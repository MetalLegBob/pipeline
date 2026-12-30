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

pub const MARKET_MAGIC: [u8; 8] = *b"FOMOPPL1";
pub const MARKET_SEED: &[u8] = b"fomo-market";

pub const POT_BPS: u64 = 6_000;
pub const DIV_BPS: u64 = 3_000;
pub const REF_BPS: u64 = 500;
pub const MIN_BUY_FLOOR: u64 = 10_000;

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
    FomoMarketState::try_from_slice(&data).map_err(|_| FomoStrategyError::InvalidMarketState.into())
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
                .ok_or(FomoStrategyError::BadInitData)?;
            let params = FomoInitParams::try_from_slice(&raw)
                .map_err(|_| FomoStrategyError::BadInitData)?;
            params.validate()?;
            if accounts.len() < init_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let (expected, _) = market_pda(program_id, &params)?;
            let state_acc = &accounts[init_accounts::MARKET_STATE];
            if state_acc.key != &expected {
                return Err(FomoStrategyError::InvalidMarketState.into());
            }
            let signer = pipeline_market_signer(program_id, state_acc.key);
            if accounts[init_accounts::MARKET_SIGNER].key != &signer {
                return Err(FomoStrategyError::InvalidMarketSigner.into());
            }
            let st = FomoMarketState {
                magic: MARKET_MAGIC,
                market_signer: signer.to_bytes(),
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
            };
            let enc = borsh::to_vec(&st).map_err(|_| FomoStrategyError::BadInitData)?;
            let mut dst = state_acc.try_borrow_mut_data()?;
            if dst.len() < enc.len() {
                return Err(ProgramError::AccountDataTooSmall);
            }
            dst[..enc.len()].copy_from_slice(&enc);
            msg!("strategy-fomo3d: initialized war-of-attrition market");
            Ok(())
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
            let out = match (req.input_index, req.output_index) {
                (0, 1) => {
                    let has_ref = req.extra.first().copied().unwrap_or(0) != 0;
                    quote_fomo_buy(&st, req.amount, has_ref, st.end_ts.saturating_sub(1).max(0))?
                        .keys_minted
                }
                (1, 0) => quote_fomo_dividend_exit(&st, req.amount, 0)?,
                _ => return Err(FomoStrategyError::InvalidDirection.into()),
            };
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
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let mut st = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            let signer = &accounts[trade_accounts::MARKET_SIGNER];
            if !signer.is_signer || signer.key.to_bytes() != st.market_signer {
                return Err(FomoStrategyError::InvalidMarketSigner.into());
            }
            let credited = psi::credited_input(req.trade.amount, 0, req.amount_sent);
            if (req.trade.input_index, req.trade.output_index) != (0, 1) {
                return Err(FomoStrategyError::InvalidDirection.into());
            }
            let has_ref = req.trade.extra.first().copied().unwrap_or(0) != 0;
            let o = quote_fomo_buy(&st, credited, has_ref, st.end_ts.saturating_sub(1).max(0))?;
            // First buy has zero prior keys, so route its dividend slice straight into pot.
            let extra_pot = if st.total_keys == 0 { o.split.div } else { 0 };
            st.pot = st.pot.saturating_add(o.split.pot).saturating_add(extra_pot);
            st.creator_accrued = st.creator_accrued.saturating_add(o.split.creator);
            st.referral_accrued = st.referral_accrued.saturating_add(o.split.referral);
            st.total_keys = st.total_keys.saturating_add(o.keys_minted);
            st.acc_per_key = o.next_acc_per_key;
            st.end_ts = o.next_end_ts;
            st.record_buy = o.next_record_buy;
            if o.new_leader {
                st.leader = req.trade.trader.unwrap_or([0u8; 32]);
            }
            st.volume = st.volume.saturating_add(credited);
            st.buys = st.buys.saturating_add(1);
            let enc = borsh::to_vec(&st).map_err(|_| FomoStrategyError::InvalidMarketState)?;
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

    fn sample() -> FomoMarketState {
        FomoMarketState {
            magic: MARKET_MAGIC,
            market_signer: [9u8; 32],
            params: FomoInitParams {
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
            },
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
        }
    }

    #[test]
    fn split_is_exact_and_conserved() {
        for &amt in &[10_000u64, 10_001, 999_999, 1_000_000_000, 123_456_789_012] {
            let s_ref = split_buy(amt, true).unwrap();
            assert_eq!(s_ref.pot + s_ref.div + s_ref.referral + s_ref.creator, amt);
            let s_noref = split_buy(amt, false).unwrap();
            assert_eq!(s_noref.pot + s_noref.div + s_noref.referral + s_noref.creator, amt);
            assert_eq!(s_noref.referral, 0);
            assert_eq!(s_ref.creator + s_ref.referral, s_noref.creator);
        }
    }

    #[test]
    fn accumulator_and_clock_extension_match_fomo_sol() {
        let mut st = sample();
        let o1 = quote_fomo_buy(&st, 1_000_000, true, 1000).unwrap();
        assert_eq!(o1.next_end_ts, 4600);
        assert!(o1.new_leader);
        st.total_keys = o1.keys_minted;
        st.record_buy = o1.next_record_buy;
        st.end_ts = o1.next_end_ts;
        st.acc_per_key = o1.next_acc_per_key;

        // Second buy near expiry beats record and extends clock!
        let o2 = quote_fomo_buy(&st, 2_000_000, false, 4500).unwrap();
        assert!(o2.new_leader);
        assert_eq!(o2.next_end_ts, 5100);
        // Existing holder earns floor(30% of 2_000_000) = 600_000 (at most 1 lamport Q64.64 dust stays in vault).
        let owed = dividends_owed(1_000_000, o2.next_acc_per_key, 0).unwrap();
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
}
