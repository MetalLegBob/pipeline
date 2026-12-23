//! Transfer-hook accounts: the extra accounts a Token-2022 `transfer_checked` needs when
//! the mint has a transfer hook.
//!
//! A hooked mint names a hook program. The program keeps an extra-account-meta list at
//! the PDA `["extra-account-metas", mint]`, and Token-2022 calls the hook with the
//! transfer's accounts plus everything on that list. Each entry is a fixed address, a
//! PDA whose seeds come from the transfer (its accounts, their data or the instruction
//! data), or an address read from the transfer's data. A transfer must be given the
//! validation account, every resolved entry and the hook program.
//!
//! [`resolve`] works out those accounts for one transfer. Entries can depend on account
//! data, so it asks for the accounts it needs through a cache: when an account is
//! missing it returns [`HookError::NeedAccount`], and the caller fetches that account,
//! adds it (or `None` if it doesn't exist) and calls again. Swaps make several transfers
//! of the same mint (trader to vault, the strategy's refund, Pipeline's fee, the
//! integrator fee), so resolve each and combine them with [`merge`].
//!
//! The list is the hook program's data, so it is untrusted: anything it says that a
//! transfer couldn't do on chain (too many or too long PDA seeds, bytes past the end of
//! an account, more accounts than Token-2022 can pass to the hook) is a [`HookError`],
//! never a panic.

use std::collections::HashMap;
use std::fmt;

use solana_pubkey::{MAX_SEEDS, MAX_SEED_LEN};

use crate::{swap_fee_account, AccountMeta, FeeSide, Pubkey, SwapAccounts, TOKEN_2022_PROGRAM_ID};

/// `sha256("spl-transfer-hook-interface:execute")[..8]`, the hook's Execute instruction
/// and the TLV type of its extra-account-meta list.
pub const EXECUTE_DISCRIMINATOR: [u8; 8] = [105, 37, 101, 197, 75, 251, 102, 26];

/// Token-2022's extension type number for `TransferHook`.
const TRANSFER_HOOK_EXTENSION: u16 = 14;
/// Where Token-2022 extensions start: after the 165-byte base account and its account
/// type byte (mints are padded to the token account size).
const EXTENSIONS_START: usize = 166;
const ACCOUNT_TYPE_MINT: u8 = 1;
const ACCOUNT_TYPE_ACCOUNT: u8 = 2;
const TOKEN_ACCOUNT_LEN: usize = 165;
const ACCOUNT_STATE_OFFSET: usize = 108;
const ACCOUNT_STATE_INITIALIZED: u8 = 1;

/// Token-2022 extension type numbers used to lay out new accounts.
mod extension {
    pub const TRANSFER_FEE_CONFIG: u16 = 1;
    pub const TRANSFER_FEE_AMOUNT: u16 = 2;
    pub const DEFAULT_ACCOUNT_STATE: u16 = 6;
    pub const IMMUTABLE_OWNER: u16 = 7;
    pub const NON_TRANSFERABLE: u16 = 9;
    pub const NON_TRANSFERABLE_ACCOUNT: u16 = 13;
    pub const TRANSFER_HOOK_ACCOUNT: u16 = 15;
    pub const PAUSABLE: u16 = 26;
    pub const PAUSABLE_ACCOUNT: u16 = 27;
}
const EXTRA_ACCOUNT_META_LEN: usize = 35;
/// Accounts of the hook's Execute before the extra ones: source, mint, destination,
/// authority and the validation account.
const EXECUTE_FIXED_ACCOUNTS: usize = 5;
/// The most extra accounts a list can have and still be called: Token-2022 passes the
/// Execute accounts to the hook by cross-program invocation, which takes at most 255
/// accounts. Longer lists can never run, so resolving them is refused rather than spent
/// on.
const MAX_EXTRA_ACCOUNT_METAS: usize = u8::MAX as usize - EXECUTE_FIXED_ACCOUNTS;
/// The most seeds a PDA's description can give: the runtime allows 16 including the
/// bump seed the derivation adds.
const MAX_ENTRY_SEEDS: usize = MAX_SEEDS - 1;

/// Account data by address, as the caller has fetched it. `None` means the account
/// doesn't exist.
pub type AccountCache = HashMap<Pubkey, Option<Vec<u8>>>;

/// How much of an account's data resolving can read, for every account but the
/// validation account: entries give offsets and lengths as single bytes, so no read ends
/// past byte 255 + 255. A caller fetching accounts for [`AccountCache`] may fetch just
/// this prefix of each and get the same result.
pub const ACCOUNT_DATA_READ_LIMIT: usize = 512;

/// PDAs derived while resolving, kept so that calling again after a
/// [`HookError::NeedAccount`] doesn't search for their bumps again (each search is up to
/// 255 hashes, each checked against the ed25519 group). Keep one for the whole resolution
/// of a swap and pass it to [`resolve_cached`] or [`resolve_all_cached`].
#[derive(Clone, Debug, Default)]
pub struct PdaCache {
    addresses: HashMap<(Pubkey, Vec<Vec<u8>>), Option<Pubkey>>,
    derivations: usize,
}

impl PdaCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// How many PDAs have been derived (not found here).
    pub fn derivations(&self) -> usize {
        self.derivations
    }
}

/// One token transfer of a hooked mint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HookTransfer {
    pub source: Pubkey,
    pub mint: Pubkey,
    pub destination: Pubkey,
    pub authority: Pubkey,
    pub amount: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HookError {
    /// Fetch this account into the cache and call again.
    NeedAccount(Pubkey),
    /// The mint's validation account exists but isn't an extra-account-meta list.
    BadValidationAccount(Pubkey),
    /// An entry reads data that the transfer doesn't have (an account that doesn't exist,
    /// bytes past the end of its data, an account index past the ones resolved so far),
    /// describes a PDA the runtime can't derive (more than 15 seeds, a seed over 32
    /// bytes), or the list has more entries than Token-2022 can pass to the hook.
    Unresolvable { entry: usize, reason: &'static str },
    /// No longer returned: Token-2022 passes every entry unsigned (see [`resolve`]). Kept
    /// so code matching on it still compiles.
    SignerRequired { entry: usize },
}

impl fmt::Display for HookError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HookError::NeedAccount(key) => write!(f, "account {key} is needed"),
            HookError::BadValidationAccount(key) => {
                write!(f, "{key} is not a transfer-hook extra-account-meta list")
            }
            HookError::Unresolvable { entry, reason } => {
                write!(
                    f,
                    "transfer-hook extra account {entry} can't be resolved: {reason}"
                )
            }
            HookError::SignerRequired { entry } => {
                write!(f, "transfer-hook extra account {entry} must sign")
            }
        }
    }
}

impl std::error::Error for HookError {}

/// The transfer-hook program of a mint, if it is a Token-2022 mint with a hook set.
/// `owner` is the mint account's owner.
pub fn transfer_hook_program(owner: &Pubkey, mint_data: &[u8]) -> Option<Pubkey> {
    if *owner != TOKEN_2022_PROGRAM_ID
        || mint_data.get(EXTENSIONS_START - 1) != Some(&ACCOUNT_TYPE_MINT)
    {
        return None;
    }
    let mut offset: usize = EXTENSIONS_START;
    while let Some(header) = mint_data.get(offset..offset.checked_add(4)?) {
        let kind = u16::from_le_bytes([header[0], header[1]]);
        let length = u16::from_le_bytes([header[2], header[3]]) as usize;
        let end = offset.checked_add(4)?.checked_add(length)?;
        let value = mint_data.get(offset + 4..end)?;
        if kind == TRANSFER_HOOK_EXTENSION {
            // Authority (32 bytes), then the program ID; all zeros means no hook.
            let program = Pubkey::new_from_array(value.get(32..64)?.try_into().ok()?);
            return (program != Pubkey::default()).then_some(program);
        }
        offset = end;
    }
    None
}

