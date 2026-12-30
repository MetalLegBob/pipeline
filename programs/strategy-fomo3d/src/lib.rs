// SPDX-License-Identifier: Apache-2.0
//! Pipeline strategy for Fomo3D / Last Bid Wins war-of-attrition games.
//!
//! Directly mirrors the Pinocchio production split and Q64.64 dividend accumulator
//! from `staccDOTsol/fomo3d.autist.design` (`fomo-sol/program/src/state.rs`):
//! - `60%` (`6_000 bps`) of every buy funds the round pot.
//! - `30%` (`3_000 bps`) accrues to every existing key via Q64.64 `acc_per_key`.
//! - `10%` (`1_000 bps`) goes to creator (`5%` diverted to direct referrer when present).
//! - Record bids inside `window_secs` extend the round clock by `extend_secs`.
//! - Strict `MIN_BUY_FLOOR = 10_000` prevents dust rounding exploits on `acc_per_key`.
//! - Conserved transparent `10 bps` stacc rake is accrued in kind on buy output through
//!   [`settlement::RakeLedger`] and pays out to the `STACC_FEE_RECIPIENT`-owned ATA.

pub mod settlement;
pub mod stacc_rake;
use borsh::{BorshDeserialize, BorshSerialize};
use pipeline_strategy_interface::{
    self as psi, info_accounts, init_accounts, trade_accounts, AccountRef, MarketInfo, QuoteResult,
    ResolveRequest, ResolveResult, SwapRequest, TradeMode, TradeRequest, BPS_DENOMINATOR,
};
use sha2::{Digest, Sha256};
use solana_account_info::AccountInfo;
use solana_cpi::{invoke_signed, set_return_data};
use solana_msg::msg;
use solana_program_error::{ProgramError, ProgramResult};
use solana_pubkey::Pubkey;
use solana_sysvar::{clock::Clock, rent::Rent, Sysvar};

#[cfg(not(feature = "no-entrypoint"))]
use solana_program_entrypoint::entrypoint;

pub const MARKET_MAGIC: [u8; 8] = *b"FOMOPPL1";
pub const MARKET_SEED: &[u8] = b"fomo-market";

pub const POT_BPS: u64 = 6_000;
pub const DIV_BPS: u64 = 3_000;
pub const REF_BPS: u64 = 500;
pub const MIN_BUY_FLOOR: u64 = 10_000;

/// Verified `@staccoverflow` mainnet fee recipient wallet.
pub const STACC_FEE_RECIPIENT: Pubkey =
    Pubkey::from_str_const(stacc_rake::STACC_FEE_RECIPIENT);
/// Associated Token Account program (`ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL`).
pub const ASSOCIATED_TOKEN_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL");

/// Fixed accounts passed after `pipeline_init_market`'s fixed accounts.
pub mod init_strategy_accounts {
    /// Writable quote vault, owned (token authority) by the `market_state` PDA.
    pub const QUOTE_VAULT: usize = pipeline_strategy_interface::init_accounts::LEN;
    /// Writable key vault, owned (token authority) by the `market_state` PDA.
    pub const KEY_VAULT: usize = pipeline_strategy_interface::init_accounts::LEN + 1;
    pub const LEN: usize = pipeline_strategy_interface::init_accounts::LEN + 2;
}

