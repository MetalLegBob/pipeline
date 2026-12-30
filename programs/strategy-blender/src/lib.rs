// SPDX-License-Identifier: Apache-2.0
//! Pipeline strategy for BlenderVaults (`8gyrzc...8XXQ`, `9ENg28...43k7`, `55U6wi...Kwen`)
//! and `delta-LP` tokenized delta-neutral vaults on Solana.
//!
//! Implements the exact master hedge split from `staccDOTsol/blender-vaults`:
//! - Cash-and-Carry (`w_b = 1`): `f_spot = L / (L + 1)`, `f_perp = 1 / (L + 1)`.
//! - CPMM / CLMM Delta-Neutral LP (`w_b in [0, BPS]`): `f_LP = L / (L + w_b)`, `f_perp = w_b / (L + w_b)`.
//! - Holder-protective NAV share mint/redeem (`floor(net_in * supply / nav)`).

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

pub const BLENDER_VAULTS_ID: &str = "8gyrzcYivmXj4itFgTTbXbdnusVUQRQ6AyqhQvqo8XXQ";
pub const BLENDER_VENUE_ID: &str = "9ENg28pf5XrzQb9syLZyb9VWmUT4widnNyR3aaCN43k7";
pub const BLENDER_BINARY_ID: &str = "55U6wiXKCSjh8YzN1hmcaag2cEmRKW7NXGVpC15dKwen";
pub const MARKET_MAGIC: [u8; 8] = *b"BLENDRV1";
pub const MARKET_SEED: &[u8] = b"blender-market";
pub const MAX_LEVERAGE_BPS: u32 = 200_000; // 20x cap
pub const MAX_HEDGE_FEE_BPS: u16 = 500;

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlenderError {
    BadInitData = 7600,
    BadTradeRequest = 7601,
    InvalidMarketState = 7602,
    InvalidMarketSigner = 7603,
    InvalidParams = 7604,
    ExactOutUnsupported = 7605,
    InvalidDirection = 7606,
    ZeroAmount = 7607,
    ZeroQuoteOutput = 7608,
    InsufficientNav = 7609,
    ArithmeticOverflow = 7610,
}

