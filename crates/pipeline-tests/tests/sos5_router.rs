//! Fifth Stronghold of Security audit, router hypotheses R04 to R08 and L01, and two
//! questions about honest trades: whether the wrapped-SOL rule ever refuses or
//! under-credits one (X2), and what a four-hop route of hooked mints costs (X1).
//!
//! L01, R04 and R05 are accepted limits, asserted as they are today: a token's transfer
//! hook acting with rights the trader gave it, or paying the trader what it owed them.

#![allow(clippy::result_large_err)]

mod common;
mod router_batch;

use borsh::BorshDeserialize;
use common::*;
use pipeline_client::wallet::{set_compute_unit_limit, system_transfer};
use pipeline_client::{self as client, pda, AccountMeta, FeeSide, Instruction, Pubkey};
use pipeline_strategy_interface::{self as psi, fees};
use router_batch::{set_lookup_table, sol_market, wsol_account, FROZEN, NATIVE, TOKEN};
use solana_account::Account;
use solana_keypair::Keypair;
use solana_message::{v0, AddressLookupTableAccount, VersionedMessage};
use solana_signer::Signer;
use solana_transaction::versioned::VersionedTransaction;

const TOKEN_2022: Pubkey = client::TOKEN_2022_PROGRAM_ID;
const NATIVE_2022: Pubkey = spl_token_2022_interface::native_mint::ID;
const SCRIPT_ID: Pubkey = Pubkey::new_from_array(*b"scripted-strategy-sos5-router-t!");
/// `test-hook-refill`: on each transfer of its mint it moves the whole balance of one
/// account to another, signed by its PDA.
const HOOK: Pubkey = client::pubkey!("BfAcC8daPZSS4iEYz1figEshePUr96gDFwtytn7DyNZ4");
const EXECUTE: [u8; 8] = [105, 37, 101, 197, 75, 251, 102, 26];

const AMOUNT_IN: u64 = 1_000_000;
const PAY: u64 = 40_000_000;
const BPS: u16 = 500;

// ------------------------------------------------------------------------------ tokens

#[derive(Clone, Copy, Debug, PartialEq)]
struct Token {
    mint: Pubkey,
    program: Pubkey,
}

const WSOL: Token = Token {
    mint: NATIVE,
    program: TOKEN,
};
const WSOL_2022: Token = Token {
    mint: NATIVE_2022,
    program: TOKEN_2022,
};

impl Token {
    fn spl(env: &mut Env) -> Self {
        Token {
            mint: env.create_mint(&TOKEN, 6, None, None),
            program: TOKEN,
        }
    }

    fn hooked(env: &mut Env, hook: Pubkey) -> Self {
        Token {
            mint: env.create_mint(&TOKEN_2022, 6, None, Some(hook)),
            program: TOKEN_2022,
        }
    }

    /// `owner`'s associated account, holding `amount`.
    fn account(&self, env: &mut Env, owner: &Pubkey, amount: u64) -> Pubkey {
        let account = env.create_ata(owner, &self.mint, &self.program);
        if amount > 0 {
            if self.mint == NATIVE || self.mint == NATIVE_2022 {
                park(env, &account, amount);
                let sync =
                    spl_token_2022_interface::instruction::sync_native(&self.program, &account)
                        .unwrap();
                env.send(&[sync], &[]).expect("wrap SOL");
            } else {
                env.mint_to(&self.mint, &self.program, &account, amount);
            }
        }
        account
    }
}

/// Sends `account` lamports without syncing them.
fn park(env: &mut Env, account: &Pubkey, lamports: u64) {
    let admin = env.admin.pubkey();
    env.send(&[system_transfer(&admin, account, lamports)], &[])
        .expect("send lamports");
}

/// `Approve`, of either token program.
fn approve(env: &mut Env, account: &Pubkey, owner: &Keypair, delegate: &Pubkey, amount: u64) {
    let program = env.svm.get_account(account).unwrap().owner;
    let mut data = vec![4u8];
    data.extend_from_slice(&amount.to_le_bytes());
    let metas = vec![
        AccountMeta::new(*account, false),
        AccountMeta::new_readonly(*delegate, false),
        AccountMeta::new_readonly(owner.pubkey(), true),
    ];
    let ix = Instruction::new_with_bytes(program, &data, metas);
    env.send(&[ix], &[owner]).expect("approve");
}

fn delegated_amount(env: &Env, account: &Pubkey) -> u64 {
    u64::from_le_bytes(env.account_data(account)[121..129].try_into().unwrap())
}

// ---------------------------------------------------------------------- transfer hooks

fn stash_authority(hook: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[b"stash"], hook).0
}

fn validation(hook: &Pubkey, mint: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[b"extra-account-metas", mint.as_ref()], hook).0
}

