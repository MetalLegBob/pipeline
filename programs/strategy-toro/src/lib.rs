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
//!
//! On-chain settlement is self-contained in [`settlement`]: market state is a real PDA created
//! with System Transfer+Allocate+Assign, vaults are validated or initialized owned by the
//! market state PDA, swaps execute live `transfer_checked` CPIs signed by the market state PDA
//! (forwarding trailing hook accounts), and `stacc_rake` is conserved, accrued and claimable.

pub mod settlement;
pub mod stacc_rake;
pub mod v3_carry;
use borsh::{BorshDeserialize, BorshSerialize};
use pipeline_strategy_interface::{
    self as psi, info_accounts, init_accounts, trade_accounts, AccountRef, MarketInfo, QuoteResult,
    ResolveRequest, ResolveResult, SwapRequest, TradeMode, TradeRequest, BPS_DENOMINATOR,
};
use settlement::RakeLedger;
use sha2::{Digest, Sha256};
use solana_account_info::AccountInfo;
use solana_clock::Clock;
use solana_cpi::{invoke_signed, set_return_data};
use solana_instruction::{AccountMeta, Instruction};
use solana_msg::msg;
use solana_program_error::{ProgramError, ProgramResult};
use solana_pubkey::Pubkey;
use solana_rent::sysvar::GetSysvar;
use solana_rent::Rent;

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

/// SPL Token program ID.
pub const SPL_TOKEN_PROGRAM_ID: &str = "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA";
/// Token-2022 program ID.
pub const TOKEN_2022_PROGRAM_ID: &str = "TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb";
/// Associated Token Account program ID.
pub const ASSOCIATED_TOKEN_PROGRAM_ID: &str = "ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL";

pub const MARKET_MAGIC: [u8; 8] = *b"TOROSTR1";
pub const MARKET_SEED: &[u8] = b"toro-market";
/// Seed for strategy-owned custody vault PDAs: `["toro-vault", market_state, mint]`.
pub const VAULT_SEED: &[u8] = b"toro-vault";
pub const TOKEN_ACCOUNT_LEN: usize = 165;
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
    InvalidVault = 7115,
    InvalidTokenProgram = 7116,
    InsufficientVaultBalance = 7117,
    InvalidRakeRecipient = 7118,
    InvalidClaimAccounts = 7119,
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
    /// Recorded custody vault balances used for Pipeline Rule 2 input crediting.
    pub underlying_vault_reserve: u64,
    pub wrapped_vault_reserve: u64,
    /// Conserved `stacc_rake` ledger mirrored in state.
    pub pending_stacc_rake: u64,
    pub paid_stacc_rake: u64,
    pub pending_stacc_rake_underlying: u64,
    pub pending_stacc_rake_wrapped: u64,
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

/// Pure post-swap accounting result shared by `pipeline_swap` and conservation tests.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToroSwapOutcome {
    pub next_state: ToroMarketState,
    pub gross_out: u64,
    pub net_out: u64,
    pub rake: u64,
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

/// Derives the strategy-owned custody vault PDA for a market/mint pair.
pub fn vault_pda(program_id: &Pubkey, market_state: &Pubkey, mint: &Pubkey) -> (Pubkey, u8) {
    Pubkey::find_program_address(&[VAULT_SEED, market_state.as_ref(), mint.as_ref()], program_id)
}

/// Canonical associated token account address for a wallet/mint/token-program triple.
pub fn ata_address(wallet: &Pubkey, token_program: &Pubkey, mint: &Pubkey) -> Pubkey {
    let ata_program = Pubkey::from_str_const(ASSOCIATED_TOKEN_PROGRAM_ID);
    Pubkey::find_program_address(
        &[wallet.as_ref(), token_program.as_ref(), mint.as_ref()],
        &ata_program,
    )
    .0
}

fn pipeline_market_signer(strategy_program: &Pubkey, market_state: &Pubkey) -> Pubkey {
    let router = Pubkey::new_from_array(psi::PIPELINE_PROGRAM_ID);
    Pubkey::find_program_address(
        &[psi::seeds::MARKET, strategy_program.as_ref(), market_state.as_ref()],
        &router,
    )
    .0
}

fn current_slot() -> Result<u64, ProgramError> {
    match Clock::get() {
        Ok(clock) => Ok(clock.slot),
        Err(e) => {
            #[cfg(target_os = "solana")]
            {
                Err(e)
            }
            #[cfg(not(target_os = "solana"))]
            {
                let _ = e;
                Ok(0)
            }
        }
    }
}

fn rent_minimum_balance(space: usize) -> Result<u64, ProgramError> {
    match Rent::get() {
        Ok(rent) => Ok(rent.minimum_balance(space)),
        Err(e) => {
            #[cfg(target_os = "solana")]
            {
                Err(e)
            }
            #[cfg(not(target_os = "solana"))]
            {
                let _ = e;
                Ok(Rent::default().minimum_balance(space))
            }
        }
    }
}

fn system_program_id() -> Pubkey {
    Pubkey::new_from_array(settlement::SYSTEM_PROGRAM_ID)
}

