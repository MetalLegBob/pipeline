// SPDX-License-Identifier: Apache-2.0
//! Pipeline strategy for SexiCurves (`EnbEwqDBTaUPNAfncLM7b1R9mxod1CmLp4ULNxFoNF1Q`).
//!
//! Mirrors `sexicurves/programs/sexicurves/src/curve.rs`:
//! `P(s) = P0 * (1 - s/V)^(-n)` for `n in 2..=9` (`n = 2` matches pump.fun's constant-product
//! pre-bond curve), partitioned into `k` rungs deployed directly on Orca Whirlpool, Raydium
//! CLMM, or Meteora DLMM with dead-gap protection (`dead_gap_bps`).

pub mod stacc_rake;
use borsh::{BorshDeserialize, BorshSerialize};
use pipeline_strategy_interface::{
    self as psi, info_accounts, init_accounts, trade_accounts, AccountRef, MarketInfo, QuoteResult,
    ResolveRequest, ResolveResult, SwapRequest, TradeMode, TradeRequest,
};
use sha2::{Digest, Sha256};
use solana_account_info::AccountInfo;
use solana_cpi::set_return_data;
use solana_program_error::{ProgramError, ProgramResult};
use solana_pubkey::Pubkey;

#[cfg(not(feature = "no-entrypoint"))]
use solana_program_entrypoint::entrypoint;

pub const SEXICURVES_PROGRAM_ID: &str = "EnbEwqDBTaUPNAfncLM7b1R9mxod1CmLp4ULNxFoNF1Q";
pub const MARKET_MAGIC: [u8; 8] = *b"SEXICRV1";
pub const MARKET_SEED: &[u8] = b"sexicurves-market";
pub const MIN_EXPONENT: u8 = 2;
pub const MAX_EXPONENT: u8 = 9;
pub const MAX_DEAD_GAP_BPS: u16 = 500;

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SexiCurvesError {
    BadInitData = 7500,
    BadTradeRequest = 7501,
    InvalidMarketState = 7502,
    InvalidMarketSigner = 7503,
    InvalidCurveParams = 7504,
    ExactOutUnsupported = 7505,
    InvalidDirection = 7506,
    ExceedsCurveSupply = 7507,
    ZeroAmount = 7508,
    ZeroQuoteOutput = 7509,
    ArithmeticOverflow = 7510,
}

impl From<SexiCurvesError> for ProgramError {
    fn from(e: SexiCurvesError) -> Self {
        ProgramError::Custom(e as u32)
    }
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct CurveParams {
    pub quote_mint: [u8; 32],
    pub token_mint: [u8; 32],
    pub quote_vault: [u8; 32],
    pub token_vault: [u8; 32],
    /// Exponent `n in 2..=9`. `n = 2` matches pump.fun's constant-product bonding curve.
    pub exponent_n: u8,
    /// Virtual quote reserve `vq0`.
    pub vq0: u64,
    /// Virtual token reserve `V` (asymptote).
    pub virtual_v: u64,
    /// Curve token supply `S < V`.
    pub curve_s: u64,
    /// Number of rungs across `[0, S)`.
    pub rungs_k: u16,
    /// Dead-gap guard separating rung refills.
    pub dead_gap_bps: u16,
}

impl CurveParams {
    pub fn validate(&self) -> Result<(), SexiCurvesError> {
        if self.exponent_n < MIN_EXPONENT
            || self.exponent_n > MAX_EXPONENT
            || self.vq0 == 0
            || self.virtual_v == 0
            || self.curve_s == 0
            || self.curve_s >= self.virtual_v
            || self.rungs_k == 0
            || self.dead_gap_bps > MAX_DEAD_GAP_BPS
            || self.quote_mint == self.token_mint
        {
            return Err(SexiCurvesError::InvalidCurveParams);
        }
        Ok(())
    }

    pub fn rung_width(&self) -> u64 {
        self.curve_s / (self.rungs_k as u64)
    }