/// Makes `hook` move the balance of `from` to `to` (both SPL) on every transfer of `mint`,
/// or do nothing. Returns the accounts such a transfer needs: the hook's program and
/// validation account first.
fn set_hook(
    env: &mut Env,
    hook: &Pubkey,
    mint: &Pubkey,
    from_to: Option<(Pubkey, Pubkey)>,
) -> Vec<AccountMeta> {
    let entries = from_to.map_or(vec![], |(from, to)| {
        vec![
            AccountMeta::new(from, false),
            AccountMeta::new_readonly(stash_authority(hook), false),
            AccountMeta::new(to, false),
            AccountMeta::new_readonly(TOKEN, false),
        ]
    });
    let mut data = EXECUTE.to_vec();
    data.extend_from_slice(&(4 + 35 * entries.len() as u32).to_le_bytes());
    data.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for entry in &entries {
        data.push(0);
        data.extend_from_slice(entry.pubkey.as_ref());
        data.extend_from_slice(&[0, entry.is_writable as u8]);
    }
    let address = validation(hook, mint);
    let account = Account {
        lamports: env.svm.minimum_balance_for_rent_exemption(data.len()),
        data,
        owner: *hook,
        executable: false,
        rent_epoch: 0,
    };
    env.svm.set_account(address, account).unwrap();
    let mut metas = vec![
        AccountMeta::new_readonly(*hook, false),
        AccountMeta::new_readonly(address, false),
    ];
    metas.extend(entries);
    metas
}

fn load_hook(env: &mut Env, hook: &Pubkey) {
    env.svm
        .add_program_from_file(*hook, sbf_dir().join("test_hook_refill.so"))
        .unwrap();
}

// -------------------------------------------------------------------- scripted markets

/// Positions among the accounts the scripted strategy receives.
const STATE: u8 = 1;
const TRADER_OUTPUT: u8 = 4;
const OUTPUT_MINT: u8 = 7;
const OUTPUT_PROGRAM: u8 = 9;
const VAULT_OUT: u8 = 10;

/// Pays the trader by token transfer, passing the token program the first `hooks` of the
/// strategy accounts after the vault.
fn pays(amount: u64, hooks: u8) -> Vec<u8> {
    let mut script = vec![15, VAULT_OUT, OUTPUT_MINT, TRADER_OUTPUT, STATE, 0];
    script.extend_from_slice(&amount.to_le_bytes());
    script.push(hooks);
    script.extend((0..hooks).map(|i| VAULT_OUT + 1 + i));
    script
}

/// `SyncNative` on the trader's output account, with the accounts of [`sync_accounts`]. The
/// market's state goes along because the runtime wants every account whose lamports moved
/// in the call; the token program ignores what follows the rent sysvar.
fn syncs() -> Vec<u8> {
    vec![
        8,
        OUTPUT_PROGRAM,
        3,
        TRADER_OUTPUT,
        1,
        VAULT_OUT + 1,
        0,
        STATE,
        1,
        1,
        17,
    ]
}

fn sync_accounts() -> [AccountMeta; 1] {
    [AccountMeta::new_readonly(RENT_SYSVAR, false)]
}

/// Pays the trader's wrapped SOL in lamports, then syncs them.
fn pays_in_lamports(amount: u64) -> Vec<u8> {
    let mut script = vec![6, STATE, TRADER_OUTPUT, 0];
    script.extend_from_slice(&amount.to_le_bytes());
    script.extend(syncs());
    script
}

/// A market whose strategy runs the script each swap carries.
struct Market {
    state: Pubkey,
    input: Token,
    output: Token,
    vault_in: Pubkey,
    vault_out: Pubkey,
}

fn new_env() -> Env {
    let mut env = Env::new();
    env.register(&SCRIPT_ID, "test_strategy_script");
    load_hook(&mut env, &HOOK);
    let admin = env.admin.pubkey();
    let ix = spl_token_2022_interface::instruction::create_native_mint(&TOKEN_2022, &admin);
    env.send(&[ix.unwrap()], &[])
        .expect("Token-2022 wrapped SOL");
    env
}

fn market(env: &mut Env, input: Token, output: Token) -> Market {
    let nonce = Pubkey::new_unique().to_bytes();
    let (state, bump) = Pubkey::find_program_address(&[b"script", &nonce], &SCRIPT_ID);
    let vault_in = input.account(env, &state, 0);
    let vault_out = output.account(env, &state, 10 * SOL);
    let info = psi::encode_market_info(
        &psi::MarketInfo {
            mints: vec![input.mint.to_bytes(), output.mint.to_bytes()],
            vaults: vec![vault_in.to_bytes(), vault_out.to_bytes()],
            supports_exact_out: false,
        },
        None,
    );
    let mut data = vec![0u8; 512];
    data[..32].copy_from_slice(&nonce);
    data[32] = bump;
    data[33..35].copy_from_slice(&(info.len() as u16).to_le_bytes());
    data[35..35 + info.len()].copy_from_slice(&info);
    let account = Account {
        lamports: 10 * SOL,
        data,
        owner: SCRIPT_ID,
        executable: false,
        rent_epoch: 0,
    };
    env.svm.set_account(state, account).unwrap();
    let admin = env.admin.pubkey();
    let key = pda::market(&SCRIPT_ID, &state);
    let mut ixs = vec![client::register_existing_market(
        &admin,
        &SCRIPT_ID,
        &state,
        vec![],
    )];
    for token in [input, output] {
        ixs.push(client::init_fee_account(
            &admin,
            &key,
            &token.mint,
            &token.program,
        ));
    }
    env.send(&ixs, &[]).expect("scripted market");
    Market {
        state,
        input,
        output,
        vault_in,
        vault_out,
    }
}

