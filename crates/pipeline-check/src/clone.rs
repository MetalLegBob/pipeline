//! Copies a market and everything its trades touch from a cluster into a local LiteSVM,
//! so the checks can trade against real state without sending anything to the cluster.
//!
//! Accounts come from an [`AccountSource`]: [`crate::rpc::RpcSource`] reads a cluster
//! over JSON-RPC (read-only calls only), and [`SvmSource`] reads another LiteSVM, which
//! lets the cloning be tested without a network.
//!
//! What is cloned: the router program (unless a local build is supplied) and its
//! config, the Market, the strategy's registration, program and ProgramData, the market
//! state, mints, vaults and fee accounts, each transfer hook's program, extra-account-meta
//! list and the extra accounts it resolves to, and every account
//! `pipeline_resolve_accounts` lists for every direction and size the checks use,
//! including programs among them. Programs LiteSVM ships (System, SPL Token, Token-2022,
//! Associated Token, Compute Budget and the loaders) and sysvars stay LiteSVM's own.

use std::collections::{BTreeSet, HashMap, HashSet};

use borsh::BorshDeserialize;
use litesvm::LiteSVM;
use pipeline_client::{self as client, pda, AccountMeta, Instruction, Pubkey};
use pipeline_strategy_interface::{self as psi, TradeMode};
use solana_account::Account;
use solana_keypair::Keypair;
use solana_signer::Signer;
use solana_transaction::Transaction;

use crate::checks::{exact_in_sizes, exact_out_sizes, CheckOptions, MAX_COMPUTE_UNITS};
use crate::hooks;
use crate::report::Source;
use crate::svm as vm;

/// The cluster's clock when cloning started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClusterInfo {
    pub slot: u64,
    pub epoch: u64,
    pub unix_timestamp: i64,
    pub genesis_hash: Option<String>,
}

/// An account's data length, owner and whether it is a program, without its data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AccountSize {
    pub len: usize,
    pub executable: bool,
    pub owner: Pubkey,
}

/// Somewhere to read accounts from. Implementations must only read.
pub trait AccountSource {
    /// The accounts at `keys`, in order; `None` where an account does not exist.
    fn get_accounts(&mut self, keys: &[Pubkey]) -> Result<Vec<Option<Account>>, String>;
    fn cluster_info(&mut self) -> Result<ClusterInfo, String>;

    /// The sizes of the accounts at `keys`, in order; `None` where an account does not
    /// exist. Used to check an untrusted account fits a budget before fetching it. A
    /// source that can't tell a size without the data may download it, at most
    /// `max_download` bytes of it, and report `usize::MAX` for an account over that. The
    /// default fetches the accounts, which suits a local source.
    fn account_sizes(
        &mut self,
        keys: &[Pubkey],
        max_download: usize,
    ) -> Result<Vec<Option<AccountSize>>, String> {
        let _ = max_download;
        Ok(self
            .get_accounts(keys)?
            .into_iter()
            .map(|account| {
                account.map(|a| AccountSize {
                    len: a.data.len(),
                    executable: a.executable,
                    owner: a.owner,
                })
            })
            .collect())
    }
}

/// An [`AccountSource`] backed by a LiteSVM, recording every address it was asked for.
pub struct SvmSource {
    svm: LiteSVM,
    info: ClusterInfo,
    pub requested: Vec<Pubkey>,
}

impl SvmSource {
    pub fn new(svm: LiteSVM) -> Self {
        let clock: solana_clock::Clock = svm.get_sysvar();
        SvmSource {
            svm,
            info: ClusterInfo {
                slot: clock.slot,
                epoch: clock.epoch,
                unix_timestamp: clock.unix_timestamp,
                genesis_hash: None,
            },
            requested: vec![],
        }
    }
}

impl AccountSource for SvmSource {
    fn get_accounts(&mut self, keys: &[Pubkey]) -> Result<Vec<Option<Account>>, String> {
        self.requested.extend_from_slice(keys);
        Ok(keys.iter().map(|key| self.svm.get_account(key)).collect())
    }

    fn cluster_info(&mut self) -> Result<ClusterInfo, String> {
        Ok(self.info.clone())
    }
}

/// A market cloned into a local VM, ready for [`crate::check_market_with_source`].
pub struct Cloned {
    pub svm: LiteSVM,
    pub cluster: ClusterInfo,
    /// Accounts copied from the source.
    pub accounts_cloned: usize,
    /// Things that could not be cloned, for the user's information.
    pub notes: Vec<String>,
}

