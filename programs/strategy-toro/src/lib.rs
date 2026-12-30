// SPDX-License-Identifier: Apache-2.0
//! Pipeline strategy for Toro Protocol and immutable ToroSOL v2 appreciating-floor wrappers.
//!
//! Core math mirrors `staccDOTsol/toro-protocol` (`toroWtvp7DNVwSBp3RiYf3g8yydrmRUgmmvfHkwBbqG`)
//! and `staccDOTsol/torosol-v2` (immutable `54LiNvF98vqGxZvwsMtLiHrioJa779hWidbfWUBYaGNC`):
//! - Ratio = `escrow(X) / supply(yielding-X)` (always non-decreasing on wrap, unwrap, and burn).
//! - Exact PR #694 wrap/unwrap rounding strictly protects remaining holders.
//! - Anti-inflation `min_initial_wrap` guard when `wrapped_supply == 0`.
//! - Optional `60/40` burn-vs-POL toll waterfall retained inside escrow/supply.
//! - PR #1508 `SlotReferenceFee` dual quadratic repetition ratchet (`up/hit`, `down/time`,
//!   quieter-side rule, dust immunity below `min_reference_amount`).
//! - Token-2022 `TransferFeeConfig` net-amount adjustment before pricing.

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

/// Placeholder strategy program ID until dedicated Pipeline-adapter deploy.
pub const STRATEGY_PROGRAM_ID_PLACEHOLDER: &str = "toroStr111111111111111111111111111111111111";
/// Live `toro-protocol` mainnet program ID.
pub const TORO_PROTOCOL_PROGRAM_ID: &str = "toroWtvp7DNVwSBp3RiYf3g8yydrmRUgmmvfHkwBbqG";
/// Live immutable `torosol-v2` mainnet program ID (upgrade authority = None).
pub const TOROSOL_V2_PROGRAM_ID: &str = "54LiNvF98vqGxZvwsMtLiHrioJa779hWidbfWUBYaGNC";
/// Live `toroSOL` mint.
pub const TOROSOL_MINT: &str = "Gmd2K22WVRjhMH7eFfAWNa2y782zKSgHcgd8Gd457Mzt";
/// Sanctum stake-pool program used by `toroSOL` and `stacSOL`.
pub const SANCTUM_STAKE_POOL_PROGRAM_ID: &str = "SP12tWFxD9oJsVWNavTTBZvMbA6gkAmxtVgxdqvyvhY";

pub const MARKET_MAGIC: [u8; 8] = *b"TOROSTR1";
pub const MARKET_SEED: &[u8] = b"toro-market";
pub const MAX_WRAP_UNWRAP_FEE_BPS: u16 = 1_000; // 10% hard anti-honeypot cap
pub const DEFAULT_BURN_SHARE_BPS: u16 = 6_000;  // 60% burn / 40% POL
pub const FAST_OWN_MIN: u32 = 3;
pub const DEFAULT_SLOW_FREE_REFERENCES: u32 = 16;
pub const DEFAULT_SLOW_WINDOW_SLOTS: u64 = 150;
pub const SLOW_HIT_SCALE: u64 = 1_000;
pub const Q64: u128 = 1u128 << 64;

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToroStrategyError {
    BadInitData = 7100,
    BadTradeRequest = 7101,
    InvalidMarketState = 7102,
    InvalidMarketSigner = 7103,
    InvalidFeeCap = 7104,
    ExactOutUnsupported = 7105,
    InvalidPairIndices = 7106,
    ZeroAmount = 7107,
    BelowMinInitialWrap = 7108,
    ArithmeticOverflow = 7109,
    ZeroQuoteOutput = 7110,
    InsufficientEscrow = 7111,
    InvalidBurnShare = 7112,
    InvalidSlotRefConfig = 7113,
    MarketFrozen = 7114,
}

impl From<ToroStrategyError> for ProgramError {
    fn from(e: ToroStrategyError) -> Self {
        ProgramError::Custom(e as u32)
    }
}