impl From<BlenderError> for ProgramError {
    fn from(e: BlenderError) -> Self {
        ProgramError::Custom(e as u32)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeltaNeutralSplit {
    pub lp_bps: u16,
    pub perp_bps: u16,
}

/// Exact conserved split `f_LP = L / (L + w_b)`, `f_perp = w_b / (L + w_b)`.
/// `leverage_bps`: `10_000` = 1x, `30_000` = 3x. `base_weight_bps`: `10_000` = spot, `5_000` = CPMM.
pub fn delta_neutral_split(leverage_bps: u32, base_weight_bps: u16) -> Result<DeltaNeutralSplit, BlenderError> {
    if leverage_bps == 0
        || leverage_bps > MAX_LEVERAGE_BPS
        || base_weight_bps as u64 > BPS_DENOMINATOR
    {
        return Err(BlenderError::InvalidParams);
    }
    let den = (leverage_bps as u128)
        .checked_add(base_weight_bps as u128)
        .ok_or(BlenderError::ArithmeticOverflow)?;
    let lp_bps = ((leverage_bps as u128)
        .checked_mul(BPS_DENOMINATOR as u128)
        .ok_or(BlenderError::ArithmeticOverflow)?
        / den) as u16;
    let perp_bps = (BPS_DENOMINATOR as u16).saturating_sub(lp_bps);
    Ok(DeltaNeutralSplit { lp_bps, perp_bps })
}

pub fn mul_div_floor(a: u64, b: u64, den: u64) -> Result<u64, BlenderError> {
    if den == 0 {
        return Err(BlenderError::InsufficientNav);
    }
    let v = (a as u128)
        .checked_mul(b as u128)
        .ok_or(BlenderError::ArithmeticOverflow)?
        / (den as u128);
    u64::try_from(v).map_err(|_| BlenderError::ArithmeticOverflow)
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlenderInitParams {
    pub quote_mint: [u8; 32],
    pub share_mint: [u8; 32],
    pub quote_vault: [u8; 32],
    pub share_vault: [u8; 32],
    pub leverage_bps: u32,
    pub base_weight_bps: u16,
    pub entry_fee_bps: u16,
    pub exit_fee_bps: u16,
    pub binary_hedge_enabled: bool,
}

impl BlenderInitParams {
    pub fn validate(&self) -> Result<(), BlenderError> {
        if self.quote_mint == self.share_mint
            || self.entry_fee_bps > MAX_HEDGE_FEE_BPS
            || self.exit_fee_bps > MAX_HEDGE_FEE_BPS
        {
            return Err(BlenderError::InvalidParams);
        }
        let _ = delta_neutral_split(self.leverage_bps, self.base_weight_bps)?;
        Ok(())
    }

    pub fn digest(&self) -> Result<[u8; 32], BlenderError> {
        let enc = borsh::to_vec(self).map_err(|_| BlenderError::BadInitData)?;
        let mut h = Sha256::new();
        h.update(&enc);
        Ok(h.finalize().into())
    }
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct BlenderMarketState {
    pub magic: [u8; 8],
    pub market_signer: [u8; 32],
    pub params: BlenderInitParams,
    pub total_nav_quote: u64,
    pub share_supply: u64,
    pub last_sync_slot: u64,
}

pub fn quote_blender(
    st: &BlenderMarketState,
    in_idx: u8,
    out_idx: u8,
    amount_in: u64,
) -> Result<(u64, u64, u64), BlenderError> {
    if amount_in == 0 {
        return Err(BlenderError::ZeroAmount);
    }
    st.params.validate()?;
    match (in_idx, out_idx) {
        // Deposit quote -> mint vault shares (bVAULT / bSHORT-Lx / bLONG-Lx)
        (0, 1) => {
            let fee = ((amount_in as u128 * st.params.entry_fee_bps as u128)
                .div_ceil(BPS_DENOMINATOR as u128)) as u64;
            let net = amount_in.saturating_sub(fee);
            let shares = if st.share_supply == 0 || st.total_nav_quote == 0 {
                net
            } else {
                mul_div_floor(net, st.share_supply, st.total_nav_quote)?
            };
            if shares == 0 {
                return Err(BlenderError::ZeroQuoteOutput);
            }
            let next_nav = st.total_nav_quote.checked_add(amount_in).ok_or(BlenderError::ArithmeticOverflow)?;
            let next_sup = st.share_supply.checked_add(shares).ok_or(BlenderError::ArithmeticOverflow)?;
            Ok((shares, next_nav, next_sup))
        }
        // Redeem vault shares -> quote
        (1, 0) => {
            if st.share_supply == 0 || st.total_nav_quote == 0 || amount_in > st.share_supply {
                return Err(BlenderError::InsufficientNav);
            }
            let gross_out = mul_div_floor(amount_in, st.total_nav_quote, st.share_supply)?;
            let fee = ((gross_out as u128 * st.params.exit_fee_bps as u128)
                .div_ceil(BPS_DENOMINATOR as u128)) as u64;
            let out = gross_out.saturating_sub(fee);
            if out == 0 {
                return Err(BlenderError::ZeroQuoteOutput);
            }
            let next_nav = st.total_nav_quote.checked_sub(out).ok_or(BlenderError::InsufficientNav)?;
            let next_sup = st.share_supply.checked_sub(amount_in).ok_or(BlenderError::InsufficientNav)?;
            Ok((out, next_nav, next_sup))
        }
        _ => Err(BlenderError::InvalidDirection),
    }
}

pub fn market_pda(program_id: &Pubkey, params: &BlenderInitParams) -> Result<(Pubkey, u8), BlenderError> {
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

fn load_market(account: &AccountInfo, program_id: &Pubkey) -> Result<BlenderMarketState, ProgramError> {
    if account.owner != program_id {
        return Err(BlenderError::InvalidMarketState.into());
    }
    let data = account.try_borrow_data()?;
    if data.len() < 8 || data[..8] != MARKET_MAGIC {
        return Err(BlenderError::InvalidMarketState.into());
    }
    BlenderMarketState::try_from_slice(&data).map_err(|_| BlenderError::InvalidMarketState.into())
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
                .ok_or(BlenderError::BadInitData)?;
            let params = BlenderInitParams::try_from_slice(&raw)
                .map_err(|_| BlenderError::BadInitData)?;
            params.validate()?;
            if accounts.len() < init_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let (expected, _) = market_pda(program_id, &params)?;
            let state_acc = &accounts[init_accounts::MARKET_STATE];
            if state_acc.key != &expected {
                return Err(BlenderError::InvalidMarketState.into());
            }
            let signer = pipeline_market_signer(program_id, state_acc.key);
            if accounts[init_accounts::MARKET_SIGNER].key != &signer {
                return Err(BlenderError::InvalidMarketSigner.into());
            }
            let st = BlenderMarketState {
                magic: MARKET_MAGIC,
                market_signer: signer.to_bytes(),
                params,
                total_nav_quote: 0,
                share_supply: 0,
                last_sync_slot: 0,
            };
            let enc = borsh::to_vec(&st).map_err(|_| BlenderError::BadInitData)?;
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
                mints: vec![st.params.quote_mint, st.params.share_mint],
                vaults: vec![st.params.quote_vault, st.params.share_vault],
                supports_exact_out: false,
            };
            set_return_data(&psi::encode_market_info(&info, Some(0)));
            Ok(())
        }
        psi::discriminator::RESOLVE_ACCOUNTS => {
            let req = psi::parse_instruction::<ResolveRequest>(disc, instruction_data)
                .ok_or(BlenderError::BadTradeRequest)?;
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let st = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            let out_vault = if req.trade.output_index == 1 {
                st.params.share_vault
            } else {
                st.params.quote_vault
            };
            let mut accs = vec![
                AccountRef { address: out_vault, writable: true },
                AccountRef { address: Pubkey::from_str_const(BLENDER_VAULTS_ID).to_bytes(), writable: false },
                AccountRef { address: Pubkey::from_str_const(BLENDER_VENUE_ID).to_bytes(), writable: false },
            ];
            if st.params.binary_hedge_enabled {
                accs.push(AccountRef {
                    address: Pubkey::from_str_const(BLENDER_BINARY_ID).to_bytes(),
                    writable: false,
                });
            }
            let enc = borsh::to_vec(&ResolveResult { accounts: accs, complete: true })
                .map_err(|_| BlenderError::BadTradeRequest)?;
            set_return_data(&enc);
            Ok(())
        }
        psi::discriminator::QUOTE => {
            let req = psi::parse_instruction::<TradeRequest>(disc, instruction_data)
                .ok_or(BlenderError::BadTradeRequest)?;
            if req.mode != TradeMode::ExactIn {
                return Err(BlenderError::ExactOutUnsupported.into());
            }
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let st = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            let (out, _, _) = quote_blender(&st, req.input_index, req.output_index, req.amount)?;
            let enc = borsh::to_vec(&QuoteResult { amount_in: req.amount, amount_out: out })
                .map_err(|_| BlenderError::BadTradeRequest)?;
            set_return_data(&enc);
            Ok(())
        }
        psi::discriminator::SWAP => {
            let req = psi::parse_instruction::<SwapRequest>(disc, instruction_data)
                .ok_or(BlenderError::BadTradeRequest)?;
            if req.trade.mode != TradeMode::ExactIn {
                return Err(BlenderError::ExactOutUnsupported.into());
            }
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let mut st = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            let signer = &accounts[trade_accounts::MARKET_SIGNER];
            if !signer.is_signer || signer.key.to_bytes() != st.market_signer {
                return Err(BlenderError::InvalidMarketSigner.into());
            }
            let credited = psi::credited_input(req.trade.amount, 0, req.amount_sent);
            let (_, next_nav, next_sup) =
                quote_blender(&st, req.trade.input_index, req.trade.output_index, credited)?;
            st.total_nav_quote = next_nav;
            st.share_supply = next_sup;
            let enc = borsh::to_vec(&st).map_err(|_| BlenderError::InvalidMarketState)?;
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

    #[test]
    fn master_split_conserved_spot_and_cpmm() {
        let cc = delta_neutral_split(30_000, 10_000).unwrap(); // 3x cash-and-carry -> 75/25
        assert_eq!((cc.lp_bps, cc.perp_bps), (7_500, 2_500));
        assert_eq!(cc.lp_bps + cc.perp_bps, 10_000);
        let cpmm = delta_neutral_split(20_000, 5_000).unwrap(); // 2x CPMM (w_b=0.5) -> 80/20
        assert_eq!((cpmm.lp_bps, cpmm.perp_bps), (8_000, 2_000));
    }

    #[test]
    fn nav_share_roundtrip_protects_holders() {
        let st = BlenderMarketState {
            magic: MARKET_MAGIC,
            market_signer: [3u8; 32],
            params: BlenderInitParams {
                quote_mint: [1u8; 32],
                share_mint: [2u8; 32],
                quote_vault: [4u8; 32],
                share_vault: [5u8; 32],
                leverage_bps: 30_000,
                base_weight_bps: 5_000,
                entry_fee_bps: 10,
                exit_fee_bps: 10,
                binary_hedge_enabled: true,
            },
            total_nav_quote: 10_000_000,
            share_supply: 9_000_000,
            last_sync_slot: 100,
        };
        let (shares, nav1, sup1) = quote_blender(&st, 0, 1, 1_000_000).unwrap();
        assert!((nav1 as u128 * st.share_supply as u128) >= (st.total_nav_quote as u128 * sup1 as u128));
        let mut st2 = st;
        st2.total_nav_quote = nav1;
        st2.share_supply = sup1;
        let (out, _, _) = quote_blender(&st2, 1, 0, shares).unwrap();
        assert!(out < 1_000_000);
    }
}