    pub fn digest(&self) -> Result<[u8; 32], SexiCurvesError> {
        let enc = borsh::to_vec(self).map_err(|_| SexiCurvesError::BadInitData)?;
        let mut h = Sha256::new();
        h.update(&enc);
        Ok(h.finalize().into())
    }
}

/// Computes `ceil((a / b)^p)` using checked `u128` integer math, or exact `quote_in` integral
/// for `P(s) = (vq0/V) * (1 - s/V)^(-n)`: `vq0 / (n - 1) * ((V / (V - s))^(n - 1) - 1)`.
/// Uses `Q64` fixed-point intermediate so quotes stay 100% deterministic with zero float drift!
const Q64: u128 = 1u128 << 64;

fn pow_q64(base_q64: u128, exp: u8) -> Result<u128, SexiCurvesError> {
    let mut acc = Q64;
    for _ in 0..exp {
        let hi = acc >> 64;
        let lo = acc & (u64::MAX as u128);
        let bh = base_q64 >> 64;
        let bl = base_q64 & (u64::MAX as u128);
        let t1 = hi.checked_mul(bh).ok_or(SexiCurvesError::ArithmeticOverflow)? << 64;
        let t2 = hi.checked_mul(bl).ok_or(SexiCurvesError::ArithmeticOverflow)?;
        let t3 = lo.checked_mul(bh).ok_or(SexiCurvesError::ArithmeticOverflow)?;
        let t4 = lo.checked_mul(bl).ok_or(SexiCurvesError::ArithmeticOverflow)? >> 64;
        acc = t1
            .checked_add(t2)
            .and_then(|v| v.checked_add(t3))
            .and_then(|v| v.checked_add(t4))
            .ok_or(SexiCurvesError::ArithmeticOverflow)?;
    }
    Ok(acc)
}

/// Total cumulative quote required to buy `sold` tokens from `s = 0` (exact Q64 integral, rounded up).
pub fn quote_in_cumulative(c: &CurveParams, sold: u64) -> Result<u64, SexiCurvesError> {
    c.validate()?;
    if sold == 0 {
        return Ok(0);
    }
    if sold >= c.virtual_v {
        return Err(SexiCurvesError::ExceedsCurveSupply);
    }
    let rem = c.virtual_v - sold;
    // ratio_q64 = V / (V - s) in Q64
    let ratio_q64 = (c.virtual_v as u128)
        .checked_mul(Q64)
        .ok_or(SexiCurvesError::ArithmeticOverflow)?
        / (rem as u128);
    let p_q64 = pow_q64(ratio_q64, c.exponent_n - 1)?;
    let diff_q64 = p_q64.saturating_sub(Q64);
    let num = (c.vq0 as u128)
        .checked_mul(diff_q64)
        .ok_or(SexiCurvesError::ArithmeticOverflow)?;
    let den = ((c.exponent_n - 1) as u128)
        .checked_mul(Q64)
        .ok_or(SexiCurvesError::ArithmeticOverflow)?;
    let v = num.div_ceil(den);
    u64::try_from(v).map_err(|_| SexiCurvesError::ArithmeticOverflow)
}

/// Binary-searches the maximum tokens purchasable for `quote_amount` starting from `sold_now`.
pub fn quote_buy_tokens(c: &CurveParams, sold_now: u64, quote_amount: u64) -> Result<u64, SexiCurvesError> {
    if quote_amount == 0 {
        return Err(SexiCurvesError::ZeroAmount);
    }
    if sold_now >= c.curve_s {
        return Err(SexiCurvesError::ExceedsCurveSupply);
    }
    let base_q = quote_in_cumulative(c, sold_now)?;
    let target_q = base_q
        .checked_add(quote_amount)
        .ok_or(SexiCurvesError::ArithmeticOverflow)?;
    let mut lo = sold_now;
    let mut hi = c.curve_s;
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        match quote_in_cumulative(c, mid) {
            Ok(q) if q <= target_q => lo = mid,
            _ => hi = mid - 1,
        }
    }
    let out = lo.saturating_sub(sold_now);
    if out == 0 {
        return Err(SexiCurvesError::ZeroQuoteOutput);
    }
    Ok(out)
}