impl Market {
    /// A swap's accounts. `output_hooks` follow the vault; `input_hooks` come last.
    fn accounts(
        &self,
        trader: &Pubkey,
        [trader_input, trader_output]: [Pubkey; 2],
        output_hooks: &[AccountMeta],
        input_hooks: &[AccountMeta],
    ) -> client::SwapAccounts {
        let mut strategy_accounts = vec![AccountMeta::new(self.vault_out, false)];
        strategy_accounts.extend_from_slice(output_hooks);
        client::SwapAccounts {
            trader: *trader,
            strategy_program: SCRIPT_ID,
            market_state: self.state,
            trader_input,
            trader_output,
            input_vault: self.vault_in,
            input_mint: self.input.mint,
            output_mint: self.output.mint,
            input_token_program: self.input.program,
            output_token_program: self.output.program,
            integrator_fee_account: None,
            strategy_accounts,
            input_hook_accounts: input_hooks.to_vec(),
        }
    }
}

fn swap_args(min: u64, integrator_fee_bps: u16, script: Vec<u8>) -> client::SwapArgs {
    client::SwapArgs {
        integrator_fee_bps,
        extra: script,
        ..exact_in(AMOUNT_IN, min)
    }
}

fn hop(accounts: client::SwapAccounts, script: Vec<u8>) -> client::RouteHopSpec {
    client::RouteHopSpec {
        fee_side: FeeSide::by_default(&accounts.output_mint),
        accounts,
        extra: script,
    }
}

fn only_event(meta: &litesvm::types::TransactionMetadata) -> pipeline_events::SwapEvent {
    let mut events = swap_events(meta);
    assert_eq!(events.len(), 1);
    events.remove(0)
}

fn bps_of(amount: u64) -> u64 {
    fees::ceil_bps(amount, BPS as u64).unwrap()
}

// --------------------------------------------------------------------------------- L01

/// Accepted limit (L01, R01). An input mint's hook that may spend from the trader's SPL
/// output account can move out what the account already held, so that much less counts as
/// received and both output-side fees fall, to 0 when the account held the whole payout.
/// It may spend from it because the trader approved it, or because it owns the account.
/// The trader signs a minimum below what counts as received.
#[test]
fn l01_a_hook_the_trader_lets_spend_their_output_lowers_the_output_side_fees() {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Right {
        Approved,
        Owns,
    }
    for (right, held) in [
        (Right::Approved, 0),
        (Right::Approved, PAY / 4),
        (Right::Approved, PAY),
        (Right::Owns, PAY),
    ] {
        let mut env = new_env();
        let token = Token::hooked(&mut env, HOOK);
        let m = market(&mut env, token, WSOL);
        let trader = env.funded_keypair();
        let input = token.account(&mut env, &trader.pubkey(), SOL);
        let hook_pda = stash_authority(&HOOK);
        let output = match right {
            Right::Approved => {
                let account = WSOL.account(&mut env, &trader.pubkey(), held);
                approve(&mut env, &account, &trader, &hook_pda, u64::MAX);
                account
            }
            Right::Owns => WSOL.account(&mut env, &hook_pda, held),
        };
        let issuer = WSOL.account(&mut env, &Pubkey::new_unique(), 0);
        let integrator = WSOL.account(&mut env, &Pubkey::new_unique(), 0);
        let hooks = set_hook(&mut env, &HOOK, &token.mint, Some((output, issuer)));
        let accounts = client::SwapAccounts {
            integrator_fee_account: Some(integrator),
            ..m.accounts(&trader.pubkey(), [input, output], &[], &hooks)
        };
        let counted = PAY - held;
        let fees = fees::pipeline_fee(counted) + bps_of(counted);

        let above = swap_args(counted - fees + 1, BPS, pays(PAY, 0));
        let refused = env.send(&[client::swap(&accounts, &above)], &[&trader]);
        assert_fails_with(refused, "InsufficientOutput");

        let args = swap_args(counted - fees, BPS, pays(PAY, 0));
        let meta = env
            .send(&[client::swap(&accounts, &args)], &[&trader])
            .unwrap_or_else(|e| panic!("{right:?} {held}: {e:?}"));
        let event = only_event(&meta);
        assert_eq!(event.received, counted, "the strategy paid {PAY}");
        assert_eq!(event.pipeline_fee, fees::pipeline_fee(counted));
        assert_eq!(event.integrator_fee, bps_of(counted));
        assert_eq!(env.token_balance(&integrator), event.integrator_fee);
        // Nothing is lost: the hook holds what it moved, the account the rest.
        assert_eq!(env.token_balance(&issuer), held);
        assert_eq!(env.token_balance(&output), PAY - fees);
    }
}

// --------------------------------------------------------------------------------- R04

/// A trader with wrapped SOL that the hook of `token` may spend, and does on each
/// transfer of `token` it gets its accounts for.
struct Approval {
    env: Env,
    token: Token,
    trader: Keypair,
    wsol: Pubkey,
    tokens: Pubkey,
    sink: Pubkey,
    hooks: Vec<AccountMeta>,
}

fn approval() -> Approval {
    let mut env = new_env();
    let token = Token::hooked(&mut env, HOOK);
    let trader = env.funded_keypair();
    let wsol = WSOL.account(&mut env, &trader.pubkey(), SOL);
    let tokens = token.account(&mut env, &trader.pubkey(), 0);
    let sink = WSOL.account(&mut env, &Pubkey::new_unique(), 0);
    approve(&mut env, &wsol, &trader, &stash_authority(&HOOK), u64::MAX);
    let hooks = set_hook(&mut env, &HOOK, &token.mint, Some((wsol, sink)));
    Approval {
        env,
        token,
        trader,
        wsol,
        tokens,
        sink,
        hooks,
    }
}