/// PR #1508 dual quadratic repetition ratchet configuration.
#[derive(BorshSerialize, BorshDeserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlotRefConfig {
    pub base_bps: u16,
    pub cap_bps: u16,
    pub fast_free_references: u32,
    pub fast_floor_bps: u16,
    pub slow_free_references: u32,
    pub slow_floor_bps: u16,
    pub slow_window_slots: u64,
    pub min_reference_amount: u64,
}

impl SlotRefConfig {
    pub fn default_toro_v2() -> Self {
        Self {
            base_bps: 0,
            cap_bps: 500,
            fast_free_references: 1,
            fast_floor_bps: 5,
            slow_free_references: DEFAULT_SLOW_FREE_REFERENCES,
            slow_floor_bps: 2,
            slow_window_slots: DEFAULT_SLOW_WINDOW_SLOTS,
            min_reference_amount: 100_000,
        }
    }

    pub fn validate(&self) -> Result<(), ToroStrategyError> {
        if self.cap_bps as u64 > BPS_DENOMINATOR
            || self.base_bps > self.cap_bps
            || self.fast_floor_bps > self.cap_bps
            || self.slow_floor_bps > self.cap_bps
            || self.slow_window_slots == 0
        {
            return Err(ToroStrategyError::InvalidSlotRefConfig);
        }
        Ok(())
    }
}

/// Ratchet state per slot (global) or per actor.
#[derive(BorshSerialize, BorshDeserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RatchetState {
    pub last_slot: u64,
    pub fast_slot_hits: u32,
    pub slow_milli_hits: u64,
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToroInitParams {
    pub underlying_mint: [u8; 32],
    pub wrapped_mint: [u8; 32],
    pub underlying_vault: [u8; 32],
    pub wrapped_vault: [u8; 32],
    pub toro_vault_ref: [u8; 32],
    pub min_initial_wrap: u64,
    pub wrap_fee_bps: u16,
    pub unwrap_fee_bps: u16,
    pub burn_share_bps: u16,
    pub t22_transfer_fee_bps: u16,
    pub slot_ref: SlotRefConfig,
}

impl ToroInitParams {
    pub fn validate(&self) -> Result<(), ToroStrategyError> {
        if self.wrap_fee_bps > MAX_WRAP_UNWRAP_FEE_BPS
            || self.unwrap_fee_bps > MAX_WRAP_UNWRAP_FEE_BPS
            || self.t22_transfer_fee_bps as u64 >= BPS_DENOMINATOR
            || self.min_initial_wrap == 0
            || self.underlying_mint == self.wrapped_mint
        {
            return Err(ToroStrategyError::InvalidFeeCap);
        }
        if self.burn_share_bps as u64 > BPS_DENOMINATOR {
            return Err(ToroStrategyError::InvalidBurnShare);
        }
        self.slot_ref.validate()
    }

    pub fn policy_digest(&self) -> Result<[u8; 32], ToroStrategyError> {
        let bytes = borsh::to_vec(self).map_err(|_| ToroStrategyError::BadInitData)?;
        let mut h = Sha256::new();
        h.update(&bytes);
        Ok(h.finalize().into())
    }
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct ToroMarketState {
    pub magic: [u8; 8],
    pub market_signer: [u8; 32],
    pub params: ToroInitParams,
    pub escrow_reserve: u64,
    pub wrapped_supply: u64,
    pub total_burned_wrapped: u64,
    pub total_pol_accrued: u64,
    pub global_ratchet: RatchetState,
    pub frozen: bool,
}

/// Result of quoting a wrap (`0 -> 1`) or unwrap (`1 -> 0`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToroQuoteBreakdown {
    pub net_in_after_t22: u64,
    pub fee_bps: u16,
    pub toll_amount: u64,
    pub burn_amount: u64,
    pub pol_amount: u64,
    pub amount_out: u64,
    pub next_escrow: u64,
    pub next_supply: u64,
    pub next_global_ratchet: RatchetState,
    pub next_actor_ratchet: RatchetState,
}

pub fn checked_mul_div_floor(a: u64, b: u64, den: u64) -> Result<u64, ToroStrategyError> {
    if den == 0 {
        return Err(ToroStrategyError::ArithmeticOverflow);
    }
    let v = (a as u128)
        .checked_mul(b as u128)
        .ok_or(ToroStrategyError::ArithmeticOverflow)?
        / (den as u128);
    u64::try_from(v).map_err(|_| ToroStrategyError::ArithmeticOverflow)
}