/// Exact floored quote returned when selling `tokens_in` back down the ladder.
pub fn quote_sell_tokens(c: &CurveParams, sold_now: u64, tokens_in: u64) -> Result<u64, SexiCurvesError> {
    if tokens_in == 0 {
        return Err(SexiCurvesError::ZeroAmount);
    }
    if tokens_in > sold_now {
        return Err(SexiCurvesError::ExceedsCurveSupply);
    }
    let q_now = quote_in_cumulative(c, sold_now)?;
    let q_after = quote_in_cumulative(c, sold_now - tokens_in)?;
    let out = q_now.saturating_sub(q_after);
    if out == 0 {
        return Err(SexiCurvesError::ZeroQuoteOutput);
    }
    Ok(out)
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct SexiCurvesState {
    pub magic: [u8; 8],
    pub market_signer: [u8; 32],
    pub params: CurveParams,
    pub sold: u64,
    pub quote_reserve: u64,
}

pub fn market_pda(program_id: &Pubkey, params: &CurveParams) -> Result<(Pubkey, u8), SexiCurvesError> {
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

fn load_market(account: &AccountInfo, program_id: &Pubkey) -> Result<SexiCurvesState, ProgramError> {
    if account.owner != program_id {
        return Err(SexiCurvesError::InvalidMarketState.into());
    }
    let data = account.try_borrow_data()?;
    if data.len() < 8 || data[..8] != MARKET_MAGIC {
        return Err(SexiCurvesError::InvalidMarketState.into());
    }
    SexiCurvesState::try_from_slice(&data).map_err(|_| SexiCurvesError::InvalidMarketState.into())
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
            let raw = psi::parse_instruction::<Vec<u8>>(disc, instruction_data)
                .ok_or(SexiCurvesError::BadInitData)?;
            let params = CurveParams::try_from_slice(&raw)
                .map_err(|_| SexiCurvesError::BadInitData)?;
            params.validate()?;
            if accounts.len() < init_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let (expected, _) = market_pda(program_id, &params)?;
            let state_acc = &accounts[init_accounts::MARKET_STATE];
            if state_acc.key != &expected {
                return Err(SexiCurvesError::InvalidMarketState.into());
            }
            let signer = pipeline_market_signer(program_id, state_acc.key);
            if accounts[init_accounts::MARKET_SIGNER].key != &signer {
                return Err(SexiCurvesError::InvalidMarketSigner.into());
            }
            let st = SexiCurvesState {
                magic: MARKET_MAGIC,
                market_signer: signer.to_bytes(),
                params,
                sold: 0,
                quote_reserve: 0,
            };
            let enc = borsh::to_vec(&st).map_err(|_| SexiCurvesError::BadInitData)?;
            let mut dst = state_acc.try_borrow_mut_data()?;
            if dst.len() < enc.len() {
                return Err(ProgramError::AccountDataTooSmall);
            }
            dst[..enc.len()].copy_from_slice(&enc);
            Ok(())
        }
        psi::discriminator::MARKET_INFO => {
            if accounts.len() < info_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let st = load_market(&accounts[info_accounts::MARKET_STATE], program_id)?;
            let info = MarketInfo {
                mints: vec![st.params.quote_mint, st.params.token_mint],
                vaults: vec![st.params.quote_vault, st.params.token_vault],
                supports_exact_out: false,
            };
            set_return_data(&psi::encode_market_info(&info, Some(0)));
            Ok(())
        }
        psi::discriminator::RESOLVE_ACCOUNTS => {
            let req = psi::parse_instruction::<ResolveRequest>(disc, instruction_data)
                .ok_or(SexiCurvesError::BadTradeRequest)?;
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let st = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            let prog = Pubkey::from_str_const(SEXICURVES_PROGRAM_ID).to_bytes();
            let out_vault = if req.trade.output_index == 1 {
                st.params.token_vault
            } else {
                st.params.quote_vault
            };
            let res = ResolveResult {
                accounts: vec![
                    AccountRef { address: out_vault, writable: true },
                    AccountRef { address: prog, writable: false },
                ],
                complete: true,
            };
            let enc = borsh::to_vec(&res).map_err(|_| SexiCurvesError::BadTradeRequest)?;
            set_return_data(&enc);
            Ok(())
        }
        psi::discriminator::QUOTE => {
            let req = psi::parse_instruction::<TradeRequest>(disc, instruction_data)
                .ok_or(SexiCurvesError::BadTradeRequest)?;
            if req.mode != TradeMode::ExactIn {
                return Err(SexiCurvesError::ExactOutUnsupported.into());
            }
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let st = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            let out = match (req.input_index, req.output_index) {
                (0, 1) => quote_buy_tokens(&st.params, st.sold, req.amount)?,
                (1, 0) => quote_sell_tokens(&st.params, st.sold, req.amount)?,
                _ => return Err(SexiCurvesError::InvalidDirection.into()),
            };
            let enc = borsh::to_vec(&QuoteResult {
                amount_in: req.amount,
                amount_out: out,
            })
            .map_err(|_| SexiCurvesError::BadTradeRequest)?;
            set_return_data(&enc);
            Ok(())
        }
        psi::discriminator::SWAP => {
            let req = psi::parse_instruction::<SwapRequest>(disc, instruction_data)
                .ok_or(SexiCurvesError::BadTradeRequest)?;
            if req.trade.mode != TradeMode::ExactIn {
                return Err(SexiCurvesError::ExactOutUnsupported.into());
            }
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let mut st = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            let signer = &accounts[trade_accounts::MARKET_SIGNER];
            if !signer.is_signer || signer.key.to_bytes() != st.market_signer {
                return Err(SexiCurvesError::InvalidMarketSigner.into());
            }
            let credited = psi::credited_input(req.trade.amount, 0, req.amount_sent);
            match (req.trade.input_index, req.trade.output_index) {
                (0, 1) => {
                    let out = quote_buy_tokens(&st.params, st.sold, credited)?;
                    st.sold = st.sold.saturating_add(out);
                    st.quote_reserve = st.quote_reserve.saturating_add(credited);
                }
                (1, 0) => {
                    let out = quote_sell_tokens(&st.params, st.sold, credited)?;
                    st.sold = st.sold.saturating_sub(credited);
                    st.quote_reserve = st.quote_reserve.saturating_sub(out);
                }
                _ => return Err(SexiCurvesError::InvalidDirection.into()),
            }
            let enc = borsh::to_vec(&st).map_err(|_| SexiCurvesError::InvalidMarketState)?;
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

    fn pump_params() -> CurveParams {
        CurveParams {
            quote_mint: [1u8; 32],
            token_mint: [2u8; 32],
            quote_vault: [3u8; 32],
            token_vault: [4u8; 32],
            exponent_n: 2,
            vq0: 30_000_000_000,
            virtual_v: 1_073_000_000_000_000,
            curve_s: 793_100_000_000_000,
            rungs_k: 24,
            dead_gap_bps: 50,
        }
    }

    #[test]
    fn n2_matches_pump_constant_product_exact_fixed_point() {
        let p = pump_params();
        let raised = quote_in_cumulative(&p, p.curve_s).unwrap();
        let sol = raised as f64 / 1e9;
        // Classic pump.fun curve raises ~85.005 SOL across 793.1M tokens!
        assert!((sol - 85.005).abs() < 0.05, "sol={sol}");
        let buy = quote_buy_tokens(&p, 0, 1_000_000_000).unwrap();
        let sell = quote_sell_tokens(&p, buy, buy).unwrap();
        assert!(sell <= 1_000_000_000 && sell > 999_999_000);
    }

    #[test]
    fn exponent_bounds_and_rung_width() {
        let mut p = pump_params();
        p.exponent_n = 1;
        assert_eq!(p.validate().unwrap_err(), SexiCurvesError::InvalidCurveParams);
        p.exponent_n = 10;
        assert_eq!(p.validate().unwrap_err(), SexiCurvesError::InvalidCurveParams);
        p.exponent_n = 5;
        assert!(p.validate().is_ok());
        assert!(p.rung_width() > 0);
    }
}
