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
//! Host-tested quote/accounting prototype implementing exact `pipeline-strategy-interface`
//! discriminators, PDA policy pinning, and safe `u128` checked math. Zero `.unwrap()` in
//! production paths.

pub mod stacc_rake;
use borsh::{BorshDeserialize, BorshSerialize};
use pipeline_strategy_interface::{
    self as psi, info_accounts, init_accounts, trade_accounts, AccountRef, MarketInfo, QuoteResult,
    ResolveRequest, ResolveResult, SwapRequest, TradeMode, TradeRequest, BPS_DENOMINATOR,
};
use sha2::{Digest, Sha256};
use solana_account_info::AccountInfo;
use solana_cpi::set_return_data;
use solana_msg::msg;
use solana_program_error::{ProgramError, ProgramResult};
use solana_pubkey::Pubkey;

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
    pub params: TokenWrapInitParams,
    pub escrow_reserve: u64,
    pub wrapped_supply: u64,
    pub total_fees_retained: u64,
    pub total_dev_premium: u64,
    pub swap_count: u64,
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
    TokenWrapMarketState::try_from_slice(&data)
        .map_err(|_| TokenWrapError::InvalidMarketState.into())
}

fn resolve_target_program(kind: WrapAdapterKind) -> [u8; 32] {
    match kind {
        WrapAdapterKind::TokenWrapPlusPlus => {
            Pubkey::from_str_const(TOKEN_WRAP_PROGRAM_ID).to_bytes()
        }
        WrapAdapterKind::OnlyKingsIsotope => {
            Pubkey::from_str_const(ISOTOPE_LAUNCH_PROGRAM_ID).to_bytes()
        }
        WrapAdapterKind::Brickr => Pubkey::from_str_const(TOKEN_WRAP_FORK_ID).to_bytes(),
        WrapAdapterKind::Sols4RentFloat => {
            Pubkey::from_str_const(RENT_FLOAT_DEV_RECIPIENT).to_bytes()
        }
    }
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
        psi::discriminator::INIT_MARKET => {
            let raw = psi::parse_instruction::<Vec<u8>>(disc, instruction_data)
                .ok_or(TokenWrapError::BadInitData)?;
            let params =
                TokenWrapInitParams::try_from_slice(&raw).map_err(|_| TokenWrapError::BadInitData)?;
            params.validate()?;
            if accounts.len() < init_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let (expected, _) = market_pda(program_id, &params)?;
            let state_acc = &accounts[init_accounts::MARKET_STATE];
            if state_acc.key != &expected {
                return Err(TokenWrapError::InvalidMarketState.into());
            }
            let signer = pipeline_market_signer(program_id, state_acc.key);
            if accounts[init_accounts::MARKET_SIGNER].key != &signer {
                return Err(TokenWrapError::InvalidMarketSigner.into());
            }
            let st = TokenWrapMarketState {
                magic: MARKET_MAGIC,
                market_signer: signer.to_bytes(),
                params,
                escrow_reserve: 0,
                wrapped_supply: 0,
                total_fees_retained: 0,
                total_dev_premium: 0,
                swap_count: 0,
            };
            let enc = borsh::to_vec(&st).map_err(|_| TokenWrapError::BadInitData)?;
            let mut dst = state_acc.try_borrow_mut_data()?;
            if dst.len() < enc.len() {
                return Err(ProgramError::AccountDataTooSmall);
            }
            dst[..enc.len()].copy_from_slice(&enc);
            msg!("strategy-token-wrap: initialized market");
            Ok(())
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
            let mut refs = vec![
                AccountRef {
                    address: out_vault,
                    writable: true,
                },
                AccountRef {
                    address: resolve_target_program(st.params.kind),
                    writable: false,
                },
            ];
            if matches!(st.params.kind, WrapAdapterKind::OnlyKingsIsotope) {
                refs.push(AccountRef {
                    address: Pubkey::from_str_const(ISOTOPE_VE_PROGRAM_ID).to_bytes(),
                    writable: false,
                });
            }
            if st.params.hook_wrapped {
                let hook_prog = Pubkey::from_str_const(TOKEN_WRAP_PROGRAM_ID);
                let (hm, _) = hail_mary_pda(&hook_prog, req.trade.amount);
                refs.push(AccountRef {
                    address: hm.to_bytes(),
                    writable: false,
                });
            }
            let enc = borsh::to_vec(&ResolveResult {
                accounts: refs,
                complete: true,
            })
            .map_err(|_| TokenWrapError::BadTradeRequest)?;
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
            let enc = borsh::to_vec(&QuoteResult {
                amount_in: req.amount,
                amount_out: q.amount_out,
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
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let mut st = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            let signer = &accounts[trade_accounts::MARKET_SIGNER];
            if !signer.is_signer || signer.key.to_bytes() != st.market_signer {
                return Err(TokenWrapError::InvalidMarketSigner.into());
            }
            let credited = psi::credited_input(req.trade.amount, 0, req.amount_sent);
            let q = quote_token_wrap(&st, req.trade.input_index, req.trade.output_index, credited)?;
            st.escrow_reserve = q.next_escrow;
            st.wrapped_supply = q.next_supply;
            st.total_fees_retained = st.total_fees_retained.saturating_add(q.fee_retained);
            st.total_dev_premium = st.total_dev_premium.saturating_add(q.dev_premium);
            st.swap_count = st.swap_count.saturating_add(1);
            let enc = borsh::to_vec(&st).map_err(|_| TokenWrapError::InvalidMarketState)?;
            let mut dst = accounts[trade_accounts::MARKET_STATE].try_borrow_mut_data()?;
            if dst.len() < enc.len() {
                return Err(ProgramError::AccountDataTooSmall);
            }
            dst[..enc.len()].copy_from_slice(&enc);
            Ok(())
        }
        _ => Err(ProgramError::InvalidInstructionData),
    }
}

#[cfg(not(feature = "no-entrypoint"))]
entrypoint!(process_instruction);

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_state(kind: WrapAdapterKind) -> TokenWrapMarketState {
        TokenWrapMarketState {
            magic: MARKET_MAGIC,
            market_signer: [7u8; 32],
            params: TokenWrapInitParams {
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
            },
            escrow_reserve: 1_100_000,
            wrapped_supply: 1_000_000,
            total_fees_retained: 0,
            total_dev_premium: 0,
            swap_count: 0,
        }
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
        let first = quote_token_wrap(&empty, 0, 1, 200_000);
        assert!(first.is_ok());

        let st = sample_state(WrapAdapterKind::TokenWrapPlusPlus);
        let ratio_before = (st.escrow_reserve as u128 * 1_000_000_000) / st.wrapped_supply as u128;
        let w = quote_token_wrap(&st, 0, 1, 500_000).expect("wrap quote");
        let ratio_after_wrap = (w.next_escrow as u128 * 1_000_000_000) / w.next_supply as u128;
        assert!(ratio_after_wrap >= ratio_before);

        let mut st2 = st.clone();
        st2.escrow_reserve = w.next_escrow;
        st2.wrapped_supply = w.next_supply;
        let u = quote_token_wrap(&st2, 1, 0, 200_000).expect("unwrap quote");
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
            let s = split_isotope_graduation(q).expect("split");
            assert_eq!(s.pair_quote + s.pair_protocol + s.join_multipool, q);
        }
        assert_eq!(
            collection_fee_ppm(25, 100, true),
            Ok(25), // 25 bps = 2500 ppm / 100 = 25 ppm
        );
        assert_eq!(
            collection_fee_ppm(1, 10_000, true),
            Ok(MIN_INTRA_FEE_PPM), // floored at 1 ppm
        );
        assert_eq!(collection_fee_ppm(25, 100, false), Ok(2_500));
        assert_eq!(
            collection_fee_ppm(25, 0, true),
            Err(TokenWrapError::InvalidDivisor)
        );
        let st = sample_state(WrapAdapterKind::OnlyKingsIsotope);
        let w = quote_token_wrap(&st, 0, 1, 500_000).expect("isotope wrap");
        assert!(w.amount_out > 0 && w.next_escrow > st.escrow_reserve);
    }

    #[test]
    fn brickr_wrapper_and_fee_caps() {
        let mut st = sample_state(WrapAdapterKind::Brickr);
        let q = quote_token_wrap(&st, 0, 1, 250_000).expect("brickr quote");
        assert!(q.amount_out > 0 && q.fee_retained > 0);
        st.params.wrap_fee_bps = MAX_WRAP_FEE_BPS + 1;
        assert_eq!(st.params.validate(), Err(TokenWrapError::InvalidParams));
    }

    #[test]
    fn sols4rent_exact_99_1_split_and_source_checks() {
        let rfq = RentFloatQuote::new(10_000_000, 100_000).expect("rfq");
        assert_eq!(rfq.developer_premium, 1_000);
        assert_eq!(rfq.source_premium, 99_000);
        assert_eq!(rfq.source_premium + rfq.developer_premium, rfq.premium);
        assert_eq!(rfq.repayment, 10_100_000);
        assert_eq!(rfq.source_return, 10_099_000);

        assert_eq!(
            RentFloatQuote::new(10_000_000, 100_050),
            Err(TokenWrapError::InvalidPremium)
        );
        assert_eq!(
            RentFloatQuote::new(0, 100),
            Err(TokenWrapError::ZeroAmount)
        );
        assert_eq!(
            validate_rent_float_source(&[1; 32], &[1; 32], &[3; 32], 5_000_000, 1_000_000, &rfq),
            Err(TokenWrapError::AccountAlias)
        );
        assert_eq!(
            validate_rent_float_source(&[1; 32], &[2; 32], &[3; 32], 999_999, 1_000_000, &rfq),
            Err(TokenWrapError::SourceNotRentExempt)
        );

        let st = sample_state(WrapAdapterKind::Sols4RentFloat);
        let out = quote_token_wrap(&st, 0, 1, 10_000_000).expect("rent-float quote");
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
        let enc = borsh::to_vec(&st).expect("encode");
        let dec = TokenWrapMarketState::try_from_slice(&enc).expect("decode");
        assert_eq!(st, dec);
        assert_eq!(&enc[..8], &MARKET_MAGIC);

        let d1 = st.params.digest().expect("d1");
        let mut p2 = st.params.clone();
        p2.wrap_fee_bps = 30;
        assert_ne!(d1, p2.digest().expect("d2"));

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
}