/// The hook program's extra-account-meta list for `mint`.
pub fn validation_address(mint: &Pubkey, hook_program: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[b"extra-account-metas", mint.as_ref()], hook_program).0
}

/// The accounts `transfer` needs for `hook_program`: the validation account, every entry
/// on its extra-account-meta list in order, then the hook program. Entries are writable
/// as the list says, unless Token-2022 passes them read-only (below); the validation
/// account and the program are read-only.
///
/// When the mint has no validation account, or nothing but lamports at its address,
/// Token-2022 is given none and calls the hook with only the transfer's own four
/// accounts, so the transfer needs just the hook program.
///
/// Token-2022 passes every entry unsigned, and an entry whose address is already one of
/// the hook's accounts (the transfer's four, the validation account or an earlier entry)
/// writable only if it was writable there. (Before `spl-tlv-account-resolution` 0.11,
/// Token-2022 kept the signer flag of an entry not already among them, and the transfer
/// then failed for want of a signature a swap can't give; it fails the same way whatever
/// is passed, so the entry is passed unsigned either way.)
pub fn resolve(
    hook_program: &Pubkey,
    transfer: &HookTransfer,
    cache: &AccountCache,
) -> Result<Vec<AccountMeta>, HookError> {
    resolve_cached(hook_program, transfer, cache, &mut PdaCache::new())
}

/// [`resolve`], reusing and adding to the PDAs in `pdas`.
pub fn resolve_cached(
    hook_program: &Pubkey,
    transfer: &HookTransfer,
    cache: &AccountCache,
    pdas: &mut PdaCache,
) -> Result<Vec<AccountMeta>, HookError> {
    let validation = validation_address(&transfer.mint, hook_program);
    let Some(data) = lookup(cache, &validation)?.filter(|data| !data.is_empty()) else {
        return Ok(vec![AccountMeta::new_readonly(*hook_program, false)]);
    };
    let entries = extra_account_metas(data).ok_or(HookError::BadValidationAccount(validation))?;
    if entries.len() / EXTRA_ACCOUNT_META_LEN > MAX_EXTRA_ACCOUNT_METAS {
        return Err(HookError::Unresolvable {
            entry: MAX_EXTRA_ACCOUNT_METAS,
            reason: "more extra accounts than Token-2022 can pass to the hook",
        });
    }

    let mut instruction_data = EXECUTE_DISCRIMINATOR.to_vec();
    instruction_data.extend_from_slice(&transfer.amount.to_le_bytes());
    // The Execute instruction's accounts, which entries refer to by index.
    let mut keys = vec![
        transfer.source,
        transfer.mint,
        transfer.destination,
        transfer.authority,
        validation,
    ];
    // Whether each of `keys` is writable in the hook's call: the Execute accounts aren't.
    let mut key_writable = vec![false; keys.len()];
    let mut metas = vec![AccountMeta::new_readonly(validation, false)];
    for (entry, raw) in entries.chunks_exact(EXTRA_ACCOUNT_META_LEN).enumerate() {
        // Type, 32 bytes of configuration, signer, writable. `chunks_exact` gives whole
        // entries, so the conversion always succeeds.
        let Ok(&[kind, ref config @ .., _signer, writable]) =
            <&[u8; EXTRA_ACCOUNT_META_LEN]>::try_from(raw)
        else {
            return Err(HookError::BadValidationAccount(validation));
        };
        let writable = writable != 0;
        let address = match kind {
            0 => Pubkey::new_from_array(*config),
            1 => {
                let seeds = seeds(config, &keys, &instruction_data, cache, entry)?;
                pda(&seeds, hook_program, entry, pdas)?
            }
            2 => pubkey_data(config, &keys, &instruction_data, cache, entry)?,
            program_index if program_index >= 128 => {
                let program =
                    *keys
                        .get((program_index - 128) as usize)
                        .ok_or(HookError::Unresolvable {
                            entry,
                            reason: "program account index out of range",
                        })?;
                let seeds = seeds(config, &keys, &instruction_data, cache, entry)?;
                pda(&seeds, &program, entry, pdas)?
            }
            _ => {
                return Err(HookError::Unresolvable {
                    entry,
                    reason: "unknown entry type",
                })
            }
        };
        // Token-2022 lowers an entry already among the hook's accounts to the privilege
        // it had there, and passes every entry unsigned (`de_escalate_account_meta`), so
        // the signer flag (`_signer` above) doesn't matter.
        let earlier = keys
            .iter()
            .zip(&key_writable)
            .filter(|(key, _)| **key == address)
            .map(|(_, writable)| *writable)
            .reduce(|a, b| a || b);
        let writable = match earlier {
            Some(earlier_writable) => writable && earlier_writable,
            None => writable,
        };
        keys.push(address);
        key_writable.push(writable);
        metas.push(if writable {
            AccountMeta::new(address, false)
        } else {
            AccountMeta::new_readonly(address, false)
        });
    }
    debug_assert_eq!(keys.len(), EXECUTE_FIXED_ACCOUNTS + metas.len() - 1);
    metas.push(AccountMeta::new_readonly(*hook_program, false));
    Ok(metas)
}

/// Adds `metas` to `into`, once per address; an address is writable if any use needs it.
pub fn merge(into: &mut Vec<AccountMeta>, metas: impl IntoIterator<Item = AccountMeta>) {
    for meta in metas {
        match into.iter_mut().find(|m| m.pubkey == meta.pubkey) {
            Some(existing) => existing.is_writable |= meta.is_writable,
            None => into.push(meta),
        }
    }
}

/// The transfers a router `swap` makes, by mint, so their hook accounts can be resolved.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SwapTransfers {
    /// Transfers of the input mint: trader to the input vault, the strategy's refund of
    /// input it doesn't keep, and the fees taken in it.
    pub input: Vec<HookTransfer>,
    /// Transfers of the output mint: the strategy paying the trader, and Pipeline's fee
    /// when it is taken in the output.
    pub output: Vec<HookTransfer>,
}

/// What a swap moves, for [`swap_transfers`]. Hook entries may be seeded by the amount, so
/// use the quote's figures; an entry that depends on an amount that later differs will
/// differ too.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SwapAmounts {
    /// `SwapArgs::amount_in`.
    pub amount_in: u64,
    /// What the strategy pays out.
    pub strategy_amount_out: u64,
    pub pipeline_fee: u64,
    pub integrator_fee: u64,
    /// The side the integrator is paid on ([`FeeSide::of_integrator`]).
    pub integrator_side: FeeSide,
}

/// The strategy sending input it doesn't keep back to the trader, for
/// [`swap_transfers_with_refund`]. It pays from the input vault to the trader's input
/// account. An exact-out swap sends `SwapArgs::amount_in` with room for slippage, so it
/// refunds whatever the strategy doesn't need; an exact-in strategy may also keep less
/// than it was sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputRefund {
    /// The authority the strategy transfers with, usually the input vault's owner. It is
    /// the strategy's choice, so this is a best guess for a hook keyed on it.
    pub authority: Pubkey,
    /// What the strategy sends back: what reached the vault less what it keeps (the
    /// strategy quote's `amount_in`). Without an input transfer fee, an exact-out swap
    /// refunds `SwapArgs::amount_in` less the quote's input.
    pub amount: u64,
}