/// Accounts of the direct `claim_stacc_rake` instruction. Trailing accounts are forwarded
/// verbatim to `transfer_checked` as transfer-hook accounts.
pub mod claim_accounts {
    pub const MARKET_STATE: usize = 0;
    pub const KEY_VAULT: usize = 1;
    pub const RAKE_ATA: usize = 2;
    pub const KEY_MINT: usize = 3;
    pub const TOKEN_PROGRAM: usize = 4;
    pub const LEN: usize = 5;
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FomoStrategyError {
    BadInitData = 7200,
    BadTradeRequest = 7201,
    InvalidMarketState = 7202,
    InvalidMarketSigner = 7203,
    InvalidParams = 7204,
    ExactOutUnsupported = 7205,
    InvalidDirection = 7206,
    BelowMinBuy = 7207,
    RoundOver = 7208,
    ArithmeticOverflow = 7209,
    NoKeys = 7210,
}

impl From<FomoStrategyError> for ProgramError {
    fn from(e: FomoStrategyError) -> Self {
        ProgramError::Custom(e as u32)
    }
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct FomoSplit {
    pub pot: u64,
    pub div: u64,
    pub referral: u64,
    pub creator: u64,
}

/// Exact conserved split (`pot + div + referral + creator == amount`).
pub fn split_buy(amount: u64, has_ref: bool) -> Result<FomoSplit, FomoStrategyError> {
    let pot = ((amount as u128)
        .checked_mul(POT_BPS as u128)
        .ok_or(FomoStrategyError::ArithmeticOverflow)?
        / BPS_DENOMINATOR as u128) as u64;
    let div = ((amount as u128)
        .checked_mul(DIV_BPS as u128)
        .ok_or(FomoStrategyError::ArithmeticOverflow)?
        / BPS_DENOMINATOR as u128) as u64;
    let referral = if has_ref {
        ((amount as u128)
            .checked_mul(REF_BPS as u128)
            .ok_or(FomoStrategyError::ArithmeticOverflow)?
            / BPS_DENOMINATOR as u128) as u64
    } else {
        0
    };
    let creator = amount
        .checked_sub(pot)
        .and_then(|v| v.checked_sub(div))
        .and_then(|v| v.checked_sub(referral))
        .ok_or(FomoStrategyError::ArithmeticOverflow)?;
    Ok(FomoSplit { pot, div, referral, creator })
}

/// Q64.64 per-key accumulator update matching `fomo-sol/program/src/state.rs`.
pub fn acc_add(acc: u128, div: u64, keys: u64) -> Result<u128, FomoStrategyError> {
    if keys == 0 {
        return Ok(acc);
    }
    let delta = ((div as u128)
        .checked_shl(64)
        .ok_or(FomoStrategyError::ArithmeticOverflow)?)
        / (keys as u128);
    acc.checked_add(delta).ok_or(FomoStrategyError::ArithmeticOverflow)
}

/// Floored dividends owed to `keys` since `snap` (dust stays in pot vault).
pub fn dividends_owed(keys: u64, acc: u128, snap: u128) -> Result<u64, FomoStrategyError> {
    let per = acc.checked_sub(snap).ok_or(FomoStrategyError::ArithmeticOverflow)?;
    let v = per
        .checked_mul(keys as u128)
        .ok_or(FomoStrategyError::ArithmeticOverflow)?
        >> 64;
    u64::try_from(v).map_err(|_| FomoStrategyError::ArithmeticOverflow)
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct FomoInitParams {
    pub quote_mint: [u8; 32],
    pub key_mint: [u8; 32],
    pub quote_vault: [u8; 32],
    pub key_vault: [u8; 32],
    pub creator: [u8; 32],
    pub game_id: u64,
    pub start_secs: u32,
    pub window_secs: u32,
    pub extend_secs: u32,
    pub min_buy: u64,
}

impl FomoInitParams {
    pub fn validate(&self) -> Result<(), FomoStrategyError> {
        if self.start_secs == 0
            || self.window_secs == 0
            || self.extend_secs == 0
            || self.min_buy < MIN_BUY_FLOOR
            || self.quote_mint == self.key_mint
            || self.quote_vault == self.key_vault
        {
            return Err(FomoStrategyError::InvalidParams);
        }
        Ok(())
    }

    pub fn digest(&self) -> Result<[u8; 32], FomoStrategyError> {
        let bytes = borsh::to_vec(self).map_err(|_| FomoStrategyError::BadInitData)?;
        let mut h = Sha256::new();
        h.update(&bytes);
        Ok(h.finalize().into())
    }
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct FomoMarketState {
    pub magic: [u8; 8],
    pub market_signer: [u8; 32],
    /// Canonical bump for `[MARKET_SEED, digest(params)]`, letting the state PDA sign
    /// token transfers out of its vaults.
    pub bump: u8,
    pub params: FomoInitParams,
    pub round: u64,
    pub end_ts: i64,
    pub leader: [u8; 32],
    pub record_buy: u64,
    pub pot: u64,
    pub total_keys: u64,
    pub acc_per_key: u128,
    pub creator_accrued: u64,
    pub referral_accrued: u64,
    pub volume: u64,
    pub buys: u64,
    /// Recorded reserve of the quote vault: donation-proof baseline for
    /// `credited_input_delta` on every buy.
    pub quote_reserve: u64,
    /// Recorded unencumbered reserve of the key vault (excludes pending rake).
    pub key_reserve: u64,
    /// Conserved transparent stacc rake ledger, denominated in key tokens.
    pub rake: settlement::RakeLedger,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FomoBuyOutcome {
    pub keys_minted: u64,
    pub split: FomoSplit,
    pub next_end_ts: i64,
    pub next_record_buy: u64,
    pub next_acc_per_key: u128,
    pub new_leader: bool,
}

/// Pure buy transition (`quote_mint (0) -> key_mint (1)`).
/// Keys mint 1:1 per quote base unit paid (normalized to `min_buy` floor) while recording
/// exact pot/dividend/creator/referrer splits and optional clock extension on a new record buy.
pub fn quote_fomo_buy(
    state: &FomoMarketState,
    amount: u64,
    has_ref: bool,
    now_ts: i64,
) -> Result<FomoBuyOutcome, FomoStrategyError> {
    if amount < state.params.min_buy {
        return Err(FomoStrategyError::BelowMinBuy);
    }
    if state.end_ts != 0 && now_ts >= state.end_ts {
        return Err(FomoStrategyError::RoundOver);
    }
    let split = split_buy(amount, has_ref)?;
    let next_acc = if state.total_keys == 0 {
        state.acc_per_key
    } else {
        acc_add(state.acc_per_key, split.div, state.total_keys)?
    };
    let mut next_end = state.end_ts;
    let mut next_record = state.record_buy;
    let mut new_leader = false;
    if state.end_ts == 0 {
        next_end = now_ts.saturating_add(state.params.start_secs as i64);
    }
    if amount > state.record_buy {
        next_record = amount;
        new_leader = true;
        if next_end.saturating_sub(now_ts) < state.params.window_secs as i64 {
            next_end = now_ts.saturating_add(state.params.extend_secs as i64);
        }
    }
    Ok(FomoBuyOutcome {
        keys_minted: amount,
        split,
        next_end_ts: next_end,
        next_record_buy: next_record,
        next_acc_per_key: next_acc,
        new_leader,
    })
}

/// Pure cashout quote (`key_mint (1) -> quote_mint (0)`): redeems proportional share of
/// unclaimed pot dividends only after round end or via creator/player claim paths.
pub fn quote_fomo_dividend_exit(
    state: &FomoMarketState,
    keys_in: u64,
    snapshot_acc: u128,
) -> Result<u64, FomoStrategyError> {
    if keys_in == 0 || state.total_keys == 0 {
        return Err(FomoStrategyError::NoKeys);
    }
    dividends_owed(keys_in, state.acc_per_key, snapshot_acc)
}

pub fn market_pda(program_id: &Pubkey, params: &FomoInitParams) -> Result<(Pubkey, u8), FomoStrategyError> {
    let d = params.digest()?;
    Ok(Pubkey::find_program_address(&[MARKET_SEED, &d], program_id))
}

fn pipeline_market_signer(strategy_program: &Pubkey, market_state: &Pubkey) -> Pubkey {
    let router = Pubkey::new_from_array(psi::PIPELINE_PROGRAM_ID);
    Pubkey::find_program_address(
        &[psi::seeds::MARKET, strategy_program.as_ref(), market_state.as_ref()],
        &router,
    )
    .0
}

fn load_market(account: &AccountInfo, program_id: &Pubkey) -> Result<FomoMarketState, ProgramError> {
    if account.owner != program_id {
        return Err(FomoStrategyError::InvalidMarketState.into());
    }
    let data = account.try_borrow_data()?;
    if data.len() < 8 || data[..8] != MARKET_MAGIC {
        return Err(FomoStrategyError::InvalidMarketState.into());
    }
    let mut slice: &[u8] = &data;
    FomoMarketState::deserialize(&mut slice)
        .map_err(|_| FomoStrategyError::InvalidMarketState.into())
}

fn store_market(account: &AccountInfo, state: &FomoMarketState) -> ProgramResult {
    let enc = borsh::to_vec(state).map_err(|_| FomoStrategyError::InvalidMarketState)?;
    let mut dst = account.try_borrow_mut_data()?;
    if dst.len() < enc.len() {
        return Err(ProgramError::AccountDataTooSmall);
    }
    dst[..enc.len()].copy_from_slice(&enc);
    Ok(())
}

/// Validates that `account` is the expected token account, holds `expected_mint`, and is
/// owned by `authority` (the `market_state` PDA owns both strategy vaults).
fn validate_vault(
    account: &AccountInfo,
    expected_key: &[u8; 32],
    expected_mint: &[u8; 32],
    authority: &[u8; 32],
) -> ProgramResult {
    if account.key.to_bytes() != *expected_key {
        return Err(FomoStrategyError::InvalidMarketState.into());
    }
    let data = account.try_borrow_data()?;
    if data.len() < settlement::TOKEN_ACCOUNT_MIN_LEN {
        return Err(ProgramError::InvalidAccountData);
    }
    if settlement::read_token_mint(&data)? != *expected_mint {
        return Err(FomoStrategyError::InvalidMarketState.into());
    }
    if settlement::read_token_owner(&data)? != *authority {
        return Err(FomoStrategyError::InvalidMarketState.into());
    }
    Ok(())
}

fn market_seed_bytes<'a>(
    digest: &'a [u8; 32],
    bump: &'a [u8; 1],
) -> [&'a [u8]; 3] {
    [MARKET_SEED, digest, bump]
}

fn process_init_market(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    instruction_data: &[u8],
) -> ProgramResult {
    let raw = psi::parse_instruction::<Vec<u8>>(psi::discriminator::INIT_MARKET, instruction_data)
        .ok_or(FomoStrategyError::BadInitData)?;
    let params =
        FomoInitParams::try_from_slice(&raw).map_err(|_| FomoStrategyError::BadInitData)?;
    params.validate()?;
    if accounts.len() < init_strategy_accounts::LEN {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let (expected, bump) = market_pda(program_id, &params)?;
    let state_acc = &accounts[init_accounts::MARKET_STATE];
    if state_acc.key != &expected {
        return Err(FomoStrategyError::InvalidMarketState.into());
    }
    let signer_key = pipeline_market_signer(program_id, state_acc.key);
    if accounts[init_accounts::MARKET_SIGNER].key != &signer_key {
        return Err(FomoStrategyError::InvalidMarketSigner.into());
    }
    let payer = &accounts[init_accounts::PAYER];
    let system_program = &accounts[init_accounts::SYSTEM_PROGRAM];
    if system_program.key.to_bytes() != settlement::SYSTEM_PROGRAM_ID {
        return Err(ProgramError::IncorrectProgramId);
    }
    let quote_vault_acc = &accounts[init_strategy_accounts::QUOTE_VAULT];
    let key_vault_acc = &accounts[init_strategy_accounts::KEY_VAULT];
    let state_key_bytes = state_acc.key.to_bytes();
    validate_vault(
        quote_vault_acc,
        &params.quote_vault,
        &params.quote_mint,
        &state_key_bytes,
    )?;
    validate_vault(
        key_vault_acc,
        &params.key_vault,
        &params.key_mint,
        &state_key_bytes,
    )?;
    let quote_reserve = {
        let data = quote_vault_acc.try_borrow_data()?;
        settlement::read_token_amount(&data)?
    };
    let key_reserve = {
        let data = key_vault_acc.try_borrow_data()?;
        settlement::read_token_amount(&data)?
    };
    let digest = params.digest()?;
    let state = FomoMarketState {
        magic: MARKET_MAGIC,
        market_signer: signer_key.to_bytes(),
        bump,
        params,
        round: 1,
        end_ts: 0,
        leader: [0u8; 32],
        record_buy: 0,
        pot: 0,
        total_keys: 0,
        acc_per_key: 0,
        creator_accrued: 0,
        referral_accrued: 0,
        volume: 0,
        buys: 0,
        quote_reserve,
        key_reserve,
        rake: settlement::RakeLedger::default(),
    };
    let enc = borsh::to_vec(&state).map_err(|_| FomoStrategyError::BadInitData)?;
    let space = enc.len();
    let lamports = Rent::get()?.minimum_balance(space);
    let bump_seed = [bump];
    let seed_bytes = market_seed_bytes(&digest, &bump_seed);
    let signer_seeds: &[&[&[u8]]] = &[&seed_bytes];

    // Pre-funded-safe PDA creation: rent from payer[2], then only the market_state PDA
    // is allocated and assigned. The payer is never reassigned or allocated.
    let transfer_ix =
        settlement::build_system_transfer_ix(payer.key, state_acc.key, lamports);
    invoke_signed(
        &transfer_ix,
        &[payer.clone(), state_acc.clone(), system_program.clone()],
        signer_seeds,
    )?;
    let allocate_ix = settlement::build_system_allocate_ix(state_acc.key, space as u64);
    invoke_signed(
        &allocate_ix,
        &[state_acc.clone(), system_program.clone()],
        signer_seeds,
    )?;
    let assign_ix = settlement::build_system_assign_ix(state_acc.key, program_id);
    invoke_signed(
        &assign_ix,
        &[state_acc.clone(), system_program.clone()],
        signer_seeds,
    )?;

    store_market(state_acc, &state)?;
    msg!("strategy-fomo3d: initialized war-of-attrition market");
    Ok(())
}

fn execute_swap(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    req: &SwapRequest,
    now_ts: i64,
) -> ProgramResult {
    if req.trade.mode != TradeMode::ExactIn {
        return Err(FomoStrategyError::ExactOutUnsupported.into());
    }
    if accounts.len() < trade_accounts::LEN + 1 {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let state_acc = &accounts[trade_accounts::MARKET_STATE];
    let mut state = load_market(state_acc, program_id)?;
    let signer = &accounts[trade_accounts::MARKET_SIGNER];
    if !signer.is_signer || signer.key.to_bytes() != state.market_signer {
        return Err(FomoStrategyError::InvalidMarketSigner.into());
    }
    if (req.trade.input_index, req.trade.output_index) != (0, 1) {
        return Err(FomoStrategyError::InvalidDirection.into());
    }
    let input_vault = &accounts[trade_accounts::INPUT_VAULT];
    let output_vault = &accounts[trade_accounts::LEN];
    if input_vault.key.to_bytes() != state.params.quote_vault
        || output_vault.key.to_bytes() != state.params.key_vault
        || accounts[trade_accounts::INPUT_MINT].key.to_bytes() != state.params.quote_mint
        || accounts[trade_accounts::OUTPUT_MINT].key.to_bytes() != state.params.key_mint
    {
        return Err(FomoStrategyError::InvalidMarketState.into());
    }
    let vault_balance = {
        let data = input_vault.try_borrow_data()?;
        settlement::read_token_amount(&data)?
    };
    let credited = settlement::credited_input_delta(
        vault_balance,
        state.quote_reserve,
        req.amount_sent,
    );
    let has_ref = req.trade.extra.first().map_or(false, |byte| *byte != 0);
    let outcome = quote_fomo_buy(&state, credited, has_ref, now_ts)?;

    // Conserved 60/30/10 split accounting (first buy rolls its zero-key dividend slice
    // into the pot so no dividend is stranded without holders).
    let split = outcome.split;
    let extra_pot = if state.total_keys == 0 { split.div } else { 0 };
    state.pot = state
        .pot
        .checked_add(split.pot)
        .and_then(|v| v.checked_add(extra_pot))
        .ok_or(FomoStrategyError::ArithmeticOverflow)?;
    state.creator_accrued = state
        .creator_accrued
        .checked_add(split.creator)
        .ok_or(FomoStrategyError::ArithmeticOverflow)?;
    state.referral_accrued = state
        .referral_accrued
        .checked_add(split.referral)
        .ok_or(FomoStrategyError::ArithmeticOverflow)?;
    state.total_keys = state
        .total_keys
        .checked_add(outcome.keys_minted)
        .ok_or(FomoStrategyError::ArithmeticOverflow)?;
    state.acc_per_key = outcome.next_acc_per_key;
    state.end_ts = outcome.next_end_ts;
    state.record_buy = outcome.next_record_buy;
    if outcome.new_leader {
        state.leader = match req.trade.trader {
            Some(trader) => trader,
            None => [0u8; 32],
        };
    }
    state.volume = state
        .volume
        .checked_add(credited)
        .ok_or(FomoStrategyError::ArithmeticOverflow)?;
    state.buys = state
        .buys
        .checked_add(1)
        .ok_or(FomoStrategyError::ArithmeticOverflow)?;

    // Conserved in-kind stacc rake via RakeLedger: net_out + rake == gross_out.
    let gross_out = outcome.keys_minted;
    let mut ledger = state.rake;
    let (net_out, _rake) =
        ledger.split_and_accrue(gross_out, stacc_rake::STACC_RAKE_BPS)?;
    state.key_reserve = state
        .key_reserve
        .checked_sub(gross_out)
        .ok_or(ProgramError::InsufficientFunds)?;
    state.quote_reserve = state
        .quote_reserve
        .checked_add(credited)
        .ok_or(FomoStrategyError::ArithmeticOverflow)?;
    state.rake = ledger;

    let digest = state.params.digest()?;
    let bump_seed = [state.bump];
    let seed_bytes = market_seed_bytes(&digest, &bump_seed);
    let signer_seeds: &[&[&[u8]]] = &[&seed_bytes];
    settlement::invoke_transfer_checked_signed(
        &accounts[trade_accounts::OUTPUT_TOKEN_PROGRAM],
        output_vault,
        &accounts[trade_accounts::OUTPUT_MINT],
        &accounts[trade_accounts::TRADER_OUTPUT],
        state_acc,
        net_out,
        &accounts[trade_accounts::LEN + 1..],
        signer_seeds,
    )?;
    store_market(state_acc, &state)?;
    msg!("strategy-fomo3d: buy settled; keys sent to trader and rake accrued");
    Ok(())
}

fn process_claim_stacc_rake(program_id: &Pubkey, accounts: &[AccountInfo]) -> ProgramResult {
    if accounts.len() < claim_accounts::LEN {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let state_acc = &accounts[claim_accounts::MARKET_STATE];
    let mut state = load_market(state_acc, program_id)?;
    let vault = &accounts[claim_accounts::KEY_VAULT];
    let rake_ata = &accounts[claim_accounts::RAKE_ATA];
    let mint = &accounts[claim_accounts::KEY_MINT];
    let token_program = &accounts[claim_accounts::TOKEN_PROGRAM];
    if vault.key.to_bytes() != state.params.key_vault
        || mint.key.to_bytes() != state.params.key_mint
    {
        return Err(FomoStrategyError::InvalidMarketState.into());
    }
    let (expected_ata, _) = Pubkey::find_program_address(
        &[
            STACC_FEE_RECIPIENT.as_ref(),
            token_program.key.as_ref(),
            mint.key.as_ref(),
        ],
        &ASSOCIATED_TOKEN_PROGRAM_ID,
    );
    if rake_ata.key != &expected_ata {
        return Err(FomoStrategyError::InvalidMarketState.into());
    }
    {
        let data = rake_ata.try_borrow_data()?;
        if data.len() < settlement::TOKEN_ACCOUNT_MIN_LEN {
            return Err(ProgramError::InvalidAccountData);
        }
        if settlement::read_token_mint(&data)? != state.params.key_mint
            || settlement::read_token_owner(&data)? != STACC_FEE_RECIPIENT.to_bytes()
        {
            return Err(FomoStrategyError::InvalidMarketState.into());
        }
    }
    {
        let data = vault.try_borrow_data()?;
        if data.len() < settlement::TOKEN_ACCOUNT_MIN_LEN {
            return Err(ProgramError::InvalidAccountData);
        }
        if settlement::read_token_mint(&data)? != state.params.key_mint
            || settlement::read_token_owner(&data)? != state_acc.key.to_bytes()
        {
            return Err(FomoStrategyError::InvalidMarketState.into());
        }
    }
    let mut ledger = state.rake;
    let payout = ledger.take_claimable()?;
    if payout == 0 {
        return Ok(());
    }
    let vault_balance = {
        let data = vault.try_borrow_data()?;
        settlement::read_token_amount(&data)?
    };
    if vault_balance < payout {
        return Err(ProgramError::InsufficientFunds);
    }
    // Checks-effects-interactions: persist the claimed ledger before paying out rake.
    state.rake = ledger;
    store_market(state_acc, &state)?;
    let digest = state.params.digest()?;
    let bump_seed = [state.bump];
    let seed_bytes = market_seed_bytes(&digest, &bump_seed);
    let signer_seeds: &[&[&[u8]]] = &[&seed_bytes];
    settlement::invoke_transfer_checked_signed(
        token_program,
        vault,
        mint,
        rake_ata,
        state_acc,
        payout,
        &accounts[claim_accounts::LEN..],
        signer_seeds,
    )?;
    msg!("strategy-fomo3d: paid accrued stacc rake to recipient ATA");
    Ok(())
}

pub fn process_instruction(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    instruction_data: &[u8],
) -> ProgramResult {
    if instruction_data.len() < 8 {
        return Err(ProgramError::InvalidInstructionData);
    }
    let disc: [u8; 8] = instruction_data[..8]
        .try_into()
        .map_err(|_| ProgramError::InvalidInstructionData)?;
    match disc {
        psi::discriminator::INIT_MARKET => {
            process_init_market(program_id, accounts, instruction_data)
        }
        psi::discriminator::MARKET_INFO => {
            if accounts.len() < info_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let st = load_market(&accounts[info_accounts::MARKET_STATE], program_id)?;
            let info = MarketInfo {
                mints: vec![st.params.quote_mint, st.params.key_mint],
                vaults: vec![st.params.quote_vault, st.params.key_vault],
                supports_exact_out: false,
            };
            set_return_data(&psi::encode_market_info(&info, Some(0)));
            Ok(())
        }
        psi::discriminator::RESOLVE_ACCOUNTS => {
            let req = psi::parse_instruction::<ResolveRequest>(disc, instruction_data)
                .ok_or(FomoStrategyError::BadTradeRequest)?;
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let st = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            let out_vault = if req.trade.output_index == 1 {
                st.params.key_vault
            } else {
                st.params.quote_vault
            };
            let res = ResolveResult {
                accounts: vec![AccountRef { address: out_vault, writable: true }],
                complete: true,
            };
            let enc = borsh::to_vec(&res).map_err(|_| FomoStrategyError::BadTradeRequest)?;
            set_return_data(&enc);
            Ok(())
        }
        psi::discriminator::QUOTE => {
            let req = psi::parse_instruction::<TradeRequest>(disc, instruction_data)
                .ok_or(FomoStrategyError::BadTradeRequest)?;
            if req.mode != TradeMode::ExactIn {
                return Err(FomoStrategyError::ExactOutUnsupported.into());
            }
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let st = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            let now_ts = match Clock::get() {
                Ok(clock) => clock.unix_timestamp,
                Err(_) => st.end_ts.saturating_sub(1).max(0),
            };
            let gross_out = match (req.input_index, req.output_index) {
                (0, 1) => {
                    let has_ref = req.extra.first().map_or(false, |byte| *byte != 0);
                    quote_fomo_buy(&st, req.amount, has_ref, now_ts)?.keys_minted
                }
                (1, 0) => quote_fomo_dividend_exit(&st, req.amount, 0)?,
                _ => return Err(FomoStrategyError::InvalidDirection.into()),
            };
            // Rule 1: pipeline_quote returns exact post-rake net, matching pipeline_swap.
            let (out, _rake) = stacc_rake::split_stacc_rake(gross_out);
            let enc = borsh::to_vec(&QuoteResult {
                amount_in: req.amount,
                amount_out: out,
            })
            .map_err(|_| FomoStrategyError::BadTradeRequest)?;
            set_return_data(&enc);
            Ok(())
        }
        psi::discriminator::SWAP => {
            let req = psi::parse_instruction::<SwapRequest>(disc, instruction_data)
                .ok_or(FomoStrategyError::BadTradeRequest)?;
            if req.trade.mode != TradeMode::ExactIn {
                return Err(FomoStrategyError::ExactOutUnsupported.into());
            }
            if accounts.len() < trade_accounts::LEN + 1 {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let now_ts = Clock::get()?.unix_timestamp;
            execute_swap(program_id, accounts, &req, now_ts)
        }
        settlement::CLAIM_STACC_RAKE_DISC => process_claim_stacc_rake(program_id, accounts),
        _ => Err(ProgramError::InvalidInstructionData),
    }
}

#[cfg(not(feature = "no-entrypoint"))]
entrypoint!(process_instruction);

#[cfg(test)]
mod tests {
    use super::*;
    use solana_sysvar::program_stubs::{set_syscall_stubs, SyscallStubs};
    use std::sync::OnceLock;

    const TEST_TIMESTAMP: i64 = 1_000_000;

    struct TestSyscallStubs;

    impl SyscallStubs for TestSyscallStubs {
        fn sol_get_rent_sysvar(&self, var_addr: *mut u8) -> u64 {
            let rent = Rent::default();
            // SAFETY: the runtime passes a pointer to a writable, aligned Rent buffer.
            unsafe {
                (var_addr as *mut Rent).write(rent);
            }
            0
        }

        fn sol_get_clock_sysvar(&self, var_addr: *mut u8) -> u64 {
            let mut clock = Clock::default();
            clock.unix_timestamp = TEST_TIMESTAMP;
            // SAFETY: the runtime passes a pointer to a writable, aligned Clock buffer.
            unsafe {
                (var_addr as *mut Clock).write(clock);
            }
            0
        }
    }

    fn ensure_syscall_stubs() {
        static INIT: OnceLock<()> = OnceLock::new();
        INIT.get_or_init(|| {
            let _ = set_syscall_stubs(Box::new(TestSyscallStubs));
        });
    }

    fn sample_params() -> FomoInitParams {
        FomoInitParams {
            quote_mint: [1u8; 32],
            key_mint: [2u8; 32],
            quote_vault: [3u8; 32],
            key_vault: [4u8; 32],
            creator: [5u8; 32],
            game_id: 1,
            start_secs: 3600,
            window_secs: 300,
            extend_secs: 600,
            min_buy: MIN_BUY_FLOOR,
        }
    }

    fn sample() -> FomoMarketState {
        FomoMarketState {
            magic: MARKET_MAGIC,
            market_signer: [9u8; 32],
            bump: 255,
            params: sample_params(),
            round: 1,
            end_ts: 0,
            leader: [0u8; 32],
            record_buy: 0,
            pot: 0,
            total_keys: 0,
            acc_per_key: 0,
            creator_accrued: 0,
            referral_accrued: 0,
            volume: 0,
            buys: 0,
            quote_reserve: 0,
            key_reserve: 0,
            rake: settlement::RakeLedger::default(),
        }
    }

    fn token_account_data(mint: [u8; 32], owner: [u8; 32], amount: u64) -> Vec<u8> {
        let mut data = vec![0u8; settlement::TOKEN_ACCOUNT_MIN_LEN];
        data[0..32].copy_from_slice(&mint);
        data[32..64].copy_from_slice(&owner);
        data[64..72].copy_from_slice(&amount.to_le_bytes());
        data
    }

    fn mint_data(decimals: u8) -> Vec<u8> {
        let mut data = vec![0u8; settlement::MINT_MIN_LEN];
        data[settlement::MINT_DECIMALS_OFFSET] = decimals;
        data
    }

    fn run_instruction(
        keys: &[Pubkey],
        owners: &[Pubkey],
        is_signer: &[bool],
        is_writable: &[bool],
        lamports: &mut [u64],
        data: &mut [Vec<u8>],
        program_id: &Pubkey,
        instruction_data: &[u8],
    ) -> (ProgramResult, Vec<Vec<u8>>) {
        let count = keys.len();
        let mut infos: Vec<AccountInfo> = Vec::with_capacity(count);
        let mut lamport_iter = lamports.iter_mut();
        let mut data_iter = data.iter_mut();
        for index in 0..count {
            let lamport = lamport_iter.next().expect("lamport slot");
            let buffer = data_iter.next().expect("data slot");
            infos.push(AccountInfo::new(
                &keys[index],
                is_signer[index],
                is_writable[index],
                lamport,
                buffer.as_mut_slice(),
                &owners[index],
                false,
            ));
        }
        let result = process_instruction(program_id, &infos, instruction_data);
        let output = infos
            .iter()
            .map(|account| {
                account
                    .try_borrow_data()
                    .expect("borrow account data")
                    .to_vec()
            })
            .collect();
        (result, output)
    }

    #[test]
    fn split_is_exact_and_conserved() {
        for &amt in &[10_000u64, 10_001, 999_999, 1_000_000_000, 123_456_789_012] {
            let s_ref = split_buy(amt, true).expect("ref split");
            assert_eq!(s_ref.pot + s_ref.div + s_ref.referral + s_ref.creator, amt);
            let s_noref = split_buy(amt, false).expect("no-ref split");
            assert_eq!(s_noref.pot + s_noref.div + s_noref.referral + s_noref.creator, amt);
            assert_eq!(s_noref.referral, 0);
            assert_eq!(s_ref.creator + s_ref.referral, s_noref.creator);
        }
    }

    #[test]
    fn accumulator_and_clock_extension_match_fomo_sol() {
        let mut st = sample();
        let o1 = quote_fomo_buy(&st, 1_000_000, true, 1000).expect("first buy");
        assert_eq!(o1.next_end_ts, 4600);
        assert!(o1.new_leader);
        st.total_keys = o1.keys_minted;
        st.record_buy = o1.next_record_buy;
        st.end_ts = o1.next_end_ts;
        st.acc_per_key = o1.next_acc_per_key;

        // Second buy near expiry beats record and extends clock!
        let o2 = quote_fomo_buy(&st, 2_000_000, false, 4500).expect("second buy");
        assert!(o2.new_leader);
        assert_eq!(o2.next_end_ts, 5100);
        // Existing holder earns floor(30% of 2_000_000) = 600_000 (at most 1 lamport Q64.64 dust stays in vault).
        let owed = dividends_owed(1_000_000, o2.next_acc_per_key, 0).expect("dividends");
        assert!(owed == 599_999 || owed == 600_000, "owed={owed}");
    }

    #[test]
    fn rejects_dust_and_expired_round() {
        let mut st = sample();
        assert_eq!(
            quote_fomo_buy(&st, MIN_BUY_FLOOR - 1, false, 100).unwrap_err(),
            FomoStrategyError::BelowMinBuy
        );
        st.end_ts = 500;
        assert_eq!(
            quote_fomo_buy(&st, 100_000, false, 500).unwrap_err(),
            FomoStrategyError::RoundOver
        );
    }

    #[test]
    fn init_market_creates_pda_and_validates_pda_owned_vaults() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = sample_params();
        let (state_key, bump) = market_pda(&program_id, &params).expect("market pda");
        let market_signer = pipeline_market_signer(&program_id, &state_key);
        let system_program = Pubkey::new_from_array(settlement::SYSTEM_PROGRAM_ID);
        let payer = Pubkey::new_from_array([40u8; 32]);
        let quote_vault = Pubkey::new_from_array(params.quote_vault);
        let key_vault = Pubkey::new_from_array(params.key_vault);
        let keys = [market_signer, state_key, payer, system_program, quote_vault, key_vault];
        let owners = [system_program; 6];
        let is_signer = [true, false, true, false, false, false];
        let is_writable = [false, true, true, false, true, true];
        let mut lamports = [1_000_000_000u64; 6];
        let mut data = vec![
            vec![],
            vec![0u8; 4096],
            vec![],
            vec![],
            token_account_data(params.quote_mint, state_key.to_bytes(), 500_000),
            token_account_data(params.key_mint, state_key.to_bytes(), 5_000_000),
        ];
        let ix = psi::instruction_data(
            psi::discriminator::INIT_MARKET,
            &borsh::to_vec(&params).expect("encode params"),
        );
        let (result, out) = run_instruction(
            &keys,
            &owners,
            &is_signer,
            &is_writable,
            &mut lamports,
            &mut data,
            &program_id,
            &ix,
        );
        assert_eq!(result, Ok(()));
        let mut slice: &[u8] = &out[1];
        let state = FomoMarketState::deserialize(&mut slice).expect("state decode");
        assert_eq!(state.magic, MARKET_MAGIC);
        assert_eq!(state.market_signer, market_signer.to_bytes());
        assert_eq!(state.bump, bump);
        assert_eq!(state.quote_reserve, 500_000);
        assert_eq!(state.key_reserve, 5_000_000);
        assert_eq!(state.rake, settlement::RakeLedger::default());

        // A vault whose token authority is not the market_state PDA is rejected.
        let mut bad_data = vec![
            vec![],
            vec![0u8; 4096],
            vec![],
            vec![],
            token_account_data(params.quote_mint, [99u8; 32], 500_000),
            token_account_data(params.key_mint, state_key.to_bytes(), 5_000_000),
        ];
        let mut bad_lamports = [1_000_000_000u64; 6];
        let (bad_result, _) = run_instruction(
            &keys,
            &owners,
            &is_signer,
            &is_writable,
            &mut bad_lamports,
            &mut bad_data,
            &program_id,
            &ix,
        );
        assert_eq!(bad_result, Err(FomoStrategyError::InvalidMarketState.into()));
    }

    fn swap_fixture(params: &FomoInitParams, program_id: &Pubkey) -> (Pubkey, Pubkey, Vec<u8>) {
        let (state_key, bump) = market_pda(program_id, params).expect("market pda");
        let market_signer = pipeline_market_signer(program_id, &state_key);
        let state = FomoMarketState {
            magic: MARKET_MAGIC,
            market_signer: market_signer.to_bytes(),
            bump,
            params: *params,
            round: 1,
            end_ts: 0,
            leader: [0u8; 32],
            record_buy: 0,
            pot: 0,
            total_keys: 0,
            acc_per_key: 0,
            creator_accrued: 0,
            referral_accrued: 0,
            volume: 0,
            buys: 0,
            quote_reserve: 500_000,
            key_reserve: 5_000_000,
            rake: settlement::RakeLedger::default(),
        };
        (state_key, market_signer, borsh::to_vec(&state).expect("encode state"))
    }

    fn swap_request(amount_sent: u64, extra: Vec<u8>) -> SwapRequest {
        SwapRequest {
            trade: TradeRequest {
                mode: TradeMode::ExactIn,
                input_index: 0,
                output_index: 1,
                amount: amount_sent,
                trader: Some([8u8; 32]),
                extra,
            },
            amount_sent,
            min_amount_out: 1,
        }
    }

    fn swap_accounts(
        program_id: &Pubkey,
        params: &FomoInitParams,
        state_key: Pubkey,
        market_signer: Pubkey,
        state_bytes: Vec<u8>,
        vault_balance: u64,
    ) -> (
        Vec<Pubkey>,
        Vec<Pubkey>,
        Vec<bool>,
        Vec<bool>,
        Vec<u64>,
        Vec<Vec<u8>>,
    ) {
        let system_program = Pubkey::new_from_array(settlement::SYSTEM_PROGRAM_ID);
        let token_program = Pubkey::new_from_array([6u8; 32]);
        let quote_mint = Pubkey::new_from_array(params.quote_mint);
        let key_mint = Pubkey::new_from_array(params.key_mint);
        let quote_vault = Pubkey::new_from_array(params.quote_vault);
        let key_vault = Pubkey::new_from_array(params.key_vault);
        let trader = Pubkey::new_from_array([50u8; 32]);
        let trader_input = Pubkey::new_from_array([51u8; 32]);
        let trader_output = Pubkey::new_from_array([52u8; 32]);
        let hook_program = Pubkey::new_from_array([60u8; 32]);
        let keys = vec![
            market_signer,
            state_key,
            trader,
            trader_input,
            trader_output,
            quote_vault,
            quote_mint,
            key_mint,
            token_program,
            token_program,
            key_vault,
            hook_program,
        ];
        let mut owners = vec![system_program; 12];
        owners[trade_accounts::MARKET_STATE] = *program_id;
        let mut is_signer = vec![false; 12];
        is_signer[trade_accounts::MARKET_SIGNER] = true;
        let mut is_writable = vec![false; 12];
        is_writable[trade_accounts::MARKET_STATE] = true;
        is_writable[trade_accounts::TRADER_INPUT] = true;
        is_writable[trade_accounts::TRADER_OUTPUT] = true;
        is_writable[trade_accounts::INPUT_VAULT] = true;
        is_writable[trade_accounts::LEN] = true;
        let lamports = vec![1_000_000_000u64; 12];
        let data = vec![
            vec![],
            state_bytes,
            vec![],
            vec![],
            token_account_data(params.key_mint, [0u8; 32], 0),
            token_account_data(params.quote_mint, state_key.to_bytes(), vault_balance),
            vec![],
            mint_data(6),
            vec![],
            vec![],
            token_account_data(params.key_mint, state_key.to_bytes(), 5_000_000),
            vec![],
        ];
        (keys, owners, is_signer, is_writable, lamports, data)
    }

    #[test]
    fn swap_reads_real_vault_credits_60_30_10_accrues_rake_and_updates_reserves() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = sample_params();
        let (state_key, market_signer, state_bytes) = swap_fixture(&params, &program_id);
        // Recorded quote reserve = 500_000; router sends 1_000_000 -> vault holds 1_500_000.
        let (keys, owners, is_signer, is_writable, mut lamports, mut data) =
            swap_accounts(&program_id, &params, state_key, market_signer, state_bytes, 1_500_000);
        let req = swap_request(1_000_000, vec![1]);
        let ix = psi::instruction_data(psi::discriminator::SWAP, &req);
        let (result, out) = run_instruction(
            &keys,
            &owners,
            &is_signer,
            &is_writable,
            &mut lamports,
            &mut data,
            &program_id,
            &ix,
        );
        assert_eq!(result, Ok(()));
        let mut slice: &[u8] = &out[trade_accounts::MARKET_STATE];
        let state = FomoMarketState::deserialize(&mut slice).expect("state decode");
        assert_eq!(state.quote_reserve, 1_500_000);
        assert_eq!(state.key_reserve, 4_000_000);
        assert_eq!(state.pot, 900_000); // 600_000 pot + 300_000 first-buy dividend roll
        assert_eq!(state.creator_accrued, 50_000);
        assert_eq!(state.referral_accrued, 50_000);
        assert_eq!(state.total_keys, 1_000_000);
        assert_eq!(state.volume, 1_000_000);
        assert_eq!(state.buys, 1);
        assert_eq!(state.end_ts, TEST_TIMESTAMP + params.start_secs as i64);
        assert_eq!(state.record_buy, 1_000_000);
        assert_eq!(state.leader, [8u8; 32]);
        assert_eq!(state.rake.accrued_total, 1_000);
        assert_eq!(state.rake.pending, 1_000);
        assert_eq!(state.rake.paid_total, 0);
        assert_eq!(state.rake.paid_total + state.rake.pending, state.rake.accrued_total);
    }

    #[test]
    fn swap_donation_beyond_amount_sent_is_not_credited() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = sample_params();
        let (state_key, market_signer, state_bytes) = swap_fixture(&params, &program_id);
        // 500_000 reserve + 1_000_000 sent + 777_777 donated directly.
        let (keys, owners, is_signer, is_writable, mut lamports, mut data) =
            swap_accounts(&program_id, &params, state_key, market_signer, state_bytes, 2_277_777);
        let req = swap_request(1_000_000, vec![]);
        let ix = psi::instruction_data(psi::discriminator::SWAP, &req);
        let (result, out) = run_instruction(
            &keys,
            &owners,
            &is_signer,
            &is_writable,
            &mut lamports,
            &mut data,
            &program_id,
            &ix,
        );
        assert_eq!(result, Ok(()));
        let mut slice: &[u8] = &out[trade_accounts::MARKET_STATE];
        let state = FomoMarketState::deserialize(&mut slice).expect("state decode");
        assert_eq!(state.volume, 1_000_000);
        assert_eq!(state.quote_reserve, 1_500_000);
        assert_eq!(state.pot, 900_000); // no-ref: 600_000 + 300_000 first-buy roll
        assert_eq!(state.creator_accrued, 100_000);
        assert_eq!(state.referral_accrued, 0);
    }

    #[test]
    fn claim_stacc_rake_pays_accrued_rake_to_recipient_ata_with_cei() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = sample_params();
        let (state_key, bump) = market_pda(&program_id, &params).expect("market pda");
        let market_signer = pipeline_market_signer(&program_id, &state_key);
        let token_program = Pubkey::new_from_array([6u8; 32]);
        let key_mint = Pubkey::new_from_array(params.key_mint);
        let key_vault = Pubkey::new_from_array(params.key_vault);
        let (rake_ata_key, _) = Pubkey::find_program_address(
            &[
                STACC_FEE_RECIPIENT.as_ref(),
                token_program.as_ref(),
                key_mint.as_ref(),
            ],
            &ASSOCIATED_TOKEN_PROGRAM_ID,
        );
        let state = FomoMarketState {
            magic: MARKET_MAGIC,
            market_signer: market_signer.to_bytes(),
            bump,
            params,
            round: 1,
            end_ts: 0,
            leader: [0u8; 32],
            record_buy: 0,
            pot: 0,
            total_keys: 0,
            acc_per_key: 0,
            creator_accrued: 0,
            referral_accrued: 0,
            volume: 0,
            buys: 0,
            quote_reserve: 0,
            key_reserve: 4_000_000,
            rake: settlement::RakeLedger {
                accrued_total: 1_000,
                paid_total: 0,
                pending: 1_000,
            },
        };
        let state_bytes = borsh::to_vec(&state).expect("encode state");
        let keys = vec![state_key, key_vault, rake_ata_key, key_mint, token_program];
        let owners = vec![program_id, token_program, token_program, token_program, program_id];
        let is_signer = vec![false; 5];
        let is_writable = vec![true, true, true, false, false];
        let mut lamports = vec![1_000_000_000u64; 5];
        let mut data = vec![
            state_bytes,
            token_account_data(state.params.key_mint, state_key.to_bytes(), 4_001_000),
            token_account_data(state.params.key_mint, STACC_FEE_RECIPIENT.to_bytes(), 0),
            mint_data(6),
            vec![],
        ];
        let ix = settlement::CLAIM_STACC_RAKE_DISC.to_vec();
        let (result, out) = run_instruction(
            &keys,
            &owners,
            &is_signer,
            &is_writable,
            &mut lamports,
            &mut data,
            &program_id,
            &ix,
        );
        assert_eq!(result, Ok(()));
        let mut slice: &[u8] = &out[claim_accounts::MARKET_STATE];
        let after = FomoMarketState::deserialize(&mut slice).expect("state decode");
        assert_eq!(after.rake.pending, 0);
        assert_eq!(after.rake.paid_total, 1_000);
        assert_eq!(after.rake.accrued_total, 1_000);
        assert_eq!(after.rake.paid_total + after.rake.pending, after.rake.accrued_total);
        assert_eq!(after.key_reserve, 4_000_000);

        // A non-ATA destination or recipient-owned mismatch is rejected.
        let mut bad_data = vec![
            borsh::to_vec(&state).expect("encode state"),
            token_account_data(state.params.key_mint, state_key.to_bytes(), 4_001_000),
            token_account_data(state.params.key_mint, [77u8; 32], 0),
            mint_data(6),
            vec![],
        ];
        let mut bad_lamports = vec![1_000_000_000u64; 5];
        let (bad_result, _) = run_instruction(
            &keys,
            &owners,
            &is_signer,
            &is_writable,
            &mut bad_lamports,
            &mut bad_data,
            &program_id,
            &ix,
        );
        assert_eq!(bad_result, Err(FomoStrategyError::InvalidMarketState.into()));
    }
}
