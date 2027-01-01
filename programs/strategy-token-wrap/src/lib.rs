// SPDX-License-Identifier: Apache-2.0
//! Pipeline strategy covering four composable wrapper and execution primitives:
//! 1. `token-wrap++` / `we-all-eat-wrap` (`TwRapQCDhWkZRrDaHfZGuHxkZ91gHDRkyuzNqeU5MgR`,
//!    fork `BDFzgK2BjLoZbV6SEewxQyf9eaXyvqKo4JPMsSybsmMs`): PR #694 deflationary
//!    escrow/supply share wrapper unlocking Token-2022 transfer-fee and transfer-hook
//!    mints for plain-SPL routers, with optional `hail-mary` amount-commitment PDA checks.
//! 2. `OnlyKingsDotFun` (`isotope-launch` `LNCHrLBqZpUmvvB7Nn5VZbdD5mW9WVWdU1Hs2k9bKqm`,
//!    `isotope-ve` `VEEgcPaDDxbc3WBCTfkMLUxrhUzaiofJxw3Gh2RjFFT`): 3-way graduation split
//!    conservation and collection multipool fee-divisor pricing (1 ppm floor).
//! 3. `brickr`: modular share-tranche wrapper reusing holder-protective floor rounding.
//! 4. `SOLs4Rent` (`rent-float`): exact 99%/1% atomic execution market split with fixed
//!    developer recipient `WzMaL78srutrF6CsxEkWuhMaDF5HZA6jNRaEPengqpb` and rent-floor checks.
//!
//! Fully self-contained executable strategy implementing exact `pipeline-strategy-interface`
//! discriminators, market_state PDA creation from `payer[2]`, Rule 2 credited-input swaps
//! with real `transfer_checked` settlement and hook forwarding, conserved in-kind `1 bps`
//! stacc rake via [`settlement::RakeLedger`], and CEI rake claims. Zero external/closed-program
//! CPIs; zero panicking unwrap/expect calls in production paths.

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

pub const TOKEN_WRAP_PROGRAM_ID: &str = "TwRapQCDhWkZRrDaHfZGuHxkZ91gHDRkyuzNqeU5MgR";
pub const TOKEN_WRAP_FORK_ID: &str = "BDFzgK2BjLoZbV6SEewxQyf9eaXyvqKo4JPMsSybsmMs";
pub const ISOTOPE_LAUNCH_PROGRAM_ID: &str = "LNCHrLBqZpUmvvB7Nn5VZbdD5mW9WVWdU1Hs2k9bKqm";
pub const ISOTOPE_VE_PROGRAM_ID: &str = "VEEgcPaDDxbc3WBCTfkMLUxrhUzaiofJxw3Gh2RjFFT";
pub const RENT_FLOAT_DEV_RECIPIENT: &str = "WzMaL78srutrF6CsxEkWuhMaDF5HZA6jNRaEPengqpb";

pub const MARKET_MAGIC: [u8; 8] = *b"TWRPPPL1";
pub const MARKET_SEED: &[u8] = b"token-wrap-market";
pub const HAIL_MARY_SEED: &[u8] = b"hail-mary";
pub const MAX_WRAP_FEE_BPS: u16 = 500;
pub const PPM_DENOMINATOR: u64 = 1_000_000;
pub const MIN_INTRA_FEE_PPM: u64 = 1;
pub const MAX_COLLECTION_DIVISOR: u16 = 10_000;

/// Verified `@staccoverflow` mainnet fee recipient wallet.
pub const STACC_FEE_RECIPIENT: Pubkey =
    Pubkey::from_str_const(stacc_rake::STACC_FEE_RECIPIENT);
/// Associated Token Account program (`ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL`).
pub const ASSOCIATED_TOKEN_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL");

/// Fixed accounts passed after `pipeline_init_market`'s fixed accounts.
pub mod init_strategy_accounts {
    /// Writable underlying vault, owned (token authority) by the `market_state` PDA.
    pub const UNDERLYING_VAULT: usize = pipeline_strategy_interface::init_accounts::LEN;
    /// Writable wrapped vault, owned (token authority) by the `market_state` PDA.
    pub const WRAPPED_VAULT: usize = pipeline_strategy_interface::init_accounts::LEN + 1;
    pub const LEN: usize = pipeline_strategy_interface::init_accounts::LEN + 2;
}

/// Accounts of the direct `claim_stacc_rake` instruction. Trailing accounts are forwarded
/// verbatim to `transfer_checked` as transfer-hook accounts.
pub mod claim_accounts {
    pub const MARKET_STATE: usize = 0;
    pub const VAULT: usize = 1;
    pub const RAKE_ATA: usize = 2;
    pub const MINT: usize = 3;
    pub const TOKEN_PROGRAM: usize = 4;
    pub const LEN: usize = 5;
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenWrapError {
    BadInitData = 7900,
    BadTradeRequest = 7901,
    InvalidMarketState = 7902,
    InvalidMarketSigner = 7903,
    InvalidParams = 7904,
    ExactOutUnsupported = 7905,
    InvalidDirection = 7906,
    ZeroAmount = 7907,
    ZeroQuoteOutput = 7908,
    BelowMinInitialWrap = 7909,
    InsufficientEscrow = 7910,
    ArithmeticOverflow = 7911,
    InvalidPremium = 7912,
    SourceNotRentExempt = 7913,
    AccountAlias = 7914,
    InvalidDivisor = 7915,
}

impl From<TokenWrapError> for ProgramError {
    fn from(e: TokenWrapError) -> Self {
        ProgramError::Custom(e as u32)
    }
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum WrapAdapterKind {
    /// PR #694 deflationary share wrapper (`token-wrap++` / `we-all-eat-wrap`).
    TokenWrapPlusPlus,
    /// `OnlyKingsDotFun` (`isotope-launch` + `isotope-ve`) collection wrapper.
    OnlyKingsIsotope,
    /// `brickr` composable tranche wrapper with holder-protective rounding.
    Brickr,
    /// `SOLs4Rent` (`rent-float`) 99%/1% atomic SOL/WSOL execution market.
    Sols4RentFloat,
}

/// Checked `floor(a * b / den)` using `u128` intermediates.
pub fn mul_div_floor(a: u64, b: u64, den: u64) -> Result<u64, TokenWrapError> {
    if den == 0 {
        return Err(TokenWrapError::InsufficientEscrow);
    }
    let v = (a as u128)
        .checked_mul(b as u128)
        .ok_or(TokenWrapError::ArithmeticOverflow)?
        / (den as u128);
    u64::try_from(v).map_err(|_| TokenWrapError::ArithmeticOverflow)
}

/// Checked `ceil(amount * bps / 10_000)` using `u128` intermediates.
pub fn ceil_bps(amount: u64, bps: u16) -> Result<u64, TokenWrapError> {
    if amount == 0 || bps == 0 {
        return Ok(0);
    }
    let num = (amount as u128)
        .checked_mul(bps as u128)
        .ok_or(TokenWrapError::ArithmeticOverflow)?;
    u64::try_from(num.div_ceil(BPS_DENOMINATOR as u128))
        .map_err(|_| TokenWrapError::ArithmeticOverflow)
}

/// Checked `ceil(amount * ppm / 1_000_000)` using `u128` intermediates.
pub fn ceil_ppm(amount: u64, ppm: u64) -> Result<u64, TokenWrapError> {
    if amount == 0 || ppm == 0 {
        return Ok(0);
    }
    let num = (amount as u128)
        .checked_mul(ppm as u128)
        .ok_or(TokenWrapError::ArithmeticOverflow)?;
    u64::try_from(num.div_ceil(PPM_DENOMINATOR as u128))
        .map_err(|_| TokenWrapError::ArithmeticOverflow)
}

/// Derives the `we-all-eat-wrap` `hail-mary` amount-commitment PDA for a wrapped mint transfer.
pub fn hail_mary_pda(hook_program_id: &Pubkey, amount: u64) -> (Pubkey, u8) {
    Pubkey::find_program_address(&[HAIL_MARY_SEED, &amount.to_le_bytes()], hook_program_id)
}

/// `OnlyKingsDotFun` `isotope-launch` 3-way graduation quote split:
/// `pair_quote = floor(q / 3)`, `pair_protocol = floor(q / 3)`,
/// `join_multipool = q - pair_quote - pair_protocol` (conserves exact total).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IsotopeGraduationSplit {
    pub pair_quote: u64,
    pub pair_protocol: u64,
    pub join_multipool: u64,
}

pub fn split_isotope_graduation(quote_total: u64) -> Result<IsotopeGraduationSplit, TokenWrapError> {
    if quote_total == 0 {
        return Err(TokenWrapError::ZeroAmount);
    }
    let third = quote_total / 3;
    let rem = quote_total
        .checked_sub(third)
        .and_then(|v| v.checked_sub(third))
        .ok_or(TokenWrapError::ArithmeticOverflow)?;
    Ok(IsotopeGraduationSplit {
        pair_quote: third,
        pair_protocol: third,
        join_multipool: rem,
    })
}

/// Computes `OnlyKingsDotFun` intra-collection fee in ppm:
/// - Balance-restoring trades pay `max(1 ppm, floor(normal_fee_ppm / divisor))`.
/// - Off-balance trades pay full `normal_fee_ppm`.
pub fn collection_fee_ppm(
    normal_fee_bps: u16,
    divisor: u16,
    rebalances_pool: bool,
) -> Result<u64, TokenWrapError> {
    if divisor == 0 || divisor > MAX_COLLECTION_DIVISOR {
        return Err(TokenWrapError::InvalidDivisor);
    }
    let normal_ppm = (normal_fee_bps as u64)
        .checked_mul(100)
        .ok_or(TokenWrapError::ArithmeticOverflow)?;
    if normal_ppm == 0 {
        return Ok(0);
    }
    if rebalances_pool {
        Ok((normal_ppm / (divisor as u64)).max(MIN_INTRA_FEE_PPM))
    } else {
        Ok(normal_ppm)
    }
}

/// Exact `SOLs4Rent` / `rent-float` integer quote (99% source owner / 1% developer).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RentFloatQuote {
    pub principal: u64,
    pub premium: u64,
    pub source_premium: u64,
    pub developer_premium: u64,
    pub repayment: u64,
    pub source_return: u64,
}