/// The transfers a `swap` with `accounts` makes when the strategy keeps all of its input.
/// Same as [`swap_transfers_with_refund`] with no refund; use that for exact-out swaps,
/// which refund unused input.
pub fn swap_transfers(
    accounts: &SwapAccounts,
    side: FeeSide,
    output_vault: Pubkey,
    output_vault_authority: Pubkey,
    amounts: SwapAmounts,
) -> SwapTransfers {
    swap_transfers_with_refund(
        accounts,
        side,
        output_vault,
        output_vault_authority,
        amounts,
        None,
    )
}

/// The transfers a `swap` with `accounts` makes, in the order they run: the trader's input
/// to the vault, the strategy's `refund` and payout, then the fees. `output_vault` is the
/// account the strategy pays from and `output_vault_authority` the authority it transfers
/// with (usually the vault's owner); they are the strategy's, so they are a best guess for
/// a hook keyed on them.
///
/// Fees of 0 are left out, because the router makes a fee transfer only when the fee is
/// above 0, and so is a refund of 0. The trader's transfer to the vault and the payout are
/// always listed: a strategy may pay out even 0, and Token-2022 calls the hook for any
/// amount.
pub fn swap_transfers_with_refund(
    accounts: &SwapAccounts,
    side: FeeSide,
    output_vault: Pubkey,
    output_vault_authority: Pubkey,
    amounts: SwapAmounts,
    refund: Option<InputRefund>,
) -> SwapTransfers {
    let fee_account = swap_fee_account(accounts, side);
    let from_trader = |destination, amount| HookTransfer {
        source: accounts.trader_input,
        mint: accounts.input_mint,
        destination,
        authority: accounts.trader,
        amount,
    };
    let mut input = vec![from_trader(accounts.input_vault, amounts.amount_in)];
    if let Some(refund) = refund.filter(|refund| refund.amount > 0) {
        input.push(HookTransfer {
            source: accounts.input_vault,
            mint: accounts.input_mint,
            destination: accounts.trader_input,
            authority: refund.authority,
            amount: refund.amount,
        });
    }
    let from_trader_output = |destination, amount| HookTransfer {
        source: accounts.trader_output,
        mint: accounts.output_mint,
        destination,
        authority: accounts.trader,
        amount,
    };
    let mut output = vec![HookTransfer {
        source: output_vault,
        mint: accounts.output_mint,
        destination: accounts.trader_output,
        authority: output_vault_authority,
        amount: amounts.strategy_amount_out,
    }];
    if amounts.pipeline_fee > 0 {
        match side {
            FeeSide::Input => input.push(from_trader(fee_account, amounts.pipeline_fee)),
            FeeSide::Output => output.push(from_trader_output(fee_account, amounts.pipeline_fee)),
        }
    }
    if let Some(integrator) = accounts.integrator_fee_account {
        if amounts.integrator_fee > 0 {
            match amounts.integrator_side {
                FeeSide::Input => input.push(from_trader(integrator, amounts.integrator_fee)),
                FeeSide::Output => {
                    output.push(from_trader_output(integrator, amounts.integrator_fee))
                }
            }
        }
    }
    SwapTransfers { input, output }
}

/// The hook accounts for all of `transfers` of one mint, merged.
pub fn resolve_all(
    hook_program: &Pubkey,
    transfers: &[HookTransfer],
    cache: &AccountCache,
) -> Result<Vec<AccountMeta>, HookError> {
    resolve_all_cached(hook_program, transfers, cache, &mut PdaCache::new())
}

/// [`resolve_all`], reusing and adding to the PDAs in `pdas`.
pub fn resolve_all_cached(
    hook_program: &Pubkey,
    transfers: &[HookTransfer],
    cache: &AccountCache,
    pdas: &mut PdaCache,
) -> Result<Vec<AccountMeta>, HookError> {
    let mut metas = Vec::new();
    for transfer in transfers {
        merge(
            &mut metas,
            resolve_cached(hook_program, transfer, cache, pdas)?,
        );
    }
    Ok(metas)
}

/// The data of a new, empty token account of `mint` owned by `owner`: what an account the
/// same transaction creates will hold when the hook runs. Seeds that read a token
/// account's mint or owner resolve against it. This is the 165-byte SPL Token layout; for
/// an associated account of a Token-2022 mint, which carries extensions, use
/// [`new_associated_token_account_data`].
pub fn new_token_account_data(mint: &Pubkey, owner: &Pubkey) -> Vec<u8> {
    let mut data = vec![0u8; TOKEN_ACCOUNT_LEN];
    data[..32].copy_from_slice(mint.as_ref());
    data[32..64].copy_from_slice(owner.as_ref());
    data[ACCOUNT_STATE_OFFSET] = ACCOUNT_STATE_INITIALIZED;
    data
}

/// The data of a new associated token account of `mint` (owned by `token_program`, with
/// data `mint_data`) for `owner`, as the associated token program creates it. For
/// Token-2022 that is the base account, the account type and its extensions: immutable
/// owner first, then the ones the mint's extensions require (a transfer fee's withheld
/// amount, a hook's transferring flag, and so on), in the mint's order; a mint whose
/// accounts start frozen gives a frozen account.
pub fn new_associated_token_account_data(
    mint: &Pubkey,
    owner: &Pubkey,
    token_program: &Pubkey,
    mint_data: &[u8],
) -> Vec<u8> {
    let mut data = new_token_account_data(mint, owner);
    if *token_program != TOKEN_2022_PROGRAM_ID {
        return data;
    }
    data.push(ACCOUNT_TYPE_ACCOUNT);
    let mut added = vec![];
    let mut add = |data: &mut Vec<u8>, kind: u16, length: usize| {
        if !added.contains(&kind) {
            added.push(kind);
            data.extend_from_slice(&kind.to_le_bytes());
            data.extend_from_slice(&(length as u16).to_le_bytes());
            data.extend(std::iter::repeat_n(0u8, length));
        }
    };
    add(&mut data, extension::IMMUTABLE_OWNER, 0);
    for (kind, value) in mint_extensions(mint_data) {
        match kind {
            extension::TRANSFER_FEE_CONFIG => add(&mut data, extension::TRANSFER_FEE_AMOUNT, 8),
            extension::NON_TRANSFERABLE => {
                add(&mut data, extension::NON_TRANSFERABLE_ACCOUNT, 0);
                add(&mut data, extension::IMMUTABLE_OWNER, 0);
            }
            TRANSFER_HOOK_EXTENSION => add(&mut data, extension::TRANSFER_HOOK_ACCOUNT, 1),
            extension::PAUSABLE => add(&mut data, extension::PAUSABLE_ACCOUNT, 0),
            extension::DEFAULT_ACCOUNT_STATE => {
                if let Some(&state) = value.first() {
                    data[ACCOUNT_STATE_OFFSET] = state;
                }
            }
            _ => {}
        }
    }
    data
}

/// The extensions of a Token-2022 mint, as (type, value), in order. Stops at the end of
/// the data or the first one that doesn't fit.
fn mint_extensions(mint_data: &[u8]) -> Vec<(u16, &[u8])> {
    let mut extensions = vec![];
    if mint_data.get(EXTENSIONS_START - 1) != Some(&ACCOUNT_TYPE_MINT) {
        return extensions;
    }
    let mut offset = EXTENSIONS_START;
    while let Some(header) = mint_data.get(offset..offset + 4) {
        let kind = u16::from_le_bytes([header[0], header[1]]);
        let length = u16::from_le_bytes([header[2], header[3]]) as usize;
        let Some(value) = mint_data.get(offset + 4..offset + 4 + length) else {
            break;
        };
        if kind == 0 {
            break;
        }
        extensions.push((kind, value));
        offset += 4 + length;
    }
    extensions
}