/// Accepted limit (R04). `trader_spent <= amount_in` is checked before the fee transfers.
/// An output mint's hook running in the integrator's fee transfer can still take the
/// trader's input token, up to the approval the trader gave it. The same debit during the
/// strategy's call is refused.
#[test]
fn r04_a_hook_can_spend_its_approval_on_the_input_during_an_output_side_fee() {
    // How many hook accounts the strategy passes with its payout: the program alone, for
    // which this hook does nothing, or all of them.
    for (passed, refused) in [(1, false), (6, true)] {
        let mut w = approval();
        let m = market(&mut w.env, WSOL, w.token);
        let integrator = w.token.account(&mut w.env, &Pubkey::new_unique(), 0);
        let accounts = client::SwapAccounts {
            integrator_fee_account: Some(integrator),
            ..m.accounts(&w.trader.pubkey(), [w.wsol, w.tokens], &w.hooks, &[])
        };
        let args = swap_args(PAY - bps_of(PAY), BPS, pays(PAY, passed));
        let result = w.env.send(&[client::swap(&accounts, &args)], &[&w.trader]);
        if refused {
            assert_fails_with(result, "SpendLimitExceeded");
            assert_eq!(w.env.token_balance(&w.wsol), SOL);
            continue;
        }
        let event = only_event(&result.expect("swap"));
        assert_eq!(event.net_sent, AMOUNT_IN, "the event leaves the debit out");
        assert_eq!(event.pipeline_fee, fees::pipeline_fee(AMOUNT_IN));
        assert_eq!(w.env.token_balance(&w.wsol), 0);
        let taken = SOL - AMOUNT_IN - event.pipeline_fee;
        assert_eq!(w.env.token_balance(&w.sink), taken);
        assert_eq!(w.env.token_balance(&w.tokens), event.kept());
    }
}

/// Accepted limit (R04), without an integrator: in a route, no later hop measures the
/// first hop's input account, and hop 2's input transfer runs the hook.
#[test]
fn r04_a_hook_can_spend_its_approval_on_a_routes_input_in_a_later_hop() {
    let mut w = approval();
    let last = Token::spl(&mut w.env);
    let first_market = market(&mut w.env, WSOL, w.token);
    let second_market = market(&mut w.env, w.token, last);
    let trader = w.trader.pubkey();
    let out = last.account(&mut w.env, &trader, 0);
    let hops = [
        hop(
            first_market.accounts(&trader, [w.wsol, w.tokens], &w.hooks[..2], &[]),
            pays(PAY, 1),
        ),
        hop(
            second_market.accounts(&trader, [w.tokens, out], &[], &w.hooks),
            pays(PAY, 0),
        ),
    ];
    let ix = client::route(&trader, None, &hops, AMOUNT_IN, PAY, 0);
    let sent = send_with_tables(&mut w.env, &[ix], &w.trader, &[]);
    let meta = sent.result.expect("route");
    let result = client::RouteResult::try_from_slice(&meta.return_data.data).unwrap();
    assert_eq!(result.net_sent, AMOUNT_IN);
    assert_eq!(w.env.token_balance(&w.wsol), 0);
    let taken = SOL - AMOUNT_IN - result.input_pipeline_fee;
    assert_eq!(w.env.token_balance(&w.sink), taken);
    assert_eq!(w.env.token_balance(&out), PAY);
}

// --------------------------------------------------------------------------------- R05

/// Accepted limit (R05). Tokens a third party owed the trader, paid into their output
/// account by code the swap runs, count as output: they can meet the minimum, and the
/// output-side fees are charged on them too.
#[test]
fn r05_money_owed_to_the_trader_and_paid_during_the_swap_counts_as_output() {
    const OWED: u64 = 100_000_000;
    // (paid by the strategy, owed by the hook)
    for (paid, owed) in [(PAY, 0), (PAY, OWED), (0, OWED)] {
        let mut env = new_env();
        let token = Token::hooked(&mut env, HOOK);
        let m = market(&mut env, token, WSOL);
        let trader = env.funded_keypair();
        let input = token.account(&mut env, &trader.pubkey(), SOL);
        let output = WSOL.account(&mut env, &trader.pubkey(), 0);
        let vesting = WSOL.account(&mut env, &stash_authority(&HOOK), owed);
        let integrator = WSOL.account(&mut env, &Pubkey::new_unique(), 0);
        let hooks = set_hook(&mut env, &HOOK, &token.mint, Some((vesting, output)));
        let accounts = client::SwapAccounts {
            integrator_fee_account: Some(integrator),
            ..m.accounts(&trader.pubkey(), [input, output], &[], &hooks)
        };
        let counted = paid + owed;
        let kept = counted - fees::pipeline_fee(counted) - bps_of(counted);
        let script = if paid > 0 { pays(paid, 0) } else { vec![] };
        let args = swap_args(kept, BPS, script);
        let meta = env
            .send(&[client::swap(&accounts, &args)], &[&trader])
            .expect("the minimum is met");
        let event = only_event(&meta);
        assert_eq!(event.received, counted);
        assert_eq!(event.pipeline_fee, fees::pipeline_fee(counted));
        assert_eq!(event.integrator_fee, bps_of(counted));
        assert_eq!(env.token_balance(&output), kept);
    }
}

// ------------------------------------------------------------------- R06, R07 and X2

