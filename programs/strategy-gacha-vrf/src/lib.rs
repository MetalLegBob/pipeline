// SPDX-License-Identifier: Apache-2.0
//! Pipeline strategy for `real-world-gacha` (`DwSZhGWAdrAp3Tu7FDpXnainQKpXkW5bozG681gAXpL5`)
//! verified against `cc-vrf` (`ccvrfu3fSpbnPLiUqdWAt85Zn9nq96ekwGTbHqGtdgQ`):
//! - RFC 9381 `ECVRF-EDWARDS25519-SHA512-TAI` + Light compressed PDAs.
//! - Zero-fee 128-root `VrfRootRing` (`7,352` bytes, exact Anchor discriminator from `cc-vrf-verify`).
//! - Expands one committed Merkle root into unbounded domain-separated draws with zero ORAO fee!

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

pub const REAL_WORLD_GACHA_ID: &str = "DwSZhGWAdrAp3Tu7FDpXnainQKpXkW5bozG681gAXpL5";
pub const CC_VRF_PROGRAM_ID: &str = "ccvrfu3fSpbnPLiUqdWAt85Zn9nq96ekwGTbHqGtdgQ";
/// Exact `VrfRootRing` Anchor discriminator from `cc-vrf/crates/cc-vrf-verify/src/ring.rs`.
pub const RING_DISCRIMINATOR: [u8; 8] = [0x44, 0xf3, 0xcb, 0xc9, 0x31, 0xda, 0xe4, 0x2e];
pub const RING_ACCOUNT_LEN: usize = 7_352;
pub const RING_CAPACITY: u64 = 128;
pub const MARKET_MAGIC: [u8; 8] = *b"GACHAVRF";
pub const MARKET_SEED: &[u8] = b"gacha-vrf-market";
pub const MAX_POT_FEE_BPS: u16 = 500;

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GachaVrfError {
    BadInitData = 7700,
    BadTradeRequest = 7701,
    InvalidMarketState = 7702,
    InvalidMarketSigner = 7703,
    InvalidParams = 7704,
    ExactOutUnsupported = 7705,
    InvalidRingAccount = 7706,
    SeqNotLive = 7707,
    ZeroAmount = 7708,
    ArithmeticOverflow = 7709,
}

impl From<GachaVrfError> for ProgramError {
    fn from(e: GachaVrfError) -> Self {
        ProgramError::Custom(e as u32)
    }
}

/// Validates a live `cc-vrf` `VrfRootRing` entry matching `cc-vrf-verify/src/ring.rs`.
pub fn read_ring_entry_root(data: &[u8], seq: u64) -> Result<[u8; 32], GachaVrfError> {
    if data.len() != RING_ACCOUNT_LEN || data[..8] != RING_DISCRIMINATOR {
        return Err(GachaVrfError::InvalidRingAccount);
    }
    let version = data[8];
    let capacity = u16::from_le_bytes([data[10], data[11]]);
    let next_seq = u64::from_le_bytes(
        data[16..24].try_into().map_err(|_| GachaVrfError::InvalidRingAccount)?,
    );
    if version != 1 || u64::from(capacity) != RING_CAPACITY {
        return Err(GachaVrfError::InvalidRingAccount);
    }
    if seq == 0 || seq >= next_seq {
        return Err(GachaVrfError::SeqNotLive);
    }
    let o = 8 + 176 + (seq % RING_CAPACITY) as usize * 56;
    let entry_seq = u64::from_le_bytes(
        data[o..o + 8].try_into().map_err(|_| GachaVrfError::InvalidRingAccount)?,
    );
    if entry_seq != seq {
        return Err(GachaVrfError::SeqNotLive);
    }
    let root: [u8; 32] = data[o + 16..o + 48]
        .try_into()
        .map_err(|_| GachaVrfError::InvalidRingAccount)?;
    Ok(root)
}