fn lookup<'a>(cache: &'a AccountCache, key: &Pubkey) -> Result<Option<&'a [u8]>, HookError> {
    match cache.get(key) {
        Some(data) => Ok(data.as_deref()),
        None => Err(HookError::NeedAccount(*key)),
    }
}

/// The packed `ExtraAccountMeta` entries of the Execute TLV entry in a validation account,
/// read as Token-2022's library reads them. The data is TLV entries of an 8-byte type and
/// a u32 length; an all-zero type ends them, as may fewer than 8 bytes of zeros, and
/// every entry before that must fit. The first Execute entry holds a u32 count and then
/// whole 35-byte entries, at least `count` of them. `None` if any of that fails.
fn extra_account_metas(data: &[u8]) -> Option<&[u8]> {
    let mut execute = None;
    // `start` stays below `data.len()` in the loop, so adding 12 to it can't overflow.
    let mut start: usize = 0;
    while let Some(rest) = data.get(start..).filter(|rest| !rest.is_empty()) {
        let Some(kind) = rest.get(..8) else {
            // Fewer than 8 bytes left: only zero padding may follow the last entry.
            if rest.iter().all(|&byte| byte == 0) {
                break;
            }
            return None;
        };
        if kind == [0; 8] {
            break;
        }
        let length = u32::from_le_bytes(rest.get(8..12)?.try_into().ok()?);
        let end = usize::try_from(length).ok()?.checked_add(12)?;
        let value = rest.get(12..end)?;
        if kind == EXECUTE_DISCRIMINATOR && execute.is_none() {
            execute = Some(value);
        }
        start += end;
    }
    let value = execute?;
    let count = u32::from_le_bytes(value.get(..4)?.try_into().ok()?);
    let entries = value.get(4..)?;
    if entries.len() % EXTRA_ACCOUNT_META_LEN != 0 {
        return None;
    }
    let len = usize::try_from(count)
        .ok()?
        .checked_mul(EXTRA_ACCOUNT_META_LEN)?;
    entries.get(..len)
}

/// Unpacks an entry's seeds (each a type byte and its arguments, until a zero byte or the
/// end) and resolves them against the transfer.
fn seeds(
    config: &[u8; 32],
    keys: &[Pubkey],
    instruction_data: &[u8],
    cache: &AccountCache,
    entry: usize,
) -> Result<Vec<Vec<u8>>, HookError> {
    let unresolvable = |reason| HookError::Unresolvable { entry, reason };
    let mut seeds = Vec::new();
    // Positions stay within the 32-byte config and every offset and length is one byte,
    // so none of the sums below can overflow; reads past an end are errors.
    let mut i = 0;
    while let Some(&seed_type) = config.get(i).filter(|&&byte| byte != 0) {
        let arg = |n: usize| {
            config
                .get(i + n)
                .copied()
                .ok_or(unresolvable("truncated seed"))
        };
        match seed_type {
            // Literal: length, then the bytes.
            1 => {
                let length = arg(1)? as usize;
                let bytes = config
                    .get(i + 2..i + 2 + length)
                    .ok_or(unresolvable("truncated seed"))?;
                seeds.push(bytes.to_vec());
                i += 2 + length;
            }
            // Instruction data: offset, length.
            2 => {
                let (start, length) = (arg(1)? as usize, arg(2)? as usize);
                let bytes = instruction_data
                    .get(start..start + length)
                    .ok_or(unresolvable("seed past the end of the instruction data"))?;
                seeds.push(bytes.to_vec());
                i += 3;
            }
            // Account key: account index.
            3 => {
                let key = keys
                    .get(arg(1)? as usize)
                    .ok_or(unresolvable("seed account index out of range"))?;
                seeds.push(key.to_bytes().to_vec());
                i += 2;
            }
            // Account data: account index, offset, length.
            4 => {
                let key = keys
                    .get(arg(1)? as usize)
                    .ok_or(unresolvable("seed account index out of range"))?;
                let (start, length) = (arg(2)? as usize, arg(3)? as usize);
                // An account that doesn't exist has no data on chain.
                let data = lookup(cache, key)?.unwrap_or_default();
                let bytes = data
                    .get(start..start + length)
                    .ok_or(unresolvable("seed past the end of the account data"))?;
                seeds.push(bytes.to_vec());
                i += 4;
            }
            _ => return Err(unresolvable("unknown seed type")),
        }
    }
    Ok(seeds)
}

/// An address read from the instruction data or an account's data.
fn pubkey_data(
    config: &[u8; 32],
    keys: &[Pubkey],
    instruction_data: &[u8],
    cache: &AccountCache,
    entry: usize,
) -> Result<Pubkey, HookError> {
    let unresolvable = |reason| HookError::Unresolvable { entry, reason };
    // Offsets are single bytes, so `offset + 32` can't overflow.
    let bytes = match config[0] {
        1 => {
            let offset = config[1] as usize;
            instruction_data
                .get(offset..offset + 32)
                .ok_or(unresolvable("address past the end of the instruction data"))?
        }
        2 => {
            let key = keys
                .get(config[1] as usize)
                .ok_or(unresolvable("address account index out of range"))?;
            let data = lookup(cache, key)?.unwrap_or_default();
            let offset = config[2] as usize;
            data.get(offset..offset + 32)
                .ok_or(unresolvable("address past the end of the account data"))?
        }
        _ => return Err(unresolvable("unknown address source")),
    };
    let bytes: [u8; 32] = bytes
        .try_into()
        .map_err(|_| unresolvable("address isn't 32 bytes"))?;
    Ok(Pubkey::new_from_array(bytes))
}

