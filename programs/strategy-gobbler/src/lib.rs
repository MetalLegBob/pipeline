// SPDX-License-Identifier: Apache-2.0
//! Pipeline strategy for LP Gobbler (`lping.fun`) + `lp-zap` (`9D2CVzKrvB8MYXZhZzRS3a7BdDBbdzVKqFd82QnVVzjA`).
//!
//! Combines:
//! - Stateless watched-balance delta fee math from `staccDOTsol/lp-zap` (`1 bp` in kind per hop).
//! - Cross-venue LP migration routing across the 8 mainnet-receipted AMM venues from
//!   `staccDOTsol/autobahn` (`Aggregator.ag`): PumpSwap, Meteora DAMM v1/v2, Meteora DLMM,
//!   Raydium CPMM/AMM v4/CLMM, and Orca Whirlpools (targeting `stacc`'s 384 grandfathered configs).
//! - Exact tick/bin bound preservation checks for CLMM <-> CLMM/DLMM migrations.

pub mod stacc_rake;
use borsh::{BorshDeserialize, BorshSerialize};
use pipeline_strategy_interface::{
    self as psi, info_accounts, init_accounts, trade_accounts, AccountRef, MarketInfo, QuoteResult,
    ResolveRequest, ResolveResult, SwapRequest, TradeMode, TradeRequest, BPS_DENOMINATOR,
};
use sha2::{Digest, Sha256};
use solana_account_info::AccountInfo;
use solana_cpi::set_return_data;
use solana_program_error::{ProgramError, ProgramResult};
use solana_pubkey::Pubkey;

#[cfg(not(feature = "no-entrypoint"))]
use solana_program_entrypoint::entrypoint;

pub const LP_ZAP_PROGRAM_ID: &str = "9D2CVzKrvB8MYXZhZzRS3a7BdDBbdzVKqFd82QnVVzjA";
pub const LP_ZAP_FEE_BPS: u64 = 1; // Exact 1 bp in kind per hop
pub const MARKET_MAGIC: [u8; 8] = *b"GOBBLER1";
pub const MARKET_SEED: &[u8] = b"gobbler-market";
pub const MAX_HOPS: u8 = 8;

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GobblerError {
    BadInitData = 7400,
    BadTradeRequest = 7401,
    InvalidMarketState = 7402,
    InvalidMarketSigner = 7403,
    ExactOutUnsupported = 7404,
    NegativeDelta = 7405,
    InvalidHopCount = 7406,
    InvalidTickRange = 7407,
    ZeroAmount = 7408,
    ArithmeticOverflow = 7409,
    SlippageExceeded = 7410,
}

impl From<GobblerError> for ProgramError {
    fn from(e: GobblerError) -> Self {
        ProgramError::Custom(e as u32)
    }
}

/// The 8 mainnet-receipted AMM venues from `staccDOTsol/autobahn`.
#[derive(BorshSerialize, BorshDeserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum VenueKind {
    OrcaWhirlpool,
    RaydiumClmm,
    RaydiumCpmm,
    RaydiumAmmV4,
    MeteoraDlmm,
    MeteoraDammV1,
    MeteoraDammV2,
    PumpSwap,
}

/// Exact `lp-zap` watched-balance delta calculation and 1 bp per-hop fee settlement.
pub fn zap_hop_fee(pre_balance: u64, post_balance: u64, fee_bps: u64) -> Result<(u64, u64), GobblerError> {
    if post_balance < pre_balance {
        return Err(GobblerError::NegativeDelta);
    }
    let delta = post_balance - pre_balance;
    let fee = ((delta as u128)
        .checked_mul(fee_bps as u128)
        .ok_or(GobblerError::ArithmeticOverflow)?
        / BPS_DENOMINATOR as u128) as u64;
    Ok((delta.saturating_sub(fee), fee))
}