const RENT_SYSVAR: Pubkey = client::pubkey!("SysvarRent111111111111111111111111111111111");
/// Lamports per byte today, after SIMD-0438, and at half of today's.
const RENT_NOW: u64 = 2_575;
const RENT_RISEN: u64 = 6_960;
const RENT_FALLEN: u64 = 1_287;

fn set_rent(env: &mut Env, per_byte: u64) {
    let mut account = env.svm.get_account(&RENT_SYSVAR).expect("rent sysvar");
    account.data[..8].copy_from_slice(&per_byte.to_le_bytes());
    env.svm.set_account(RENT_SYSVAR, account).unwrap();
}

/// The strategy can't pay with SOL the trader already had in the output account, in either
/// wrapped-SOL mint, or between the two.
#[test]
fn r06_the_wrapped_sol_rule_covers_both_native_mints() {
    let mut env = new_env();
    let token = Token::spl(&mut env);
    for (from, to) in [
        (token, WSOL),
        (token, WSOL_2022),
        (WSOL, WSOL_2022),
        (WSOL_2022, WSOL),
    ] {
        let m = market(&mut env, from, to);
        let trader = env.funded_keypair();
        let input = from.account(&mut env, &trader.pubkey(), SOL);
        let output = to.account(&mut env, &trader.pubkey(), 0);
        park(&mut env, &output, SOL);
        let accounts = m.accounts(&trader.pubkey(), [input, output], &sync_accounts(), &[]);
        let start = env.svm.clone();
        // (the strategy's script, the minimum) -> what counts as received.
        for (script, min, received) in [
            (syncs(), 1, None),
            (syncs(), 0, Some(0)),
            (pays(PAY, 0), 1, Some(PAY)),
            ([pays(PAY, 0), syncs()].concat(), 1, Some(PAY)),
            (pays_in_lamports(PAY), 1, Some(PAY)),
            (pays_in_lamports(PAY), PAY + 1, None),
        ] {
            env.svm = start.clone();
            let ix = client::swap(&accounts, &swap_args(min, 0, script));
            let result = env.send(&[ix], &[&trader]);
            match received {
                None => assert_fails_with(result, "InsufficientOutput"),
                Some(received) => {
                    let event = only_event(&result.expect("swap"));
                    assert_eq!(event.received, received, "{from:?} to {to:?}");
                }
            }
        }
    }
}

/// X2 and R07. Whatever the state of the trader's wrapped-SOL account, a payout by token
/// transfer is credited exactly. So is one in lamports and a `SyncNative`, except that the
/// first sync after a rent rise moves the rise out of the account's token balance and into
/// its rent reserve. That is the token program's doing: what the router credits is then
/// exactly what the token balance gained, and a balance that fell is refused as it always
/// was. SOL already waiting in the account makes up for the rise.
#[test]
fn x2_an_honest_wrapped_sol_payout_is_credited_in_full_whatever_the_accounts_state() {
    let mut refused = 0;
    let mut short = 0;
    for to in [WSOL, WSOL_2022] {
        let mut env = new_env();
        let token = Token::spl(&mut env);
        let m = market(&mut env, token, to);
        let trader = env.funded_keypair();
        let input = token.account(&mut env, &trader.pubkey(), SOL);
        let output = to.account(&mut env, &trader.pubkey(), 0);
        let accounts = m.accounts(&trader.pubkey(), [input, output], &sync_accounts(), &[]);
        let empty = env.svm.clone();
        let bytes = 128 + env.account_data(&output).len() as u64;
        let rise = bytes * (RENT_RISEN - RENT_NOW);

        for rent in [RENT_NOW, RENT_RISEN, RENT_FALLEN] {
            for held in [0, SOL] {
                for parked in [0, 1, rise, SOL] {
                    for paid in [1, 100_000, rise, PAY] {
                        for in_lamports in [false, true] {
                            env.svm = empty.clone();
                            to.account(&mut env, &trader.pubkey(), held);
                            if parked > 0 {
                                park(&mut env, &output, parked);
                            }
                            set_rent(&mut env, rent);
                            let before = env.lamports(&output);
                            // What a sync adds to the token balance.
                            let gained = paid as i64 + parked as i64
                                - bytes as i64 * (rent as i64 - RENT_NOW as i64);
                            let (script, received) = if in_lamports {
                                (pays_in_lamports(paid), (paid as i64).min(gained))
                            } else {
                                (pays(paid, 0), paid as i64)
                            };
                            let case = format!(
                                "{to:?} rent {rent} held {held} parked {parked} paid {paid} \
                                 in lamports {in_lamports}"
                            );
                            let fee_side = FeeSide::by_default(&to.mint);
                            let kept = |received: u64| match fee_side {
                                FeeSide::Output => received - fees::pipeline_fee(received),
                                FeeSide::Input => received,
                            };
                            let min = kept(received.max(0) as u64);
                            let ix = client::swap(&accounts, &swap_args(min, 0, script));
                            let result = env.send(&[ix], &[&trader]);
                            if received < 0 {
                                assert_eq!(rent, RENT_RISEN, "{case}");
                                assert!(parked + paid < rise, "{case}");
                                assert!(result.is_err(), "{case}");
                                if held > 0 {
                                    assert_fails_with(result, "OutputDecreased");
                                }
                                refused += 1;
                                continue;
                            }
                            let received = received as u64;
                            if received < paid {
                                assert_eq!(rent, RENT_RISEN, "{case}");
                                assert!(in_lamports && parked < rise, "{case}");
                                short += 1;
                            }
                            let meta = result.unwrap_or_else(|e| panic!("{case}: {e:?}"));
                            let event = only_event(&meta);
                            assert_eq!(event.received, received, "{case}");
                            assert_eq!(event.kept(), min, "{case}");
                            let fee = received - min;
                            assert_eq!(env.lamports(&output), before + paid - fee, "{case}");
                        }
                    }
                }
            }
        }
    }
    println!("after a rent rise: {refused} lamport payouts refused, {short} credited short");
    assert!(refused > 0 && short > 0);
}