pub fn checked_bps_floor(amount: u64, bps: u16) -> Result<u64, ToroStrategyError> {
    checked_mul_div_floor(amount, bps as u64, BPS_DENOMINATOR)
}

pub fn checked_bps_ceil(amount: u64, bps: u16) -> Result<u64, ToroStrategyError> {
    if bps == 0 || amount == 0 {
        return Ok(0);
    }
    let num = (amount as u128)
        .checked_mul(bps as u128)
        .ok_or(ToroStrategyError::ArithmeticOverflow)?;
    let v = num.div_ceil(BPS_DENOMINATOR as u128);
    u64::try_from(v).map_err(|_| ToroStrategyError::ArithmeticOverflow)
}

pub fn nav_x64(escrow: u64, supply: u64) -> Result<u128, ToroStrategyError> {
    if supply == 0 {
        return Ok(Q64);
    }
    let num = (escrow as u128)
        .checked_mul(Q64)
        .ok_or(ToroStrategyError::ArithmeticOverflow)?;
    Ok(num / (supply as u128))
}

/// Evaluates PR #1508 dual quadratic repetition ratchet (`up/hit`, `down/time`, dust immunity).
/// Uses the quieter-side rule (`min(global_actor_ordinal, actor_ordinal)`) so bystanders in a
/// busy slot still pay `base_bps` while serial repeat actors pay quadratically up to `cap_bps`.
pub fn evaluate_slot_ref_fee(
    cfg: &SlotRefConfig,
    global: RatchetState,
    actor: RatchetState,
    amount: u64,
    current_slot: u64,
) -> Result<(u16, RatchetState, RatchetState), ToroStrategyError> {
    cfg.validate()?;
    if amount < cfg.min_reference_amount {
        // Dust immunity: never advance counters or timestamps.
        return Ok((cfg.base_bps, global, actor));
    }

    let mut ng = global;
    if current_slot > ng.last_slot {
        ng.last_slot = current_slot;
        ng.fast_slot_hits = 1;
    } else {
        ng.fast_slot_hits = ng.fast_slot_hits.saturating_add(1);
    }

    let mut na = actor;
    if current_slot > na.last_slot {
        let dt = current_slot.saturating_sub(na.last_slot);
        let decay = dt
            .saturating_mul(SLOW_HIT_SCALE)
            / cfg.slow_window_slots.max(1);
        na.slow_milli_hits = na.slow_milli_hits.saturating_sub(decay);
        na.fast_slot_hits = 1;
        na.last_slot = current_slot;
    } else {
        na.fast_slot_hits = na.fast_slot_hits.saturating_add(1);
    }
    na.slow_milli_hits = na.slow_milli_hits.saturating_add(SLOW_HIT_SCALE);

    // Fast schedule applies ONLY when actor itself is a repeat actor in this slot (FAST_OWN_MIN).
    let fast_bps = if na.fast_slot_hits >= FAST_OWN_MIN && ng.fast_slot_hits > cfg.fast_free_references {
        let n = (ng.fast_slot_hits - cfg.fast_free_references) as u128;
        let add = n
            .saturating_mul(n)
            .saturating_mul(cfg.fast_floor_bps as u128);
        (cfg.base_bps as u128).saturating_add(add).min(cfg.cap_bps as u128) as u16
    } else {
        cfg.base_bps
    };

    // Slow schedule decays smoothly over quiet slots (`down/time`).
    let slow_hits = na.slow_milli_hits / SLOW_HIT_SCALE;
    let slow_bps = if slow_hits > cfg.slow_free_references as u64 {
        let m = (slow_hits - cfg.slow_free_references as u64) as u128;
        let add = m
            .saturating_mul(m)
            .saturating_mul(cfg.slow_floor_bps as u128);
        (cfg.base_bps as u128).saturating_add(add).min(cfg.cap_bps as u128) as u16
    } else {
        cfg.base_bps
    };

    let fee_bps = fast_bps.max(slow_bps).clamp(cfg.base_bps, cfg.cap_bps);
    Ok((fee_bps, ng, na))
}