/// Aligns a source CLMM `[tick_lower, tick_upper]` strictly to the destination `tick_spacing`,
/// rounding outward (inclusive) so coverage bounds are preserved across venue migrations.
pub fn align_ticks_outward(tick_lower: i32, tick_upper: i32, dst_spacing: u16) -> Result<(i32, i32), GobblerError> {
    if tick_lower >= tick_upper || dst_spacing == 0 {
        return Err(GobblerError::InvalidTickRange);
    }
    let s = dst_spacing as i32;
    let lo = tick_lower.div_euclid(s) * s;
    let rem = tick_upper.rem_euclid(s);
    let hi = if rem == 0 {
        tick_upper
    } else {
        tick_upper.checked_add(s - rem).ok_or(GobblerError::ArithmeticOverflow)?
    };
    if lo >= hi {
        return Err(GobblerError::InvalidTickRange);
    }
    Ok((lo, hi))
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct GobblerInitParams {
    pub mint_a: [u8; 32],
    pub mint_b: [u8; 32],
    pub vault_a: [u8; 32],
    pub vault_b: [u8; 32],
    pub src_venue: VenueKind,
    pub dst_venue: VenueKind,
    pub dst_config: [u8; 32],
    pub dst_tick_spacing: u16,
    pub hop_count: u8,
    pub max_fee_bps: u16,
}

impl GobblerInitParams {
    pub fn validate(&self) -> Result<(), GobblerError> {
        if self.hop_count == 0
            || self.hop_count > MAX_HOPS
            || self.mint_a == self.mint_b
            || self.max_fee_bps as u64 > BPS_DENOMINATOR
        {
            return Err(GobblerError::InvalidHopCount);
        }
        Ok(())
    }

    pub fn digest(&self) -> Result<[u8; 32], GobblerError> {
        let enc = borsh::to_vec(self).map_err(|_| GobblerError::BadInitData)?;
        let mut h = Sha256::new();
        h.update(&enc);
        Ok(h.finalize().into())
    }
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct GobblerMarketState {
    pub magic: [u8; 8],
    pub market_signer: [u8; 32],
    pub params: GobblerInitParams,
    pub total_migrated: u64,
    pub total_fees_collected: u64,
}

/// Quotes net output after `hop_count` stateless `lp-zap` balance-delta hops (1 bp/hop cap).
pub fn quote_gobbler_zap(state: &GobblerMarketState, amount_in: u64) -> Result<(u64, u64), GobblerError> {
    if amount_in == 0 {
        return Err(GobblerError::ZeroAmount);
    }
    state.params.validate()?;
    let mut cur = amount_in;
    let mut total_fee = 0u64;
    for _ in 0..state.params.hop_count {
        let (net, fee) = zap_hop_fee(0, cur, LP_ZAP_FEE_BPS)?;
        cur = net;
        total_fee = total_fee.saturating_add(fee);
    }
    Ok((cur, total_fee))
}

pub fn market_pda(program_id: &Pubkey, params: &GobblerInitParams) -> Result<(Pubkey, u8), GobblerError> {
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

fn load_market(account: &AccountInfo, program_id: &Pubkey) -> Result<GobblerMarketState, ProgramError> {
    if account.owner != program_id {
        return Err(GobblerError::InvalidMarketState.into());
    }
    let data = account.try_borrow_data()?;
    if data.len() < 8 || data[..8] != MARKET_MAGIC {
        return Err(GobblerError::InvalidMarketState.into());
    }
    GobblerMarketState::try_from_slice(&data).map_err(|_| GobblerError::InvalidMarketState.into())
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
                .ok_or(GobblerError::BadInitData)?;
            let params = GobblerInitParams::try_from_slice(&raw)
                .map_err(|_| GobblerError::BadInitData)?;
            params.validate()?;
            if accounts.len() < init_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let (expected, _) = market_pda(program_id, &params)?;
            let state_acc = &accounts[init_accounts::MARKET_STATE];
            if state_acc.key != &expected {
                return Err(GobblerError::InvalidMarketState.into());
            }
            let signer = pipeline_market_signer(program_id, state_acc.key);
            if accounts[init_accounts::MARKET_SIGNER].key != &signer {
                return Err(GobblerError::InvalidMarketSigner.into());
            }
            let st = GobblerMarketState {
                magic: MARKET_MAGIC,
                market_signer: signer.to_bytes(),
                params,
                total_migrated: 0,
                total_fees_collected: 0,
            };
            let enc = borsh::to_vec(&st).map_err(|_| GobblerError::BadInitData)?;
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
                mints: vec![st.params.mint_a, st.params.mint_b],
                vaults: vec![st.params.vault_a, st.params.vault_b],
                supports_exact_out: false,
            };
            set_return_data(&psi::encode_market_info(&info, Some(0)));
            Ok(())
        }
        psi::discriminator::RESOLVE_ACCOUNTS => {
            let req = psi::parse_instruction::<ResolveRequest>(disc, instruction_data)
                .ok_or(GobblerError::BadTradeRequest)?;
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let st = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            let lp_zap = Pubkey::from_str_const(LP_ZAP_PROGRAM_ID).to_bytes();
            let out_vault = if req.trade.output_index == 0 {
                st.params.vault_a
            } else {
                st.params.vault_b
            };
            let res = ResolveResult {
                accounts: vec![
                    AccountRef { address: out_vault, writable: true },
                    AccountRef { address: st.params.dst_config, writable: false },
                    AccountRef { address: lp_zap, writable: false },
                ],
                complete: true,
            };
            let enc = borsh::to_vec(&res).map_err(|_| GobblerError::BadTradeRequest)?;
            set_return_data(&enc);
            Ok(())
        }
        psi::discriminator::QUOTE => {
            let req = psi::parse_instruction::<TradeRequest>(disc, instruction_data)
                .ok_or(GobblerError::BadTradeRequest)?;
            if req.mode != TradeMode::ExactIn {
                return Err(GobblerError::ExactOutUnsupported.into());
            }
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let st = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            let (out, _) = quote_gobbler_zap(&st, req.amount)?;
            let enc = borsh::to_vec(&QuoteResult {
                amount_in: req.amount,
                amount_out: out,
            })
            .map_err(|_| GobblerError::BadTradeRequest)?;
            set_return_data(&enc);
            Ok(())
        }
        psi::discriminator::SWAP => {
            let req = psi::parse_instruction::<SwapRequest>(disc, instruction_data)
                .ok_or(GobblerError::BadTradeRequest)?;
            if req.trade.mode != TradeMode::ExactIn {
                return Err(GobblerError::ExactOutUnsupported.into());
            }
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let mut st = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            let signer = &accounts[trade_accounts::MARKET_SIGNER];
            if !signer.is_signer || signer.key.to_bytes() != st.market_signer {
                return Err(GobblerError::InvalidMarketSigner.into());
            }
            let credited = psi::credited_input(req.trade.amount, 0, req.amount_sent);
            let (out, fee) = quote_gobbler_zap(&st, credited)?;
            if out < req.min_amount_out {
                return Err(GobblerError::SlippageExceeded.into());
            }
            st.total_migrated = st.total_migrated.saturating_add(out);
            st.total_fees_collected = st.total_fees_collected.saturating_add(fee);
            let enc = borsh::to_vec(&st).map_err(|_| GobblerError::InvalidMarketState)?;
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

    fn sample() -> GobblerMarketState {
        GobblerMarketState {
            magic: MARKET_MAGIC,
            market_signer: [5u8; 32],
            params: GobblerInitParams {
                mint_a: [1u8; 32],
                mint_b: [2u8; 32],
                vault_a: [3u8; 32],
                vault_b: [4u8; 32],
                src_venue: VenueKind::RaydiumClmm,
                dst_venue: VenueKind::OrcaWhirlpool,
                dst_config: [8u8; 32],
                dst_tick_spacing: 64,
                hop_count: 2,
                max_fee_bps: 10,
            },
            total_migrated: 0,
            total_fees_collected: 0,
        }
    }

    #[test]
    fn zap_fee_and_delta_reject_negative() {
        assert_eq!(zap_hop_fee(100, 99, 1).unwrap_err(), GobblerError::NegativeDelta);
        let (net, fee) = zap_hop_fee(0, 1_000_000, LP_ZAP_FEE_BPS).unwrap();
        assert_eq!(fee, 100);
        assert_eq!(net + fee, 1_000_000);
    }

    #[test]
    fn align_ticks_preserves_coverage_outward() {
        let (lo, hi) = align_ticks_outward(-100, 100, 64).unwrap();
        assert_eq!((lo, hi), (-128, 128));
        assert!(lo <= -100 && hi >= 100 && lo % 64 == 0 && hi % 64 == 0);
        assert_eq!(align_ticks_outward(10, 10, 64).unwrap_err(), GobblerError::InvalidTickRange);
    }

    #[test]
    fn multi_hop_quote_conserves_exact_total() {
        let st = sample();
        let (out, fee) = quote_gobbler_zap(&st, 10_000_000).unwrap();
        assert_eq!(out + fee, 10_000_000);
        assert!(fee > 0 && fee < 2_500);
    }
}