/// X2 in a route: a middle hop through the trader's wrapped SOL passes on exactly what the
/// first hop delivered and leaves what was in the account alone.
#[test]
fn x2_a_route_through_wrapped_sol_leaves_the_accounts_own_sol_alone() {
    for middle in [WSOL, WSOL_2022] {
        let mut env = new_env();
        let (first, last) = (Token::spl(&mut env), Token::spl(&mut env));
        let markets = [
            market(&mut env, first, middle),
            market(&mut env, middle, last),
        ];
        let trader = env.funded_keypair();
        let key = trader.pubkey();
        let input = first.account(&mut env, &key, SOL);
        let wrapped = middle.account(&mut env, &key, 0);
        let output = last.account(&mut env, &key, 0);
        let start = env.svm.clone();
        for rent in [RENT_NOW, RENT_RISEN, RENT_FALLEN] {
            for (held, parked) in [(0, 0), (0, SOL), (SOL, 0), (SOL, SOL)] {
                for in_lamports in [false, true] {
                    env.svm = start.clone();
                    middle.account(&mut env, &key, held);
                    if parked > 0 {
                        park(&mut env, &wrapped, parked);
                    }
                    set_rent(&mut env, rent);
                    let before = env.lamports(&wrapped);
                    let first_script = if in_lamports {
                        pays_in_lamports(PAY)
                    } else {
                        pays(PAY, 0)
                    };
                    let hops = [
                        hop(
                            markets[0].accounts(&key, [input, wrapped], &sync_accounts(), &[]),
                            first_script,
                        ),
                        hop(
                            markets[1].accounts(&key, [wrapped, output], &[], &[]),
                            pays(PAY, 0),
                        ),
                    ];
                    let ix = client::route(&key, None, &hops, AMOUNT_IN, PAY, 0);
                    let case = format!("{middle:?} {rent} {held} {parked} {in_lamports}");
                    let meta = send_with_tables(&mut env, &[ix], &trader, &[])
                        .result
                        .unwrap_or_else(|e| panic!("{case}: {e:?}"));
                    let events = swap_events(&meta);
                    let bytes = 128 + env.account_data(&wrapped).len() as u64;
                    let rise = bytes * rent.saturating_sub(RENT_NOW);
                    let short = if in_lamports {
                        rise.saturating_sub(parked)
                    } else {
                        0
                    };
                    assert_eq!(events[0].received, PAY - short, "{case}");
                    let spent = events[1].net_sent + events[1].pipeline_fee;
                    assert_eq!(events[1].fee_mint, middle.mint);
                    let dust = events[0].kept() - spent;
                    assert!(dust <= 1, "{case}: {dust}");
                    assert_eq!(env.lamports(&wrapped), before + short + dust, "{case}");
                }
            }
        }
    }
}

// --------------------------------------------------------------------------------- R08

/// A trader who only holds approvals on someone else's accounts trades exactly as the
/// owner would, on a route that comes back to the account it started from, and needs an
/// approval for no more than what the router moves.
#[test]
fn r08_a_delegate_can_run_a_route_that_returns_to_its_first_account() {
    let run = |approvals: Option<[u64; 2]>| {
        let mut env = Env::new();
        let token = Token::spl(&mut env);
        let pool = sol_market(&mut env, token.mint);
        let owner = env.funded_keypair();
        let wsol = wsol_account(&mut env, &owner.pubkey(), 10 * SOL);
        let tokens = token.account(&mut env, &owner.pubkey(), SOL);
        let integrator = token.account(&mut env, &Pubkey::new_unique(), 0);
        let signer = match approvals {
            None => owner.insecure_clone(),
            Some([sol, token_amount]) => {
                let delegate = env.funded_keypair();
                approve(&mut env, &wsol, &owner, &delegate.pubkey(), sol);
                approve(&mut env, &tokens, &owner, &delegate.pubkey(), token_amount);
                delegate
            }
        };
        let key = signer.pubkey();
        let hops = [
            cp_swap_accounts(&pool, &key, &NATIVE, &wsol, &token.mint, &tokens),
            cp_swap_accounts(&pool, &key, &token.mint, &tokens, &NATIVE, &wsol),
        ]
        .map(|accounts| hop(accounts, vec![]));
        let ix = client::route(&key, Some(integrator), &hops, SOL, 1, BPS);
        let result = send_with_tables(&mut env, &[ix], &signer, &[]).result;
        result.map(|meta| {
            let balances = [wsol, tokens, integrator].map(|a| env.token_balance(&a));
            let left = [wsol, tokens].map(|a| delegated_amount(&env, &a));
            (swap_events(&meta), balances, left)
        })
    };
    let (events, balances, _) = run(None).expect("the owner");
    assert_eq!(events[0].integrator_fee, bps_of(events[0].received));
    assert_eq!(events[0].fee_mint, NATIVE);
    assert_eq!(events[1].fee_mint, NATIVE);
    let sol = events[0].net_sent + events[0].pipeline_fee + events[1].pipeline_fee;
    let tokens = events[0].integrator_fee + events[1].net_sent;

    let (delegated, same_balances, left) = run(Some([sol, tokens])).expect("the delegate");
    assert_eq!(same_balances, balances);
    assert_eq!(left, [0, 0]);
    for (delegated, owned) in delegated.iter().zip(&events) {
        assert_eq!(delegated.received, owned.received);
        assert_eq!(delegated.kept(), owned.kept());
        assert_eq!(delegated.net_sent, owned.net_sent);
    }
    assert!(run(Some([sol - 1, tokens])).is_err());
    assert!(run(Some([sol, tokens - 1])).is_err());
}