impl Cloned {
    /// The report's description of where the state came from.
    pub fn source(&self) -> Source {
        Source {
            kind: "rpc".into(),
            cluster: self
                .cluster
                .genesis_hash
                .as_deref()
                .and_then(cluster_name)
                .map(str::to_string),
            genesis_hash: self.cluster.genesis_hash.clone(),
            slot: self.cluster.slot,
            unix_timestamp: self.cluster.unix_timestamp,
        }
    }
}

/// The well-known clusters, by genesis hash.
pub fn cluster_name(genesis_hash: &str) -> Option<&'static str> {
    match genesis_hash {
        "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d" => Some("mainnet-beta"),
        "EtWTRABZaYq6iMfeYKouRu166VU2xqa1wcaWoxPkrZBG" => Some("devnet"),
        "4uhcVJyU9pJkvQyS88uRDiswHXSCkY3zQawwpjk2NsNY" => Some("testnet"),
        _ => None,
    }
}

/// Clones `market` from `source`. `router_elf`, if given, replaces the cluster's router
/// program with a local build. `options` decides which trades' accounts are resolved,
/// so pass the options the checks will use.
pub fn clone_market(
    source: &mut dyn AccountSource,
    market: Pubkey,
    router_elf: Option<&[u8]>,
    options: &CheckOptions,
) -> Result<Cloned, String> {
    let cluster = source.cluster_info()?;
    let mut svm = LiteSVM::new();
    if cluster.slot > 0 {
        svm.warp_to_slot(cluster.slot);
    }
    let mut clock: solana_clock::Clock = svm.get_sysvar();
    clock.epoch = cluster.epoch;
    clock.leader_schedule_epoch = cluster.epoch + 1;
    clock.unix_timestamp = cluster.unix_timestamp;
    clock.epoch_start_timestamp = cluster.unix_timestamp;
    svm.set_sysvar(&clock);

    let mut cloner = Cloner {
        source,
        // Everything LiteSVM starts with (builtins, its bundled token programs and
        // sysvars) stays as it is.
        preexisting: HashSet::new(),
        seen: HashSet::new(),
        svm,
        accounts_cloned: 0,
        notes: vec![],
    };
    if let Some(elf) = router_elf {
        cloner
            .svm
            .add_program(client::PROGRAM_ID, elf)
            .map_err(|e| format!("the local router build does not load: {e}"))?;
        cloner.seen.insert(client::PROGRAM_ID);
        cloner.seen.insert(pda::program_data(&client::PROGRAM_ID));
    }

    cloner.fetch(&[market, pda::config(), client::PROGRAM_ID])?;
    let record = cloner
        .svm
        .get_account(&market)
        .filter(|a| a.owner == client::PROGRAM_ID)
        .and_then(|a| client::decode_market(&a.data))
        .ok_or_else(|| format!("{market} is not a Pipeline Market account"))?;
    let mint_count = record.mint_count as usize;
    let mut keys = vec![
        pda::strategy(&record.strategy_program),
        record.strategy_program,
        record.market_state,
    ];
    keys.extend(record.mints());
    keys.extend(&record.vaults[..mint_count]);
    cloner.fetch(&keys)?;

    // Fee accounts, and transfer-hook programs with their meta lists.
    let mut mints = vec![];
    for mint in record.mints() {
        match vm::mint_facts(&cloner.svm, mint) {
            Ok(facts) => mints.push(facts),
            Err(error) => return Err(format!("cannot read mint: {error}")),
        }
    }
    let mut keys = vec![];
    for mint in &mints {
        keys.push(pda::fee_account(
            &market,
            &mint.address,
            &mint.token_program,
        ));
        if let Some(hook) = mint.transfer_hook_program {
            keys.push(hook);
            keys.push(hooks::validation_address(&hook, &mint.address));
        }
    }
    cloner.fetch(&keys)?;
    cloner.fetch_hook_accounts(&record, &mints)?;
    cloner.resolve_all(&market, &record, &mints, options)?;

    Ok(Cloned {
        svm: cloner.svm,
        cluster,
        accounts_cloned: cloner.accounts_cloned,
        notes: cloner.notes,
    })
}

/// The most accounts cloned for all of a market's transfer hooks, and the most data they
/// (and the ProgramData of programs among them) may hold. Every one is an account a hook
/// is passed, and a transaction holds at most 64; a list naming more can't run anyway.
const MAX_HOOK_ACCOUNTS: usize = 64;
const MAX_HOOK_ACCOUNT_BYTES: usize = 32 << 20;