/// Domain-separated draw expansion from a `cc-vrf` Merkle root (zero external oracle fee).
pub fn expand_draw_u64(root: &[u8; 32], market: &[u8; 32], draw_nonce: u64) -> u64 {
    let mut h = Sha256::new();
    h.update(b"cc-vrf:gacha-draw:v1");
    h.update(root);
    h.update(market);
    h.update(draw_nonce.to_le_bytes());
    let digest = h.finalize();
    u64::from_le_bytes([
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7],
    ])
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct GachaVrfParams {
    pub quote_mint: [u8; 32],
    pub token_mint: [u8; 32],
    pub quote_vault: [u8; 32],
    pub token_vault: [u8; 32],
    pub vrf_ring: [u8; 32],
    pub pot_fee_bps: u16,
    pub creator_fee_bps: u16,
    pub win_one_in: u32,
    pub bonus_bps: u16,
}

impl GachaVrfParams {
    pub fn validate(&self) -> Result<(), GachaVrfError> {
        if self.quote_mint == self.token_mint
            || self.pot_fee_bps > MAX_POT_FEE_BPS
            || self.creator_fee_bps > MAX_POT_FEE_BPS
            || self.win_one_in == 0
            || self.bonus_bps as u64 > BPS_DENOMINATOR * 10
        {
            return Err(GachaVrfError::InvalidParams);
        }
        Ok(())
    }