impl RentFloatQuote {
    pub fn new(principal: u64, premium: u64) -> Result<Self, TokenWrapError> {
        if principal == 0 {
            return Err(TokenWrapError::ZeroAmount);
        }
        if premium == 0 || premium % 100 != 0 {
            return Err(TokenWrapError::InvalidPremium);
        }
        let developer_premium = premium / 100;
        let source_premium = premium
            .checked_sub(developer_premium)
            .ok_or(TokenWrapError::ArithmeticOverflow)?;
        let repayment = principal
            .checked_add(premium)
            .ok_or(TokenWrapError::ArithmeticOverflow)?;
        let source_return = principal
            .checked_add(source_premium)
            .ok_or(TokenWrapError::ArithmeticOverflow)?;
        Ok(Self {
            principal,
            premium,
            source_premium,
            developer_premium,
            repayment,
            source_return,
        })
    }
}

/// Checks `SOLs4Rent` source balance, rent floor, and distinct account aliases.
pub fn validate_rent_float_source(
    source: &[u8; 32],
    receiver: &[u8; 32],
    developer: &[u8; 32],
    source_lamports: u64,
    rent_floor: u64,
    quote: &RentFloatQuote,
) -> Result<(), TokenWrapError> {
    if source == receiver || source == developer || receiver == developer {
        return Err(TokenWrapError::AccountAlias);
    }
    if source_lamports < rent_floor || source_lamports < quote.principal {
        return Err(TokenWrapError::SourceNotRentExempt);
    }
    source_lamports
        .checked_add(quote.source_premium)
        .ok_or(TokenWrapError::ArithmeticOverflow)?;
    Ok(())
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct TokenWrapInitParams {
    pub kind: WrapAdapterKind,
    pub underlying_mint: [u8; 32],
    pub wrapped_mint: [u8; 32],
    pub underlying_vault: [u8; 32],
    pub wrapped_vault: [u8; 32],
    pub min_initial_wrap: u64,
    pub wrap_fee_bps: u16,
    pub unwrap_fee_bps: u16,
    pub t22_transfer_fee_bps: u16,
    pub collection_divisor: u16,
    /// True when the wrapped Token-2022 mint enforces `we-all-eat-wrap` `hail-mary` hooks.
    pub hook_wrapped: bool,
    /// Optional `SOLs4Rent` premium ratio in bps (must yield exact integer multiple of 100 units).
    pub rent_premium_bps: u16,
    pub rent_floor_lamports: u64,
    /// Optional creator referrer pubkey aligning with `programs/pipeline/src/referral.rs`.
    pub creator_referrer: [u8; 32],
}

impl TokenWrapInitParams {
    pub fn validate(&self) -> Result<(), TokenWrapError> {
        if self.underlying_mint == self.wrapped_mint
            || self.underlying_vault == self.wrapped_vault
            || self.min_initial_wrap == 0
            || self.wrap_fee_bps > MAX_WRAP_FEE_BPS
            || self.unwrap_fee_bps > MAX_WRAP_FEE_BPS
            || self.t22_transfer_fee_bps as u64 >= BPS_DENOMINATOR
            || self.rent_premium_bps > MAX_WRAP_FEE_BPS
        {
            return Err(TokenWrapError::InvalidParams);
        }
        if matches!(self.kind, WrapAdapterKind::OnlyKingsIsotope)
            && (self.collection_divisor == 0 || self.collection_divisor > MAX_COLLECTION_DIVISOR)
        {
            return Err(TokenWrapError::InvalidDivisor);
        }
        Ok(())
    }

    pub fn digest(&self) -> Result<[u8; 32], TokenWrapError> {
        let enc = borsh::to_vec(self).map_err(|_| TokenWrapError::BadInitData)?;
        let mut h = Sha256::new();
        h.update(&enc);
        Ok(h.finalize().into())
    }
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct TokenWrapMarketState {
    pub magic: [u8; 8],
    pub market_signer: [u8; 32],
    /// Canonical bump for `[MARKET_SEED, digest(params)]`, letting the state PDA sign
    /// token transfers out of its vaults.
    pub bump: u8,
    pub params: TokenWrapInitParams,
    /// Recorded unencumbered reserve of the underlying vault (Rule 2 baseline).
    pub escrow_reserve: u64,
    /// Recorded unencumbered reserve of the wrapped vault (Rule 2 baseline).
    pub wrapped_supply: u64,
    pub total_fees_retained: u64,
    pub total_dev_premium: u64,
    pub swap_count: u64,
    /// Conserved transparent stacc rake ledger denominated in wrapped tokens.
    pub rake: settlement::RakeLedger,
    /// Conserved transparent stacc rake ledger denominated in underlying tokens.
    pub quote_rake: settlement::RakeLedger,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WrapQuoteOutcome {
    pub net_in: u64,
    pub fee_retained: u64,
    pub dev_premium: u64,
    pub amount_out: u64,
    pub next_escrow: u64,
    pub next_supply: u64,
}

/// Shared quote and accounting transition for both `pipeline_quote` and `pipeline_swap`.
/// - `(0, 1)`: deposit underlying -> mint wrapped shares (or atomic rent-float execution).
/// - `(1, 0)`: redeem wrapped shares -> release underlying escrow.
pub fn quote_token_wrap(
    state: &TokenWrapMarketState,
    in_idx: u8,
    out_idx: u8,
    gross_in: u64,
) -> Result<WrapQuoteOutcome, TokenWrapError> {
    if gross_in == 0 {
        return Err(TokenWrapError::ZeroAmount);
    }
    state.params.validate()?;
    let t22_fee = ceil_bps(gross_in, state.params.t22_transfer_fee_bps)?;
    let net_in = gross_in.saturating_sub(t22_fee);
    if net_in == 0 {
        return Err(TokenWrapError::ZeroQuoteOutput);
    }

    match state.params.kind {
        WrapAdapterKind::TokenWrapPlusPlus | WrapAdapterKind::Brickr => {
            quote_share_wrapper(state, in_idx, out_idx, net_in)
        }
        WrapAdapterKind::OnlyKingsIsotope => {
            quote_isotope_collection(state, in_idx, out_idx, net_in)
        }
        WrapAdapterKind::Sols4RentFloat => quote_rent_float(state, in_idx, out_idx, net_in),
    }
}

fn quote_share_wrapper(
    state: &TokenWrapMarketState,
    in_idx: u8,
    out_idx: u8,
    net_in: u64,
) -> Result<WrapQuoteOutcome, TokenWrapError> {
    match (in_idx, out_idx) {
        (0, 1) => {
            if state.wrapped_supply == 0 && net_in < state.params.min_initial_wrap {
                return Err(TokenWrapError::BelowMinInitialWrap);
            }
            let fee = ceil_bps(net_in, state.params.wrap_fee_bps)?;
            let priced_in = net_in.saturating_sub(fee);
            let minted = if state.wrapped_supply == 0 || state.escrow_reserve == 0 {
                priced_in
            } else {
                mul_div_floor(priced_in, state.wrapped_supply, state.escrow_reserve)?
            };
            if minted == 0 {
                return Err(TokenWrapError::ZeroQuoteOutput);
            }
            let next_escrow = state
                .escrow_reserve
                .checked_add(net_in)
                .ok_or(TokenWrapError::ArithmeticOverflow)?;
            let next_supply = state
                .wrapped_supply
                .checked_add(minted)
                .ok_or(TokenWrapError::ArithmeticOverflow)?;
            Ok(WrapQuoteOutcome {
                net_in,
                fee_retained: fee,
                dev_premium: 0,
                amount_out: minted,
                next_escrow,
                next_supply,
            })
        }
        (1, 0) => {
            if state.wrapped_supply == 0 || state.escrow_reserve == 0 || net_in > state.wrapped_supply {
                return Err(TokenWrapError::InsufficientEscrow);
            }
            let fee_tokens = ceil_bps(net_in, state.params.unwrap_fee_bps)?;
            let redeem_tokens = net_in.saturating_sub(fee_tokens);
            let out = mul_div_floor(redeem_tokens, state.escrow_reserve, state.wrapped_supply)?;
            if out == 0 {
                return Err(TokenWrapError::ZeroQuoteOutput);
            }
            let next_escrow = state
                .escrow_reserve
                .checked_sub(out)
                .ok_or(TokenWrapError::InsufficientEscrow)?;
            let next_supply = state
                .wrapped_supply
                .checked_sub(net_in)
                .ok_or(TokenWrapError::InsufficientEscrow)?;
            Ok(WrapQuoteOutcome {
                net_in,
                fee_retained: fee_tokens,
                dev_premium: 0,
                amount_out: out,
                next_escrow,
                next_supply,
            })
        }
        _ => Err(TokenWrapError::InvalidDirection),
    }
}

fn quote_isotope_collection(
    state: &TokenWrapMarketState,
    in_idx: u8,
    out_idx: u8,
    net_in: u64,
) -> Result<WrapQuoteOutcome, TokenWrapError> {
    if !matches!((in_idx, out_idx), (0, 1) | (1, 0)) {
        return Err(TokenWrapError::InvalidDirection);
    }
    let normal_bps = if in_idx == 0 {
        state.params.wrap_fee_bps
    } else {
        state.params.unwrap_fee_bps
    };
    let rebalances = in_idx == 1 && state.wrapped_supply > state.escrow_reserve;
    let fee_ppm = collection_fee_ppm(normal_bps, state.params.collection_divisor, rebalances)?;
    let fee = ceil_ppm(net_in, fee_ppm)?;
    let priced_in = net_in.saturating_sub(fee);
    match (in_idx, out_idx) {
        (0, 1) => {
            if state.wrapped_supply == 0 && net_in < state.params.min_initial_wrap {
                return Err(TokenWrapError::BelowMinInitialWrap);
            }
            let minted = if state.wrapped_supply == 0 || state.escrow_reserve == 0 {
                priced_in
            } else {
                mul_div_floor(priced_in, state.wrapped_supply, state.escrow_reserve)?
            };
            if minted == 0 {
                return Err(TokenWrapError::ZeroQuoteOutput);
            }
            Ok(WrapQuoteOutcome {
                net_in,
                fee_retained: fee,
                dev_premium: 0,
                amount_out: minted,
                next_escrow: state
                    .escrow_reserve
                    .checked_add(net_in)
                    .ok_or(TokenWrapError::ArithmeticOverflow)?,
                next_supply: state
                    .wrapped_supply
                    .checked_add(minted)
                    .ok_or(TokenWrapError::ArithmeticOverflow)?,
            })
        }
        (1, 0) => {
            if state.wrapped_supply == 0 || state.escrow_reserve == 0 || net_in > state.wrapped_supply {
                return Err(TokenWrapError::InsufficientEscrow);
            }
            let out = mul_div_floor(priced_in, state.escrow_reserve, state.wrapped_supply)?;
            if out == 0 {
                return Err(TokenWrapError::ZeroQuoteOutput);
            }
            Ok(WrapQuoteOutcome {
                net_in,
                fee_retained: fee,
                dev_premium: 0,
                amount_out: out,
                next_escrow: state
                    .escrow_reserve
                    .checked_sub(out)
                    .ok_or(TokenWrapError::InsufficientEscrow)?,
                next_supply: state
                    .wrapped_supply
                    .checked_sub(net_in)
                    .ok_or(TokenWrapError::InsufficientEscrow)?,
            })
        }
        _ => Err(TokenWrapError::InvalidDirection),
    }
}

fn quote_rent_float(
    state: &TokenWrapMarketState,
    in_idx: u8,
    out_idx: u8,
    net_in: u64,
) -> Result<WrapQuoteOutcome, TokenWrapError> {
    if (in_idx, out_idx) != (0, 1) {
        return Err(TokenWrapError::InvalidDirection);
    }
    if state.escrow_reserve < state.params.rent_floor_lamports {
        return Err(TokenWrapError::SourceNotRentExempt);
    }
    // Round premium up to the nearest multiple of 100 units for exact 99%/1% division.
    let raw_premium = ceil_bps(net_in, state.params.rent_premium_bps)?;
    if raw_premium == 0 {
        return Err(TokenWrapError::InvalidPremium);
    }
    let rem = raw_premium % 100;
    let premium = if rem == 0 {
        raw_premium
    } else {
        raw_premium
            .checked_add(100 - rem)
            .ok_or(TokenWrapError::ArithmeticOverflow)?
    };
    let rfq = RentFloatQuote::new(net_in, premium)?;
    let out = net_in
        .checked_sub(rfq.premium)
        .ok_or(TokenWrapError::InsufficientEscrow)?;
    if out == 0 {
        return Err(TokenWrapError::ZeroQuoteOutput);
    }
    let next_escrow = state
        .escrow_reserve
        .checked_add(rfq.source_premium)
        .ok_or(TokenWrapError::ArithmeticOverflow)?;
    Ok(WrapQuoteOutcome {
        net_in,
        fee_retained: rfq.source_premium,
        dev_premium: rfq.developer_premium,
        amount_out: out,
        next_escrow,
        next_supply: state.wrapped_supply,
    })
}

pub fn market_pda(
    program_id: &Pubkey,
    params: &TokenWrapInitParams,
) -> Result<(Pubkey, u8), TokenWrapError> {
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
) -> Result<TokenWrapMarketState, ProgramError> {
    if account.owner != program_id {
        return Err(TokenWrapError::InvalidMarketState.into());
    }
    let data = account.try_borrow_data()?;
    if data.len() < 8 || data[..8] != MARKET_MAGIC {
        return Err(TokenWrapError::InvalidMarketState.into());
    }
    let mut slice: &[u8] = &data;
    TokenWrapMarketState::deserialize(&mut slice)
        .map_err(|_| TokenWrapError::InvalidMarketState.into())
}

fn store_market(account: &AccountInfo, state: &TokenWrapMarketState) -> ProgramResult {
    let enc = borsh::to_vec(state).map_err(|_| TokenWrapError::InvalidMarketState)?;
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
        return Err(TokenWrapError::InvalidMarketState.into());
    }
    let data = account.try_borrow_data()?;
    if data.len() < settlement::TOKEN_ACCOUNT_MIN_LEN {
        return Err(ProgramError::InvalidAccountData);
    }
    if settlement::read_token_mint(&data)? != *expected_mint {
        return Err(TokenWrapError::InvalidMarketState.into());
    }
    if settlement::read_token_owner(&data)? != *authority {
        return Err(TokenWrapError::InvalidMarketState.into());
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
        .ok_or(TokenWrapError::BadInitData)?;
    let params =
        TokenWrapInitParams::try_from_slice(&raw).map_err(|_| TokenWrapError::BadInitData)?;
    params.validate()?;
    if accounts.len() < init_strategy_accounts::LEN {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let (expected, bump) = market_pda(program_id, &params)?;
    let state_acc = &accounts[init_accounts::MARKET_STATE];
    if state_acc.key != &expected {
        return Err(TokenWrapError::InvalidMarketState.into());
    }
    let signer_key = pipeline_market_signer(program_id, state_acc.key);
    if accounts[init_accounts::MARKET_SIGNER].key != &signer_key {
        return Err(TokenWrapError::InvalidMarketSigner.into());
    }
    let payer = &accounts[init_accounts::PAYER];
    let system_program = &accounts[init_accounts::SYSTEM_PROGRAM];
    if system_program.key.to_bytes() != settlement::SYSTEM_PROGRAM_ID {
        return Err(ProgramError::IncorrectProgramId);
    }
    let underlying_vault_acc = &accounts[init_strategy_accounts::UNDERLYING_VAULT];
    let wrapped_vault_acc = &accounts[init_strategy_accounts::WRAPPED_VAULT];
    let state_key_bytes = state_acc.key.to_bytes();
    validate_vault(
        underlying_vault_acc,
        &params.underlying_vault,
        &params.underlying_mint,
        &state_key_bytes,
    )?;
    validate_vault(
        wrapped_vault_acc,
        &params.wrapped_vault,
        &params.wrapped_mint,
        &state_key_bytes,
    )?;
    let escrow_reserve = {
        let data = underlying_vault_acc.try_borrow_data()?;
        settlement::read_token_amount(&data)?
    };
    let wrapped_reserve = {
        let data = wrapped_vault_acc.try_borrow_data()?;
        settlement::read_token_amount(&data)?
    };
    let digest = params.digest()?;
    let state = TokenWrapMarketState {
        magic: MARKET_MAGIC,
        market_signer: signer_key.to_bytes(),
        bump,
        params,
        escrow_reserve,
        wrapped_supply: wrapped_reserve,
        total_fees_retained: 0,
        total_dev_premium: 0,
        swap_count: 0,
        rake: settlement::RakeLedger::default(),
        quote_rake: settlement::RakeLedger::default(),
    };
    let enc = borsh::to_vec(&state).map_err(|_| TokenWrapError::BadInitData)?;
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
    msg!("strategy-token-wrap: initialized wrapped-share market");
    Ok(())
}

fn execute_swap(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    req: &SwapRequest,
) -> ProgramResult {
    if req.trade.mode != TradeMode::ExactIn {
        return Err(TokenWrapError::ExactOutUnsupported.into());
    }
    if accounts.len() < trade_accounts::LEN + 1 {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let state_acc = &accounts[trade_accounts::MARKET_STATE];
    let mut state = load_market(state_acc, program_id)?;
    let signer = &accounts[trade_accounts::MARKET_SIGNER];
    if !signer.is_signer || signer.key.to_bytes() != state.market_signer {
        return Err(TokenWrapError::InvalidMarketSigner.into());
    }
    let (expected_in_vault, expected_in_mint, expected_out_vault, expected_out_mint) =
        match (req.trade.input_index, req.trade.output_index) {
            (0, 1) => (
                state.params.underlying_vault,
                state.params.underlying_mint,
                state.params.wrapped_vault,
                state.params.wrapped_mint,
            ),
            (1, 0) => (
                state.params.wrapped_vault,
                state.params.wrapped_mint,
                state.params.underlying_vault,
                state.params.underlying_mint,
            ),
            _ => return Err(TokenWrapError::InvalidDirection.into()),
        };
    let input_vault = &accounts[trade_accounts::INPUT_VAULT];
    let output_vault = &accounts[trade_accounts::LEN];
    if input_vault.key.to_bytes() != expected_in_vault
        || output_vault.key.to_bytes() != expected_out_vault
        || accounts[trade_accounts::INPUT_MINT].key.to_bytes() != expected_in_mint
        || accounts[trade_accounts::OUTPUT_MINT].key.to_bytes() != expected_out_mint
    {
        return Err(TokenWrapError::InvalidMarketState.into());
    }
    let vault_balance = {
        let data = input_vault.try_borrow_data()?;
        settlement::read_token_amount(&data)?
    };
    // Rule 2 baseline includes any pending rake sitting in the same vault so only the
    // present call's arrival can ever be credited.
    let recorded_reserve = if req.trade.input_index == 0 {
        state
            .escrow_reserve
            .checked_add(state.quote_rake.pending)
            .ok_or(TokenWrapError::ArithmeticOverflow)?
    } else {
        state
            .wrapped_supply
            .checked_add(state.rake.pending)
            .ok_or(TokenWrapError::ArithmeticOverflow)?
    };
    let credited = settlement::credited_input_delta(vault_balance, recorded_reserve, req.amount_sent);
    let q = quote_token_wrap(&state, req.trade.input_index, req.trade.output_index, credited)?;
    let gross_out = q.amount_out;

    // Conserved in-kind stacc rake via the matching RakeLedger: net_out + rake == gross_out.
    let (net_out, _rake) = if req.trade.output_index == 1 {
        state
            .rake
            .split_and_accrue(gross_out, stacc_rake::STACC_RAKE_BPS)?
    } else {
        state
            .quote_rake
            .split_and_accrue(gross_out, stacc_rake::STACC_RAKE_BPS)?
    };

    // Update recorded unencumbered reserves from the shared quote transition.
    state.escrow_reserve = q.next_escrow;
    state.wrapped_supply = q.next_supply;
    state.total_fees_retained = state
        .total_fees_retained
        .checked_add(q.fee_retained)
        .ok_or(TokenWrapError::ArithmeticOverflow)?;
    state.total_dev_premium = state
        .total_dev_premium
        .checked_add(q.dev_premium)
        .ok_or(TokenWrapError::ArithmeticOverflow)?;
    state.swap_count = state
        .swap_count
        .checked_add(1)
        .ok_or(TokenWrapError::ArithmeticOverflow)?;

    let digest = state.params.digest()?;
    let bump_seed = [state.bump];
    let seed_bytes = market_seed_bytes(&digest, &bump_seed);
    let signer_seeds: &[&[&[u8]]] = &[&seed_bytes];
    // Effects before interactions.
    store_market(state_acc, &state)?;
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
    msg!("strategy-token-wrap: swap settled; output sent to trader and rake accrued");
    Ok(())
}

fn process_claim_stacc_rake(program_id: &Pubkey, accounts: &[AccountInfo]) -> ProgramResult {
    if accounts.len() < claim_accounts::LEN {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let state_acc = &accounts[claim_accounts::MARKET_STATE];
    let mut state = load_market(state_acc, program_id)?;
    let vault = &accounts[claim_accounts::VAULT];
    let rake_ata = &accounts[claim_accounts::RAKE_ATA];
    let mint = &accounts[claim_accounts::MINT];
    let token_program = &accounts[claim_accounts::TOKEN_PROGRAM];
    let mint_bytes = mint.key.to_bytes();
    let (expected_vault, is_wrapped) = if mint_bytes == state.params.wrapped_mint {
        (state.params.wrapped_vault, true)
    } else if mint_bytes == state.params.underlying_mint {
        (state.params.underlying_vault, false)
    } else {
        return Err(TokenWrapError::InvalidMarketState.into());
    };
    if vault.key.to_bytes() != expected_vault {
        return Err(TokenWrapError::InvalidMarketState.into());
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
        return Err(TokenWrapError::InvalidMarketState.into());
    }
    {
        let data = rake_ata.try_borrow_data()?;
        if data.len() < settlement::TOKEN_ACCOUNT_MIN_LEN {
            return Err(ProgramError::InvalidAccountData);
        }
        if settlement::read_token_mint(&data)? != mint_bytes
            || settlement::read_token_owner(&data)? != STACC_FEE_RECIPIENT.to_bytes()
        {
            return Err(TokenWrapError::InvalidMarketState.into());
        }
    }
    {
        let data = vault.try_borrow_data()?;
        if data.len() < settlement::TOKEN_ACCOUNT_MIN_LEN {
            return Err(ProgramError::InvalidAccountData);
        }
        if settlement::read_token_mint(&data)? != mint_bytes
            || settlement::read_token_owner(&data)? != state_acc.key.to_bytes()
        {
            return Err(TokenWrapError::InvalidMarketState.into());
        }
    }
    let payout = if is_wrapped {
        state.rake.take_claimable()?
    } else {
        state.quote_rake.take_claimable()?
    };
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
    msg!("strategy-token-wrap: paid accrued stacc rake to recipient ATA");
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
                mints: vec![st.params.underlying_mint, st.params.wrapped_mint],
                vaults: vec![st.params.underlying_vault, st.params.wrapped_vault],
                supports_exact_out: false,
            };
            set_return_data(&psi::encode_market_info(&info, Some(0)));
            Ok(())
        }
        psi::discriminator::RESOLVE_ACCOUNTS => {
            let req = psi::parse_instruction::<ResolveRequest>(disc, instruction_data)
                .ok_or(TokenWrapError::BadTradeRequest)?;
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let st = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            let out_vault = if req.trade.output_index == 0 {
                st.params.underlying_vault
            } else if req.trade.output_index == 1 {
                st.params.wrapped_vault
            } else {
                return Err(TokenWrapError::InvalidDirection.into());
            };
            let res = ResolveResult {
                accounts: vec![AccountRef {
                    address: out_vault,
                    writable: true,
                }],
                complete: true,
            };
            let enc = borsh::to_vec(&res).map_err(|_| TokenWrapError::BadTradeRequest)?;
            set_return_data(&enc);
            Ok(())
        }
        psi::discriminator::QUOTE => {
            let req = psi::parse_instruction::<TradeRequest>(disc, instruction_data)
                .ok_or(TokenWrapError::BadTradeRequest)?;
            if req.mode != TradeMode::ExactIn {
                return Err(TokenWrapError::ExactOutUnsupported.into());
            }
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let st = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            let q = quote_token_wrap(&st, req.input_index, req.output_index, req.amount)?;
            // Rule 1: pipeline_quote returns exact post-rake net, matching pipeline_swap.
            let (amount_out, _rake) = stacc_rake::split_stacc_rake(q.amount_out);
            let enc = borsh::to_vec(&QuoteResult {
                amount_in: req.amount,
                amount_out,
            })
            .map_err(|_| TokenWrapError::BadTradeRequest)?;
            set_return_data(&enc);
            Ok(())
        }
        psi::discriminator::SWAP => {
            let req = psi::parse_instruction::<SwapRequest>(disc, instruction_data)
                .ok_or(TokenWrapError::BadTradeRequest)?;
            if req.trade.mode != TradeMode::ExactIn {
                return Err(TokenWrapError::ExactOutUnsupported.into());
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

    fn must<T, E: std::fmt::Debug>(result: Result<T, E>, what: &str) -> T {
        match result {
            Ok(value) => value,
            Err(err) => panic!("{what}: {err:?}"),
        }
    }

    fn must_some<T>(value: Option<T>, what: &str) -> T {
        match value {
            Some(inner) => inner,
            None => panic!("{what}: missing"),
        }
    }

    fn sample_params(kind: WrapAdapterKind) -> TokenWrapInitParams {
        TokenWrapInitParams {
            kind,
            underlying_mint: [1u8; 32],
            wrapped_mint: [2u8; 32],
            underlying_vault: [3u8; 32],
            wrapped_vault: [4u8; 32],
            min_initial_wrap: 100_000,
            wrap_fee_bps: 25,
            unwrap_fee_bps: 25,
            t22_transfer_fee_bps: 100,
            collection_divisor: 100,
            hook_wrapped: true,
            rent_premium_bps: 50,
            rent_floor_lamports: 1_000_000,
            creator_referrer: [42u8; 32],
        }
    }

    fn sample_state(kind: WrapAdapterKind) -> TokenWrapMarketState {
        TokenWrapMarketState {
            magic: MARKET_MAGIC,
            market_signer: [7u8; 32],
            bump: 255,
            params: sample_params(kind),
            escrow_reserve: 1_100_000,
            wrapped_supply: 1_000_000,
            total_fees_retained: 0,
            total_dev_premium: 0,
            swap_count: 0,
            rake: settlement::RakeLedger::default(),
            quote_rake: settlement::RakeLedger::default(),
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
            let lamport = must_some(lamport_iter.next(), "lamport slot");
            let buffer = must_some(data_iter.next(), "data slot");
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
                must(account.try_borrow_data(), "borrow account data").to_vec()
            })
            .collect();
        (result, output)
    }

    #[test]
    fn token_wrap_pr694_ratio_never_falls_and_guards_inflation() {
        let mut empty = sample_state(WrapAdapterKind::TokenWrapPlusPlus);
        empty.escrow_reserve = 0;
        empty.wrapped_supply = 0;
        assert_eq!(
            quote_token_wrap(&empty, 0, 1, 50_000),
            Err(TokenWrapError::BelowMinInitialWrap)
        );
        assert!(quote_token_wrap(&empty, 0, 1, 200_000).is_ok());

        let st = sample_state(WrapAdapterKind::TokenWrapPlusPlus);
        let ratio_before = (st.escrow_reserve as u128 * 1_000_000_000) / st.wrapped_supply as u128;
        let w = must(quote_token_wrap(&st, 0, 1, 500_000), "wrap quote");
        let ratio_after_wrap = (w.next_escrow as u128 * 1_000_000_000) / w.next_supply as u128;
        assert!(ratio_after_wrap >= ratio_before);

        let mut st2 = st.clone();
        st2.escrow_reserve = w.next_escrow;
        st2.wrapped_supply = w.next_supply;
        let u = must(quote_token_wrap(&st2, 1, 0, 200_000), "unwrap quote");
        let ratio_after_unwrap = (u.next_escrow as u128 * 1_000_000_000) / u.next_supply as u128;
        assert!(ratio_after_unwrap >= ratio_after_wrap);
        assert!(u.amount_out < 200_000 * 11 / 10);

        // Simulated burn raises backing strictly.
        let mut burned = st;
        burned.wrapped_supply -= 100_000;
        let ratio_burned =
            (burned.escrow_reserve as u128 * 1_000_000_000) / burned.wrapped_supply as u128;
        assert!(ratio_burned > ratio_before);

        let prog = Pubkey::from_str_const(TOKEN_WRAP_PROGRAM_ID);
        assert_ne!(hail_mary_pda(&prog, 100).0, hail_mary_pda(&prog, 101).0);
    }

    #[test]
    fn onlykings_isotope_split_and_fee_divisor() {
        for q in [1u64, 3, 100, 1_000_000, u64::MAX - 1] {
            let s = must(split_isotope_graduation(q), "split");
            assert_eq!(s.pair_quote + s.pair_protocol + s.join_multipool, q);
        }
        assert_eq!(collection_fee_ppm(25, 100, true), Ok(25));
        assert_eq!(
            collection_fee_ppm(1, 10_000, true),
            Ok(MIN_INTRA_FEE_PPM)
        );
        assert_eq!(collection_fee_ppm(25, 100, false), Ok(2_500));
        assert_eq!(
            collection_fee_ppm(25, 0, true),
            Err(TokenWrapError::InvalidDivisor)
        );
        let st = sample_state(WrapAdapterKind::OnlyKingsIsotope);
        let w = must(quote_token_wrap(&st, 0, 1, 500_000), "isotope wrap");
        assert!(w.amount_out > 0 && w.next_escrow > st.escrow_reserve);
    }

    #[test]
    fn brickr_wrapper_and_fee_caps() {
        let mut st = sample_state(WrapAdapterKind::Brickr);
        let q = must(quote_token_wrap(&st, 0, 1, 250_000), "brickr quote");
        assert!(q.amount_out > 0 && q.fee_retained > 0);
        st.params.wrap_fee_bps = MAX_WRAP_FEE_BPS + 1;
        assert_eq!(st.params.validate(), Err(TokenWrapError::InvalidParams));
    }

    #[test]
    fn sols4rent_exact_99_1_split_and_source_checks() {
        let rfq = must(RentFloatQuote::new(10_000_000, 100_000), "rfq");
        assert_eq!(rfq.developer_premium, 1_000);
        assert_eq!(rfq.source_premium, 99_000);
        assert_eq!(rfq.source_premium + rfq.developer_premium, rfq.premium);
        assert_eq!(rfq.repayment, 10_100_000);
        assert_eq!(rfq.source_return, 10_099_000);

        assert_eq!(
            RentFloatQuote::new(10_000_000, 100_050),
            Err(TokenWrapError::InvalidPremium)
        );
        assert_eq!(RentFloatQuote::new(0, 100), Err(TokenWrapError::ZeroAmount));
        assert_eq!(
            validate_rent_float_source(&[1; 32], &[1; 32], &[3; 32], 5_000_000, 1_000_000, &rfq),
            Err(TokenWrapError::AccountAlias)
        );
        assert_eq!(
            validate_rent_float_source(&[1; 32], &[2; 32], &[3; 32], 999_999, 1_000_000, &rfq),
            Err(TokenWrapError::SourceNotRentExempt)
        );

        let st = sample_state(WrapAdapterKind::Sols4RentFloat);
        let out = must(quote_token_wrap(&st, 0, 1, 10_000_000), "rent-float quote");
        assert_eq!((out.fee_retained + out.dev_premium) % 100, 0);
        assert_eq!(out.fee_retained, out.dev_premium * 99);
        assert_eq!(
            quote_token_wrap(&st, 1, 0, 10_000_000),
            Err(TokenWrapError::InvalidDirection)
        );
        let mut under = st;
        under.escrow_reserve = 100;
        assert_eq!(
            quote_token_wrap(&under, 0, 1, 10_000_000),
            Err(TokenWrapError::SourceNotRentExempt)
        );
    }

    #[test]
    fn borsh_roundtrip_policy_digest_and_overflow_guards() {
        let st = sample_state(WrapAdapterKind::TokenWrapPlusPlus);
        let enc = must(borsh::to_vec(&st), "encode");
        let dec = must(TokenWrapMarketState::try_from_slice(&enc), "decode");
        assert_eq!(st, dec);
        assert_eq!(&enc[..8], &MARKET_MAGIC);

        let d1 = must(st.params.digest(), "d1");
        let mut p2 = st.params.clone();
        p2.wrap_fee_bps = 30;
        assert_ne!(d1, must(p2.digest(), "d2"));

        assert_eq!(
            quote_token_wrap(&st, 0, 0, 100_000),
            Err(TokenWrapError::InvalidDirection)
        );
        let mut zero_sup = st.clone();
        zero_sup.wrapped_supply = 0;
        assert_eq!(
            quote_token_wrap(&zero_sup, 1, 0, 100_000),
            Err(TokenWrapError::InsufficientEscrow)
        );
        let mut max_esc = st.clone();
        max_esc.escrow_reserve = u64::MAX;
        assert_eq!(
            quote_token_wrap(&max_esc, 0, 1, 1_000_000),
            Err(TokenWrapError::ZeroQuoteOutput)
        );
        let mut overflow_esc = st;
        overflow_esc.escrow_reserve = u64::MAX;
        overflow_esc.wrapped_supply = u64::MAX;
        assert_eq!(
            quote_token_wrap(&overflow_esc, 0, 1, 1_000_000),
            Err(TokenWrapError::ArithmeticOverflow)
        );
    }

    #[test]
    fn unknown_discriminator_rejected() {
        let pid = Pubkey::from_str_const(TOKEN_WRAP_PROGRAM_ID);
        assert!(process_instruction(&pid, &[], &[0u8; 4]).is_err());
        assert!(process_instruction(&pid, &[], &[9u8; 8]).is_err());
    }

    #[test]
    fn init_market_creates_pda_via_payer_and_validates_pda_owned_vaults() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = sample_params(WrapAdapterKind::TokenWrapPlusPlus);
        let (state_key, bump) = must(market_pda(&program_id, &params), "market pda");
        let market_signer = pipeline_market_signer(&program_id, &state_key);
        let system_program = Pubkey::new_from_array(settlement::SYSTEM_PROGRAM_ID);
        let payer = Pubkey::new_from_array([40u8; 32]);
        let underlying_vault = Pubkey::new_from_array(params.underlying_vault);
        let wrapped_vault = Pubkey::new_from_array(params.wrapped_vault);
        let keys = [
            market_signer,
            state_key,
            payer,
            system_program,
            underlying_vault,
            wrapped_vault,
        ];
        let owners = [system_program; 6];
        let is_signer = [true, false, true, false, false, false];
        let is_writable = [false, true, true, false, true, true];
        let mut lamports = [1_000_000_000u64; 6];
        let mut data = vec![
            vec![],
            vec![0u8; 4096],
            vec![],
            vec![],
            token_account_data(params.underlying_mint, state_key.to_bytes(), 500_000),
            token_account_data(params.wrapped_mint, state_key.to_bytes(), 5_000_000),
        ];
        let ix = psi::instruction_data(
            psi::discriminator::INIT_MARKET,
            &must(borsh::to_vec(&params), "encode params"),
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
        let state = must(TokenWrapMarketState::deserialize(&mut slice), "state decode");
        assert_eq!(state.magic, MARKET_MAGIC);
        assert_eq!(state.market_signer, market_signer.to_bytes());
        assert_eq!(state.bump, bump);
        assert_eq!(state.escrow_reserve, 500_000);
        assert_eq!(state.wrapped_supply, 5_000_000);
        assert_eq!(state.rake, settlement::RakeLedger::default());
        assert_eq!(state.quote_rake, settlement::RakeLedger::default());

        // A vault whose token authority is not the market_state PDA is rejected.
        let mut bad_data = vec![
            vec![],
            vec![0u8; 4096],
            vec![],
            vec![],
            token_account_data(params.underlying_mint, [99u8; 32], 500_000),
            token_account_data(params.wrapped_mint, state_key.to_bytes(), 5_000_000),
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
        assert_eq!(bad_result, Err(TokenWrapError::InvalidMarketState.into()));
    }

    fn swap_fixture(
        params: &TokenWrapInitParams,
        program_id: &Pubkey,
    ) -> (Pubkey, Pubkey, Vec<u8>) {
        let (state_key, bump) = must(market_pda(program_id, params), "market pda");
        let market_signer = pipeline_market_signer(program_id, &state_key);
        let state = TokenWrapMarketState {
            magic: MARKET_MAGIC,
            market_signer: market_signer.to_bytes(),
            bump,
            params: params.clone(),
            escrow_reserve: 1_100_000,
            wrapped_supply: 1_000_000,
            total_fees_retained: 0,
            total_dev_premium: 0,
            swap_count: 0,
            rake: settlement::RakeLedger::default(),
            quote_rake: settlement::RakeLedger::default(),
        };
        (state_key, market_signer, must(borsh::to_vec(&state), "encode state"))
    }

    fn swap_request(input_index: u8, output_index: u8, amount_sent: u64) -> SwapRequest {
        SwapRequest {
            trade: TradeRequest {
                mode: TradeMode::ExactIn,
                input_index,
                output_index,
                amount: amount_sent,
                trader: Some([8u8; 32]),
                extra: vec![],
            },
            amount_sent,
            min_amount_out: 1,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn swap_accounts(
        program_id: &Pubkey,
        params: &TokenWrapInitParams,
        state_key: Pubkey,
        market_signer: Pubkey,
        state_bytes: Vec<u8>,
        input_index: u8,
        vault_balance: u64,
        output_balance: u64,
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
        let underlying_mint = Pubkey::new_from_array(params.underlying_mint);
        let wrapped_mint = Pubkey::new_from_array(params.wrapped_mint);
        let underlying_vault = Pubkey::new_from_array(params.underlying_vault);
        let wrapped_vault = Pubkey::new_from_array(params.wrapped_vault);
        let trader = Pubkey::new_from_array([50u8; 32]);
        let trader_input = Pubkey::new_from_array([51u8; 32]);
        let trader_output = Pubkey::new_from_array([52u8; 32]);
        let hook_program = Pubkey::new_from_array([60u8; 32]);
        let (in_vault, in_mint, out_mint, out_vault) = if input_index == 0 {
            (underlying_vault, underlying_mint, wrapped_mint, wrapped_vault)
        } else {
            (wrapped_vault, wrapped_mint, underlying_mint, underlying_vault)
        };
        let keys = vec![
            market_signer,
            state_key,
            trader,
            trader_input,
            trader_output,
            in_vault,
            in_mint,
            out_mint,
            token_program,
            token_program,
            out_vault,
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
            token_account_data(out_mint.to_bytes(), [0u8; 32], 0),
            token_account_data(in_mint.to_bytes(), state_key.to_bytes(), vault_balance),
            vec![],
            mint_data(6),
            vec![],
            vec![],
            token_account_data(out_mint.to_bytes(), state_key.to_bytes(), output_balance),
            vec![],
        ];
        (keys, owners, is_signer, is_writable, lamports, data)
    }

    #[test]
    fn swap_wrap_reads_vault_credits_rule2_accrues_rake_and_updates_reserves() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = sample_params(WrapAdapterKind::TokenWrapPlusPlus);
        let (state_key, market_signer, state_bytes) = swap_fixture(&params, &program_id);
        // Recorded escrow reserve = 1_100_000; router sends 1_000_000 -> vault holds 2_100_000.
        let (keys, owners, is_signer, is_writable, mut lamports, mut data) = swap_accounts(
            &program_id,
            &params,
            state_key,
            market_signer,
            state_bytes,
            0,
            2_100_000,
            1_000_000,
        );
        let req = swap_request(0, 1, 1_000_000);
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
        let state = must(TokenWrapMarketState::deserialize(&mut slice), "state decode");
        // credited = 1_000_000; t22 fee = 10_000; wrap fee = 2_475; priced = 987_525;
        // minted = floor(987_525 * 1_000_000 / 1_100_000) = 897_750.
        // rake = floor(897_750 * 1 / 10_000) = 89; net_out = 897_661.
        assert_eq!(state.escrow_reserve, 2_090_000);
        assert_eq!(state.wrapped_supply, 1_897_750);
        assert_eq!(state.total_fees_retained, 2_475);
        assert_eq!(state.total_dev_premium, 0);
        assert_eq!(state.swap_count, 1);
        assert_eq!(state.rake.accrued_total, 89);
        assert_eq!(state.rake.pending, 89);
        assert_eq!(state.rake.paid_total, 0);
        assert_eq!(state.rake.paid_total + state.rake.pending, state.rake.accrued_total);
        assert_eq!(state.quote_rake, settlement::RakeLedger::default());
    }

    #[test]
    fn swap_donation_beyond_amount_sent_is_not_credited() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = sample_params(WrapAdapterKind::TokenWrapPlusPlus);
        let (state_key, market_signer, state_bytes) = swap_fixture(&params, &program_id);
        // 1_100_000 reserve + 1_000_000 sent + 777_777 donated directly.
        let (keys, owners, is_signer, is_writable, mut lamports, mut data) = swap_accounts(
            &program_id,
            &params,
            state_key,
            market_signer,
            state_bytes,
            0,
            2_877_777,
            1_000_000,
        );
        let req = swap_request(0, 1, 1_000_000);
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
        let state = must(TokenWrapMarketState::deserialize(&mut slice), "state decode");
        assert_eq!(state.escrow_reserve, 2_090_000);
        assert_eq!(state.wrapped_supply, 1_897_750);
        assert_eq!(state.swap_count, 1);
    }

    #[test]
    fn swap_unwrap_accrues_underlying_rake_and_updates_reserves() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = sample_params(WrapAdapterKind::TokenWrapPlusPlus);
        let (state_key, market_signer, state_bytes) = swap_fixture(&params, &program_id);
        // Recorded wrapped reserve = 1_000_000; 200_000 sent -> vault holds 1_200_000.
        let (keys, owners, is_signer, is_writable, mut lamports, mut data) = swap_accounts(
            &program_id,
            &params,
            state_key,
            market_signer,
            state_bytes,
            1,
            1_200_000,
            1_100_000,
        );
        let req = swap_request(1, 0, 200_000);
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
        let state = must(TokenWrapMarketState::deserialize(&mut slice), "state decode");
        // credited = 200_000; t22 fee = 2_000; net = 198_000; unwrap fee = 495;
        // redeem = 197_505; out = floor(197_505 * 1_100_000 / 1_000_000) = 217_255.
        // rake = floor(217_255 * 1 / 10_000) = 21; net_out = 217_234.
        assert_eq!(state.escrow_reserve, 882_745);
        assert_eq!(state.wrapped_supply, 802_000);
        assert_eq!(state.total_fees_retained, 495);
        assert_eq!(state.quote_rake.accrued_total, 21);
        assert_eq!(state.quote_rake.pending, 21);
        assert_eq!(state.quote_rake.paid_total, 0);
        assert_eq!(state.rake, settlement::RakeLedger::default());
    }

    fn claim_fixture(
        program_id: &Pubkey,
        params: &TokenWrapInitParams,
        wrapped_claim: bool,
    ) -> (
        Vec<Pubkey>,
        Vec<Pubkey>,
        Vec<bool>,
        Vec<bool>,
        Vec<u64>,
        Vec<Vec<u8>>,
    ) {
        let (state_key, bump) = must(market_pda(program_id, params), "market pda");
        let market_signer = pipeline_market_signer(program_id, &state_key);
        let token_program = Pubkey::new_from_array([6u8; 32]);
        let (mint_bytes, vault_bytes) = if wrapped_claim {
            (params.wrapped_mint, params.wrapped_vault)
        } else {
            (params.underlying_mint, params.underlying_vault)
        };
        let mint_key = Pubkey::new_from_array(mint_bytes);
        let vault_key = Pubkey::new_from_array(vault_bytes);
        let (rake_ata_key, _) = Pubkey::find_program_address(
            &[
                STACC_FEE_RECIPIENT.as_ref(),
                token_program.as_ref(),
                mint_key.as_ref(),
            ],
            &ASSOCIATED_TOKEN_PROGRAM_ID,
        );
        let ledger = settlement::RakeLedger {
            accrued_total: 1_000,
            paid_total: 0,
            pending: 1_000,
        };
        let state = TokenWrapMarketState {
            magic: MARKET_MAGIC,
            market_signer: market_signer.to_bytes(),
            bump,
            params: params.clone(),
            escrow_reserve: 1_000_000,
            wrapped_supply: 4_000_000,
            total_fees_retained: 0,
            total_dev_premium: 0,
            swap_count: 1,
            rake: if wrapped_claim {
                ledger
            } else {
                settlement::RakeLedger::default()
            },
            quote_rake: if wrapped_claim {
                settlement::RakeLedger::default()
            } else {
                ledger
            },
        };
        let keys = vec![state_key, vault_key, rake_ata_key, mint_key, token_program];
        let owners = vec![*program_id, token_program, token_program, token_program, *program_id];
        let is_signer = vec![false; 5];
        let is_writable = vec![true, true, true, false, false];
        let lamports = vec![1_000_000_000u64; 5];
        let data = vec![
            must(borsh::to_vec(&state), "encode state"),
            token_account_data(mint_bytes, state_key.to_bytes(), 4_001_000),
            token_account_data(mint_bytes, STACC_FEE_RECIPIENT.to_bytes(), 0),
            mint_data(6),
            vec![],
        ];
        (keys, owners, is_signer, is_writable, lamports, data)
    }

    #[test]
    fn claim_stacc_rake_pays_wrapped_and_underlying_with_cei() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = sample_params(WrapAdapterKind::TokenWrapPlusPlus);
        for wrapped_claim in [true, false] {
            let (keys, owners, is_signer, is_writable, mut lamports, mut data) =
                claim_fixture(&program_id, &params, wrapped_claim);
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
            let after = must(TokenWrapMarketState::deserialize(&mut slice), "state decode");
            let (claimed, untouched) = if wrapped_claim {
                (after.rake, after.quote_rake)
            } else {
                (after.quote_rake, after.rake)
            };
            assert_eq!(claimed.pending, 0);
            assert_eq!(claimed.paid_total, 1_000);
            assert_eq!(claimed.accrued_total, 1_000);
            assert_eq!(claimed.paid_total + claimed.pending, claimed.accrued_total);
            assert_eq!(untouched, settlement::RakeLedger::default());
        }

        // A non-ATA destination or recipient-owned mismatch is rejected.
        let (keys, owners, is_signer, is_writable, _, mut data) =
            claim_fixture(&program_id, &params, true);
        data[claim_accounts::RAKE_ATA] =
            token_account_data(params.wrapped_mint, [77u8; 32], 0);
        let mut bad_lamports = vec![1_000_000_000u64; 5];
        let ix = settlement::CLAIM_STACC_RAKE_DISC.to_vec();
        let (bad_result, _) = run_instruction(
            &keys,
            &owners,
            &is_signer,
            &is_writable,
            &mut bad_lamports,
            &mut data,
            &program_id,
            &ix,
        );
        assert_eq!(bad_result, Err(TokenWrapError::InvalidMarketState.into()));
    }
}
