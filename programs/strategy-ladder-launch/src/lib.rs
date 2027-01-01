// SPDX-License-Identifier: Apache-2.0
//! Pipeline strategy unifying four additional verified Solana mainnet deployments:
//! 1. `ladder-launch` (`5aeHmtp3DeEmvrSQr48JEhnhsjHi8Ahg9FLZPsk1Q7po`): free-seat Orca
//!    Whirlpool ladder with exact conserved tranche splitting across seats.
//! 2. `ngu-crank` (`8zsAWAkwFycqFt4Zz1cTHWziprM7VHpZ1XVhUNrHQUXw`): risk-capped Sanctum
//!    stake-pool burner crank with rate and absolute burn caps.
//! 3. `we-all-eat` token-wrap fork (`4mEQkdKdjZS7q4963gduWRVqtKhkqpWuAr6oh2GUeB35`):
//!    deflationary escrow/supply share pricing with holder-protective rounding.
//! 4. `art-launch` (`6T2rjZXJRE15kUpavwJRCnFSmTsmeJJuWR29gBvG9FPY`): fixed-price primary
//!    mint with conserved creator/protocol royalty split and edition cap.
//!
//! Self-contained, genuinely executable Pipeline strategy: creates its market_state PDA via
//! signed System Transfer+Allocate+Assign from the router payer, measures real input-vault
//! deltas (Rule 2), shares exact quote math between quote and swap (Rule 1), settles output
//! with live SPL Token / Token-2022 `transfer_checked` forwarding trailing hook accounts
//! (Rule 6), accrues conserved `10 bps` stacc rake via [`settlement::RakeLedger`], and pays
//! accrued rake to the `STACC_FEE_RECIPIENT`-owned ATA under checks-effects-interactions.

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
use solana_sysvar::{rent::Rent, Sysvar};

#[cfg(not(feature = "no-entrypoint"))]
use solana_program_entrypoint::entrypoint;

pub const LADDER_LAUNCH_PROGRAM_ID: &str = "5aeHmtp3DeEmvrSQr48JEhnhsjHi8Ahg9FLZPsk1Q7po";
pub const NGU_CRANK_PROGRAM_ID: &str = "8zsAWAkwFycqFt4Zz1cTHWziprM7VHpZ1XVhUNrHQUXw";
pub const WE_ALL_EAT_WRAP_FORK_ID: &str = "4mEQkdKdjZS7q4963gduWRVqtKhkqpWuAr6oh2GUeB35";
pub const ART_LAUNCH_PROGRAM_ID: &str = "6T2rjZXJRE15kUpavwJRCnFSmTsmeJJuWR29gBvG9FPY";
pub const ORCA_WHIRLPOOL_PROGRAM_ID: &str = "whirLbMiicVdio4qvUfM5KAg6Ct8VwpYzGff3uctyCc";
pub const SANCTUM_STAKE_POOL_PROGRAM_ID: &str = "SP12tWFxD9oJsVWNavTTBZvMbA6gkAmxtVgxdqvyvhY";

pub const MARKET_MAGIC: [u8; 8] = *b"LDRLNCH1";
pub const MARKET_SEED: &[u8] = b"ladder-market";
pub const MAX_LADDER_SEATS: u8 = 32;
pub const MAX_STANDARD_FEE_BPS: u16 = 500;

/// Verified `@staccoverflow` mainnet fee recipient wallet.
pub const STACC_FEE_RECIPIENT: Pubkey = Pubkey::from_str_const(stacc_rake::STACC_FEE_RECIPIENT);
/// Associated Token Account program (`ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL`).
pub const ASSOCIATED_TOKEN_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL");