/// An owner who approved themselves spends their own approval; a sale with both fees taken
/// in the output works the same.
#[test]
fn r08_an_owner_who_approved_themselves_pays_the_same_output_side_fees() {
    let run = |approves: bool| {
        let mut env = Env::new();
        let token = Token::spl(&mut env);
        let pool = sol_market(&mut env, token.mint);
        let owner = env.funded_keypair();
        let key = owner.pubkey();
        let tokens = token.account(&mut env, &key, SOL);
        let wsol = wsol_account(&mut env, &key, SOL);
        let integrator = WSOL.account(&mut env, &Pubkey::new_unique(), 0);
        if approves {
            approve(&mut env, &wsol, &owner, &key, SOL);
            approve(&mut env, &tokens, &owner, &key, SOL);
        }
        let accounts = client::SwapAccounts {
            integrator_fee_account: Some(integrator),
            ..cp_swap_accounts(&pool, &key, &token.mint, &tokens, &NATIVE, &wsol)
        };
        let ix = client::swap(&accounts, &swap_args(1, BPS, vec![]));
        let event = only_event(&env.send(&[ix], &[&owner]).expect("sell"));
        assert_eq!(env.token_balance(&wsol), SOL + event.kept());
        if approves {
            let fees = event.pipeline_fee + event.integrator_fee;
            assert_eq!(delegated_amount(&env, &wsol), SOL - fees);
            assert_eq!(delegated_amount(&env, &tokens), SOL - AMOUNT_IN);
        }
        (event.received, event.pipeline_fee, event.integrator_fee)
    };
    assert_eq!(run(true), run(false));
}

// --------------------------------------------------------------------------------- X1

const TRACE_LIMIT: usize = 64;
const LOCK_LIMIT: usize = 64;
const COMPUTE_LIMIT: u64 = 1_400_000;
const HOPS: usize = 4;

struct Sent {
    result: TxResult,
    /// Serialised transaction size.
    bytes: usize,
    /// Accounts the transaction locks.
    locks: usize,
}

/// Sends a v0 transaction paid for and signed by `signer`, loading what it can from
/// `tables`. Unlike `send_v0` it reports the size, so a test can say what does not fit.
fn send_with_tables(
    env: &mut Env,
    ixs: &[Instruction],
    signer: &Keypair,
    tables: &[AddressLookupTableAccount],
) -> Sent {
    env.svm.expire_blockhash();
    let blockhash = env.svm.latest_blockhash();
    let message = v0::Message::try_compile(&signer.pubkey(), ixs, tables, blockhash).unwrap();
    let loaded: usize = message
        .address_table_lookups
        .iter()
        .map(|l| l.writable_indexes.len() + l.readonly_indexes.len())
        .sum();
    let locks = message.account_keys.len() + loaded;
    let tx = VersionedTransaction::try_new(VersionedMessage::V0(message), &[signer]).unwrap();
    Sent {
        bytes: bincode::serialize(&tx).unwrap().len(),
        locks,
        result: env.svm.send_transaction(tx),
    }
}

struct HookedRoute {
    /// Top-level instructions (the route and a compute limit) and every CPI.
    trace: usize,
    compute: u64,
    locks: usize,
    bytes: usize,
}