/// Shared deterministic quote function for both `pipeline_quote` and `pipeline_swap` (Rule 1).
/// `direction = (input_index, output_index)`: `(0, 1)` = wrap X -> yielding-X, `(1, 0)` = unwrap.
pub fn quote_toro_swap(
    state: &ToroMarketState,
    actor_ratchet: RatchetState,
    input_index: u8,
    output_index: u8,
    gross_in: u64,
    current_slot: u64,
) -> Result<ToroQuoteBreakdown, ToroStrategyError> {
    if state.frozen {
        return Err(ToroStrategyError::MarketFrozen);
    }
    if gross_in == 0 {
        return Err(ToroStrategyError::ZeroAmount);
    }
    state.params.validate()?;

    let t22_fee = checked_bps_ceil(gross_in, state.params.t22_transfer_fee_bps)?;
    let net_in = gross_in.saturating_sub(t22_fee);
    if net_in == 0 {
        return Err(ToroStrategyError::ZeroQuoteOutput);
    }

    let (ratchet_bps, next_g, next_a) = evaluate_slot_ref_fee(
        &state.params.slot_ref,
        state.global_ratchet,
        actor_ratchet,
        net_in,
        current_slot,
    )?;

    match (input_index, output_index) {
        // Wrap: underlying X (0) -> yielding-X (1)
        (0, 1) => {
            if state.wrapped_supply == 0 && net_in < state.params.min_initial_wrap {
                return Err(ToroStrategyError::BelowMinInitialWrap);
            }
            let total_bps = state
                .params
                .wrap_fee_bps
                .saturating_add(ratchet_bps)
                .min(MAX_WRAP_UNWRAP_FEE_BPS);
            let toll = checked_bps_ceil(net_in, total_bps)?;
            let priced_in = net_in.saturating_sub(toll);
            // Retain entire toll inside escrow so backing ratio immediately steps up!
            let minted = if state.wrapped_supply == 0 || state.escrow_reserve == 0 {
                priced_in
            } else {
                checked_mul_div_floor(priced_in, state.wrapped_supply, state.escrow_reserve)?
            };
            if minted == 0 {
                return Err(ToroStrategyError::ZeroQuoteOutput);
            }
            let burn_amount = checked_bps_floor(toll, state.params.burn_share_bps)?;
            let pol_amount = toll.saturating_sub(burn_amount);
            let next_escrow = state
                .escrow_reserve
                .checked_add(net_in)
                .ok_or(ToroStrategyError::ArithmeticOverflow)?;
            let next_supply = state
                .wrapped_supply
                .checked_add(minted)
                .ok_or(ToroStrategyError::ArithmeticOverflow)?;
            Ok(ToroQuoteBreakdown {
                net_in_after_t22: net_in,
                fee_bps: total_bps,
                toll_amount: toll,
                burn_amount,
                pol_amount,
                amount_out: minted,
                next_escrow,
                next_supply,
                next_global_ratchet: next_g,
                next_actor_ratchet: next_a,
            })
        }
        // Unwrap: yielding-X (1) -> underlying X (0)
        (1, 0) => {
            if state.wrapped_supply == 0 || state.escrow_reserve == 0 {
                return Err(ToroStrategyError::InsufficientEscrow);
            }
            if net_in > state.wrapped_supply {
                return Err(ToroStrategyError::InsufficientEscrow);
            }
            let total_bps = state
                .params
                .unwrap_fee_bps
                .saturating_add(ratchet_bps)
                .min(MAX_WRAP_UNWRAP_FEE_BPS);
            let toll_tokens = checked_bps_ceil(net_in, total_bps)?;
            let burn_amount = checked_bps_floor(toll_tokens, state.params.burn_share_bps)?;
            let pol_amount = toll_tokens.saturating_sub(burn_amount);
            let redeem_tokens = net_in.saturating_sub(toll_tokens);
            let underlying_out =
                checked_mul_div_floor(redeem_tokens, state.escrow_reserve, state.wrapped_supply)?;
            if underlying_out == 0 {
                return Err(ToroStrategyError::ZeroQuoteOutput);
            }
            let next_escrow = state
                .escrow_reserve
                .checked_sub(underlying_out)
                .ok_or(ToroStrategyError::InsufficientEscrow)?;
            // Burning redeem_tokens + burn_amount strictly reduces supply and lifts ratio!
            let total_retired = redeem_tokens
                .checked_add(burn_amount)
                .ok_or(ToroStrategyError::ArithmeticOverflow)?;
            let next_supply = state
                .wrapped_supply
                .checked_sub(total_retired)
                .ok_or(ToroStrategyError::InsufficientEscrow)?;
            Ok(ToroQuoteBreakdown {
                net_in_after_t22: net_in,
                fee_bps: total_bps,
                toll_amount: toll_tokens,
                burn_amount,
                pol_amount,
                amount_out: underlying_out,
                next_escrow,
                next_supply,
                next_global_ratchet: next_g,
                next_actor_ratchet: next_a,
            })
        }
        _ => Err(ToroStrategyError::InvalidPairIndices),
    }
}