fn is_token_program(key: &Pubkey) -> bool {
    let spl = Pubkey::from_str_const(SPL_TOKEN_PROGRAM_ID);
    let t22 = Pubkey::from_str_const(TOKEN_2022_PROGRAM_ID);
    key == &spl || key == &t22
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

fn write_market(account: &AccountInfo, state: &ToroMarketState) -> Result<(), ProgramError> {
    let encoded = borsh::to_vec(state).map_err(|_| ToroStrategyError::InvalidMarketState)?;
    let mut dst = account.try_borrow_mut_data()?;
    if dst.len() < encoded.len() {
        return Err(ProgramError::AccountDataTooSmall);
    }
    dst[..encoded.len()].copy_from_slice(&encoded);
    Ok(())
}

fn verify_market_pda(
    program_id: &Pubkey,
    market_state_key: &Pubkey,
    params: &ToroInitParams,
) -> Result<([u8; 32], u8), ProgramError> {
    let digest = params.policy_digest()?;
    let (expected, bump) = Pubkey::find_program_address(&[MARKET_SEED, &digest], program_id);
    if &expected != market_state_key {
        return Err(ToroStrategyError::InvalidMarketState.into());
    }
    Ok((digest, bump))
}

/// Validates an existing token vault or initializes it owned by the market state PDA.
/// Returns the vault's current token balance.
fn validate_or_init_vault<'a>(
    program_id: &Pubkey,
    market_state: &AccountInfo<'a>,
    mint_key: &Pubkey,
    mint_account: Option<&AccountInfo<'a>>,
    vault_key: &Pubkey,
    vault_account: &AccountInfo<'a>,
    extras: &[AccountInfo<'a>],
    payer: &AccountInfo<'a>,
    system_program: &AccountInfo<'a>,
) -> Result<u64, ProgramError> {
    if vault_account.key != vault_key {
        return Err(ToroStrategyError::InvalidVault.into());
    }
    if let Some(mint_acc) = mint_account {
        if !is_token_program(mint_acc.owner) {
            return Err(ToroStrategyError::InvalidTokenProgram.into());
        }
        let mint_data = mint_acc.try_borrow_data()?;
        if mint_data.len() < settlement::MINT_MIN_LEN {
            return Err(ToroStrategyError::InvalidVault.into());
        }
    }

    if !vault_account.data_is_empty() {
        if !is_token_program(vault_account.owner) {
            return Err(ToroStrategyError::InvalidTokenProgram.into());
        }
        if let Some(mint_acc) = mint_account {
            if vault_account.owner != mint_acc.owner {
                return Err(ToroStrategyError::InvalidTokenProgram.into());
            }
        }
        let data = vault_account.try_borrow_data()?;
        if data.len() < settlement::TOKEN_ACCOUNT_MIN_LEN {
            return Err(ToroStrategyError::InvalidVault.into());
        }
        if &data[..32] != mint_key.as_ref() {
            return Err(ToroStrategyError::InvalidVault.into());
        }
        if &data[32..64] != market_state.key.as_ref() {
            return Err(ToroStrategyError::InvalidVault.into());
        }
        return settlement::read_token_amount(&data);
    }

    // Empty vault: initialize it owned by market_state under the mint's token program.
    if vault_account.owner != system_program.key {
        return Err(ToroStrategyError::InvalidVault.into());
    }
    let mint_acc = mint_account.ok_or(ToroStrategyError::InvalidVault)?;
    if !is_token_program(mint_acc.owner) {
        return Err(ToroStrategyError::InvalidTokenProgram.into());
    }
    let token_program_key = *mint_acc.owner;
    let token_program_acc = extras
        .iter()
        .find(|a| a.key == &token_program_key)
        .ok_or(ToroStrategyError::InvalidTokenProgram)?;

    let (derived_vault, vault_bump) = vault_pda(program_id, market_state.key, mint_key);
    if vault_account.key == &derived_vault {
        let min_rent = rent_minimum_balance(TOKEN_ACCOUNT_LEN)?;
        let current = vault_account.lamports();
        if current < min_rent {
            let diff = min_rent
                .checked_sub(current)
                .ok_or(ToroStrategyError::ArithmeticOverflow)?;
            invoke_signed(
                &settlement::build_system_transfer_ix(payer.key, vault_account.key, diff),
                &[payer.clone(), vault_account.clone(), system_program.clone()],
                &[],
            )?;
        }
        let bump_slice = [vault_bump];
        let seeds: &[&[u8]] = &[
            VAULT_SEED,
            market_state.key.as_ref(),
            mint_key.as_ref(),
            &bump_slice,
        ];
        invoke_signed(
            &settlement::build_system_allocate_ix(vault_account.key, TOKEN_ACCOUNT_LEN as u64),
            &[vault_account.clone(), system_program.clone()],
            &[seeds],
        )?;
        invoke_signed(
            &settlement::build_system_assign_ix(vault_account.key, &token_program_key),
            &[vault_account.clone(), system_program.clone()],
            &[seeds],
        )?;
        let ix = build_initialize_account3_ix(
            &token_program_key,
            vault_account.key,
            mint_key,
            market_state.key,
        );
        invoke_signed(
            &ix,
            &[
                vault_account.clone(),
                mint_acc.clone(),
                token_program_acc.clone(),
            ],
            &[],
        )?;
        let data = vault_account.try_borrow_data()?;
        return settlement::read_token_amount(&data);
    }

    let expected_ata = ata_address(market_state.key, &token_program_key, mint_key);
    if vault_account.key == &expected_ata {
        let ata_program_id = Pubkey::from_str_const(ASSOCIATED_TOKEN_PROGRAM_ID);
        let ata_program_acc = extras
            .iter()
            .find(|a| a.key == &ata_program_id)
            .ok_or(ToroStrategyError::InvalidVault)?;
        let ix = build_create_ata_idempotent_ix(
            payer.key,
            vault_account.key,
            market_state.key,
            mint_key,
            &token_program_key,
        );
        invoke_signed(
            &ix,
            &[
                payer.clone(),
                vault_account.clone(),
                market_state.clone(),
                mint_acc.clone(),
                system_program.clone(),
                token_program_acc.clone(),
                ata_program_acc.clone(),
            ],
            &[],
        )?;
        let data = vault_account.try_borrow_data()?;
        if data.len() < settlement::TOKEN_ACCOUNT_MIN_LEN {
            return Err(ToroStrategyError::InvalidVault.into());
        }
        if &data[..32] != mint_key.as_ref() || &data[32..64] != market_state.key.as_ref() {
            return Err(ToroStrategyError::InvalidVault.into());
        }
        return settlement::read_token_amount(&data);
    }

    Err(ToroStrategyError::InvalidVault.into())
}

fn build_initialize_account3_ix(
    token_program: &Pubkey,
    account: &Pubkey,
    mint: &Pubkey,
    owner: &Pubkey,
) -> Instruction {
    let mut data = Vec::with_capacity(33);
    data.push(18u8); // InitializeAccount3
    data.extend_from_slice(owner.as_ref());
    Instruction {
        program_id: *token_program,
        accounts: vec![
            AccountMeta::new(*account, false),
            AccountMeta::new_readonly(*mint, false),
        ],
        data,
    }
}

fn build_create_ata_idempotent_ix(
    payer: &Pubkey,
    ata: &Pubkey,
    owner: &Pubkey,
    mint: &Pubkey,
    token_program: &Pubkey,
) -> Instruction {
    Instruction {
        program_id: Pubkey::from_str_const(ASSOCIATED_TOKEN_PROGRAM_ID),
        accounts: vec![
            AccountMeta::new(*payer, true),
            AccountMeta::new(*ata, false),
            AccountMeta::new_readonly(*owner, false),
            AccountMeta::new_readonly(*mint, false),
            AccountMeta::new_readonly(system_program_id(), false),
            AccountMeta::new_readonly(*token_program, false),
        ],
        data: vec![1u8], // CreateIdempotent
    }
}

fn validate_vault_account(
    vault: &AccountInfo,
    mint_key: &Pubkey,
    authority: &Pubkey,
    token_program_key: &Pubkey,
) -> Result<u64, ProgramError> {
    if vault.owner != token_program_key {
        return Err(ToroStrategyError::InvalidTokenProgram.into());
    }
    let data = vault.try_borrow_data()?;
    if data.len() < settlement::TOKEN_ACCOUNT_MIN_LEN {
        return Err(ToroStrategyError::InvalidVault.into());
    }
    if &data[..32] != mint_key.as_ref() {
        return Err(ToroStrategyError::InvalidVault.into());
    }
    if &data[32..64] != authority.as_ref() {
        return Err(ToroStrategyError::InvalidVault.into());
    }
    settlement::read_token_amount(&data)
}

fn validate_init_vaults<'a>(
    program_id: &Pubkey,
    market_state: &AccountInfo<'a>,
    params: &ToroInitParams,
    extras: &[AccountInfo<'a>],
    payer: &AccountInfo<'a>,
    system_program: &AccountInfo<'a>,
) -> Result<(u64, u64), ProgramError> {
    let underlying_mint = Pubkey::new_from_array(params.underlying_mint);
    let wrapped_mint = Pubkey::new_from_array(params.wrapped_mint);
    let underlying_vault = Pubkey::new_from_array(params.underlying_vault);
    let wrapped_vault = Pubkey::new_from_array(params.wrapped_vault);

    let mut underlying_mint_acc: Option<&AccountInfo<'a>> = None;
    let mut wrapped_mint_acc: Option<&AccountInfo<'a>> = None;
    for acc in extras {
        if acc.key == &underlying_mint {
            underlying_mint_acc = Some(acc);
        } else if acc.key == &wrapped_mint {
            wrapped_mint_acc = Some(acc);
        }
    }

    let mut underlying_balance = 0u64;
    let mut wrapped_balance = 0u64;
    for acc in extras {
        if acc.key == &underlying_vault {
            underlying_balance = validate_or_init_vault(
                program_id,
                market_state,
                &underlying_mint,
                underlying_mint_acc,
                &underlying_vault,
                acc,
                extras,
                payer,
                system_program,
            )?;
        } else if acc.key == &wrapped_vault {
            wrapped_balance = validate_or_init_vault(
                program_id,
                market_state,
                &wrapped_mint,
                wrapped_mint_acc,
                &wrapped_vault,
                acc,
                extras,
                payer,
                system_program,
            )?;
        }
    }
    Ok((underlying_balance, wrapped_balance))
}

fn process_init_market(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    instruction_data: &[u8],
) -> ProgramResult {
    let init_data = match psi::parse_instruction::<Vec<u8>>(psi::discriminator::INIT_MARKET, instruction_data) {
        Some(data) => data,
        None => return Err(ToroStrategyError::BadInitData.into()),
    };
    let params = ToroInitParams::try_from_slice(&init_data)
        .map_err(|_| ToroStrategyError::BadInitData)?;
    params.validate()?;
    if accounts.len() < init_accounts::LEN {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let digest = params.policy_digest()?;
    let (expected_state, state_bump) =
        Pubkey::find_program_address(&[MARKET_SEED, &digest], program_id);
    let state_acc = &accounts[init_accounts::MARKET_STATE];
    if state_acc.key != &expected_state {
        return Err(ToroStrategyError::InvalidMarketState.into());
    }
    let expected_signer = pipeline_market_signer(program_id, state_acc.key);
    if accounts[init_accounts::MARKET_SIGNER].key != &expected_signer {
        return Err(ToroStrategyError::InvalidMarketSigner.into());
    }
    let payer = &accounts[init_accounts::PAYER];
    let system_program = &accounts[init_accounts::SYSTEM_PROGRAM];
    if system_program.key != &system_program_id() {
        return Err(ProgramError::IncorrectProgramId);
    }
    if !payer.is_signer {
        return Err(ProgramError::MissingRequiredSignature);
    }
    if state_acc.owner != system_program.key {
        return Err(ToroStrategyError::InvalidMarketState.into());
    }
    if !state_acc.data_is_empty() {
        return Err(ProgramError::AccountAlreadyInitialized);
    }

    let mut st = ToroMarketState {
        magic: MARKET_MAGIC,
        market_signer: expected_signer.to_bytes(),
        params,
        escrow_reserve: 0,
        wrapped_supply: 0,
        total_burned_wrapped: 0,
        total_pol_accrued: 0,
        global_ratchet: RatchetState::default(),
        frozen: false,
        underlying_vault_reserve: 0,
        wrapped_vault_reserve: 0,
        pending_stacc_rake: 0,
        paid_stacc_rake: 0,
        pending_stacc_rake_underlying: 0,
        pending_stacc_rake_wrapped: 0,
    };
    let encoded_len = borsh::to_vec(&st)
        .map_err(|_| ToroStrategyError::BadInitData)?
        .len();

    // Create market_state PDA safely (Transfer + Allocate + Assign) so pre-funded PDAs work.
    let min_rent = rent_minimum_balance(encoded_len)?;
    let current_lamports = state_acc.lamports();
    if current_lamports < min_rent {
        let diff = min_rent
            .checked_sub(current_lamports)
            .ok_or(ToroStrategyError::ArithmeticOverflow)?;
        invoke_signed(
            &settlement::build_system_transfer_ix(payer.key, state_acc.key, diff),
            &[payer.clone(), state_acc.clone(), system_program.clone()],
            &[],
        )?;
    }
    let bump_slice = [state_bump];
    let state_seeds: &[&[u8]] = &[MARKET_SEED, &digest, &bump_slice];
    invoke_signed(
        &settlement::build_system_allocate_ix(state_acc.key, encoded_len as u64),
        &[state_acc.clone(), system_program.clone()],
        &[state_seeds],
    )?;
    invoke_signed(
        &settlement::build_system_assign_ix(state_acc.key, program_id),
        &[state_acc.clone(), system_program.clone()],
        &[state_seeds],
    )?;

    // Validate or initialize the custody vaults owned by the market_state PDA.
    let extras = &accounts[init_accounts::LEN..];
    let (underlying_balance, wrapped_balance) = validate_init_vaults(
        program_id,
        state_acc,
        &st.params,
        extras,
        payer,
        system_program,
    )?;
    st.underlying_vault_reserve = underlying_balance;
    st.wrapped_vault_reserve = wrapped_balance;

    write_market(state_acc, &st)?;
    msg!("strategy-toro: initialized appreciating-floor market");
    Ok(())
}

fn process_market_info(program_id: &Pubkey, accounts: &[AccountInfo]) -> ProgramResult {
    if accounts.len() < info_accounts::LEN {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let market_acc = &accounts[info_accounts::MARKET_STATE];
    let st = load_market(market_acc, program_id)?;
    let _ = verify_market_pda(program_id, market_acc.key, &st.params)?;
    let info = MarketInfo {
        mints: vec![st.params.underlying_mint, st.params.wrapped_mint],
        vaults: vec![st.params.underlying_vault, st.params.wrapped_vault],
        supports_exact_out: false,
    };
    set_return_data(&psi::encode_market_info(&info, Some(0)));
    Ok(())
}

fn process_resolve_accounts(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    req: ResolveRequest,
) -> ProgramResult {
    if accounts.len() < trade_accounts::LEN {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let market_acc = &accounts[trade_accounts::MARKET_STATE];
    let st = load_market(market_acc, program_id)?;
    let _ = verify_market_pda(program_id, market_acc.key, &st.params)?;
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

fn process_quote(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    req: TradeRequest,
) -> ProgramResult {
    if req.mode != TradeMode::ExactIn {
        return Err(ToroStrategyError::ExactOutUnsupported.into());
    }
    if accounts.len() < trade_accounts::LEN {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let market_acc = &accounts[trade_accounts::MARKET_STATE];
    let st = load_market(market_acc, program_id)?;
    let _ = verify_market_pda(program_id, market_acc.key, &st.params)?;
    let slot = current_slot()?;
    let q = quote_toro_swap(
        &st,
        RatchetState::default(),
        req.input_index,
        req.output_index,
        req.amount,
        slot,
    )?;
    // Rule 1: pipeline_quote returns exact post-rake net, matching pipeline_swap.
    let (amount_out, _rake) = stacc_rake::split_stacc_rake(q.amount_out);
    let res = QuoteResult {
        amount_in: req.amount,
        amount_out,
    };
    let encoded = borsh::to_vec(&res).map_err(|_| ToroStrategyError::BadTradeRequest)?;
    set_return_data(&encoded);
    Ok(())
}

/// Pure state transition for a swap, shared by `pipeline_swap` and unit tests.
pub fn apply_toro_swap(
    state: &ToroMarketState,
    input_index: u8,
    output_index: u8,
    credited_input: u64,
    input_vault_balance: u64,
    output_vault_balance: u64,
    current_slot: u64,
) -> Result<ToroSwapOutcome, ProgramError> {
    let q = quote_toro_swap(
        state,
        RatchetState::default(),
        input_index,
        output_index,
        credited_input,
        current_slot,
    )?;
    let gross_out = q.amount_out;
    let mut ledger = RakeLedger {
        accrued_total: state
            .paid_stacc_rake
            .checked_add(state.pending_stacc_rake)
            .ok_or(ToroStrategyError::ArithmeticOverflow)?,
        paid_total: state.paid_stacc_rake,
        pending: state.pending_stacc_rake,
    };
    let (net_out, rake) =
        ledger.split_and_accrue(gross_out, stacc_rake::STACC_RAKE_BPS)?;
    if net_out.checked_add(rake) != Some(gross_out) {
        return Err(ToroStrategyError::ArithmeticOverflow.into());
    }
    if output_vault_balance < gross_out {
        return Err(ToroStrategyError::InsufficientVaultBalance.into());
    }
    let post_output_balance = output_vault_balance
        .checked_sub(net_out)
        .ok_or(ToroStrategyError::InsufficientVaultBalance)?;

    let mut next = state.clone();
    next.escrow_reserve = q.next_escrow;
    next.wrapped_supply = q.next_supply;
    next.total_burned_wrapped = state
        .total_burned_wrapped
        .checked_add(q.burn_amount)
        .ok_or(ToroStrategyError::ArithmeticOverflow)?;
    next.total_pol_accrued = state
        .total_pol_accrued
        .checked_add(q.pol_amount)
        .ok_or(ToroStrategyError::ArithmeticOverflow)?;
    next.global_ratchet = q.next_global_ratchet;
    next.pending_stacc_rake = ledger.pending;
    next.paid_stacc_rake = ledger.paid_total;

    match (input_index, output_index) {
        (0, 1) => {
            next.underlying_vault_reserve = input_vault_balance;
            next.wrapped_vault_reserve = post_output_balance;
            next.pending_stacc_rake_wrapped = state
                .pending_stacc_rake_wrapped
                .checked_add(rake)
                .ok_or(ToroStrategyError::ArithmeticOverflow)?;
        }
        (1, 0) => {
            next.wrapped_vault_reserve = input_vault_balance;
            next.underlying_vault_reserve = post_output_balance;
            next.pending_stacc_rake_underlying = state
                .pending_stacc_rake_underlying
                .checked_add(rake)
                .ok_or(ToroStrategyError::ArithmeticOverflow)?;
        }
        _ => return Err(ToroStrategyError::InvalidPairIndices.into()),
    }

    Ok(ToroSwapOutcome {
        next_state: next,
        gross_out,
        net_out,
        rake,
    })
}

/// Pure state transition for a conserved `stacc_rake` claim (CEI effects applied before CPI).
pub fn apply_rake_claim(
    state: &ToroMarketState,
    side: u8,
    vault_balance: u64,
) -> Result<(ToroMarketState, u64), ProgramError> {
    let pending_side = match side {
        0 => state.pending_stacc_rake_underlying,
        1 => state.pending_stacc_rake_wrapped,
        _ => return Err(ToroStrategyError::InvalidPairIndices.into()),
    };
    if pending_side == 0 {
        return Ok((state.clone(), 0));
    }
    if vault_balance < pending_side {
        return Err(ToroStrategyError::InsufficientVaultBalance.into());
    }
    let mut next = state.clone();
    next.paid_stacc_rake = state
        .paid_stacc_rake
        .checked_add(pending_side)
        .ok_or(ToroStrategyError::ArithmeticOverflow)?;
    next.pending_stacc_rake = state
        .pending_stacc_rake
        .checked_sub(pending_side)
        .ok_or(ToroStrategyError::ArithmeticOverflow)?;
    if side == 0 {
        next.pending_stacc_rake_underlying = 0;
        next.underlying_vault_reserve = vault_balance
            .checked_sub(pending_side)
            .ok_or(ToroStrategyError::InsufficientVaultBalance)?;
    } else {
        next.pending_stacc_rake_wrapped = 0;
        next.wrapped_vault_reserve = vault_balance
            .checked_sub(pending_side)
            .ok_or(ToroStrategyError::InsufficientVaultBalance)?;
    }
    Ok((next, pending_side))
}

fn process_swap(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    req: SwapRequest,
) -> ProgramResult {
    if req.trade.mode != TradeMode::ExactIn {
        return Err(ToroStrategyError::ExactOutUnsupported.into());
    }
    if accounts.len() < trade_accounts::LEN {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let market_acc = &accounts[trade_accounts::MARKET_STATE];
    let st = load_market(market_acc, program_id)?;
    let signer_acc = &accounts[trade_accounts::MARKET_SIGNER];
    if !signer_acc.is_signer || signer_acc.key.to_bytes() != st.market_signer {
        return Err(ToroStrategyError::InvalidMarketSigner.into());
    }
    let (digest, state_bump) = verify_market_pda(program_id, market_acc.key, &st.params)?;

    let (input_index, output_index) = (req.trade.input_index, req.trade.output_index);
    let (expected_input_vault, expected_input_mint, expected_output_vault, expected_output_mint) =
        match (input_index, output_index) {
            (0, 1) => (
                st.params.underlying_vault,
                st.params.underlying_mint,
                st.params.wrapped_vault,
                st.params.wrapped_mint,
            ),
            (1, 0) => (
                st.params.wrapped_vault,
                st.params.wrapped_mint,
                st.params.underlying_vault,
                st.params.underlying_mint,
            ),
            _ => return Err(ToroStrategyError::InvalidPairIndices.into()),
        };
    let input_vault_key = Pubkey::new_from_array(expected_input_vault);
    let input_mint_key = Pubkey::new_from_array(expected_input_mint);
    let output_vault_key = Pubkey::new_from_array(expected_output_vault);
    let output_mint_key = Pubkey::new_from_array(expected_output_mint);

    let input_vault_acc = &accounts[trade_accounts::INPUT_VAULT];
    let input_mint_acc = &accounts[trade_accounts::INPUT_MINT];
    let output_mint_acc = &accounts[trade_accounts::OUTPUT_MINT];
    let input_tp_acc = &accounts[trade_accounts::INPUT_TOKEN_PROGRAM];
    let output_tp_acc = &accounts[trade_accounts::OUTPUT_TOKEN_PROGRAM];
    if input_vault_acc.key != &input_vault_key
        || input_mint_acc.key != &input_mint_key
        || output_mint_acc.key != &output_mint_key
    {
        return Err(ToroStrategyError::InvalidVault.into());
    }
    if !is_token_program(input_tp_acc.key) || !is_token_program(output_tp_acc.key) {
        return Err(ToroStrategyError::InvalidTokenProgram.into());
    }
    if input_mint_acc.owner != input_tp_acc.key || output_mint_acc.owner != output_tp_acc.key {
        return Err(ToroStrategyError::InvalidTokenProgram.into());
    }

    let input_vault_balance = validate_vault_account(
        input_vault_acc,
        &input_mint_key,
        market_acc.key,
        input_tp_acc.key,
    )?;
    let recorded_reserve = if input_index == 0 {
        st.underlying_vault_reserve
    } else {
        st.wrapped_vault_reserve
    };
    let credited = settlement::credited_input_delta(
        input_vault_balance,
        recorded_reserve,
        req.amount_sent,
    );
    if credited == 0 {
        return Err(ToroStrategyError::ZeroAmount.into());
    }

    let extras = &accounts[trade_accounts::LEN..];
    let output_vault_pos = match extras.iter().position(|a| a.key == &output_vault_key) {
        Some(pos) => pos,
        None => return Err(ToroStrategyError::InvalidVault.into()),
    };
    let output_vault_acc = &extras[output_vault_pos];
    let output_vault_balance = validate_vault_account(
        output_vault_acc,
        &output_mint_key,
        market_acc.key,
        output_tp_acc.key,
    )?;

    let toro_ref_key = Pubkey::new_from_array(st.params.toro_vault_ref);
    let hook_accounts: Vec<AccountInfo> = extras
        .iter()
        .enumerate()
        .filter(|(i, a)| *i != output_vault_pos && a.key != &toro_ref_key)
        .map(|(_, a)| a.clone())
        .collect();

    let slot = current_slot()?;
    let outcome = apply_toro_swap(
        &st,
        input_index,
        output_index,
        credited,
        input_vault_balance,
        output_vault_balance,
        slot,
    )?;

    // Effects before interactions: persist reserves and rake before the transfer CPI.
    write_market(market_acc, &outcome.next_state)?;

    let bump_slice = [state_bump];
    let seeds: [&[u8]; 3] = [MARKET_SEED, &digest, &bump_slice];
    let signer_seeds: &[&[&[u8]]] = &[&seeds];
    settlement::invoke_transfer_checked_signed(
        output_tp_acc,
        output_vault_acc,
        output_mint_acc,
        &accounts[trade_accounts::TRADER_OUTPUT],
        market_acc,
        outcome.net_out,
        &hook_accounts,
        signer_seeds,
    )?;
    msg!("strategy-toro: swap settled with appreciating floor");
    Ok(())
}

fn process_claim_stacc_rake(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    args: &[u8],
) -> ProgramResult {
    let requested_side: Option<u8> = if args.is_empty() {
        None
    } else if args.len() == 1 {
        let side = args[0];
        if side > 1 {
            return Err(ToroStrategyError::InvalidClaimAccounts.into());
        }
        Some(side)
    } else {
        return Err(ProgramError::InvalidInstructionData);
    };

    let mut market_pos: Option<usize> = None;
    for (i, acc) in accounts.iter().enumerate() {
        if acc.owner != program_id {
            continue;
        }
        let data = acc.try_borrow_data()?;
        if data.len() >= 8 && data[..8] == MARKET_MAGIC {
            market_pos = Some(i);
            break;
        }
    }
    let market_pos = market_pos.ok_or(ToroStrategyError::InvalidMarketState)?;
    let market_acc = &accounts[market_pos];
    let st = load_market(market_acc, program_id)?;
    let (digest, state_bump) = verify_market_pda(program_id, market_acc.key, &st.params)?;

    let underlying_vault_key = Pubkey::new_from_array(st.params.underlying_vault);
    let wrapped_vault_key = Pubkey::new_from_array(st.params.wrapped_vault);
    let second_vault = if requested_side == Some(0) {
        wrapped_vault_key
    } else {
        underlying_vault_key
    };
    let primary_vault = if requested_side == Some(1) {
        wrapped_vault_key
    } else {
        underlying_vault_key
    };
    let mut primary_pos: Option<usize> = None;
    let mut second_pos: Option<usize> = None;
    for (i, acc) in accounts.iter().enumerate() {
        if i == market_pos {
            continue;
        }
        if acc.key == &primary_vault {
            primary_pos = Some(i);
        } else if acc.key == &second_vault {
            second_pos = Some(i);
        }
    }

    let (side, vault_pos) = if let Some(side) = requested_side {
        let pos = if side == 0 {
            accounts
                .iter()
                .position(|a| a.key == &underlying_vault_key)
        } else {
            accounts
                .iter()
                .position(|a| a.key == &wrapped_vault_key)
        };
        (side, pos.ok_or(ToroStrategyError::InvalidClaimAccounts)?)
    } else if primary_pos.is_some() && second_pos.is_some() {
        let underlying_pending = st.pending_stacc_rake_underlying;
        let wrapped_pending = st.pending_stacc_rake_wrapped;
        if wrapped_pending > 0 && underlying_pending == 0 {
            (1, second_pos.ok_or(ToroStrategyError::InvalidClaimAccounts)?)
        } else {
            (0, primary_pos.ok_or(ToroStrategyError::InvalidClaimAccounts)?)
        }
    } else if let Some(pos) = primary_pos {
        (0, pos)
    } else if let Some(pos) = second_pos {
        (1, pos)
    } else {
        return Err(ToroStrategyError::InvalidClaimAccounts.into());
    };

    let vault_acc = &accounts[vault_pos];
    let mint_key = if side == 0 {
        Pubkey::new_from_array(st.params.underlying_mint)
    } else {
        Pubkey::new_from_array(st.params.wrapped_mint)
    };
    let mint_pos = accounts
        .iter()
        .position(|a| a.key == &mint_key)
        .ok_or(ToroStrategyError::InvalidClaimAccounts)?;
    let mint_acc = &accounts[mint_pos];
    if !is_token_program(mint_acc.owner) {
        return Err(ToroStrategyError::InvalidTokenProgram.into());
    }
    let token_program_key = *mint_acc.owner;
    if vault_acc.owner != &token_program_key {
        return Err(ToroStrategyError::InvalidTokenProgram.into());
    }
    let token_program_pos = accounts
        .iter()
        .position(|a| a.key == &token_program_key)
        .ok_or(ToroStrategyError::InvalidTokenProgram)?;
    let token_program_acc = &accounts[token_program_pos];
    let vault_balance = validate_vault_account(
        vault_acc,
        &mint_key,
        market_acc.key,
        &token_program_key,
    )?;

    let recipient = Pubkey::from_str_const(stacc_rake::STACC_FEE_RECIPIENT);
    let canonical_ata = ata_address(&recipient, &token_program_key, &mint_key);
    let mut destination_pos: Option<usize> = None;
    for (i, acc) in accounts.iter().enumerate() {
        if i == market_pos || i == vault_pos || i == mint_pos || i == token_program_pos {
            continue;
        }
        if acc.key == &canonical_ata {
            destination_pos = Some(i);
            break;
        }
    }
    if destination_pos.is_none() {
        for (i, acc) in accounts.iter().enumerate() {
            if i == market_pos || i == vault_pos || i == mint_pos || i == token_program_pos {
                continue;
            }
            if acc.owner != &token_program_key {
                continue;
            }
            let data = acc.try_borrow_data()?;
            if data.len() >= settlement::TOKEN_ACCOUNT_MIN_LEN
                && &data[..32] == mint_key.as_ref()
                && &data[32..64] == recipient.as_ref()
            {
                destination_pos = Some(i);
                break;
            }
        }
    }
    let destination_pos = destination_pos.ok_or(ToroStrategyError::InvalidRakeRecipient)?;
    let destination_acc = &accounts[destination_pos];
    let destination_balance = validate_vault_account(
        destination_acc,
        &mint_key,
        &recipient,
        &token_program_key,
    )?;
    let _ = destination_balance;

    let (next_state, claimable) = apply_rake_claim(&st, side, vault_balance)?;
    if claimable == 0 {
        return Ok(());
    }

    // CEI: zero pending rake in state before the transfer CPI.
    write_market(market_acc, &next_state)?;

    let hook_accounts: Vec<AccountInfo> = accounts
        .iter()
        .enumerate()
        .filter(|(i, _)| {
            *i != market_pos
                && *i != vault_pos
                && *i != mint_pos
                && *i != token_program_pos
                && *i != destination_pos
        })
        .map(|(_, a)| a.clone())
        .collect();

    let bump_slice = [state_bump];
    let seeds: [&[u8]; 3] = [MARKET_SEED, &digest, &bump_slice];
    let signer_seeds: &[&[&[u8]]] = &[&seeds];
    settlement::invoke_transfer_checked_signed(
        token_program_acc,
        vault_acc,
        mint_acc,
        destination_acc,
        market_acc,
        claimable,
        &hook_accounts,
        signer_seeds,
    )?;
    msg!("strategy-toro: claimed pending stacc_rake");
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
        psi::discriminator::MARKET_INFO => process_market_info(program_id, accounts),
        psi::discriminator::RESOLVE_ACCOUNTS => {
            let req = psi::parse_instruction::<ResolveRequest>(disc, instruction_data)
                .ok_or(ToroStrategyError::BadTradeRequest)?;
            process_resolve_accounts(program_id, accounts, req)
        }
        psi::discriminator::QUOTE => {
            let req = psi::parse_instruction::<TradeRequest>(disc, instruction_data)
                .ok_or(ToroStrategyError::BadTradeRequest)?;
            process_quote(program_id, accounts, req)
        }
        psi::discriminator::SWAP => {
            let req = psi::parse_instruction::<SwapRequest>(disc, instruction_data)
                .ok_or(ToroStrategyError::BadTradeRequest)?;
            process_swap(program_id, accounts, req)
        }
        settlement::CLAIM_STACC_RAKE_DISC => {
            process_claim_stacc_rake(program_id, accounts, &instruction_data[8..])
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
            underlying_vault_reserve: 2_545_000,
            wrapped_vault_reserve: 2_475_000,
            pending_stacc_rake: 0,
            paid_stacc_rake: 0,
            pending_stacc_rake_underlying: 0,
            pending_stacc_rake_wrapped: 0,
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

    #[test]
    fn real_pda_seed_derivation_matches_manual_find_program_address() {
        let program_id = Pubkey::new_from_array([9u8; 32]);
        let params = sample_state().params;
        let digest = params.policy_digest().expect("digest");
        let (market, bump) = market_pda(&program_id, &params).expect("market pda");
        let (manual_market, manual_bump) =
            Pubkey::find_program_address(&[MARKET_SEED, &digest], &program_id);
        assert_eq!(market, manual_market);
        assert_eq!(bump, manual_bump);

        let other_program = Pubkey::new_from_array([10u8; 32]);
        let (other_market, _) = market_pda(&other_program, &params).expect("other pda");
        assert_ne!(market, other_market);

        let underlying_mint = Pubkey::new_from_array(params.underlying_mint);
        let (vault, vault_bump) = vault_pda(&program_id, &market, &underlying_mint);
        let (manual_vault, manual_vault_bump) = Pubkey::find_program_address(
            &[VAULT_SEED, market.as_ref(), underlying_mint.as_ref()],
            &program_id,
        );
        assert_eq!(vault, manual_vault);
        assert_eq!(vault_bump, manual_vault_bump);

        let signer = pipeline_market_signer(&program_id, &market);
        let router = Pubkey::new_from_array(psi::PIPELINE_PROGRAM_ID);
        let (manual_signer, _) = Pubkey::find_program_address(
            &[psi::seeds::MARKET, program_id.as_ref(), market.as_ref()],
            &router,
        );
        assert_eq!(signer, manual_signer);
    }

    #[test]
    fn full_swap_conservation_and_rake_claim() {
        let st = sample_state();
        let amount_sent = 1_000_000u64;
        let input_vault_balance = st.underlying_vault_reserve + amount_sent;
        let output_vault_balance = st.wrapped_vault_reserve;
        let credited = settlement::credited_input_delta(
            input_vault_balance,
            st.underlying_vault_reserve,
            amount_sent,
        );
        assert_eq!(credited, amount_sent);
        let slot = 42u64;
        let outcome = apply_toro_swap(
            &st,
            0,
            1,
            credited,
            input_vault_balance,
            output_vault_balance,
            slot,
        )
        .expect("swap outcome");
        let expected_quote =
            quote_toro_swap(&st, RatchetState::default(), 0, 1, credited, slot)
                .expect("quote");
        assert_eq!(outcome.gross_out, expected_quote.amount_out);
        assert_eq!(
            outcome.net_out.checked_add(outcome.rake),
            Some(outcome.gross_out)
        );
        let expected_rake = (outcome.gross_out as u128 * stacc_rake::STACC_RAKE_BPS as u128
            / 10_000u128) as u64;
        assert_eq!(outcome.rake, expected_rake);
        assert_eq!(outcome.next_state.pending_stacc_rake, outcome.rake);
        assert_eq!(outcome.next_state.paid_stacc_rake, 0);
        assert_eq!(outcome.next_state.escrow_reserve, expected_quote.next_escrow);
        assert_eq!(outcome.next_state.wrapped_supply, expected_quote.next_supply);
        assert_eq!(outcome.next_state.underlying_vault_reserve, input_vault_balance);
        let post_output_balance = output_vault_balance - outcome.net_out;
        assert_eq!(outcome.next_state.wrapped_vault_reserve, post_output_balance);
        // Rake stayed physically inside the wrapped output vault.
        assert_eq!(
            post_output_balance - (output_vault_balance - outcome.gross_out),
            outcome.rake
        );
        // Claim the accrued rake from the wrapped vault.
        let (claimed_state, claimed) =
            apply_rake_claim(&outcome.next_state, 1, post_output_balance).expect("claim");
        assert_eq!(claimed, outcome.rake);
        assert_eq!(claimed_state.pending_stacc_rake, 0);
        assert_eq!(claimed_state.pending_stacc_rake_wrapped, 0);
        assert_eq!(claimed_state.paid_stacc_rake, outcome.rake);
        assert_eq!(
            claimed_state.paid_stacc_rake + claimed_state.pending_stacc_rake,
            outcome.next_state.paid_stacc_rake + outcome.next_state.pending_stacc_rake
        );
        assert_eq!(claimed_state.wrapped_vault_reserve, post_output_balance - claimed);
        assert_eq!(apply_rake_claim(&claimed_state, 1, post_output_balance - claimed), Ok((claimed_state, 0)));
    }

    #[test]
    fn unwrap_swap_conserves_rake_and_floor() {
        let st = sample_state();
        let amount_sent = 500_000u64;
        let input_vault_balance = st.wrapped_vault_reserve + amount_sent;
        let output_vault_balance = st.underlying_vault_reserve;
        let credited = settlement::credited_input_delta(
            input_vault_balance,
            st.wrapped_vault_reserve,
            amount_sent,
        );
        assert_eq!(credited, amount_sent);
        let nav_before = nav_x64(st.escrow_reserve, st.wrapped_supply).expect("nav");
        let outcome = apply_toro_swap(
            &st,
            1,
            0,
            credited,
            input_vault_balance,
            output_vault_balance,
            43,
        )
        .expect("unwrap outcome");
        let expected_quote =
            quote_toro_swap(&st, RatchetState::default(), 1, 0, credited, 43).expect("quote");
        assert_eq!(outcome.gross_out, expected_quote.amount_out);
        assert_eq!(outcome.net_out + outcome.rake, outcome.gross_out);
        assert_eq!(outcome.next_state.pending_stacc_rake_underlying, outcome.rake);
        assert_eq!(outcome.next_state.pending_stacc_rake, outcome.rake);
        assert_eq!(
            outcome.next_state.underlying_vault_reserve,
            output_vault_balance - outcome.net_out
        );
        let nav_after =
            nav_x64(outcome.next_state.escrow_reserve, outcome.next_state.wrapped_supply)
                .expect("nav");
        assert!(nav_after > nav_before, "unwrap must strictly lift floor");
    }
}