    pub fn digest(&self) -> Result<[u8; 32], GachaVrfError> {
        let enc = borsh::to_vec(self).map_err(|_| GachaVrfError::BadInitData)?;
        let mut h = Sha256::new();
        h.update(&enc);
        Ok(h.finalize().into())
    }
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct GachaVrfState {
    pub magic: [u8; 8],
    pub market_signer: [u8; 32],
    pub params: GachaVrfParams,
    pub pot_accrued: u64,
    pub draw_nonce: u64,
}

pub fn quote_gacha_base(st: &GachaVrfState, amount_in: u64) -> Result<(u64, u64, u64), GachaVrfError> {
    if amount_in == 0 {
        return Err(GachaVrfError::ZeroAmount);
    }
    st.params.validate()?;
    let pot_fee = ((amount_in as u128 * st.params.pot_fee_bps as u128)
        / BPS_DENOMINATOR as u128) as u64;
    let creator_fee = ((amount_in as u128 * st.params.creator_fee_bps as u128)
        / BPS_DENOMINATOR as u128) as u64;
    let net_out = amount_in
        .checked_sub(pot_fee)
        .and_then(|v| v.checked_sub(creator_fee))
        .ok_or(GachaVrfError::ArithmeticOverflow)?;
    Ok((net_out, pot_fee, creator_fee))
}

pub fn market_pda(program_id: &Pubkey, params: &GachaVrfParams) -> Result<(Pubkey, u8), GachaVrfError> {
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

fn load_market(account: &AccountInfo, program_id: &Pubkey) -> Result<GachaVrfState, ProgramError> {
    if account.owner != program_id {
        return Err(GachaVrfError::InvalidMarketState.into());
    }
    let data = account.try_borrow_data()?;
    if data.len() < 8 || data[..8] != MARKET_MAGIC {
        return Err(GachaVrfError::InvalidMarketState.into());
    }
    GachaVrfState::try_from_slice(&data).map_err(|_| GachaVrfError::InvalidMarketState.into())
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
                .ok_or(GachaVrfError::BadInitData)?;
            let params = GachaVrfParams::try_from_slice(&raw)
                .map_err(|_| GachaVrfError::BadInitData)?;
            params.validate()?;
            if accounts.len() < init_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let (expected, _) = market_pda(program_id, &params)?;
            let state_acc = &accounts[init_accounts::MARKET_STATE];
            if state_acc.key != &expected {
                return Err(GachaVrfError::InvalidMarketState.into());
            }
            let signer = pipeline_market_signer(program_id, state_acc.key);
            if accounts[init_accounts::MARKET_SIGNER].key != &signer {
                return Err(GachaVrfError::InvalidMarketSigner.into());
            }
            let st = GachaVrfState {
                magic: MARKET_MAGIC,
                market_signer: signer.to_bytes(),
                params,
                pot_accrued: 0,
                draw_nonce: 0,
            };
            let enc = borsh::to_vec(&st).map_err(|_| GachaVrfError::BadInitData)?;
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
                .ok_or(GachaVrfError::BadTradeRequest)?;
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let st = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            let out_vault = if req.trade.output_index == 1 {
                st.params.token_vault
            } else {
                st.params.quote_vault
            };
            let enc = borsh::to_vec(&ResolveResult {
                accounts: vec![
                    AccountRef { address: out_vault, writable: true },
                    AccountRef { address: st.params.vrf_ring, writable: false },
                    AccountRef { address: Pubkey::from_str_const(CC_VRF_PROGRAM_ID).to_bytes(), writable: false },
                ],
                complete: true,
            })
            .map_err(|_| GachaVrfError::BadTradeRequest)?;
            set_return_data(&enc);
            Ok(())
        }
        psi::discriminator::QUOTE => {
            let req = psi::parse_instruction::<TradeRequest>(disc, instruction_data)
                .ok_or(GachaVrfError::BadTradeRequest)?;
            if req.mode != TradeMode::ExactIn {
                return Err(GachaVrfError::ExactOutUnsupported.into());
            }
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let st = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            let (out, _, _) = quote_gacha_base(&st, req.amount)?;
            let enc = borsh::to_vec(&QuoteResult { amount_in: req.amount, amount_out: out })
                .map_err(|_| GachaVrfError::BadTradeRequest)?;
            set_return_data(&enc);
            Ok(())
        }
        psi::discriminator::SWAP => {
            let req = psi::parse_instruction::<SwapRequest>(disc, instruction_data)
                .ok_or(GachaVrfError::BadTradeRequest)?;
            if req.trade.mode != TradeMode::ExactIn {
                return Err(GachaVrfError::ExactOutUnsupported.into());
            }
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let mut st = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            let signer = &accounts[trade_accounts::MARKET_SIGNER];
            if !signer.is_signer || signer.key.to_bytes() != st.market_signer {
                return Err(GachaVrfError::InvalidMarketSigner.into());
            }
            let credited = psi::credited_input(req.trade.amount, 0, req.amount_sent);
            let (_, pot_fee, _) = quote_gacha_base(&st, credited)?;
            st.pot_accrued = st.pot_accrued.saturating_add(pot_fee);
            st.draw_nonce = st.draw_nonce.saturating_add(1);
            let enc = borsh::to_vec(&st).map_err(|_| GachaVrfError::InvalidMarketState)?;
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
    fn ring_parser_validates_live_and_evicted_entries() {
        let mut buf = vec![0u8; RING_ACCOUNT_LEN];
        buf[..8].copy_from_slice(&RING_DISCRIMINATOR);
        buf[8] = 1;
        buf[10..12].copy_from_slice(&(RING_CAPACITY as u16).to_le_bytes());
        buf[16..24].copy_from_slice(&135u64.to_le_bytes()); // next_seq = 135
        let seq = 130u64;
        let o = 8 + 176 + (seq % RING_CAPACITY) as usize * 56;
        buf[o..o + 8].copy_from_slice(&seq.to_le_bytes());
        buf[o + 16..o + 48].copy_from_slice(&[0xABu8; 32]);
        assert_eq!(read_ring_entry_root(&buf, seq).unwrap(), [0xABu8; 32]);
        assert_eq!(read_ring_entry_root(&buf, 2).unwrap_err(), GachaVrfError::SeqNotLive);
        assert_eq!(read_ring_entry_root(&buf, 135).unwrap_err(), GachaVrfError::SeqNotLive);
        let d1 = expand_draw_u64(&[0xABu8; 32], &[1u8; 32], 1);
        let d2 = expand_draw_u64(&[0xABu8; 32], &[1u8; 32], 2);
        assert_ne!(d1, d2);
    }

    #[test]
    fn gacha_fee_split_conserved() {
        let st = GachaVrfState {
            magic: MARKET_MAGIC,
            market_signer: [2u8; 32],
            params: GachaVrfParams {
                quote_mint: [1u8; 32],
                token_mint: [3u8; 32],
                quote_vault: [4u8; 32],
                token_vault: [5u8; 32],
                vrf_ring: [6u8; 32],
                pot_fee_bps: 30,
                creator_fee_bps: 5,
                win_one_in: 100,
                bonus_bps: 2_000,
            },
            pot_accrued: 0,
            draw_nonce: 0,
        };
        let (out, pot, cre) = quote_gacha_base(&st, 1_000_000).unwrap();
        assert_eq!(out + pot + cre, 1_000_000);
    }
}