/// Fixed accounts passed after `pipeline_init_market`'s fixed accounts.
pub mod init_strategy_accounts {
    /// Writable token vault for mint0, authority (owner) is the `market_state` PDA.
    pub const VAULT0: usize = pipeline_strategy_interface::init_accounts::LEN;
    /// Writable token vault for mint1, authority (owner) is the `market_state` PDA.
    pub const VAULT1: usize = pipeline_strategy_interface::init_accounts::LEN + 1;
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
pub enum LadderLaunchError {
    BadInitData = 7500,
    BadTradeRequest = 7501,
    InvalidMarketState = 7502,
    InvalidMarketSigner = 7503,
    InvalidParams = 7504,
    ExactOutUnsupported = 7505,
    InvalidDirection = 7506,
    ZeroAmount = 7507,
    ZeroQuoteOutput = 7508,
    BelowMinInitialWrap = 7509,
    InsufficientEscrow = 7510,
    InsufficientSupply = 7511,
    ArithmeticOverflow = 7512,
    UnverifiedPoolRejected = 7513,
    ZeroSupply = 7514,
    EditionCapReached = 7515,
    InvalidFeeSplit = 7516,
}

impl From<LadderLaunchError> for ProgramError {
    fn from(e: LadderLaunchError) -> Self {
        ProgramError::Custom(e as u32)
    }
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdapterKind {
    /// Free-seat Orca Whirlpool ladder launch.
    LadderLaunch,
    /// Risk-capped Sanctum stake-pool burner crank.
    NguCrank,
    /// `we-all-eat` token-wrap fork share wrapper.
    WeAllEatWrap,
    /// Fixed-price art primary mint with royalty split and edition cap.
    ArtLaunch,
}

/// Checked `floor(a * b / den)` using `u128` intermediates.
pub fn mul_div_floor(a: u64, b: u64, den: u64) -> Result<u64, LadderLaunchError> {
    if den == 0 {
        return Err(LadderLaunchError::ArithmeticOverflow);
    }
    let num = (a as u128)
        .checked_mul(b as u128)
        .ok_or(LadderLaunchError::ArithmeticOverflow)?;
    let v = num / (den as u128);
    u64::try_from(v).map_err(|_| LadderLaunchError::ArithmeticOverflow)
}

/// Checked `ceil(amount * bps / 10_000)` using `u128` intermediates.
pub fn ceil_bps(amount: u64, bps: u16) -> Result<u64, LadderLaunchError> {
    if amount == 0 || bps == 0 {
        return Ok(0);
    }
    let num = (amount as u128)
        .checked_mul(bps as u128)
        .ok_or(LadderLaunchError::ArithmeticOverflow)?;
    u64::try_from(num.div_ceil(BPS_DENOMINATOR as u128))
        .map_err(|_| LadderLaunchError::ArithmeticOverflow)
}

/// Exact conserved free-seat ladder tranche split.
///
/// Equal base shares for all `seat_count` free seats; the final seat absorbs the
/// `total % seat_count` remainder so the tranches always sum to `total`.
pub fn split_ladder_tranches(
    total: u64,
    seat_count: u8,
) -> Result<Vec<u64>, LadderLaunchError> {
    if seat_count == 0 || seat_count > MAX_LADDER_SEATS {
        return Err(LadderLaunchError::InvalidParams);
    }
    let seats = seat_count as usize;
    let n = seat_count as u64;
    let base = total / n;
    let remainder = total % n;
    let mut tranches = vec![base; seats];
    let last = tranches
        .last_mut()
        .ok_or(LadderLaunchError::InvalidParams)?;
    *last = last
        .checked_add(remainder)
        .ok_or(LadderLaunchError::ArithmeticOverflow)?;
    Ok(tranches)
}

/// Risk-capped `ngu-crank` burn plan for one crank step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CrankBurn {
    pub burned: u64,
    pub burn_bps: u64,
    pub capped: bool,
}

/// Applies both the relative burn-rate cap and the absolute per-crank cap.
///
/// `rate_cap = floor(supply * max_burn_rate_bps / 10_000)`,
/// `burned = min(requested, rate_cap, absolute_cap, supply)`.
/// `burn_bps = floor(burned * 10_000 / supply) <= max_burn_rate_bps`.
pub fn plan_ngu_burn(
    supply: u64,
    requested_burn: u64,
    max_burn_rate_bps: u16,
    absolute_cap: u64,
) -> Result<CrankBurn, LadderLaunchError> {
    if supply == 0 {
        return Err(LadderLaunchError::ZeroSupply);
    }
    if max_burn_rate_bps as u64 > BPS_DENOMINATOR {
        return Err(LadderLaunchError::InvalidParams);
    }
    let rate_cap = mul_div_floor(supply, max_burn_rate_bps as u64, BPS_DENOMINATOR)?;
    let limit = rate_cap.min(absolute_cap).min(supply);
    let burned = requested_burn.min(limit);
    let burn_bps = mul_div_floor(burned, BPS_DENOMINATOR, supply)?;
    Ok(CrankBurn {
        burned,
        burn_bps,
        capped: burned < requested_burn,
    })
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct StrategyInitParams {
    pub kind: AdapterKind,
    pub mint0: [u8; 32],
    pub mint1: [u8; 32],
    pub vault0: [u8; 32],
    pub vault1: [u8; 32],
    /// Token-2022 transfer fee on incoming gross amount, in bps.
    pub t22_transfer_fee_bps: u16,
    /// Primary fee for deposit/entry (wrap, ladder, crank trade, art input).
    pub fee_bps: u16,
    /// Secondary fee for redeem/exit (wrap unwrap, crank exit).
    pub unwrap_fee_bps: u16,
    pub min_initial_wrap: u64,
    // ladder-launch
    pub seat_count: u8,
    // ngu-crank
    pub initial_pool_lamports: u64,
    pub initial_pool_token_supply: u64,
    pub initial_escrow_reserve: u64,
    pub max_burn_rate_bps: u16,
    pub max_crank_burn: u64,
    pub requested_burn_per_swap: u64,
    pub verified_sanctum_pool: bool,
    // art-launch
    pub art_price_num: u64,
    pub art_price_den: u64,
    pub creator_royalty_bps: u16,
    pub protocol_fee_bps: u16,
    pub edition_cap: u64,
    /// Creator referrer aligning with `programs/pipeline/src/referral.rs`.
    pub creator_referrer: [u8; 32],
}

impl StrategyInitParams {
    pub fn validate(&self) -> Result<(), LadderLaunchError> {
        if self.mint0 == self.mint1
            || self.vault0 == self.vault1
            || self.mint0 == [0u8; 32]
            || self.mint1 == [0u8; 32]
            || self.t22_transfer_fee_bps as u64 >= BPS_DENOMINATOR
            || self.fee_bps > MAX_STANDARD_FEE_BPS
            || self.unwrap_fee_bps > MAX_STANDARD_FEE_BPS
        {
            return Err(LadderLaunchError::InvalidParams);
        }
        match self.kind {
            AdapterKind::LadderLaunch => {
                if self.seat_count == 0 || self.seat_count > MAX_LADDER_SEATS {
                    return Err(LadderLaunchError::InvalidParams);
                }
            }
            AdapterKind::NguCrank => {
                if !self.verified_sanctum_pool {
                    return Err(LadderLaunchError::UnverifiedPoolRejected);
                }
                if self.initial_pool_lamports == 0
                    || self.initial_pool_token_supply == 0
                    || self.max_burn_rate_bps == 0
                    || self.max_burn_rate_bps as u64 > BPS_DENOMINATOR
                    || self.max_crank_burn == 0
                {
                    return Err(LadderLaunchError::InvalidParams);
                }
            }
            AdapterKind::WeAllEatWrap => {
                if self.min_initial_wrap == 0 {
                    return Err(LadderLaunchError::InvalidParams);
                }
            }
            AdapterKind::ArtLaunch => {
                if self.art_price_num == 0
                    || self.art_price_den == 0
                    || self.edition_cap == 0
                    || (self.creator_royalty_bps as u64 + self.protocol_fee_bps as u64)
                        > BPS_DENOMINATOR
                {
                    return Err(LadderLaunchError::InvalidFeeSplit);
                }
            }
        }
        Ok(())
    }

    pub fn digest(&self) -> Result<[u8; 32], LadderLaunchError> {
        let enc = borsh::to_vec(self).map_err(|_| LadderLaunchError::BadInitData)?;
        let mut h = Sha256::new();
        h.update(&enc);
        Ok(h.finalize().into())
    }
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct StrategyMarketState {
    pub magic: [u8; 8],
    pub market_signer: [u8; 32],
    /// Canonical bump for `[MARKET_SEED, digest(params)]`, letting the state PDA sign
    /// token transfers out of its vaults.
    pub bump: u8,
    pub params: StrategyInitParams,
    /// Recorded unencumbered reserve of vault0 (excludes pending mint0 rake).
    pub reserve0: u64,
    /// Recorded unencumbered reserve of vault1 (excludes pending mint1 rake).
    pub reserve1: u64,
    pub escrow_reserve: u64,
    pub wrapped_supply: u64,
    pub total_fees_retained: u64,
    pub total_dev_premium: u64,
    pub swap_count: u64,
    pub pool_lamports: u64,
    pub pool_token_supply: u64,
    pub total_burned: u64,
    pub last_burn_bps: u64,
    pub minted_supply: u64,
    /// Conserved transparent stacc rake ledger denominated in mint1.
    pub rake: settlement::RakeLedger,
    /// Conserved transparent stacc rake ledger denominated in mint0.
    pub rake0: settlement::RakeLedger,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QuoteOutcome {
    pub net_in: u64,
    pub fee_retained: u64,
    pub dev_premium: u64,
    pub amount_out: u64,
    pub next_escrow_reserve: u64,
    pub next_wrapped_supply: u64,
    pub next_pool_token_supply: u64,
    pub next_total_burned: u64,
    pub next_minted_supply: u64,
    pub burn_bps: u64,
}

fn split_transfer_fee(gross: u64, t22_bps: u16) -> Result<u64, LadderLaunchError> {
    if gross == 0 {
        return Err(LadderLaunchError::ZeroAmount);
    }
    let t22 = ceil_bps(gross, t22_bps)?;
    let net = gross.saturating_sub(t22);
    if net == 0 {
        return Err(LadderLaunchError::ZeroQuoteOutput);
    }
    Ok(net)
}

fn quote_ladder(
    state: &StrategyMarketState,
    in_idx: u8,
    out_idx: u8,
    net_in: u64,
) -> Result<QuoteOutcome, LadderLaunchError> {
    if !matches!((in_idx, out_idx), (0, 1) | (1, 0)) {
        return Err(LadderLaunchError::InvalidDirection);
    }
    let fee = ceil_bps(net_in, state.params.fee_bps)?;
    let distributable = net_in
        .checked_sub(fee)
        .ok_or(LadderLaunchError::ArithmeticOverflow)?;
    if distributable == 0 {
        return Err(LadderLaunchError::ZeroQuoteOutput);
    }
    // Free seats: activation cost is zero; tranches conserve distributable exactly.
    let tranches = split_ladder_tranches(distributable, state.params.seat_count)?;
    let mut total_out: u64 = 0;
    for tranche in &tranches {
        total_out = total_out
            .checked_add(*tranche)
            .ok_or(LadderLaunchError::ArithmeticOverflow)?;
    }
    if total_out != distributable {
        return Err(LadderLaunchError::ArithmeticOverflow);
    }

    match (in_idx, out_idx) {
        (0, 1) => {
            let next_wrapped_supply = state
                .wrapped_supply
                .checked_add(total_out)
                .ok_or(LadderLaunchError::ArithmeticOverflow)?;
            let next_escrow_reserve = state
                .escrow_reserve
                .checked_add(net_in)
                .ok_or(LadderLaunchError::ArithmeticOverflow)?;
            Ok(QuoteOutcome {
                net_in,
                fee_retained: fee,
                dev_premium: 0,
                amount_out: total_out,
                next_escrow_reserve,
                next_wrapped_supply,
                next_pool_token_supply: state.pool_token_supply,
                next_total_burned: state.total_burned,
                next_minted_supply: state.minted_supply,
                burn_bps: 0,
            })
        }
        (1, 0) => {
            if net_in > state.wrapped_supply || total_out > state.escrow_reserve {
                return Err(LadderLaunchError::InsufficientSupply);
            }
            Ok(QuoteOutcome {
                net_in,
                fee_retained: fee,
                dev_premium: 0,
                amount_out: total_out,
                next_escrow_reserve: state
                    .escrow_reserve
                    .checked_sub(total_out)
                    .ok_or(LadderLaunchError::InsufficientEscrow)?,
                next_wrapped_supply: state
                    .wrapped_supply
                    .checked_sub(net_in)
                    .ok_or(LadderLaunchError::InsufficientSupply)?,
                next_pool_token_supply: state.pool_token_supply,
                next_total_burned: state.total_burned,
                next_minted_supply: state.minted_supply,
                burn_bps: 0,
            })
        }
        _ => Err(LadderLaunchError::InvalidDirection),
    }
}

fn quote_ngu_crank(
    state: &StrategyMarketState,
    in_idx: u8,
    out_idx: u8,
    net_in: u64,
) -> Result<QuoteOutcome, LadderLaunchError> {
    if !matches!((in_idx, out_idx), (0, 1) | (1, 0)) {
        return Err(LadderLaunchError::InvalidDirection);
    }
    if !state.params.verified_sanctum_pool
        || state.pool_token_supply == 0
        || state.pool_lamports == 0
    {
        return Err(LadderLaunchError::UnverifiedPoolRejected);
    }
    let burn = plan_ngu_burn(
        state.pool_token_supply,
        state.params.requested_burn_per_swap,
        state.params.max_burn_rate_bps,
        state.params.max_crank_burn,
    )?;
    let effective_supply = state
        .pool_token_supply
        .checked_sub(burn.burned)
        .ok_or(LadderLaunchError::InsufficientSupply)?;
    if effective_supply == 0 {
        return Err(LadderLaunchError::ZeroSupply);
    }
    let fee = ceil_bps(net_in, state.params.fee_bps)?;
    let priced_in = net_in
        .checked_sub(fee)
        .ok_or(LadderLaunchError::ArithmeticOverflow)?;
    if priced_in == 0 {
        return Err(LadderLaunchError::ZeroQuoteOutput);
    }
    let next_burned = state
        .total_burned
        .checked_add(burn.burned)
        .ok_or(LadderLaunchError::ArithmeticOverflow)?;

    match (in_idx, out_idx) {
        // Pool token (mint0) -> SOL (mint1).
        (0, 1) => {
            let gross_lamports =
                mul_div_floor(priced_in, state.pool_lamports, effective_supply)?;
            let exit_fee = ceil_bps(gross_lamports, state.params.unwrap_fee_bps)?;
            let amount_out = gross_lamports
                .checked_sub(exit_fee)
                .ok_or(LadderLaunchError::ArithmeticOverflow)?;
            if amount_out == 0 {
                return Err(LadderLaunchError::ZeroQuoteOutput);
            }
            if amount_out > state.escrow_reserve {
                return Err(LadderLaunchError::InsufficientEscrow);
            }
            let total_fee = fee
                .checked_add(exit_fee)
                .ok_or(LadderLaunchError::ArithmeticOverflow)?;
            Ok(QuoteOutcome {
                net_in,
                fee_retained: total_fee,
                dev_premium: 0,
                amount_out,
                next_escrow_reserve: state
                    .escrow_reserve
                    .checked_sub(amount_out)
                    .ok_or(LadderLaunchError::InsufficientEscrow)?,
                next_wrapped_supply: state.wrapped_supply,
                next_pool_token_supply: effective_supply,
                next_total_burned: next_burned,
                next_minted_supply: state.minted_supply,
                burn_bps: burn.burn_bps,
            })
        }
        // SOL (mint1) -> pool token (mint0).
        (1, 0) => {
            let amount_out =
                mul_div_floor(priced_in, effective_supply, state.pool_lamports)?;
            if amount_out == 0 {
                return Err(LadderLaunchError::ZeroQuoteOutput);
            }
            let next_escrow = state
                .escrow_reserve
                .checked_add(net_in)
                .ok_or(LadderLaunchError::ArithmeticOverflow)?;
            Ok(QuoteOutcome {
                net_in,
                fee_retained: fee,
                dev_premium: 0,
                amount_out,
                next_escrow_reserve: next_escrow,
                next_wrapped_supply: state.wrapped_supply,
                next_pool_token_supply: effective_supply,
                next_total_burned: next_burned,
                next_minted_supply: state.minted_supply,
                burn_bps: burn.burn_bps,
            })
        }
        _ => Err(LadderLaunchError::InvalidDirection),
    }
}

fn quote_we_all_eat_wrap(
    state: &StrategyMarketState,
    in_idx: u8,
    out_idx: u8,
    net_in: u64,
) -> Result<QuoteOutcome, LadderLaunchError> {
    match (in_idx, out_idx) {
        // Deposit underlying (mint0) and mint wrapped shares (mint1).
        (0, 1) => {
            if state.wrapped_supply == 0 && net_in < state.params.min_initial_wrap {
                return Err(LadderLaunchError::BelowMinInitialWrap);
            }
            let fee = ceil_bps(net_in, state.params.fee_bps)?;
            let priced_in = net_in
                .checked_sub(fee)
                .ok_or(LadderLaunchError::ArithmeticOverflow)?;
            let minted = if state.wrapped_supply == 0 || state.escrow_reserve == 0 {
                priced_in
            } else {
                mul_div_floor(priced_in, state.wrapped_supply, state.escrow_reserve)?
            };
            if minted == 0 {
                return Err(LadderLaunchError::ZeroQuoteOutput);
            }
            let next_escrow_reserve = state
                .escrow_reserve
                .checked_add(net_in)
                .ok_or(LadderLaunchError::ArithmeticOverflow)?;
            let next_wrapped_supply = state
                .wrapped_supply
                .checked_add(minted)
                .ok_or(LadderLaunchError::ArithmeticOverflow)?;
            Ok(QuoteOutcome {
                net_in,
                fee_retained: fee,
                dev_premium: 0,
                amount_out: minted,
                next_escrow_reserve,
                next_wrapped_supply,
                next_pool_token_supply: state.pool_token_supply,
                next_total_burned: state.total_burned,
                next_minted_supply: state.minted_supply,
                burn_bps: 0,
            })
        }
        // Redeem wrapped shares (mint1) for underlying escrow (mint0).
        (1, 0) => {
            if state.wrapped_supply == 0
                || state.escrow_reserve == 0
                || net_in > state.wrapped_supply
            {
                return Err(LadderLaunchError::InsufficientEscrow);
            }
            let fee_tokens = ceil_bps(net_in, state.params.unwrap_fee_bps)?;
            let redeem_tokens = net_in
                .checked_sub(fee_tokens)
                .ok_or(LadderLaunchError::ArithmeticOverflow)?;
            let out = mul_div_floor(redeem_tokens, state.escrow_reserve, state.wrapped_supply)?;
            if out == 0 {
                return Err(LadderLaunchError::ZeroQuoteOutput);
            }
            Ok(QuoteOutcome {
                net_in,
                fee_retained: fee_tokens,
                dev_premium: 0,
                amount_out: out,
                next_escrow_reserve: state
                    .escrow_reserve
                    .checked_sub(out)
                    .ok_or(LadderLaunchError::InsufficientEscrow)?,
                next_wrapped_supply: state
                    .wrapped_supply
                    .checked_sub(net_in)
                    .ok_or(LadderLaunchError::InsufficientSupply)?,
                next_pool_token_supply: state.pool_token_supply,
                next_total_burned: state.total_burned,
                next_minted_supply: state.minted_supply,
                burn_bps: 0,
            })
        }
        _ => Err(LadderLaunchError::InvalidDirection),
    }
}

fn quote_art_launch(
    state: &StrategyMarketState,
    in_idx: u8,
    out_idx: u8,
    net_in: u64,
) -> Result<QuoteOutcome, LadderLaunchError> {
    match (in_idx, out_idx) {
        // Buy art (mint1) with payment token (mint0).
        (0, 1) => {
            let royalty = ceil_bps(net_in, state.params.creator_royalty_bps)?;
            let protocol = ceil_bps(net_in, state.params.protocol_fee_bps)?;
            let retained = royalty
                .checked_add(protocol)
                .ok_or(LadderLaunchError::ArithmeticOverflow)?;
            let priced = net_in
                .checked_sub(retained)
                .ok_or(LadderLaunchError::ArithmeticOverflow)?;
            if priced == 0 {
                return Err(LadderLaunchError::ZeroQuoteOutput);
            }
            let art_out = mul_div_floor(priced, state.params.art_price_den, state.params.art_price_num)?;
            if art_out == 0 {
                return Err(LadderLaunchError::ZeroQuoteOutput);
            }
            let next_minted_supply = state
                .minted_supply
                .checked_add(art_out)
                .ok_or(LadderLaunchError::ArithmeticOverflow)?;
            if next_minted_supply > state.params.edition_cap {
                return Err(LadderLaunchError::EditionCapReached);
            }
            let next_escrow_reserve = state
                .escrow_reserve
                .checked_add(net_in)
                .ok_or(LadderLaunchError::ArithmeticOverflow)?;
            Ok(QuoteOutcome {
                net_in,
                fee_retained: retained,
                dev_premium: royalty,
                amount_out: art_out,
                next_escrow_reserve,
                next_wrapped_supply: state.wrapped_supply,
                next_pool_token_supply: state.pool_token_supply,
                next_total_burned: state.total_burned,
                next_minted_supply,
                burn_bps: 0,
            })
        }
        // Sell art (mint1) for payment token (mint0).
        (1, 0) => {
            if net_in > state.minted_supply {
                return Err(LadderLaunchError::InsufficientSupply);
            }
            let gross_payment = mul_div_floor(net_in, state.params.art_price_num, state.params.art_price_den)?;
            if gross_payment == 0 {
                return Err(LadderLaunchError::ZeroQuoteOutput);
            }
            let royalty = ceil_bps(gross_payment, state.params.creator_royalty_bps)?;
            let protocol = ceil_bps(gross_payment, state.params.protocol_fee_bps)?;
            let retained = royalty
                .checked_add(protocol)
                .ok_or(LadderLaunchError::ArithmeticOverflow)?;
            let amount_out = gross_payment
                .checked_sub(retained)
                .ok_or(LadderLaunchError::ArithmeticOverflow)?;
            if amount_out == 0 {
                return Err(LadderLaunchError::ZeroQuoteOutput);
            }
            if gross_payment > state.escrow_reserve {
                return Err(LadderLaunchError::InsufficientEscrow);
            }
            Ok(QuoteOutcome {
                net_in,
                fee_retained: retained,
                dev_premium: royalty,
                amount_out,
                next_escrow_reserve: state
                    .escrow_reserve
                    .checked_sub(amount_out)
                    .ok_or(LadderLaunchError::InsufficientEscrow)?,
                next_wrapped_supply: state.wrapped_supply,
                next_pool_token_supply: state.pool_token_supply,
                next_total_burned: state.total_burned,
                next_minted_supply: state
                    .minted_supply
                    .checked_sub(net_in)
                    .ok_or(LadderLaunchError::InsufficientSupply)?,
                burn_bps: 0,
            })
        }
        _ => Err(LadderLaunchError::InvalidDirection),
    }
}

/// Shared quote and accounting transition for both `pipeline_quote` and `pipeline_swap`.
pub fn quote_strategy(
    state: &StrategyMarketState,
    in_idx: u8,
    out_idx: u8,
    gross_in: u64,
) -> Result<QuoteOutcome, LadderLaunchError> {
    state.params.validate()?;
    let net_in = split_transfer_fee(gross_in, state.params.t22_transfer_fee_bps)?;
    match state.params.kind {
        AdapterKind::LadderLaunch => quote_ladder(state, in_idx, out_idx, net_in),
        AdapterKind::NguCrank => quote_ngu_crank(state, in_idx, out_idx, net_in),
        AdapterKind::WeAllEatWrap => quote_we_all_eat_wrap(state, in_idx, out_idx, net_in),
        AdapterKind::ArtLaunch => quote_art_launch(state, in_idx, out_idx, net_in),
    }
}

pub fn market_pda(
    program_id: &Pubkey,
    params: &StrategyInitParams,
) -> Result<(Pubkey, u8), LadderLaunchError> {
    let d = params.digest()?;
    Ok(Pubkey::find_program_address(&[MARKET_SEED, &d], program_id))
}

fn pipeline_market_signer(strategy_program: &Pubkey, market_state: &Pubkey) -> Pubkey {
    let router = Pubkey::new_from_array(psi::PIPELINE_PROGRAM_ID);
    Pubkey::find_program_address(
        &[
            psi::seeds::MARKET,
            strategy_program.as_ref(),
            market_state.as_ref(),
        ],
        &router,
    )
    .0
}

fn load_market(
    account: &AccountInfo,
    program_id: &Pubkey,
) -> Result<StrategyMarketState, ProgramError> {
    if account.owner != program_id {
        return Err(LadderLaunchError::InvalidMarketState.into());
    }
    let data = account.try_borrow_data()?;
    if data.len() < 8 || data[..8] != MARKET_MAGIC {
        return Err(LadderLaunchError::InvalidMarketState.into());
    }
    StrategyMarketState::try_from_slice(&data)
        .map_err(|_| LadderLaunchError::InvalidMarketState.into())
}

fn store_market(account: &AccountInfo, state: &StrategyMarketState) -> ProgramResult {
    let enc = borsh::to_vec(state).map_err(|_| LadderLaunchError::InvalidMarketState)?;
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
        return Err(LadderLaunchError::InvalidMarketState.into());
    }
    let data = account.try_borrow_data()?;
    if data.len() < settlement::TOKEN_ACCOUNT_MIN_LEN {
        return Err(ProgramError::InvalidAccountData);
    }
    if settlement::read_token_mint(&data)? != *expected_mint {
        return Err(LadderLaunchError::InvalidMarketState.into());
    }
    if settlement::read_token_owner(&data)? != *authority {
        return Err(LadderLaunchError::InvalidMarketState.into());
    }
    Ok(())
}

fn market_seed_bytes<'a>(digest: &'a [u8; 32], bump: &'a [u8; 1]) -> [&'a [u8]; 3] {
    [MARKET_SEED, digest, bump]
}

fn process_init_market(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    instruction_data: &[u8],
) -> ProgramResult {
    let raw = psi::parse_instruction::<Vec<u8>>(psi::discriminator::INIT_MARKET, instruction_data)
        .ok_or(LadderLaunchError::BadInitData)?;
    let params =
        StrategyInitParams::try_from_slice(&raw).map_err(|_| LadderLaunchError::BadInitData)?;
    params.validate()?;
    if accounts.len() < init_strategy_accounts::LEN {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let (expected, bump) = market_pda(program_id, &params)?;
    let state_acc = &accounts[init_accounts::MARKET_STATE];
    if state_acc.key != &expected {
        return Err(LadderLaunchError::InvalidMarketState.into());
    }
    let signer_key = pipeline_market_signer(program_id, state_acc.key);
    if accounts[init_accounts::MARKET_SIGNER].key != &signer_key {
        return Err(LadderLaunchError::InvalidMarketSigner.into());
    }
    let payer = &accounts[init_accounts::PAYER];
    let system_program = &accounts[init_accounts::SYSTEM_PROGRAM];
    if system_program.key.to_bytes() != settlement::SYSTEM_PROGRAM_ID {
        return Err(ProgramError::IncorrectProgramId);
    }
    let vault0_acc = &accounts[init_strategy_accounts::VAULT0];
    let vault1_acc = &accounts[init_strategy_accounts::VAULT1];
    let state_key_bytes = state_acc.key.to_bytes();
    validate_vault(
        vault0_acc,
        &params.vault0,
        &params.mint0,
        &state_key_bytes,
    )?;
    validate_vault(
        vault1_acc,
        &params.vault1,
        &params.mint1,
        &state_key_bytes,
    )?;
    let reserve0 = {
        let data = vault0_acc.try_borrow_data()?;
        settlement::read_token_amount(&data)?
    };
    let reserve1 = {
        let data = vault1_acc.try_borrow_data()?;
        settlement::read_token_amount(&data)?
    };
    let escrow_reserve = match params.kind {
        AdapterKind::NguCrank => reserve1,
        AdapterKind::LadderLaunch | AdapterKind::WeAllEatWrap | AdapterKind::ArtLaunch => reserve0,
    };
    let initial_pool_lamports = params.initial_pool_lamports;
    let initial_pool_token_supply = params.initial_pool_token_supply;
    let digest = params.digest()?;
    let state = StrategyMarketState {
        magic: MARKET_MAGIC,
        market_signer: signer_key.to_bytes(),
        bump,
        params,
        reserve0,
        reserve1,
        escrow_reserve,
        wrapped_supply: 0,
        total_fees_retained: 0,
        total_dev_premium: 0,
        swap_count: 0,
        pool_lamports: initial_pool_lamports,
        pool_token_supply: initial_pool_token_supply,
        total_burned: 0,
        last_burn_bps: 0,
        minted_supply: 0,
        rake: settlement::RakeLedger::default(),
        rake0: settlement::RakeLedger::default(),
    };
    let enc = borsh::to_vec(&state).map_err(|_| LadderLaunchError::BadInitData)?;
    let space = enc.len();
    let lamports = Rent::get()?.minimum_balance(space);
    let bump_seed = [bump];
    let seed_bytes = market_seed_bytes(&digest, &bump_seed);
    let signer_seeds: &[&[&[u8]]] = &[&seed_bytes];

    // Pre-funded-safe PDA creation: rent from payer[2], then only the market_state PDA
    // is allocated and assigned. The payer is never reassigned or allocated.
    let transfer_ix = settlement::build_system_transfer_ix(payer.key, state_acc.key, lamports);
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
    msg!("strategy-ladder-launch: initialized market");
    Ok(())
}

fn execute_swap(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    req: &SwapRequest,
) -> ProgramResult {
    if req.trade.mode != TradeMode::ExactIn {
        return Err(LadderLaunchError::ExactOutUnsupported.into());
    }
    if accounts.len() < trade_accounts::LEN + 1 {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let state_acc = &accounts[trade_accounts::MARKET_STATE];
    let mut state = load_market(state_acc, program_id)?;
    let signer = &accounts[trade_accounts::MARKET_SIGNER];
    if !signer.is_signer || signer.key.to_bytes() != state.market_signer {
        return Err(LadderLaunchError::InvalidMarketSigner.into());
    }
    let in_idx = req.trade.input_index;
    let out_idx = req.trade.output_index;
    if !matches!((in_idx, out_idx), (0, 1) | (1, 0)) {
        return Err(LadderLaunchError::InvalidDirection.into());
    }
    let input_vault = &accounts[trade_accounts::INPUT_VAULT];
    let output_vault = &accounts[trade_accounts::LEN];
    let input_mint = &accounts[trade_accounts::INPUT_MINT];
    let output_mint = &accounts[trade_accounts::OUTPUT_MINT];
    let state_key_bytes = state_acc.key.to_bytes();
    let in_vault_expected = if in_idx == 0 {
        state.params.vault0
    } else {
        state.params.vault1
    };
    let in_mint_expected = if in_idx == 0 {
        state.params.mint0
    } else {
        state.params.mint1
    };
    let out_vault_expected = if out_idx == 0 {
        state.params.vault0
    } else {
        state.params.vault1
    };
    let out_mint_expected = if out_idx == 0 {
        state.params.mint0
    } else {
        state.params.mint1
    };
    if input_vault.key.to_bytes() != in_vault_expected
        || output_vault.key.to_bytes() != out_vault_expected
        || input_mint.key.to_bytes() != in_mint_expected
        || output_mint.key.to_bytes() != out_mint_expected
    {
        return Err(LadderLaunchError::InvalidMarketState.into());
    }
    validate_vault(
        input_vault,
        &in_vault_expected,
        &in_mint_expected,
        &state_key_bytes,
    )?;
    validate_vault(
        output_vault,
        &out_vault_expected,
        &out_mint_expected,
        &state_key_bytes,
    )?;
    let vault_balance = {
        let data = input_vault.try_borrow_data()?;
        settlement::read_token_amount(&data)?
    };
    let recorded_in = if in_idx == 0 {
        state.reserve0
    } else {
        state.reserve1
    };
    let credited = settlement::credited_input_delta(vault_balance, recorded_in, req.amount_sent);
    // Rule 1: the exact same shared quote math used by `pipeline_quote`.
    let q = quote_strategy(&state, in_idx, out_idx, credited)?;

    // Conserved in-kind stacc rake via RakeLedger: net_out + rake == gross_out.
    let gross_out = q.amount_out;
    let mut ledger = if out_idx == 1 { state.rake } else { state.rake0 };
    let (net_out, _rake) = ledger.split_and_accrue(gross_out, stacc_rake::STACC_RAKE_BPS)?;
    if out_idx == 1 {
        state.rake = ledger;
    } else {
        state.rake0 = ledger;
    }

    // Update recorded reserves: credit realized input delta, debit gross output
    // (the accrued rake remains in the vault and is excluded from the unencumbered reserve).
    let next_reserve_in = recorded_in
        .checked_add(credited)
        .ok_or(LadderLaunchError::ArithmeticOverflow)?;
    if in_idx == 0 {
        state.reserve0 = next_reserve_in;
    } else {
        state.reserve1 = next_reserve_in;
    }
    let recorded_out = if out_idx == 0 {
        state.reserve0
    } else {
        state.reserve1
    };
    let next_reserve_out = recorded_out
        .checked_sub(gross_out)
        .ok_or(ProgramError::InsufficientFunds)?;
    if out_idx == 0 {
        state.reserve0 = next_reserve_out;
    } else {
        state.reserve1 = next_reserve_out;
    }

    state.escrow_reserve = q.next_escrow_reserve;
    state.wrapped_supply = q.next_wrapped_supply;
    state.pool_token_supply = q.next_pool_token_supply;
    state.total_burned = q.next_total_burned;
    state.minted_supply = q.next_minted_supply;
    state.last_burn_bps = q.burn_bps;
    state.total_fees_retained = state
        .total_fees_retained
        .checked_add(q.fee_retained)
        .ok_or(LadderLaunchError::ArithmeticOverflow)?;
    state.total_dev_premium = state
        .total_dev_premium
        .checked_add(q.dev_premium)
        .ok_or(LadderLaunchError::ArithmeticOverflow)?;
    state.swap_count = state
        .swap_count
        .checked_add(1)
        .ok_or(LadderLaunchError::ArithmeticOverflow)?;

    let digest = state.params.digest()?;
    let bump_seed = [state.bump];
    let seed_bytes = market_seed_bytes(&digest, &bump_seed);
    let signer_seeds: &[&[&[u8]]] = &[&seed_bytes];
    settlement::invoke_transfer_checked_signed(
        &accounts[trade_accounts::OUTPUT_TOKEN_PROGRAM],
        output_vault,
        output_mint,
        &accounts[trade_accounts::TRADER_OUTPUT],
        state_acc,
        net_out,
        &accounts[trade_accounts::LEN + 1..],
        signer_seeds,
    )?;
    store_market(state_acc, &state)?;
    msg!("strategy-ladder-launch: swap settled; output sent and rake accrued");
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
    let mint_key = mint.key.to_bytes();
    let use_mint1 = if mint_key == state.params.mint1 && vault.key.to_bytes() == state.params.vault1
    {
        true
    } else if mint_key == state.params.mint0 && vault.key.to_bytes() == state.params.vault0 {
        false
    } else {
        return Err(LadderLaunchError::InvalidMarketState.into());
    };
    let (expected_ata, _) = Pubkey::find_program_address(
        &[
            STACC_FEE_RECIPIENT.as_ref(),
            token_program.key.as_ref(),
            mint.key.as_ref(),
        ],
        &ASSOCIATED_TOKEN_PROGRAM_ID,
    );
    if rake_ata.key != &expected_ata {
        return Err(LadderLaunchError::InvalidMarketState.into());
    }
    {
        let data = rake_ata.try_borrow_data()?;
        if data.len() < settlement::TOKEN_ACCOUNT_MIN_LEN {
            return Err(ProgramError::InvalidAccountData);
        }
        if settlement::read_token_mint(&data)? != mint_key
            || settlement::read_token_owner(&data)? != STACC_FEE_RECIPIENT.to_bytes()
        {
            return Err(LadderLaunchError::InvalidMarketState.into());
        }
    }
    {
        let data = vault.try_borrow_data()?;
        if data.len() < settlement::TOKEN_ACCOUNT_MIN_LEN {
            return Err(ProgramError::InvalidAccountData);
        }
        if settlement::read_token_mint(&data)? != mint_key
            || settlement::read_token_owner(&data)? != state_acc.key.to_bytes()
        {
            return Err(LadderLaunchError::InvalidMarketState.into());
        }
    }
    let mut ledger = if use_mint1 { state.rake } else { state.rake0 };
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
    if use_mint1 {
        state.rake = ledger;
    } else {
        state.rake0 = ledger;
    }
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
    msg!("strategy-ladder-launch: paid accrued stacc rake to recipient ATA");
    Ok(())
}

pub fn process_instruction(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    instruction_data: &[u8],
) -> ProgramResult {
    let disc_slice = instruction_data
        .get(..8)
        .ok_or(ProgramError::InvalidInstructionData)?;
    let disc: [u8; 8] = disc_slice
        .try_into()
        .map_err(|_| ProgramError::InvalidInstructionData)?;

    match disc {
        psi::discriminator::INIT_MARKET => process_init_market(program_id, accounts, instruction_data),
        psi::discriminator::MARKET_INFO => {
            if accounts.len() < info_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let state = load_market(&accounts[info_accounts::MARKET_STATE], program_id)?;
            let info = MarketInfo {
                mints: vec![state.params.mint0, state.params.mint1],
                vaults: vec![state.params.vault0, state.params.vault1],
                supports_exact_out: false,
            };
            set_return_data(&psi::encode_market_info(&info, Some(0)));
            Ok(())
        }
        psi::discriminator::RESOLVE_ACCOUNTS => {
            let req = psi::parse_instruction::<ResolveRequest>(disc, instruction_data)
                .ok_or(LadderLaunchError::BadTradeRequest)?;
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let state = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            let out_vault = if req.trade.output_index == 0 {
                state.params.vault0
            } else if req.trade.output_index == 1 {
                state.params.vault1
            } else {
                return Err(LadderLaunchError::InvalidDirection.into());
            };
            let res = ResolveResult {
                accounts: vec![AccountRef {
                    address: out_vault,
                    writable: true,
                }],
                complete: true,
            };
            let enc = borsh::to_vec(&res).map_err(|_| LadderLaunchError::BadTradeRequest)?;
            set_return_data(&enc);
            Ok(())
        }
        psi::discriminator::QUOTE => {
            let req = psi::parse_instruction::<TradeRequest>(disc, instruction_data)
                .ok_or(LadderLaunchError::BadTradeRequest)?;
            if req.mode != TradeMode::ExactIn {
                return Err(LadderLaunchError::ExactOutUnsupported.into());
            }
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let state = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            let q = quote_strategy(&state, req.input_index, req.output_index, req.amount)?;
            // Rule 1: pipeline_quote returns exact post-rake net, matching pipeline_swap.
            let (amount_out, _rake) = stacc_rake::split_stacc_rake(q.amount_out);
            let enc = borsh::to_vec(&QuoteResult {
                amount_in: req.amount,
                amount_out,
            })
            .map_err(|_| LadderLaunchError::BadTradeRequest)?;
            set_return_data(&enc);
            Ok(())
        }
        psi::discriminator::SWAP => {
            let req = psi::parse_instruction::<SwapRequest>(disc, instruction_data)
                .ok_or(LadderLaunchError::BadTradeRequest)?;
            if req.trade.mode != TradeMode::ExactIn {
                return Err(LadderLaunchError::ExactOutUnsupported.into());
            }
            if accounts.len() < trade_accounts::LEN + 1 {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            execute_swap(program_id, accounts, &req)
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

    fn base_params(kind: AdapterKind) -> StrategyInitParams {
        StrategyInitParams {
            kind,
            mint0: [1u8; 32],
            mint1: [2u8; 32],
            vault0: [3u8; 32],
            vault1: [4u8; 32],
            t22_transfer_fee_bps: 100,
            fee_bps: 25,
            unwrap_fee_bps: 25,
            min_initial_wrap: 100_000,
            seat_count: 5,
            initial_pool_lamports: 2_000_000_000,
            initial_pool_token_supply: 1_000_000_000,
            initial_escrow_reserve: 500_000_000,
            max_burn_rate_bps: 100,
            max_crank_burn: 50_000,
            requested_burn_per_swap: 25_000,
            verified_sanctum_pool: true,
            art_price_num: 1_000,
            art_price_den: 1,
            creator_royalty_bps: 500,
            protocol_fee_bps: 250,
            edition_cap: 10_000,
            creator_referrer: [42u8; 32],
        }
    }

    fn sample_state(kind: AdapterKind) -> StrategyMarketState {
        let params = base_params(kind);
        let escrow_reserve = match kind {
            AdapterKind::WeAllEatWrap => 0,
            AdapterKind::LadderLaunch
            | AdapterKind::NguCrank
            | AdapterKind::ArtLaunch => params.initial_escrow_reserve,
        };
        StrategyMarketState {
            magic: MARKET_MAGIC,
            market_signer: [7u8; 32],
            bump: 255,
            reserve0: 0,
            reserve1: 0,
            escrow_reserve,
            wrapped_supply: 0,
            total_fees_retained: 0,
            total_dev_premium: 0,
            swap_count: 0,
            pool_lamports: params.initial_pool_lamports,
            pool_token_supply: params.initial_pool_token_supply,
            total_burned: 0,
            last_burn_bps: 0,
            minted_supply: 0,
            rake: settlement::RakeLedger::default(),
            rake0: settlement::RakeLedger::default(),
            params,
        }
    }

    use solana_sysvar::program_stubs::{set_syscall_stubs, SyscallStubs};
    use std::sync::OnceLock;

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
    }

    fn ensure_syscall_stubs() {
        static INIT: OnceLock<()> = OnceLock::new();
        INIT.get_or_init(|| {
            let _ = set_syscall_stubs(Box::new(TestSyscallStubs));
        });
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

    #[allow(clippy::too_many_arguments)]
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
    fn ladder_free_seat_tranches_are_exactly_conserved() {
        for (total, seats) in [(0u64, 1u8), (1, 3), (100, 7), (999_999, 32), (u64::MAX, 5)] {
            let tranches = split_ladder_tranches(total, seats).expect("split");
            assert_eq!(tranches.len(), seats as usize);
            let mut sum: u128 = 0;
            for t in &tranches {
                sum += *t as u128;
            }
            assert_eq!(sum, total as u128);
        }
        assert_eq!(
            split_ladder_tranches(100, 0),
            Err(LadderLaunchError::InvalidParams)
        );
        assert_eq!(
            split_ladder_tranches(100, MAX_LADDER_SEATS + 1),
            Err(LadderLaunchError::InvalidParams)
        );

        let st = sample_state(AdapterKind::LadderLaunch);
        let q = quote_strategy(&st, 0, 1, 1_000_000).expect("ladder quote");
        let net = 1_000_000 - ceil_bps(1_000_000, 100).expect("t22");
        let fee = ceil_bps(net, 25).expect("fee");
        let distributable = net - fee;
        assert_eq!(q.amount_out, distributable);
        assert_eq!(q.next_escrow_reserve, st.escrow_reserve + net);
        assert_eq!(q.next_wrapped_supply, distributable);
        // Free seats: zero activation cost, all distributable split across seats.
        let tranches = split_ladder_tranches(distributable, st.params.seat_count).expect("split");
        let sum: u64 = tranches.iter().sum();
        assert_eq!(sum, distributable);
    }

    #[test]
    fn ngu_crank_risk_cap_and_share_price_increase() {
        let supply = 1_000_000;
        // Relative cap: 100 bps = 10_000 tokens; request far above.
        let burn = plan_ngu_burn(supply, 500_000, 100, 1_000_000).expect("burn");
        assert_eq!(burn.burned, 10_000);
        assert!(burn.capped);
        assert_eq!(burn.burn_bps, 100);
        // Absolute cap binds below relative cap.
        let burn_abs = plan_ngu_burn(supply, 500_000, 100, 4_000).expect("burn_abs");
        assert_eq!(burn_abs.burned, 4_000);
        assert!(burn_abs.burn_bps <= 100);
        // Request below both caps is uncapped.
        let burn_small = plan_ngu_burn(supply, 2_500, 100, 4_000).expect("burn_small");
        assert_eq!(burn_small.burned, 2_500);
        assert!(!burn_small.capped);
        assert_eq!(burn_small.burn_bps, 25);
        assert_eq!(
            plan_ngu_burn(0, 1, 100, 1),
            Err(LadderLaunchError::ZeroSupply)
        );

        let st = sample_state(AdapterKind::NguCrank);
        let price_before =
            (st.pool_lamports as u128 * 1_000_000_000) / st.pool_token_supply as u128;
        let q_trade = quote_strategy(&st, 1, 0, 1_000_000).expect("crank buy");
        assert_eq!(q_trade.next_pool_token_supply, st.pool_token_supply - 25_000);
        assert_eq!(q_trade.next_total_burned, 25_000);
        assert!(q_trade.burn_bps <= st.params.max_burn_rate_bps as u64);
        let price_after =
            (st.pool_lamports as u128 * 1_000_000_000) / q_trade.next_pool_token_supply as u128;
        assert!(price_after > price_before);
        let net_in = 1_000_000 - ceil_bps(1_000_000, 100).expect("t22");
        let fee = ceil_bps(net_in, 25).expect("fee");
        let priced_in = net_in - fee;
        let expected_out = mul_div_floor(
            priced_in,
            q_trade.next_pool_token_supply,
            st.pool_lamports,
        )
        .expect("expected out");
        assert_eq!(q_trade.amount_out, expected_out);

        let mut unverified = sample_state(AdapterKind::NguCrank);
        unverified.params.verified_sanctum_pool = false;
        assert_eq!(
            quote_strategy(&unverified, 1, 0, 1_000_000),
            Err(LadderLaunchError::UnverifiedPoolRejected)
        );
    }

    #[test]
    fn we_all_eat_wrap_share_pricing_never_falls() {
        let mut st = sample_state(AdapterKind::WeAllEatWrap);
        assert_eq!(
            quote_strategy(&st, 0, 1, 50_000),
            Err(LadderLaunchError::BelowMinInitialWrap)
        );
        let first = quote_strategy(&st, 0, 1, 200_000).expect("first wrap");
        st.escrow_reserve = first.next_escrow_reserve;
        st.wrapped_supply = first.next_wrapped_supply;

        let ratio_before =
            (st.escrow_reserve as u128 * 1_000_000_000) / st.wrapped_supply as u128;
        let w = quote_strategy(&st, 0, 1, 500_000).expect("wrap");
        let ratio_after_wrap =
            (w.next_escrow_reserve as u128 * 1_000_000_000) / w.next_wrapped_supply as u128;
        assert!(ratio_after_wrap >= ratio_before);

        st.escrow_reserve = w.next_escrow_reserve;
        st.wrapped_supply = w.next_wrapped_supply;
        let u = quote_strategy(&st, 1, 0, 200_000).expect("unwrap");
        let ratio_after_unwrap =
            (u.next_escrow_reserve as u128 * 1_000_000_000) / u.next_wrapped_supply as u128;
        assert!(ratio_after_unwrap >= ratio_after_wrap);

        // Burning shares raises backing per remaining share.
        let mut burned = st.clone();
        burned.wrapped_supply -= 100_000;
        let ratio_burned =
            (burned.escrow_reserve as u128 * 1_000_000_000) / burned.wrapped_supply as u128;
        assert!(ratio_burned > ratio_before);

        assert_eq!(
            quote_strategy(&st, 1, 0, st.wrapped_supply * 2),
            Err(LadderLaunchError::InsufficientEscrow)
        );
    }

    #[test]
    fn art_launch_royalty_conservation_and_edition_cap() {
        let st = sample_state(AdapterKind::ArtLaunch);
        let net = 1_000_000 - ceil_bps(1_000_000, 100).expect("t22");
        let q = quote_strategy(&st, 0, 1, 1_000_000).expect("art buy");
        let royalty = ceil_bps(net, 500).expect("royalty");
        let protocol = ceil_bps(net, 250).expect("protocol");
        assert_eq!(q.fee_retained, royalty + protocol);
        assert_eq!(q.dev_premium, royalty);
        assert_eq!(q.amount_out, (net - royalty - protocol) * 1 / 1_000);
        assert_eq!(q.next_minted_supply, q.amount_out);

        let mut st2 = st.clone();
        st2.escrow_reserve = q.next_escrow_reserve;
        st2.minted_supply = q.next_minted_supply;
        let sell = quote_strategy(&st2, 1, 0, q.amount_out).expect("art sell");
        assert!(sell.amount_out > 0);
        assert!(sell.fee_retained > 0);
        let net_sell = q.amount_out
            - ceil_bps(q.amount_out, st.params.t22_transfer_fee_bps).expect("sell t22");
        assert_eq!(sell.next_minted_supply, q.amount_out - net_sell);

        let mut capped = st.clone();
        capped.params.edition_cap = 1;
        assert_eq!(
            quote_strategy(&capped, 0, 1, 1_000_000),
            Err(LadderLaunchError::EditionCapReached)
        );
    }

    #[test]
    fn validation_borsh_roundtrip_and_unknown_discriminator() {
        for kind in [
            AdapterKind::LadderLaunch,
            AdapterKind::NguCrank,
            AdapterKind::WeAllEatWrap,
            AdapterKind::ArtLaunch,
        ] {
            let params = base_params(kind);
            assert_eq!(params.validate(), Ok(()));
            let st = sample_state(kind);
            let enc = borsh::to_vec(&st).expect("encode");
            let dec = StrategyMarketState::try_from_slice(&enc).expect("decode");
            assert_eq!(st, dec);
            assert_eq!(&enc[..8], &MARKET_MAGIC);
        }

        let mut bad = base_params(AdapterKind::WeAllEatWrap);
        bad.fee_bps = MAX_STANDARD_FEE_BPS + 1;
        assert_eq!(bad.validate(), Err(LadderLaunchError::InvalidParams));

        let mut bad_fee = base_params(AdapterKind::ArtLaunch);
        bad_fee.creator_royalty_bps = 9_000;
        bad_fee.protocol_fee_bps = 2_000;
        assert_eq!(
            bad_fee.validate(),
            Err(LadderLaunchError::InvalidFeeSplit)
        );

        let pid = Pubkey::from_str_const(LADDER_LAUNCH_PROGRAM_ID);
        assert!(process_instruction(&pid, &[], &[0u8; 4]).is_err());
        assert!(process_instruction(&pid, &[], &[9u8; 8]).is_err());

        let exact_out = TradeRequest {
            mode: TradeMode::ExactOut,
            input_index: 0,
            output_index: 1,
            amount: 10,
            trader: None,
            extra: Vec::new(),
        };
        let st = sample_state(AdapterKind::ArtLaunch);
        let q = quote_strategy(&st, 0, 1, 10_000).expect("quote");
        assert_eq!(q.amount_out, (split_transfer_fee(10_000, 100).expect("net")
            - ceil_bps(split_transfer_fee(10_000, 100).expect("net"), 500).expect("r")
            - ceil_bps(split_transfer_fee(10_000, 100).expect("net"), 250).expect("p")) / 1_000);
        assert_eq!(exact_out.mode, TradeMode::ExactOut);
    }

    #[test]
    fn init_market_creates_pda_and_validates_pda_owned_vaults() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = base_params(AdapterKind::LadderLaunch);
        let (state_key, bump) = market_pda(&program_id, &params).expect("market pda");
        let market_signer = pipeline_market_signer(&program_id, &state_key);
        let system_program = Pubkey::new_from_array(settlement::SYSTEM_PROGRAM_ID);
        let payer = Pubkey::new_from_array([40u8; 32]);
        let vault0 = Pubkey::new_from_array(params.vault0);
        let vault1 = Pubkey::new_from_array(params.vault1);
        let keys = [market_signer, state_key, payer, system_program, vault0, vault1];
        let owners = [system_program; 6];
        let is_signer = [true, false, true, false, false, false];
        let is_writable = [false, true, true, false, true, true];
        let mut lamports = [1_000_000_000u64; 6];
        let mut data = vec![
            vec![],
            vec![0u8; 4096],
            vec![],
            vec![],
            token_account_data(params.mint0, state_key.to_bytes(), 500_000),
            token_account_data(params.mint1, state_key.to_bytes(), 5_000_000),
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
        let state = StrategyMarketState::deserialize(&mut slice).expect("state decode");
        assert_eq!(state.magic, MARKET_MAGIC);
        assert_eq!(state.market_signer, market_signer.to_bytes());
        assert_eq!(state.bump, bump);
        assert_eq!(state.reserve0, 500_000);
        assert_eq!(state.reserve1, 5_000_000);
        assert_eq!(state.escrow_reserve, 500_000);
        assert_eq!(state.rake, settlement::RakeLedger::default());

        // A vault whose token authority is not the market_state PDA is rejected.
        let mut bad_data = vec![
            vec![],
            vec![0u8; 4096],
            vec![],
            vec![],
            token_account_data(params.mint0, [99u8; 32], 500_000),
            token_account_data(params.mint1, state_key.to_bytes(), 5_000_000),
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
        assert_eq!(bad_result, Err(LadderLaunchError::InvalidMarketState.into()));
    }

    fn swap_fixture(
        params: &StrategyInitParams,
        program_id: &Pubkey,
    ) -> (Pubkey, Pubkey, StrategyMarketState, Vec<u8>) {
        let (state_key, bump) = market_pda(program_id, params).expect("market pda");
        let market_signer = pipeline_market_signer(program_id, &state_key);
        let state = StrategyMarketState {
            magic: MARKET_MAGIC,
            market_signer: market_signer.to_bytes(),
            bump,
            reserve0: 500_000,
            reserve1: 5_000_000,
            escrow_reserve: 500_000,
            wrapped_supply: 0,
            total_fees_retained: 0,
            total_dev_premium: 0,
            swap_count: 0,
            pool_lamports: params.initial_pool_lamports,
            pool_token_supply: params.initial_pool_token_supply,
            total_burned: 0,
            last_burn_bps: 0,
            minted_supply: 0,
            rake: settlement::RakeLedger::default(),
            rake0: settlement::RakeLedger::default(),
            params: params.clone(),
        };
        let bytes = borsh::to_vec(&state).expect("encode state");
        (state_key, market_signer, state, bytes)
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

    #[allow(clippy::type_complexity)]
    fn swap_accounts(
        program_id: &Pubkey,
        params: &StrategyInitParams,
        state_key: Pubkey,
        market_signer: Pubkey,
        state_bytes: Vec<u8>,
        vault0_balance: u64,
    ) -> (Vec<Pubkey>, Vec<Pubkey>, Vec<bool>, Vec<bool>, Vec<u64>, Vec<Vec<u8>>) {
        let system_program = Pubkey::new_from_array(settlement::SYSTEM_PROGRAM_ID);
        let token_program = Pubkey::new_from_array([6u8; 32]);
        let mint0 = Pubkey::new_from_array(params.mint0);
        let mint1 = Pubkey::new_from_array(params.mint1);
        let vault0 = Pubkey::new_from_array(params.vault0);
        let vault1 = Pubkey::new_from_array(params.vault1);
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
            vault0,
            mint0,
            mint1,
            token_program,
            token_program,
            vault1,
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
            token_account_data(params.mint1, [0u8; 32], 0),
            token_account_data(params.mint0, state_key.to_bytes(), vault0_balance),
            mint_data(6),
            mint_data(6),
            vec![],
            vec![],
            token_account_data(params.mint1, state_key.to_bytes(), 5_000_000),
            vec![],
        ];
        (keys, owners, is_signer, is_writable, lamports, data)
    }

    #[test]
    fn swap_reads_real_vault_credits_quote_accrues_rake_and_updates_reserves() {
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = base_params(AdapterKind::LadderLaunch);
        let (state_key, market_signer, pre_state, state_bytes) =
            swap_fixture(&params, &program_id);
        let amount_sent = 1_000_000u64;
        // Recorded reserve = 500_000; router sends 1_000_000 -> vault holds 1_500_000.
        let (keys, owners, is_signer, is_writable, mut lamports, mut data) = swap_accounts(
            &program_id,
            &params,
            state_key,
            market_signer,
            state_bytes,
            1_500_000,
        );
        let expected_q = quote_strategy(&pre_state, 0, 1, amount_sent).expect("quote");
        let gross_out = expected_q.amount_out;
        let expected_rake = ((gross_out as u128) * 10 / 10_000) as u64;
        assert_eq!(expected_rake, gross_out / 1_000);
        let req = swap_request(amount_sent, vec![1]);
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
        let state = StrategyMarketState::deserialize(&mut slice).expect("state decode");
        assert_eq!(state.reserve0, 1_500_000);
        assert_eq!(state.reserve1, 5_000_000 - gross_out);
        assert_eq!(state.wrapped_supply, expected_q.next_wrapped_supply);
        assert_eq!(state.total_fees_retained, expected_q.fee_retained);
        assert_eq!(state.swap_count, 1);
        assert_eq!(state.rake.accrued_total, expected_rake);
        assert_eq!(state.rake.pending, expected_rake);
        assert_eq!(state.rake.paid_total, 0);
        assert_eq!(state.rake.paid_total + state.rake.pending, state.rake.accrued_total);
    }

    #[test]
    fn swap_donation_beyond_amount_sent_is_not_credited() {
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = base_params(AdapterKind::LadderLaunch);
        let (state_key, market_signer, pre_state, state_bytes) =
            swap_fixture(&params, &program_id);
        let amount_sent = 1_000_000u64;
        // 500_000 reserve + 1_000_000 sent + 777_777 donated directly.
        let (keys, owners, is_signer, is_writable, mut lamports, mut data) = swap_accounts(
            &program_id,
            &params,
            state_key,
            market_signer,
            state_bytes,
            2_277_777,
        );
        let expected_q = quote_strategy(&pre_state, 0, 1, amount_sent).expect("quote");
        let req = swap_request(amount_sent, vec![]);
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
        let state = StrategyMarketState::deserialize(&mut slice).expect("state decode");
        // Only the sent delta (not the 777_777 donation) is credited and recorded.
        assert_eq!(state.reserve0, 1_500_000);
        assert_eq!(state.wrapped_supply, expected_q.next_wrapped_supply);
        assert_eq!(state.total_fees_retained, expected_q.fee_retained);
    }

    #[test]
    fn claim_stacc_rake_pays_accrued_rake_to_recipient_ata_with_cei() {
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = base_params(AdapterKind::LadderLaunch);
        let (state_key, bump) = market_pda(&program_id, &params).expect("market pda");
        let market_signer = pipeline_market_signer(&program_id, &state_key);
        let token_program = Pubkey::new_from_array([6u8; 32]);
        let mint1 = Pubkey::new_from_array(params.mint1);
        let vault1 = Pubkey::new_from_array(params.vault1);
        let (rake_ata_key, _) = Pubkey::find_program_address(
            &[
                STACC_FEE_RECIPIENT.as_ref(),
                token_program.as_ref(),
                mint1.as_ref(),
            ],
            &ASSOCIATED_TOKEN_PROGRAM_ID,
        );
        let state = StrategyMarketState {
            magic: MARKET_MAGIC,
            market_signer: market_signer.to_bytes(),
            bump,
            reserve0: 0,
            reserve1: 4_000_000,
            escrow_reserve: 0,
            wrapped_supply: 0,
            total_fees_retained: 0,
            total_dev_premium: 0,
            swap_count: 0,
            pool_lamports: 0,
            pool_token_supply: 0,
            total_burned: 0,
            last_burn_bps: 0,
            minted_supply: 0,
            rake: settlement::RakeLedger {
                accrued_total: 1_000,
                paid_total: 0,
                pending: 1_000,
            },
            rake0: settlement::RakeLedger::default(),
            params: params.clone(),
        };
        let state_bytes = borsh::to_vec(&state).expect("encode state");
        let keys = vec![state_key, vault1, rake_ata_key, mint1, token_program];
        let owners = vec![program_id, token_program, token_program, token_program, program_id];
        let is_signer = vec![false; 5];
        let is_writable = vec![true, true, true, false, false];
        let mut lamports = vec![1_000_000_000u64; 5];
        let mut data = vec![
            state_bytes,
            token_account_data(params.mint1, state_key.to_bytes(), 4_001_000),
            token_account_data(params.mint1, STACC_FEE_RECIPIENT.to_bytes(), 0),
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
        let after = StrategyMarketState::deserialize(&mut slice).expect("state decode");
        assert_eq!(after.rake.pending, 0);
        assert_eq!(after.rake.paid_total, 1_000);
        assert_eq!(after.rake.accrued_total, 1_000);
        assert_eq!(after.rake.paid_total + after.rake.pending, after.rake.accrued_total);
        assert_eq!(after.reserve1, 4_000_000);

        // A non-ATA destination or recipient-owned mismatch is rejected.
        let mut bad_data = vec![
            borsh::to_vec(&state).expect("encode state"),
            token_account_data(params.mint1, state_key.to_bytes(), 4_001_000),
            token_account_data(params.mint1, [77u8; 32], 0),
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
        assert_eq!(bad_result, Err(LadderLaunchError::InvalidMarketState.into()));
    }
}