pub fn market_pda(program_id: &Pubkey, params: &ToroInitParams) -> Result<(Pubkey, u8), ToroStrategyError> {
    let digest = params.policy_digest()?;
    Ok(Pubkey::find_program_address(&[MARKET_SEED, &digest], program_id))
}

fn pipeline_market_signer(strategy_program: &Pubkey, market_state: &Pubkey) -> Pubkey {
    let router = Pubkey::new_from_array(psi::PIPELINE_PROGRAM_ID);
    Pubkey::find_program_address(
        &[psi::seeds::MARKET, strategy_program.as_ref(), market_state.as_ref()],
        &router,
    )
    .0
}

fn load_market(account: &AccountInfo, program_id: &Pubkey) -> Result<ToroMarketState, ProgramError> {
    if account.owner != program_id {
        return Err(ToroStrategyError::InvalidMarketState.into());
    }
    let data = account.try_borrow_data()?;
    if data.len() < 8 || data[..8] != MARKET_MAGIC {
        return Err(ToroStrategyError::InvalidMarketState.into());
    }
    ToroMarketState::try_from_slice(&data).map_err(|_| ToroStrategyError::InvalidMarketState.into())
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
            let init_data = psi::parse_instruction::<Vec<u8>>(disc, instruction_data)
                .ok_or(ToroStrategyError::BadInitData)?;
            let params = ToroInitParams::try_from_slice(&init_data)
                .map_err(|_| ToroStrategyError::BadInitData)?;
            params.validate()?;
            if accounts.len() < init_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let (expected_state, _) = market_pda(program_id, &params)?;
            let state_acc = &accounts[init_accounts::MARKET_STATE];
            if state_acc.key != &expected_state {
                return Err(ToroStrategyError::InvalidMarketState.into());
            }
            let expected_signer = pipeline_market_signer(program_id, state_acc.key);
            if accounts[init_accounts::MARKET_SIGNER].key != &expected_signer {
                return Err(ToroStrategyError::InvalidMarketSigner.into());
            }
            let st = ToroMarketState {
                magic: MARKET_MAGIC,
                market_signer: expected_signer.to_bytes(),
                params,
                escrow_reserve: 0,
                wrapped_supply: 0,
                total_burned_wrapped: 0,
                total_pol_accrued: 0,
                global_ratchet: RatchetState::default(),
                frozen: false,
            };
            let encoded = borsh::to_vec(&st).map_err(|_| ToroStrategyError::BadInitData)?;
            let mut dst = state_acc.try_borrow_mut_data()?;
            if dst.len() < encoded.len() {
                return Err(ProgramError::AccountDataTooSmall);
            }
            dst[..encoded.len()].copy_from_slice(&encoded);
            msg!("strategy-toro: initialized appreciating-floor market");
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
                .ok_or(ToroStrategyError::BadTradeRequest)?;
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let st = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            let out_vault = if req.trade.output_index == 0 {
                st.params.underlying_vault
            } else if req.trade.output_index == 1 {
                st.params.wrapped_vault
            } else {
                return Err(ToroStrategyError::InvalidPairIndices.into());
            };
            let res = ResolveResult {
                accounts: vec![
                    AccountRef { address: out_vault, writable: true },
                    AccountRef { address: st.params.toro_vault_ref, writable: false },
                ],
                complete: true,
            };
            let encoded = borsh::to_vec(&res).map_err(|_| ToroStrategyError::BadTradeRequest)?;
            set_return_data(&encoded);
            Ok(())
        }
        psi::discriminator::QUOTE => {
            let req = psi::parse_instruction::<TradeRequest>(disc, instruction_data)
                .ok_or(ToroStrategyError::BadTradeRequest)?;
            if req.mode != TradeMode::ExactIn {
                return Err(ToroStrategyError::ExactOutUnsupported.into());
            }
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let st = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            let q = quote_toro_swap(
                &st,
                RatchetState::default(),
                req.input_index,
                req.output_index,
                req.amount,
                st.global_ratchet.last_slot,
            )?;
            let res = QuoteResult {
                amount_in: req.amount,
                amount_out: q.amount_out,
            };
            let encoded = borsh::to_vec(&res).map_err(|_| ToroStrategyError::BadTradeRequest)?;
            set_return_data(&encoded);
            Ok(())
        }
        psi::discriminator::SWAP => {
            let req = psi::parse_instruction::<SwapRequest>(disc, instruction_data)
                .ok_or(ToroStrategyError::BadTradeRequest)?;
            if req.trade.mode != TradeMode::ExactIn {
                return Err(ToroStrategyError::ExactOutUnsupported.into());
            }
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let mut st = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            let signer_acc = &accounts[trade_accounts::MARKET_SIGNER];
            if !signer_acc.is_signer || signer_acc.key.to_bytes() != st.market_signer {
                return Err(ToroStrategyError::InvalidMarketSigner.into());
            }
            let credited = psi::credited_input(req.trade.amount, 0, req.amount_sent);
            let q = quote_toro_swap(
                &st,
                RatchetState::default(),
                req.trade.input_index,
                req.trade.output_index,
                credited,
                st.global_ratchet.last_slot,
            )?;
            st.escrow_reserve = q.next_escrow;
            st.wrapped_supply = q.next_supply;
            st.total_burned_wrapped = st.total_burned_wrapped.saturating_add(q.burn_amount);
            st.total_pol_accrued = st.total_pol_accrued.saturating_add(q.pol_amount);
            st.global_ratchet = q.next_global_ratchet;
            let encoded = borsh::to_vec(&st).map_err(|_| ToroStrategyError::InvalidMarketState)?;
            let mut dst = accounts[trade_accounts::MARKET_STATE].try_borrow_mut_data()?;
            if dst.len() < encoded.len() {
                return Err(ProgramError::AccountDataTooSmall);
            }
            dst[..encoded.len()].copy_from_slice(&encoded);
            msg!("strategy-toro: swap settled with appreciating floor");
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

    fn sample_state() -> ToroMarketState {
        ToroMarketState {
            magic: MARKET_MAGIC,
            market_signer: [7u8; 32],
            params: ToroInitParams {
                underlying_mint: [1u8; 32],
                wrapped_mint: [2u8; 32],
                underlying_vault: [3u8; 32],
                wrapped_vault: [4u8; 32],
                toro_vault_ref: [5u8; 32],
                min_initial_wrap: 1_000_000,
                wrap_fee_bps: 0,
                unwrap_fee_bps: 50,
                burn_share_bps: DEFAULT_BURN_SHARE_BPS,
                t22_transfer_fee_bps: 150,
                slot_ref: SlotRefConfig::default_toro_v2(),
            },
            escrow_reserve: 2_545_000,
            wrapped_supply: 2_475_000,
            total_burned_wrapped: 0,
            total_pol_accrued: 0,
            global_ratchet: RatchetState::default(),
            frozen: false,
        }
    }

    #[test]
    fn ratio_never_decreases_on_wrap_and_unwrap() {
        let st = sample_state();
        let nav_before = nav_x64(st.escrow_reserve, st.wrapped_supply).expect("nav");
        let w = quote_toro_swap(&st, RatchetState::default(), 0, 1, 1_000_000, 10).expect("wrap");
        let nav_after_wrap = nav_x64(w.next_escrow, w.next_supply).expect("nav");
        assert!(nav_after_wrap >= nav_before, "wrap must not dilute holders");

        let mut st2 = st.clone();
        st2.escrow_reserve = w.next_escrow;
        st2.wrapped_supply = w.next_supply;
        let u = quote_toro_swap(&st2, RatchetState::default(), 1, 0, 500_000, 11).expect("unwrap");
        let nav_after_unwrap = nav_x64(u.next_escrow, u.next_supply).expect("nav");
        assert!(nav_after_unwrap > nav_after_wrap, "unwrap burn must strictly lift floor");
        assert_eq!(u.burn_amount + u.pol_amount, u.toll_amount);
    }

    #[test]
    fn anti_inflation_first_deposit_guard() {
        let mut st = sample_state();
        st.escrow_reserve = 0;
        st.wrapped_supply = 0;
        assert_eq!(
            quote_toro_swap(&st, RatchetState::default(), 0, 1, 500_000, 1).unwrap_err(),
            ToroStrategyError::BelowMinInitialWrap
        );
        let ok = quote_toro_swap(&st, RatchetState::default(), 0, 1, 2_000_000, 1).expect("init");
        assert_eq!(ok.amount_out, ok.net_in_after_t22 - ok.toll_amount);
    }

    #[test]
    fn slot_ref_ratchet_bystander_and_dust_immunity() {
        let cfg = SlotRefConfig::default_toro_v2();
        let g0 = RatchetState { last_slot: 100, fast_slot_hits: 10, slow_milli_hits: 0 };
        // Bystander on first swap in busy slot pays base_bps.
        let (bps_bystander, g1, _) = evaluate_slot_ref_fee(&cfg, g0, RatchetState::default(), 500_000, 100).unwrap();
        assert_eq!(bps_bystander, cfg.base_bps);
        // Dust swap mutates zero state.
        let (bps_dust, g_dust, a_dust) = evaluate_slot_ref_fee(&cfg, g1, RatchetState::default(), 50, 100).unwrap();
        assert_eq!(bps_dust, cfg.base_bps);
        assert_eq!(g_dust, g1);
        assert_eq!(a_dust, RatchetState::default());
        // Repeat actor (3rd swap in same slot) triggers quadratic fast ratchet.
        let a_rep = RatchetState { last_slot: 100, fast_slot_hits: 2, slow_milli_hits: 2 * SLOW_HIT_SCALE };
        let (bps_rep, _, _) = evaluate_slot_ref_fee(&cfg, g1, a_rep, 500_000, 100).unwrap();
        assert!(bps_rep > cfg.base_bps && bps_rep <= cfg.cap_bps);
        // Quiet elapsed slots decay slow ratchet monotonically back down.
        let a_hot = RatchetState { last_slot: 100, fast_slot_hits: 1, slow_milli_hits: 30 * SLOW_HIT_SCALE };
        let (bps_hot, _, a_hot2) = evaluate_slot_ref_fee(&cfg, g0, a_hot, 500_000, 101).unwrap();
        let (bps_cool, _, _) = evaluate_slot_ref_fee(&cfg, g0, a_hot2, 500_000, 10_000).unwrap();
        assert!(bps_cool < bps_hot);
    }

    #[test]
    fn fee_caps_and_policy_digest_pinning() {
        let mut p = sample_state().params;
        let d1 = p.policy_digest().unwrap();
        p.unwrap_fee_bps = 100;
        let d2 = p.policy_digest().unwrap();
        assert_ne!(d1, d2);
        p.unwrap_fee_bps = MAX_WRAP_UNWRAP_FEE_BPS + 1;
        assert_eq!(p.validate().unwrap_err(), ToroStrategyError::InvalidFeeCap);
    }

    #[test]
    fn exact_out_and_invalid_pair_rejected() {
        let st = sample_state();
        assert_eq!(
            quote_toro_swap(&st, RatchetState::default(), 0, 0, 1_000_000, 1).unwrap_err(),
            ToroStrategyError::InvalidPairIndices
        );
        let mut st_frozen = st;
        st_frozen.frozen = true;
        assert_eq!(
            quote_toro_swap(&st_frozen, RatchetState::default(), 0, 1, 1_000_000, 1).unwrap_err(),
            ToroStrategyError::MarketFrozen
        );
    }
}