/// The PDA of `seeds` under `program`, from `pdas` if it was derived before. The runtime
/// refuses more than 15 seeds (16 with the bump) or a seed over 32 bytes, and so does
/// this, rather than let `find_program_address` panic on what an untrusted list says.
fn pda(
    seeds: &[Vec<u8>],
    program: &Pubkey,
    entry: usize,
    pdas: &mut PdaCache,
) -> Result<Pubkey, HookError> {
    let unresolvable = |reason| HookError::Unresolvable { entry, reason };
    if seeds.len() > MAX_ENTRY_SEEDS {
        return Err(unresolvable("more than 15 PDA seeds"));
    }
    if seeds.iter().any(|seed| seed.len() > MAX_SEED_LEN) {
        return Err(unresolvable("PDA seed longer than 32 bytes"));
    }
    let key = (*program, seeds.to_vec());
    let address = match pdas.addresses.get(&key) {
        Some(address) => *address,
        None => {
            pdas.derivations += 1;
            let slices: Vec<&[u8]> = seeds.iter().map(Vec::as_slice).collect();
            let address =
                Pubkey::try_find_program_address(&slices, program).map(|(address, _)| address);
            pdas.addresses.insert(key, address);
            address
        }
    };
    address.ok_or(unresolvable("no PDA bump seed found"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(byte: u8) -> Pubkey {
        Pubkey::new_from_array([byte; 32])
    }

    fn entry(kind: u8, config: &[u8], writable: bool) -> Vec<u8> {
        let mut raw = vec![kind];
        let mut padded = [0u8; 32];
        padded[..config.len()].copy_from_slice(config);
        raw.extend_from_slice(&padded);
        raw.push(0);
        raw.push(writable as u8);
        raw
    }

    fn validation_data(entries: &[Vec<u8>]) -> Vec<u8> {
        // An unrelated TLV entry first, to check the Execute entry is found by type.
        let mut data = [7u8; 8].to_vec();
        data.extend_from_slice(&3u32.to_le_bytes());
        data.extend_from_slice(&[1, 2, 3]);
        data.extend_from_slice(&EXECUTE_DISCRIMINATOR);
        data.extend_from_slice(&((4 + entries.len() * 35) as u32).to_le_bytes());
        data.extend_from_slice(&(entries.len() as u32).to_le_bytes());
        for e in entries {
            data.extend_from_slice(e);
        }
        data
    }

    fn transfer() -> HookTransfer {
        HookTransfer {
            source: key(1),
            mint: key(2),
            destination: key(3),
            authority: key(4),
            amount: 0x0102_0304_0506_0708,
        }
    }

    fn cache_with(hook: &Pubkey, entries: &[Vec<u8>]) -> AccountCache {
        let mut cache = AccountCache::new();
        cache.insert(
            validation_address(&key(2), hook),
            Some(validation_data(entries)),
        );
        cache
    }

    #[test]
    fn resolves_every_entry_type() {
        let hook = key(9);
        let fixed = key(42);
        // Destination token account: mint, then owner at 32..64.
        let mut destination = vec![0u8; 165];
        destination[32..64].copy_from_slice(&[77u8; 32]);
        let entries = [
            entry(0, fixed.as_ref(), false),
            // PDA of the hook: "src", source key.
            entry(1, &[1, 3, b's', b'r', b'c', 3, 0], true),
            // PDA of the hook: destination owner, then the amount.
            entry(1, &[4, 2, 32, 32, 2, 8, 8], false),
            // PDA of the program at account index 5 (the fixed entry): "x".
            entry(128 + 5, &[1, 1, b'x'], false),
            // Address from the destination's data (its owner).
            entry(2, &[2, 2, 32], true),
            // PDA of the hook keyed by entry 1's address (account index 6).
            entry(1, &[3, 6], false),
        ];
        let mut cache = cache_with(&hook, &entries);
        assert_eq!(
            resolve(&hook, &transfer(), &cache),
            Err(HookError::NeedAccount(key(3)))
        );
        cache.insert(key(3), Some(destination));
        let metas = resolve(&hook, &transfer(), &cache).unwrap();

        let source_pda = Pubkey::find_program_address(&[b"src", key(1).as_ref()], &hook).0;
        let expected = vec![
            AccountMeta::new_readonly(validation_address(&key(2), &hook), false),
            AccountMeta::new_readonly(fixed, false),
            AccountMeta::new(source_pda, false),
            AccountMeta::new_readonly(
                Pubkey::find_program_address(
                    &[&[77u8; 32], &0x0102_0304_0506_0708u64.to_le_bytes()],
                    &hook,
                )
                .0,
                false,
            ),
            AccountMeta::new_readonly(Pubkey::find_program_address(&[b"x"], &fixed).0, false),
            AccountMeta::new(key(77), false),
            AccountMeta::new_readonly(
                Pubkey::find_program_address(&[source_pda.as_ref()], &hook).0,
                false,
            ),
            AccountMeta::new_readonly(hook, false),
        ];
        assert_eq!(metas, expected);
    }

    #[test]
    fn empty_list_is_validation_and_program() {
        let hook = key(9);
        let metas = resolve(&hook, &transfer(), &cache_with(&hook, &[])).unwrap();
        assert_eq!(
            metas,
            vec![
                AccountMeta::new_readonly(validation_address(&key(2), &hook), false),
                AccountMeta::new_readonly(hook, false),
            ]
        );
    }

    #[test]
    fn unresolvable_entries_are_errors() {
        let hook = key(9);
        let cases: [(Vec<u8>, &str); 5] = [
            // The destination doesn't exist, so it has no data to read.
            (
                entry(1, &[4, 2, 0, 32], false),
                "seed past the end of the account data",
            ),
            (
                entry(1, &[2, 10, 8], false),
                "seed past the end of the instruction data",
            ),
            (entry(1, &[3, 9], false), "seed account index out of range"),
            (entry(1, &[9], false), "unknown seed type"),
            (entry(5, &[], false), "unknown entry type"),
        ];
        for (raw, reason) in cases {
            let mut cache = cache_with(&hook, &[raw]);
            cache.insert(key(3), None);
            assert_eq!(
                resolve(&hook, &transfer(), &cache),
                Err(HookError::Unresolvable { entry: 0, reason })
            );
        }
        // A zero-length read of an account that doesn't exist is an empty seed, as it is
        // on chain.
        let mut cache = cache_with(&hook, &[entry(1, &[4, 2, 0, 0], false)]);
        cache.insert(key(3), None);
        let metas = resolve(&hook, &transfer(), &cache).unwrap();
        assert_eq!(
            metas[1].pubkey,
            Pubkey::find_program_address(&[&[]], &hook).0
        );
    }

    /// Without a validation account Token-2022 calls the hook with only the transfer's
    /// accounts, so the transfer needs just the program.
    #[test]
    fn no_validation_account_needs_only_the_program() {
        let hook = key(9);
        // Missing, or holding no data (anyone can send lamports to the address).
        for data in [None, Some(vec![])] {
            let cache = AccountCache::from([(validation_address(&key(2), &hook), data)]);
            assert_eq!(
                resolve(&hook, &transfer(), &cache),
                Ok(vec![AccountMeta::new_readonly(hook, false)])
            );
        }
    }

    /// Token-2022 passes an entry that repeats one of the hook's accounts read-only unless
    /// an earlier use was writable.
    #[test]
    fn repeated_entries_are_no_more_writable_than_before() {
        let hook = key(9);
        let entries = [
            // The source, writable: the Execute accounts are read-only.
            entry(0, key(1).as_ref(), true),
            // A new address, writable, then again writable and read-only.
            entry(0, key(5).as_ref(), true),
            entry(0, key(5).as_ref(), true),
            entry(0, key(5).as_ref(), false),
            // A new address read-only, then again writable.
            entry(0, key(6).as_ref(), false),
            entry(0, key(6).as_ref(), true),
        ];
        let metas = resolve(&hook, &transfer(), &cache_with(&hook, &entries)).unwrap();
        let writable: Vec<bool> = metas[1..metas.len() - 1]
            .iter()
            .map(|m| m.is_writable)
            .collect();
        assert_eq!(writable, vec![false, true, true, false, false, false]);
    }

    /// A PDA is derived once however many times resolving starts again for an account it
    /// needs: a list of 100 PDAs that each read the one before needs 100 rounds, and
    /// derives 100 PDAs in all rather than about 5,000.
    #[test]
    fn pdas_are_derived_once_across_rounds() {
        let hook = key(9);
        let entries: Vec<Vec<u8>> = (0..100u8)
            .map(|i| {
                entry(
                    1,
                    &[1, 1, i, 4, if i == 0 { 0 } else { 4 + i }, 0, 32],
                    false,
                )
            })
            .collect();
        let mut cache = cache_with(&hook, &entries);
        let mut pdas = PdaCache::new();
        let mut rounds = 0;
        let metas = loop {
            match resolve_cached(&hook, &transfer(), &cache, &mut pdas) {
                Err(HookError::NeedAccount(key)) => {
                    rounds += 1;
                    cache.insert(key, Some(key.to_bytes().to_vec()));
                }
                result => break result.unwrap(),
            }
        };
        assert_eq!(metas.len(), 102);
        assert_eq!(rounds, 100);
        assert_eq!(pdas.derivations(), 100);
    }

    /// A Token-2022 associated account carries the account type, immutable owner and the
    /// extensions its mint requires, in the mint's order; SPL Token's has none.
    #[test]
    fn new_associated_accounts_have_their_extensions() {
        let mut mint = vec![0u8; EXTENSIONS_START];
        mint[EXTENSIONS_START - 1] = ACCOUNT_TYPE_MINT;
        // Default account state frozen, a hook, then a transfer fee config.
        for (kind, value) in [(6u16, vec![2u8]), (14, vec![0; 64]), (1, vec![0; 108])] {
            mint.extend_from_slice(&kind.to_le_bytes());
            mint.extend_from_slice(&(value.len() as u16).to_le_bytes());
            mint.extend_from_slice(&value);
        }
        let data =
            new_associated_token_account_data(&key(1), &key(2), &TOKEN_2022_PROGRAM_ID, &mint);
        let mut expected = new_token_account_data(&key(1), &key(2));
        expected[ACCOUNT_STATE_OFFSET] = 2;
        expected.push(ACCOUNT_TYPE_ACCOUNT);
        expected.extend_from_slice(&[7, 0, 0, 0]);
        expected.extend_from_slice(&[15, 0, 1, 0, 0]);
        expected.extend_from_slice(&[2, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(data, expected);
        assert_eq!(
            new_associated_token_account_data(&key(1), &key(2), &crate::TOKEN_PROGRAM_ID, &mint),
            new_token_account_data(&key(1), &key(2))
        );
    }

    /// Token-2022 passes every entry unsigned, whether or not its address is already one
    /// of the hook's accounts.
    #[test]
    fn signer_entries_are_passed_unsigned() {
        let hook = key(9);
        let signer = |config: &[u8]| {
            let mut raw = entry(0, config, true);
            raw[33] = 1;
            raw
        };
        // The authority, the validation account, an earlier entry and a new address.
        let validation = validation_address(&key(2), &hook);
        for (entries, address) in [
            (vec![signer(key(4).as_ref())], key(4)),
            (vec![signer(validation.as_ref())], validation),
            (
                vec![entry(0, key(5).as_ref(), false), signer(key(5).as_ref())],
                key(5),
            ),
            (vec![signer(key(6).as_ref())], key(6)),
        ] {
            let metas = resolve(&hook, &transfer(), &cache_with(&hook, &entries)).unwrap();
            let meta = &metas[entries.len()];
            assert_eq!(meta.pubkey, address);
            assert!(!meta.is_signer);
        }
    }

    /// The list is read as Token-2022's library reads it: an all-zero type ends the TLV
    /// entries (with only zeros allowed in a short remainder), every entry before it must
    /// fit, and the Execute value must hold whole entries.
    #[test]
    fn lists_parse_as_token_2022_parses_them() {
        let hook = key(9);
        let validation = validation_address(&key(2), &hook);
        let resolve_data = |data: Vec<u8>| {
            let cache = AccountCache::from([(validation, Some(data))]);
            resolve(&hook, &transfer(), &cache)
        };
        let bad = Err(HookError::BadValidationAccount(validation));
        let full = validation_data(&[entry(0, key(5).as_ref(), false)]);
        assert!(resolve_data(full.clone()).is_ok());
        // Zero padding after the list, short or long.
        for padding in [1, 7, 8, 64] {
            assert!(
                resolve_data([full.clone(), vec![0; padding]].concat()).is_ok(),
                "{padding} bytes of padding"
            );
        }
        // A short non-zero remainder, or a later entry that doesn't fit.
        assert_eq!(resolve_data([full.clone(), vec![1]].concat()), bad);
        let mut overflowing = [7u8; 8].to_vec();
        overflowing.extend_from_slice(&100u32.to_le_bytes());
        assert_eq!(resolve_data([full.clone(), overflowing].concat()), bad);
        // An Execute entry after an all-zero type isn't read.
        assert_eq!(resolve_data([vec![0; 12], full.clone()].concat()), bad);
        // Trailing bytes in the Execute value that aren't a whole entry.
        let execute_length_at = 8 + 4 + 3 + 8;
        let mut trailing = full.clone();
        trailing.push(0);
        let length = (4 + 35 + 1) as u32;
        trailing[execute_length_at..execute_length_at + 4].copy_from_slice(&length.to_le_bytes());
        assert_eq!(resolve_data(trailing), bad);
        // Room for more entries than the count is fine.
        let mut roomy = validation_data(&[
            entry(0, key(5).as_ref(), false),
            entry(0, key(6).as_ref(), false),
        ]);
        roomy[execute_length_at + 4..execute_length_at + 8].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(resolve_data(roomy).unwrap().len(), 3);
    }

    /// Resolves one entry against the test transfer, with the destination (`key(3)`) cached
    /// as a 165-byte token account.
    fn resolve_one(raw: Vec<u8>) -> Result<Vec<AccountMeta>, HookError> {
        let hook = key(9);
        let mut cache = cache_with(&hook, &[raw]);
        cache.insert(key(3), Some(vec![5u8; 165]));
        resolve(&hook, &transfer(), &cache)
    }

    fn unresolvable(reason: &'static str) -> Result<Vec<AccountMeta>, HookError> {
        Err(HookError::Unresolvable { entry: 0, reason })
    }

    /// The runtime derives a PDA from at most 15 seeds of at most 32 bytes. A list asking
    /// for more is an error, not a panic in `find_program_address`.
    #[test]
    fn over_limit_pda_seeds_are_errors() {
        // Sixteen account-key seeds (two bytes each) fill the config.
        let sixteen: Vec<u8> = [3u8, 0].repeat(16);
        assert_eq!(
            resolve_one(entry(1, &sixteen, false)),
            unresolvable("more than 15 PDA seeds")
        );
        // The same for a PDA of another program.
        assert_eq!(
            resolve_one(entry(128, &sixteen, false)),
            unresolvable("more than 15 PDA seeds")
        );
        // Sixteen empty literals.
        assert_eq!(
            resolve_one(entry(1, &[1u8, 0].repeat(16), false)),
            unresolvable("more than 15 PDA seeds")
        );
        // Fifteen are fine.
        let fifteen: Vec<u8> = [3u8, 0].repeat(15);
        let metas = resolve_one(entry(1, &fifteen, false)).unwrap();
        let source = key(1);
        let seeds = vec![source.as_ref(); 15];
        assert_eq!(
            metas[1].pubkey,
            Pubkey::find_program_address(&seeds, &key(9)).0
        );

        // 33 bytes of the destination's data.
        assert_eq!(
            resolve_one(entry(1, &[4, 2, 0, 33], false)),
            unresolvable("PDA seed longer than 32 bytes")
        );
        assert_eq!(
            resolve_one(entry(130, &[4, 2, 0, 165], false)),
            unresolvable("PDA seed longer than 32 bytes")
        );
        // 32 bytes are fine.
        let metas = resolve_one(entry(1, &[4, 2, 0, 32], false)).unwrap();
        assert_eq!(
            metas[1].pubkey,
            Pubkey::find_program_address(&[&[5u8; 32]], &key(9)).0
        );
    }

    /// Offsets, lengths and indexes are single bytes the list chooses; any of them past
    /// what the transfer has is an error.
    #[test]
    fn absurd_offsets_lengths_and_indexes_are_errors() {
        // A literal of 29 bytes leaves one byte: a seed type with no room for its
        // arguments.
        let mut short = vec![1, 29];
        short.extend_from_slice(&[7u8; 29]);
        let cases: [(Vec<u8>, &str); 14] = [
            (entry(1, &[1, 255], false), "truncated seed"),
            (entry(1, &[1, 31, 1], false), "truncated seed"),
            (
                entry(1, &[short.clone(), vec![4]].concat(), false),
                "truncated seed",
            ),
            (
                entry(1, &[short.clone(), vec![2]].concat(), false),
                "truncated seed",
            ),
            (
                entry(1, &[short, vec![3]].concat(), false),
                "truncated seed",
            ),
            (
                entry(1, &[2, 255, 255], false),
                "seed past the end of the instruction data",
            ),
            (
                entry(1, &[2, 0, 17], false),
                "seed past the end of the instruction data",
            ),
            (
                entry(1, &[4, 2, 255, 255], false),
                "seed past the end of the account data",
            ),
            (
                entry(1, &[4, 2, 160, 6], false),
                "seed past the end of the account data",
            ),
            (
                entry(1, &[4, 255, 0, 1], false),
                "seed account index out of range",
            ),
            (
                entry(1, &[3, 255], false),
                "seed account index out of range",
            ),
            (
                entry(2, &[1, 255], false),
                "address past the end of the instruction data",
            ),
            (
                entry(2, &[2, 2, 255], false),
                "address past the end of the account data",
            ),
            (
                entry(2, &[2, 255, 0], false),
                "address account index out of range",
            ),
        ];
        for (raw, reason) in cases {
            assert_eq!(resolve_one(raw), unresolvable(reason), "{reason}");
        }
        assert_eq!(
            resolve_one(entry(255, &[1, 1, b'x'], false)),
            unresolvable("program account index out of range")
        );
        assert_eq!(
            resolve_one(entry(2, &[3], false)),
            unresolvable("unknown address source")
        );
    }

    /// A validation account whose TLV or entry count runs past its end isn't a list.
    #[test]
    fn truncated_validation_data_is_bad() {
        let hook = key(9);
        let validation = validation_address(&key(2), &hook);
        let resolve_data = |data: Vec<u8>| {
            let cache = AccountCache::from([(validation, Some(data))]);
            resolve(&hook, &transfer(), &cache)
        };
        let bad = Err(HookError::BadValidationAccount(validation));
        let full = validation_data(&[entry(0, key(5).as_ref(), false)]);
        // Every truncation, from empty up to one byte short.
        // (No data at all is no list, covered below.)
        for len in 1..full.len() {
            assert_eq!(resolve_data(full[..len].to_vec()), bad, "{len} bytes");
        }
        assert!(resolve_data(full.clone()).is_ok());

        // An entry count the data doesn't hold, up to one whose size overflows on 32 bits.
        let count_at = 8 + 4 + 3 + 8 + 4;
        for count in [2u32, 1 << 30, u32::MAX] {
            let mut data = full.clone();
            data[count_at..count_at + 4].copy_from_slice(&count.to_le_bytes());
            assert_eq!(resolve_data(data), bad, "count {count}");
        }
        // A TLV length past the end, on the unrelated entry and on Execute itself.
        for length_at in [8, 8 + 4 + 3 + 8] {
            let mut data = full.clone();
            data[length_at..length_at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
            assert_eq!(resolve_data(data), bad, "length at {length_at}");
        }
        // No Execute entry, or an Execute value too short for its count.
        assert_eq!(resolve_data([7u8; 12].to_vec()), bad);
        let mut empty_value = EXECUTE_DISCRIMINATOR.to_vec();
        empty_value.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(resolve_data(empty_value), bad);
    }

    /// Token-2022 can't pass the hook more than 255 accounts, five of them the transfer's
    /// own, so a longer list is refused before any of it is resolved.
    #[test]
    fn lists_longer_than_a_hook_call_are_refused() {
        let hook = key(9);
        let fixed = |n: usize| vec![entry(0, key(5).as_ref(), false); n];
        let metas = resolve(&hook, &transfer(), &cache_with(&hook, &fixed(250))).unwrap();
        // The validation account, 250 entries and the program.
        assert_eq!(metas.len(), 252);
        assert_eq!(
            resolve(&hook, &transfer(), &cache_with(&hook, &fixed(251))),
            Err(HookError::Unresolvable {
                entry: 250,
                reason: "more extra accounts than Token-2022 can pass to the hook",
            })
        );
    }

    fn swap_accounts(integrator: Option<Pubkey>) -> SwapAccounts {
        SwapAccounts {
            trader: key(10),
            strategy_program: key(11),
            market_state: key(12),
            trader_input: key(13),
            trader_output: key(14),
            input_vault: key(15),
            input_mint: key(16),
            output_mint: key(17),
            input_token_program: TOKEN_2022_PROGRAM_ID,
            output_token_program: TOKEN_2022_PROGRAM_ID,
            integrator_fee_account: integrator,
            strategy_accounts: vec![],
            input_hook_accounts: vec![],
        }
    }

    const AMOUNTS: SwapAmounts = SwapAmounts {
        amount_in: 1_000,
        strategy_amount_out: 900,
        pipeline_fee: 3,
        integrator_fee: 5,
        integrator_side: FeeSide::Input,
    };

    /// Every transfer the router and the strategy make, in order, with the amounts given.
    #[test]
    fn swap_transfers_list_each_transfer() {
        let accounts = swap_accounts(Some(key(18)));
        let refund = InputRefund {
            authority: key(19),
            amount: 40,
        };
        let input_fee = swap_fee_account(&accounts, FeeSide::Input);
        let transfers = swap_transfers_with_refund(
            &accounts,
            FeeSide::Input,
            key(20),
            key(21),
            AMOUNTS,
            Some(refund),
        );
        let from_trader = |destination, amount| HookTransfer {
            source: key(13),
            mint: key(16),
            destination,
            authority: key(10),
            amount,
        };
        assert_eq!(
            transfers.input,
            vec![
                from_trader(key(15), 1_000),
                HookTransfer {
                    source: key(15),
                    mint: key(16),
                    destination: key(13),
                    authority: key(19),
                    amount: 40,
                },
                from_trader(input_fee, 3),
                from_trader(key(18), 5),
            ]
        );
        let payout = HookTransfer {
            source: key(20),
            mint: key(17),
            destination: key(14),
            authority: key(21),
            amount: 900,
        };
        assert_eq!(transfers.output, vec![payout]);

        // With the fee in the output, it follows the payout.
        let transfers =
            swap_transfers_with_refund(&accounts, FeeSide::Output, key(20), key(21), AMOUNTS, None);
        assert_eq!(
            transfers.input,
            vec![from_trader(key(15), 1_000), from_trader(key(18), 5)]
        );
        assert_eq!(
            transfers.output,
            vec![
                payout,
                HookTransfer {
                    source: key(14),
                    mint: key(17),
                    destination: swap_fee_account(&accounts, FeeSide::Output),
                    authority: key(10),
                    amount: 3,
                },
            ]
        );
        // An integrator paid in the output is paid there, after Pipeline.
        let paid_out = SwapAmounts {
            integrator_side: FeeSide::Output,
            ..AMOUNTS
        };
        let both_out = swap_transfers_with_refund(
            &accounts,
            FeeSide::Output,
            key(20),
            key(21),
            paid_out,
            None,
        );
        assert_eq!(both_out.input, vec![from_trader(key(15), 1_000)]);
        assert_eq!(both_out.output[..2], transfers.output[..]);
        assert_eq!(
            both_out.output[2..],
            [HookTransfer {
                source: key(14),
                mint: key(17),
                destination: key(18),
                authority: key(10),
                amount: 5,
            }]
        );
        // `swap_transfers` is the same with no refund.
        assert_eq!(
            swap_transfers(&accounts, FeeSide::Output, key(20), key(21), AMOUNTS),
            transfers
        );
    }

    /// The router skips fee transfers of 0, and strategies skip empty payouts and refunds,
    /// so none of them is listed; the trader's transfer to the vault always is.
    #[test]
    fn swap_transfers_leave_out_transfers_of_zero() {
        let accounts = swap_accounts(Some(key(18)));
        let zero = SwapAmounts {
            amount_in: 0,
            ..SwapAmounts::default()
        };
        let no_refund = Some(InputRefund {
            authority: key(19),
            amount: 0,
        });
        for side in [FeeSide::Input, FeeSide::Output] {
            let transfers =
                swap_transfers_with_refund(&accounts, side, key(20), key(21), zero, no_refund);
            assert_eq!(transfers.input.len(), 1, "{side:?}");
            assert_eq!(transfers.input[0].destination, key(15));
            // The payout is listed even at 0: Token-2022 calls the hook for any amount.
            assert_eq!(transfers.output.len(), 1, "{side:?}");
            assert_eq!(transfers.output[0].destination, key(14));
            assert_eq!(transfers.output[0].amount, 0);
        }
        // Only the integrator's fee is 0.
        let transfers = swap_transfers(
            &accounts,
            FeeSide::Input,
            key(20),
            key(21),
            SwapAmounts {
                integrator_fee: 0,
                ..AMOUNTS
            },
        );
        assert_eq!(transfers.input.len(), 2);
        assert!(transfers.input.iter().all(|t| t.destination != key(18)));
    }

    /// An entry type, with the valid ones and the external-PDA range most likely.
    fn arb_kind() -> impl proptest::strategy::Strategy<Value = u8> {
        use proptest::prelude::*;
        prop_oneof![
            1 => Just(0u8),
            3 => Just(1),
            1 => Just(2),
            2 => 128u8..=136,
            1 => any::<u8>(),
        ]
    }

    /// One packed seed: a literal, instruction data, an account key or account data, with
    /// indexes near the accounts a transfer has and lengths often over 32.
    fn arb_seed() -> impl proptest::strategy::Strategy<Value = Vec<u8>> {
        use proptest::prelude::*;
        prop_oneof![
            (0u8..31).prop_map(|n| [vec![1, n], vec![7; n as usize]].concat()),
            (0u8..20, 0u8..20).prop_map(|(offset, length)| vec![2, offset, length]),
            (0u8..12).prop_map(|index| vec![3, index]),
            (0u8..12, 0u8..64, any::<u8>())
                .prop_map(|(index, offset, length)| vec![4, index, offset, length]),
        ]
    }

    /// An entry's 32 config bytes (zero-padded): random bytes, seeds that may run past the
    /// end, or as many two-byte seeds as fit (up to 16).
    fn arb_config() -> impl proptest::strategy::Strategy<Value = Vec<u8>> {
        use proptest::prelude::*;
        // The transfer's own five accounts, so every seed resolves.
        let short_seed = prop_oneof![(0u8..5).prop_map(|i| vec![3, i]), Just(vec![1, 0])];
        let fit = |seeds: Vec<Vec<u8>>| {
            let mut config = seeds.concat();
            config.truncate(32);
            config
        };
        prop_oneof![
            proptest::collection::vec(any::<u8>(), 0..=32),
            proptest::collection::vec(arb_seed(), 0..8).prop_map(fit),
            proptest::collection::vec(short_seed, 13..=16).prop_map(fit),
        ]
    }

    fn arb_entry() -> impl proptest::strategy::Strategy<Value = Vec<u8>> {
        use proptest::prelude::*;
        (
            arb_kind(),
            arb_config(),
            proptest::bool::weighted(0.05),
            any::<bool>(),
        )
            .prop_map(|(kind, config, signer, writable)| {
                let mut raw = entry(kind, &config, writable);
                raw[33] = signer as u8;
                raw
            })
    }

    /// Validation account bytes: a well-formed list of random entries, possibly with its
    /// count or TLV length overwritten and cut short, or just random bytes.
    fn arb_validation_data() -> impl proptest::strategy::Strategy<Value = Vec<u8>> {
        use proptest::prelude::*;
        let list = (
            proptest::collection::vec(arb_entry(), 0..8),
            proptest::option::weighted(0.1, any::<u32>()),
            proptest::option::weighted(0.1, any::<u32>()),
            proptest::option::weighted(0.1, any::<usize>()),
        )
            .prop_map(|(entries, count, length, cut)| {
                let mut data = validation_data(&entries);
                let execute_at = 8 + 4 + 3;
                if let Some(length) = length {
                    data[execute_at + 8..execute_at + 12].copy_from_slice(&length.to_le_bytes());
                }
                if let Some(count) = count {
                    data[execute_at + 12..execute_at + 16].copy_from_slice(&count.to_le_bytes());
                }
                if let Some(cut) = cut {
                    data.truncate(cut % (data.len() + 1));
                }
                data
            });
        prop_oneof![
            4 => list,
            1 => proptest::collection::vec(any::<u8>(), 0..512),
        ]
    }

    proptest::proptest! {
        /// Whatever the hook's list says and whatever the accounts it reads hold,
        /// resolving returns metas or an error and never panics.
        #[test]
        fn resolve_never_panics(
            validation in arb_validation_data(),
            accounts in proptest::collection::vec(
                proptest::option::of(proptest::collection::vec(proptest::prelude::any::<u8>(), 0..200)),
                1..6,
            ),
            parties in proptest::array::uniform4(0u8..6),
            amount in proptest::prelude::any::<u64>(),
        ) {
            let hook = key(9);
            let transfer = HookTransfer {
                source: key(parties[0]),
                mint: key(2),
                destination: key(parties[1]),
                authority: key(parties[2]),
                amount,
            };
            let mut cache = AccountCache::from([(validation_address(&key(2), &hook), Some(validation))]);
            // Each round answers one request with one of the random accounts, so it
            // ends: a list of n entries can ask for at most n + 5 accounts.
            for round in 0..64 {
                match resolve(&hook, &transfer, &cache) {
                    Err(HookError::NeedAccount(needed)) => {
                        let data = accounts[(round + parties[3] as usize) % accounts.len()].clone();
                        proptest::prop_assert!(cache.insert(needed, data).is_none());
                    }
                    Ok(metas) => {
                        proptest::prop_assert!(!metas.is_empty());
                        break;
                    }
                    Err(_) => break,
                }
            }
        }
    }

    #[test]
    fn merge_dedupes_and_keeps_writable() {
        let mut metas = vec![AccountMeta::new_readonly(key(1), false)];
        merge(
            &mut metas,
            [
                AccountMeta::new(key(1), false),
                AccountMeta::new_readonly(key(2), false),
            ],
        );
        assert_eq!(
            metas,
            vec![
                AccountMeta::new(key(1), false),
                AccountMeta::new_readonly(key(2), false)
            ]
        );
    }

    #[test]
    fn finds_the_hook_program_in_a_mint() {
        let mut mint = vec![0u8; EXTENSIONS_START];
        mint[EXTENSIONS_START - 1] = ACCOUNT_TYPE_MINT;
        // A transfer-fee config first (type 1, 108 bytes), then the hook.
        mint.extend_from_slice(&1u16.to_le_bytes());
        mint.extend_from_slice(&108u16.to_le_bytes());
        mint.extend_from_slice(&[0u8; 108]);
        mint.extend_from_slice(&TRANSFER_HOOK_EXTENSION.to_le_bytes());
        mint.extend_from_slice(&64u16.to_le_bytes());
        mint.extend_from_slice(&[0u8; 32]);
        mint.extend_from_slice(key(9).as_ref());
        assert_eq!(
            transfer_hook_program(&TOKEN_2022_PROGRAM_ID, &mint),
            Some(key(9))
        );
        assert_eq!(transfer_hook_program(&crate::TOKEN_PROGRAM_ID, &mint), None);
        let len = mint.len();
        mint[len - 32..].fill(0);
        assert_eq!(transfer_hook_program(&TOKEN_2022_PROGRAM_ID, &mint), None);
        assert_eq!(
            transfer_hook_program(&TOKEN_2022_PROGRAM_ID, &[0u8; 82]),
            None
        );
    }
}