/// A four-hop route through five hooked mints, with the integrator paid out of the output
/// of hop `charged`. Each hook call makes one CPI if `cpis`. The mints share one hook
/// program, or have one each. `memos` more instructions fill the trace. The transaction
/// uses each market's own lookup table, which holds no hook accounts, and one more table
/// for those if `hook_table`.
fn hooked_route(
    charged: usize,
    cpis: bool,
    own_hooks: bool,
    hook_table: bool,
    memos: usize,
) -> (HookedRoute, TxResult) {
    const MEMO: Pubkey = client::pubkey!("MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr");
    let mut env = Env::new();
    let coin = Token::spl(&mut env);
    let programs: Vec<Pubkey> = (0..=HOPS)
        .map(|_| {
            if own_hooks {
                Pubkey::new_unique()
            } else {
                HOOK
            }
        })
        .collect();
    let mut tokens = vec![];
    let mut hooks = vec![];
    for program in &programs {
        load_hook(&mut env, program);
        let token = Token::hooked(&mut env, *program);
        // One CPI per call: the hook moves a stash to itself.
        let stash = cpis.then(|| {
            let stash = env.create_ata(&stash_authority(program), &coin.mint, &TOKEN);
            env.mint_to(&coin.mint, &TOKEN, &stash, 1);
            (stash, stash)
        });
        hooks.push(set_hook(&mut env, program, &token.mint, stash));
        tokens.push(token);
    }
    let trader = env.funded_keypair();
    let key = trader.pubkey();
    let accounts: Vec<Pubkey> = tokens
        .iter()
        .enumerate()
        .map(|(i, t)| t.account(&mut env, &key, if i == 0 { SOL } else { 0 }))
        .collect();
    let integrator = tokens[charged + 1].account(&mut env, &Pubkey::new_unique(), 0);

    let mut hops = vec![];
    let mut tables = vec![];
    for i in 0..HOPS {
        let (a, b) = (tokens[i], tokens[i + 1]);
        let pool = setup_cp_market_with_mints(
            &mut env,
            a.mint,
            a.program,
            b.mint,
            b.program,
            1_000 * SOL,
            1_000 * SOL,
            30,
            [hooks[i].clone(), hooks[i + 1].clone()].concat(),
        );
        let mut accounts = cp_swap_accounts(
            &pool,
            &key,
            &a.mint,
            &accounts[i],
            &b.mint,
            &accounts[i + 1],
        );
        accounts.strategy_accounts.extend(hooks[i + 1].clone());
        accounts.input_hook_accounts = hooks[i].clone();
        hops.push(hop(accounts, vec![]));
        let addresses = client::lookup_table_addresses(
            &pool.market,
            &env.market(&pool.market),
            &[TOKEN_2022, TOKEN_2022],
        );
        let table = set_lookup_table(&mut env, &addresses, FROZEN);
        tables.push(AddressLookupTableAccount {
            key: table,
            addresses,
        });
    }
    if hook_table {
        let mut addresses: Vec<Pubkey> = hooks.iter().flatten().map(|meta| meta.pubkey).collect();
        addresses.sort();
        addresses.dedup();
        tables.push(AddressLookupTableAccount {
            key: set_lookup_table(&mut env, &addresses, FROZEN),
            addresses,
        });
    }
    let mut ixs = vec![set_compute_unit_limit(COMPUTE_LIMIT as u32)];
    for i in 0..memos {
        ixs.push(Instruction::new_with_bytes(MEMO, &[b'0' + i as u8], vec![]));
    }
    ixs.push(client::route(
        &key,
        Some(integrator),
        &hops,
        SOL / 2,
        1,
        BPS,
    ));
    let sent = send_with_tables(&mut env, &ixs, &trader, &tables);
    let meta = match &sent.result {
        Ok(meta) => meta,
        Err(failed) => &failed.meta,
    };
    if sent.result.is_ok() {
        let events = swap_events(meta);
        assert_eq!(events.len(), HOPS);
        assert_eq!(
            events[charged].integrator_fee,
            bps_of(events[charged].received)
        );
        assert_eq!(
            env.token_balance(&integrator),
            events[charged].integrator_fee
        );
    }
    let route = HookedRoute {
        trace: ixs.len() + meta.inner_instructions.iter().map(Vec::len).sum::<usize>(),
        compute: meta.compute_units_consumed,
        locks: sent.locks,
        bytes: sent.bytes,
    };
    (route, sent.result)
}

/// Every hooked transfer of the route: input, payout and Pipeline's fee in each hop, and the
/// integrator's fee.
const HOOK_CALLS: usize = 3 * HOPS + 1;

/// X1: the longest route, every mint hooked, with one more hooked transfer for the
/// integrator's fee, stays inside the trace, account, compute and size limits when each
/// hook call makes no CPI or one. With a hook program of its own for every mint, and a
/// stash of its own for each, the transaction needs a lookup table for the hooks' accounts.
#[test]
fn x1_a_four_hop_hooked_route_with_an_output_side_integrator_fits_every_limit() {
    for (own_hooks, hook_table) in [(false, false), (true, true), (true, false)] {
        for charged in [0, HOPS - 1] {
            for cpis in [false, true] {
                let (route, result) = hooked_route(charged, cpis, own_hooks, hook_table, 0);
                println!(
                    "own hooks {own_hooks}, hook table {hook_table}, charged at hop {charged}, \
                     hook CPIs {}: trace {}, {} CU, {} accounts, {} bytes",
                    cpis as u8, route.trace, route.compute, route.locks, route.bytes
                );
                result.expect("route");
                assert_eq!(route.trace, 36 + cpis as usize * HOOK_CALLS);
                assert!(route.locks <= LOCK_LIMIT);
                // Address searches vary by tens of thousands of units between runs.
                assert!(route.compute < COMPUTE_LIMIT / 2);
                let needs_table = own_hooks && cpis && !hook_table;
                assert_eq!(route.bytes > MAX_TRANSACTION_SIZE, needs_table);
            }
        }
    }
}

/// With one CPI per hook call the route has room for 15 more trace entries. Hooks that
/// make two would use 13 of them, so they fit; three would need 75 entries in all. Memos
/// stand in for the second CPI, as no test hook makes two.
#[test]
fn x1_the_trace_has_room_for_hooks_that_make_two_cpis() {
    let used = 36 + HOOK_CALLS;
    let two_cpis = 36 + 2 * HOOK_CALLS;
    assert_eq!((used, two_cpis), (49, 62));
    for entries in [two_cpis, TRACE_LIMIT] {
        let (route, result) = hooked_route(0, true, false, false, entries - used);
        result.expect("fits");
        assert_eq!(route.trace, entries);
    }
    let (_, result) = hooked_route(0, true, false, false, TRACE_LIMIT + 1 - used);
    assert_fails_with(result, "MaxInstructionTraceLengthExceeded");
}