/// Why a hook account of `len` bytes (with any ProgramData) was left out.
fn too_large(key: &Pubkey, len: usize) -> String {
    format!(
        "{key} holds {len} bytes, more than is left of the {} MiB its accounts may hold; it was not cloned",
        MAX_HOOK_ACCOUNT_BYTES >> 20
    )
}

/// What is left of [`MAX_HOOK_ACCOUNTS`] and [`MAX_HOOK_ACCOUNT_BYTES`], and why
/// accounts were left out.
struct HookBudget {
    accounts: usize,
    bytes: usize,
    left_out: Vec<String>,
}

impl HookBudget {
    fn leave_out(&mut self, reason: String) {
        if !self.left_out.contains(&reason) {
            self.left_out.push(reason);
        }
    }
}

struct Cloner<'a> {
    source: &'a mut dyn AccountSource,
    svm: LiteSVM,
    preexisting: HashSet<Pubkey>,
    seen: HashSet<Pubkey>,
    accounts_cloned: usize,
    notes: Vec<String>,
}

impl Cloner<'_> {
    /// Copies the accounts at `keys` that are not already present. Programs are
    /// installed after their ProgramData, which the VM needs to load them.
    fn fetch(&mut self, keys: &[Pubkey]) -> Result<(), String> {
        let mut wanted = vec![];
        for key in keys {
            if self.seen.contains(key) || self.preexisting.contains(key) {
                continue;
            }
            if self.svm.get_account(key).is_some() {
                self.preexisting.insert(*key);
                continue;
            }
            self.seen.insert(*key);
            wanted.push(*key);
        }
        if wanted.is_empty() {
            return Ok(());
        }
        let accounts = self.source.get_accounts(&wanted)?;
        let mut programs = vec![];
        for (key, account) in wanted.into_iter().zip(accounts) {
            let Some(account) = account else {
                continue;
            };
            if account.owner == vm::SYSVAR_OWNER || account.owner == vm::NATIVE_LOADER {
                continue;
            }
            self.accounts_cloned += 1;
            if account.executable {
                programs.push((key, account));
            } else {
                self.install(key, account);
            }
        }
        let program_data: Vec<Pubkey> = programs
            .iter()
            .filter(|(_, account)| account.owner == vm::LOADER_V3)
            .map(|(key, _)| pda::program_data(key))
            .filter(|key| self.seen.insert(*key))
            .collect();
        if !program_data.is_empty() {
            let accounts = self.source.get_accounts(&program_data)?;
            for (key, account) in program_data.into_iter().zip(accounts) {
                if let Some(account) = account {
                    self.accounts_cloned += 1;
                    self.install(key, account);
                }
            }
        }
        for (key, account) in programs {
            self.install(key, account);
        }
        Ok(())
    }

    fn install(&mut self, key: Pubkey, account: Account) {
        if let Err(error) = self.svm.set_account(key, account) {
            self.notes.push(format!(
                "account {key} could not be loaded locally: {error}"
            ));
        }
    }

    /// Clones every account each mint's transfer hook is passed: what its list reads while
    /// resolving (fetched as the resolver asks for it) and then every address it resolves
    /// to, in one batch. Trader-specific accounts use placeholders and are not cloned; for
    /// a new trader they would not exist on the cluster either.
    ///
    /// The list is the token issuer's, so each account's size (a program's with its
    /// ProgramData) is checked before it is fetched, and at most [`MAX_HOOK_ACCOUNTS`]
    /// accounts and [`MAX_HOOK_ACCOUNT_BYTES`] are cloned for all hooks. What is left out
    /// is noted, and a swap that needs it fails here; it stays fetchable for anything else
    /// that names it. A source error ends the clone; a list that can't be resolved is
    /// noted.
    fn fetch_hook_accounts(
        &mut self,
        record: &client::Market,
        mints: &[vm::MintFacts],
    ) -> Result<(), String> {
        let mut budget = HookBudget {
            accounts: MAX_HOOK_ACCOUNTS,
            bytes: MAX_HOOK_ACCOUNT_BYTES,
            left_out: vec![],
        };
        for (i, mint) in mints.iter().enumerate() {
            let Some(hook) = mint.transfer_hook_program else {
                continue;
            };
            let vault = record.vaults[i];
            let transfer = client::hooks::HookTransfer {
                source: vault,
                mint: mint.address,
                destination: vault,
                authority: vm::token_owner(&self.svm, &vault).unwrap_or_default(),
                amount: 0,
            };
            let mut source_error = None;
            let resolved = hooks::resolve_all(&hook, &[transfer], |key| {
                match self.fetch_hook_accounts_batch(&[*key], &mut budget) {
                    Ok(()) => Ok(self.svm.get_account(key).map(|a| a.data)),
                    Err(error) => {
                        source_error = Some(error.clone());
                        Err(error)
                    }
                }
            });
            if let Some(error) = source_error {
                return Err(error);
            }
            match resolved {
                Ok(metas) => {
                    let keys: Vec<Pubkey> = metas.iter().map(|m| m.pubkey).collect();
                    self.fetch_hook_accounts_batch(&keys, &mut budget)?;
                }
                Err(error) => self.notes.push(format!(
                    "mint {i}'s transfer-hook accounts can't be resolved: {error}"
                )),
            }
            for reason in budget.left_out.drain(..) {
                self.notes
                    .push(format!("mint {i}'s transfer hook: {reason}"));
            }
        }
        Ok(())
    }

    /// Clones the accounts at `keys` a transfer hook needs that aren't here yet, as far as
    /// `budget` allows, sizing them first (and the ProgramData of upgradeable programs
    /// among them, which is cloned with them); records why any were left out.
    fn fetch_hook_accounts_batch(
        &mut self,
        keys: &[Pubkey],
        budget: &mut HookBudget,
    ) -> Result<(), String> {
        let mut wanted: Vec<Pubkey> = vec![];
        for key in keys {
            if !self.seen.contains(key)
                && !wanted.contains(key)
                && self.svm.get_account(key).is_none()
            {
                wanted.push(*key);
            }
        }
        if wanted.is_empty() {
            return Ok(());
        }
        let sizes = self.source.account_sizes(&wanted, budget.bytes)?;
        let program_data: Vec<Pubkey> = wanted
            .iter()
            .zip(&sizes)
            .filter(|(_, size)| size.is_some_and(|s| s.executable && s.owner == vm::LOADER_V3))
            .map(|(key, _)| pda::program_data(key))
            .collect();
        let program_data_sizes: HashMap<Pubkey, usize> = if program_data.is_empty() {
            HashMap::new()
        } else {
            let sizes = self.source.account_sizes(&program_data, budget.bytes)?;
            program_data
                .iter()
                .zip(sizes)
                .map(|(key, size)| (*key, size.map_or(0, |s| s.len)))
                .collect()
        };
        let mut accepted = vec![];
        for (key, size) in wanted.into_iter().zip(sizes) {
            let Some(size) = size else {
                // Doesn't exist: nothing to clone, and nothing to ask again.
                self.seen.insert(key);
                continue;
            };
            let program_data_len = if size.executable && size.owner == vm::LOADER_V3 {
                program_data_sizes
                    .get(&pda::program_data(&key))
                    .copied()
                    .unwrap_or(0)
            } else {
                0
            };
            let total = size.len.saturating_add(program_data_len);
            if budget.accounts == 0 {
                budget.leave_out(format!(
                    "it names more than {MAX_HOOK_ACCOUNTS} accounts; the rest were not cloned"
                ));
            } else if total > budget.bytes {
                budget.leave_out(too_large(&key, total));
            } else {
                budget.accounts -= 1;
                budget.bytes -= total;
                accepted.push((key, total));
            }
        }
        let keys: Vec<Pubkey> = accepted.iter().map(|(key, _)| *key).collect();
        self.fetch(&keys)?;
        // An account can grow between sizing and downloading: what came in larger is kept
        // only if the budget still covers the difference.
        for (key, sized) in accepted {
            let actual = self.cloned_len(&key);
            if actual <= sized {
                budget.bytes += sized - actual;
            } else if actual - sized <= budget.bytes {
                budget.bytes -= actual - sized;
            } else {
                budget.bytes += sized;
                self.forget(&key);
                budget.leave_out(too_large(&key, actual));
            }
        }
        Ok(())
    }

    /// The data cloned for `key`: its own, and its ProgramData's if it is an upgradeable
    /// program.
    fn cloned_len(&self, key: &Pubkey) -> usize {
        let Some(account) = self.svm.get_account(key) else {
            return 0;
        };
        let program_data = if account.executable && account.owner == vm::LOADER_V3 {
            self.svm
                .get_account(&pda::program_data(key))
                .map_or(0, |a| a.data.len())
        } else {
            0
        };
        account.data.len() + program_data
    }

    /// Removes a cloned account (and a program's ProgramData), as if it was never fetched.
    fn forget(&mut self, key: &Pubkey) {
        let program_data = pda::program_data(key);
        for address in [*key, program_data] {
            if self.seen.remove(&address) && self.svm.get_account(&address).is_some() {
                // A zero-lamport account is deleted from the VM's store.
                let _ = self.svm.set_account(address, Account::default());
                self.accounts_cloned = self.accounts_cloned.saturating_sub(1);
            }
        }
    }

    /// Runs `pipeline_resolve_accounts` for every trade the checks will make, fetching
    /// each round's accounts before the next round.
    fn resolve_all(
        &mut self,
        market: &Pubkey,
        record: &client::Market,
        mints: &[vm::MintFacts],
        options: &CheckOptions,
    ) -> Result<(), String> {
        let payer = Keypair::new();
        let mut trades = BTreeSet::new();
        for input in 0..mints.len() {
            for output in (0..mints.len()).filter(|o| *o != input) {
                let reserve_in = vm::token_amount(&self.svm, &record.vaults[input]).unwrap_or(0);
                let reserve_out = vm::token_amount(&self.svm, &record.vaults[output]).unwrap_or(0);
                let mut amounts = vec![0, 1];
                amounts.extend(
                    exact_in_sizes(reserve_in, mints[input].decimals, options)
                        .into_iter()
                        .map(|(_, a)| a),
                );
                for amount in amounts {
                    trades.insert((input, output, true, amount));
                }
                if record.supports_exact_out {
                    for (_, amount) in exact_out_sizes(reserve_out) {
                        trades.insert((input, output, false, amount));
                    }
                }
            }
        }
        let mut failures = HashMap::new();
        for (input, output, exact_in, amount) in trades {
            let trade = psi::TradeRequest {
                mode: if exact_in {
                    TradeMode::ExactIn
                } else {
                    TradeMode::ExactOut
                },
                input_index: input as u8,
                output_index: output as u8,
                amount,
                trader: None,
                extra: options.extra.clone(),
            };
            if let Err(error) = self.resolve(&payer, market, record, mints, &trade) {
                failures.entry(error).or_insert((input, output, amount));
            }
        }
        for (error, (input, output, amount)) in failures {
            self.notes.push(format!(
                "resolving {input}→{output} for {amount} stopped early: {error}"
            ));
        }
        Ok(())
    }

    fn resolve(
        &mut self,
        payer: &Keypair,
        market: &Pubkey,
        record: &client::Market,
        mints: &[vm::MintFacts],
        trade: &psi::TradeRequest,
    ) -> Result<(), String> {
        let input = trade.input_index as usize;
        let output = trade.output_index as usize;
        let trader = Pubkey::default();
        let fixed = vec![
            AccountMeta::new_readonly(*market, false),
            AccountMeta::new_readonly(record.market_state, false),
            AccountMeta::new_readonly(trader, false),
            AccountMeta::new_readonly(
                pda::associated_token(&trader, &mints[input].address, &mints[input].token_program),
                false,
            ),
            AccountMeta::new_readonly(
                pda::associated_token(
                    &trader,
                    &mints[output].address,
                    &mints[output].token_program,
                ),
                false,
            ),
            AccountMeta::new_readonly(record.vaults[input], false),
            AccountMeta::new_readonly(mints[input].address, false),
            AccountMeta::new_readonly(mints[output].address, false),
            AccountMeta::new_readonly(mints[input].token_program, false),
            AccountMeta::new_readonly(mints[output].token_program, false),
        ];
        vm::fund_lamports(&mut self.svm, &payer.pubkey(), 1_000_000_000);
        let mut known: Vec<Pubkey> = vec![];
        for round in 0..psi::MAX_RESOLVE_ROUNDS {
            let mut accounts = fixed.clone();
            accounts.extend(known.iter().map(|k| AccountMeta::new_readonly(*k, false)));
            let data = psi::instruction_data(
                psi::discriminator::RESOLVE_ACCOUNTS,
                &psi::ResolveRequest {
                    trade: trade.clone(),
                    round,
                },
            );
            let ix = Instruction::new_with_bytes(record.strategy_program, &data, accounts);
            self.svm.expire_blockhash();
            let tx = Transaction::new_signed_with_payer(
                &[vm::compute_limit_instruction(MAX_COMPUTE_UNITS), ix],
                Some(&payer.pubkey()),
                &[payer],
                self.svm.latest_blockhash(),
            );
            let info = self
                .svm
                .simulate_transaction(tx)
                .map_err(|failed| vm::failure_text(&failed))?;
            if info.meta.return_data.program_id != record.strategy_program {
                return Err("no return data".into());
            }
            let result = psi::ResolveResult::try_from_slice(&info.meta.return_data.data)
                .map_err(|_| "malformed return data".to_string())?;
            known = result
                .accounts
                .iter()
                .map(|a| Pubkey::new_from_array(a.address))
                .collect();
            self.fetch(&known)?;
            if result.complete {
                return Ok(());
            }
        }
        Err(format!(
            "not complete after {} rounds",
            psi::MAX_RESOLVE_ROUNDS
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An account a hook names that is left out stays fetchable: something else (the
    /// strategy, say) that needs it still gets it cloned.
    #[test]
    fn hook_accounts_left_out_can_still_be_cloned() {
        let mut source_svm = LiteSVM::new();
        let named = Pubkey::new_unique();
        source_svm
            .set_account(
                named,
                Account {
                    lamports: 1_000_000,
                    data: vec![1; 1_000],
                    owner: Pubkey::new_unique(),
                    executable: false,
                    rent_epoch: 0,
                },
            )
            .unwrap();
        let mut source = SvmSource::new(source_svm);
        let mut cloner = Cloner {
            source: &mut source,
            svm: LiteSVM::new(),
            preexisting: HashSet::new(),
            seen: HashSet::new(),
            accounts_cloned: 0,
            notes: vec![],
        };
        let mut budget = HookBudget {
            accounts: MAX_HOOK_ACCOUNTS,
            bytes: 999,
            left_out: vec![],
        };
        cloner
            .fetch_hook_accounts_batch(&[named], &mut budget)
            .unwrap();
        assert!(cloner.svm.get_account(&named).is_none());
        assert_eq!(budget.left_out, vec![too_large(&named, 1_000)]);
        cloner.fetch(&[named]).unwrap();
        assert!(cloner.svm.get_account(&named).is_some());
    }

    /// A source whose accounts are larger when fetched than when sized, as one that grew
    /// in between would be.
    struct Growing(usize);

    impl AccountSource for Growing {
        fn get_accounts(&mut self, keys: &[Pubkey]) -> Result<Vec<Option<Account>>, String> {
            Ok(keys
                .iter()
                .map(|_| {
                    Some(Account {
                        lamports: 1_000_000_000,
                        data: vec![1; self.0],
                        owner: Pubkey::new_from_array([7; 32]),
                        executable: false,
                        rent_epoch: 0,
                    })
                })
                .collect())
        }

        fn cluster_info(&mut self) -> Result<ClusterInfo, String> {
            Err("unused".into())
        }

        fn account_sizes(
            &mut self,
            keys: &[Pubkey],
            _max_download: usize,
        ) -> Result<Vec<Option<AccountSize>>, String> {
            Ok(keys
                .iter()
                .map(|_| {
                    Some(AccountSize {
                        len: 100,
                        executable: false,
                        owner: Pubkey::new_from_array([7; 32]),
                    })
                })
                .collect())
        }
    }

    /// An account that comes in larger than it was sized is kept only if the budget still
    /// covers it.
    #[test]
    fn hook_accounts_that_grew_are_checked_again() {
        for (budget_bytes, kept) in [(5_000, true), (1_500, false)] {
            let mut source = Growing(2_000);
            let mut cloner = Cloner {
                source: &mut source,
                svm: LiteSVM::new(),
                preexisting: HashSet::new(),
                seen: HashSet::new(),
                accounts_cloned: 0,
                notes: vec![],
            };
            let mut budget = HookBudget {
                accounts: MAX_HOOK_ACCOUNTS,
                bytes: budget_bytes,
                left_out: vec![],
            };
            let named = Pubkey::new_unique();
            cloner
                .fetch_hook_accounts_batch(&[named], &mut budget)
                .unwrap();
            assert_eq!(cloner.svm.get_account(&named).is_some(), kept);
            if kept {
                assert_eq!(budget.bytes, budget_bytes - 2_000);
            } else {
                assert_eq!(budget.bytes, budget_bytes);
                assert_eq!(budget.left_out, vec![too_large(&named, 2_000)]);
                assert!(!cloner.seen.contains(&named));
            }
        }
    }
}
