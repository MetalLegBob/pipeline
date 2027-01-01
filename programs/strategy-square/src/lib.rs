// SPDX-License-Identifier: Apache-2.0
//! Pipeline strategy uniting five flagship primitives for `@staccoverflow`:
//!
//! 1. `$SQUARE` quadratic/anti-cabal Token-2022 transfer-tax/floor model.
//! 2. `r-freestacc` (`pSYRpDqr847kB2nD5ZhjcPsHLV2ZpUxweXm1MwiSTcc`) Sanctum LST
//!    fair-ordering funding hook.
//! 3. `fomox402` / FOMO Capital Tower agent-payable last-bidder-wins auction state.
//! 4. HoloSol versioned Merkle-root LP contribution snapshot verifier.
//! 5. Explicit transparent stacc protocol rake: `STACC_FEE_RECIPIENT` at
//!    `STACC_RAKE_BPS = 10` (0.10%), deducted inside both quote and swap with exact
//!    conservation `net_out + rake == amount_in` at the rake split.
//!
//! Unverified external programs are represented by clearly marked spec/placeholder
//! symbols only. No mainnet program ID is fabricated for `$SQUARE` or `fomox402`.
//!
//! Host-tested prototype implementing the exact five `pipeline-strategy-interface`
//! instructions with checked arithmetic and zero panic-unwrap calls in production paths.

pub mod settlement;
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

// ---------------------------------------------------------------------------
// Pinned references and transparent placeholders
// ---------------------------------------------------------------------------

/// Verified `r-freestacc` quote mint ID used by every market in this strategy.
pub const R_FREESTACC_MINT_ID: &str = "pSYRpDqr847kB2nD5ZhjcPsHLV2ZpUxweXm1MwiSTcc";
/// Verified `r-freestacc` quote mint bytes.
pub const R_FREESTACC_MINT: [u8; 32] = [
    12, 39, 45, 164, 252, 93, 93, 142, 214, 15, 49, 163, 111, 186, 38, 18, 60, 11, 222, 212,
    148, 171, 185, 156, 53, 175, 49, 34, 101, 105, 251, 241,
];
/// Verified Sanctum stake-pool program ID.
pub const SANCTUM_STAKE_POOL_PROGRAM_ID: &str = "SP12tWFxD9oJsVWNavTTBZvMbA6gkAmxtVgxdqvyvhY";
/// Verified `@staccoverflow` mainnet fee recipient wallet.
pub const STACC_FEE_RECIPIENT: &str = "331nEBz4i3XjyaUHVyHnpw9xBoW7D6P1qMPnUPd76Mth";
/// Verified `@staccoverflow` mainnet fee recipient wallet key.
pub const STACC_FEE_RECIPIENT_PUBKEY: Pubkey =
    Pubkey::from_str_const(STACC_FEE_RECIPIENT);
/// Associated Token Account program (`ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL`).
pub const ASSOCIATED_TOKEN_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL");
/// Transparent protocol rake in basis points (`10 bps` = `0.10%`).
pub const STACC_RAKE_BPS: u16 = 10;
/// Basis-point denominator used by the rake split.
pub const RAKE_BPS_DENOMINATOR: u128 = 10_000;

/// Unverified spec placeholder for `$SQUARE`: no mainnet program ID is claimed.
pub const SQUARE_PROGRAM_ID_PLACEHOLDER: &str =
    "UNVERIFIED_SPEC_PLACEHOLDER_NO_MAINNET_SQUARE_ID";
/// Unverified spec placeholder for `fomox402` / FOMO Capital Tower: no ID claimed.
pub const FOMOX402_PROGRAM_ID_PLACEHOLDER: &str =
    "UNVERIFIED_SPEC_PLACEHOLDER_NO_MAINNET_FOMOX402_ID";
/// HoloSol snapshot verifier is a spec model; no mainnet program ID is claimed.
pub const HOLOSOL_SNAPSHOT_PLACEHOLDER: &str =
    "UNVERIFIED_SPEC_PLACEHOLDER_NO_MAINNET_HOLOSOL_ID";

pub const MARKET_MAGIC: [u8; 8] = *b"SQUAREM1";
pub const MARKET_SEED: &[u8] = b"strategy-square-market";

/// Fixed accounts passed after `pipeline_init_market`'s fixed accounts.
pub mod init_strategy_accounts {
    /// Writable quote vault, owned (token authority) by the `market_state` PDA.
    pub const QUOTE_VAULT: usize = pipeline_strategy_interface::init_accounts::LEN;
    /// Writable SQUARE vault, owned (token authority) by the `market_state` PDA.
    pub const SQUARE_VAULT: usize = pipeline_strategy_interface::init_accounts::LEN + 1;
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

// ---------------------------------------------------------------------------
// $SQUARE quadratic anti-cabal constants
// ---------------------------------------------------------------------------

pub const SQUARE_FAST_FLOOR_BPS: u64 = 10;
pub const SQUARE_FAST_FREE: u64 = 2;
pub const SQUARE_FAST_CAP_BPS: u64 = 10_000;
pub const SQUARE_SLOW_FLOOR_BPS: u64 = 2;
pub const SQUARE_SLOW_FREE: u64 = 6;
pub const SQUARE_SLOW_CAP_BPS: u64 = 10_000;
pub const SQUARE_MIN_REF_PPM: u64 = 100;
pub const PPM_DENOMINATOR: u64 = 1_000_000;

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SquareError {
    BadInitData = 8100,
    BadTradeRequest = 8101,
    BadTradeExtra = 8102,
    InvalidMarketState = 8103,
    InvalidMarketSigner = 8104,
    InvalidParams = 8105,
    ExactOutUnsupported = 8106,
    InvalidDirection = 8107,
    EmptyPool = 8108,
    ZeroAmount = 8109,
    ZeroQuoteOutput = 8110,
    ArithmeticOverflow = 8111,
    InsufficientFloorLiquidity = 8112,
    SlippageExceeded = 8113,
    FairOrderViolation = 8114,
    InvalidAuctionBid = 8115,
    AuctionEnded = 8116,
    AuctionNotEnded = 8117,
    PaymentReplay = 8118,
    SnapshotNotConfigured = 8119,
    SnapshotVersionMismatch = 8120,
    InvalidMerkleProof = 8121,
    InvalidLpContribution = 8122,
    InvalidLpAccount = 8123,
    InvalidPaymentRef = 8124,
    NoAuctionLeader = 8125,
}

impl From<SquareError> for ProgramError {
    fn from(error: SquareError) -> Self {
        ProgramError::Custom(error as u32)
    }
}

// ---------------------------------------------------------------------------
// Checked arithmetic helpers
// ---------------------------------------------------------------------------

pub fn mul_div_floor(a: u64, b: u64, den: u64) -> Result<u64, SquareError> {
    if den == 0 {
        return Err(SquareError::ArithmeticOverflow);
    }
    let num = (a as u128)
        .checked_mul(b as u128)
        .ok_or(SquareError::ArithmeticOverflow)?;
    let value = num / (den as u128);
    u64::try_from(value).map_err(|_| SquareError::ArithmeticOverflow)
}

pub fn floor_bps(amount: u64, bps: u16) -> Result<u64, SquareError> {
    if amount == 0 || bps == 0 {
        return Ok(0);
    }
    let num = (amount as u128)
        .checked_mul(bps as u128)
        .ok_or(SquareError::ArithmeticOverflow)?;
    let value = num / RAKE_BPS_DENOMINATOR;
    u64::try_from(value).map_err(|_| SquareError::ArithmeticOverflow)
}

pub fn ceil_bps(amount: u64, bps: u16) -> Result<u64, SquareError> {
    if amount == 0 || bps == 0 {
        return Ok(0);
    }
    let num = (amount as u128)
        .checked_mul(bps as u128)
        .ok_or(SquareError::ArithmeticOverflow)?;
    let value = num.div_ceil(RAKE_BPS_DENOMINATOR);
    u64::try_from(value).map_err(|_| SquareError::ArithmeticOverflow)
}

/// Explicit transparent stacc rake split.
///
/// Splits `amount_in` (the pre-rake amount entering the split) into `(net_out, rake)`
/// with exact conservation `net_out + rake == amount_in`. The rake is floored so
/// rounding dust stays with the trader. Called inside both quote and swap.
#[inline]
pub fn split_stacc_rake(amount_in: u64) -> (u64, u64) {
    let rake = ((amount_in as u128) * (STACC_RAKE_BPS as u128) / RAKE_BPS_DENOMINATOR) as u64;
    let net_out = amount_in.saturating_sub(rake);
    (net_out, rake)
}

// ---------------------------------------------------------------------------
// 1. $SQUARE quadratic anti-cabal Token-2022 transfer-tax/floor model
// ---------------------------------------------------------------------------

#[derive(BorshSerialize, BorshDeserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SquareRatchetState {
    pub fast_slot: u64,
    pub fast_count: u32,
    pub slow_window: u64,
    pub slow_actor: [u8; 32],
    pub slow_count: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SquareRatchetPreview {
    pub next: SquareRatchetState,
    pub fast_n: u64,
    pub slow_m: u64,
    pub fast_bps: u16,
    pub slow_bps: u16,
    pub ratchet_bps: u16,
    pub counted_globally: bool,
    pub birth_exempt: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SquareTaxBreakdown {
    pub fast_bps: u16,
    pub slow_bps: u16,
    pub ratchet_bps: u16,
    pub t22_transfer_fee_bps: u16,
    pub ratchet_fee: u64,
    pub t22_fee: u64,
    pub total_fee: u64,
    pub net_amount: u64,
}

/// Quadratic ratchet rate: `min(cap, floor_bps * n^2)` after `free` free references.
pub fn quadratic_ratchet_bps(
    n: u64,
    floor_bps: u64,
    free: u64,
    cap_bps: u64,
) -> Result<u16, SquareError> {
    if n <= free {
        return Ok(0);
    }
    if floor_bps == 0 || cap_bps == 0 {
        return Ok(0);
    }
    let n128 = n as u128;
    let raw = match n128
        .checked_mul(n128)
        .and_then(|v| v.checked_mul(floor_bps as u128))
    {
        Some(value) => value,
        None => cap_bps as u128,
    };
    let capped = raw.min(cap_bps as u128);
    u16::try_from(capped).map_err(|_| SquareError::ArithmeticOverflow)
}

pub fn square_fast_fee_bps(n: u64) -> Result<u16, SquareError> {
    quadratic_ratchet_bps(
        n,
        SQUARE_FAST_FLOOR_BPS,
        SQUARE_FAST_FREE,
        SQUARE_FAST_CAP_BPS,
    )
}

pub fn square_slow_fee_bps(m: u64) -> Result<u16, SquareError> {
    quadratic_ratchet_bps(
        m,
        SQUARE_SLOW_FLOOR_BPS,
        SQUARE_SLOW_FREE,
        SQUARE_SLOW_CAP_BPS,
    )
}

pub fn quadratic_max_bps(fast_n: u64, slow_m: u64) -> Result<u16, SquareError> {
    Ok(square_fast_fee_bps(fast_n)?.max(square_slow_fee_bps(slow_m)?))
}

/// Whether a transfer is large enough to count on the global fast ratchet
/// (`amount >= 0.01%` of supply). Dust cannot raise anyone else's `k`.
pub fn square_counts_globally(
    amount: u64,
    total_supply: u64,
) -> Result<bool, SquareError> {
    let lhs = (amount as u128)
        .checked_mul(PPM_DENOMINATOR as u128)
        .ok_or(SquareError::ArithmeticOverflow)?;
    let rhs = (total_supply as u128)
        .checked_mul(SQUARE_MIN_REF_PPM as u128)
        .ok_or(SquareError::ArithmeticOverflow)?;
    Ok(lhs >= rhs)
}

/// Previews the two quadratic ratchets for a transfer at `current_slot` by `actor`.
/// The birth slot is exempt: transfers in it neither count nor pay ratchet fees.
pub fn preview_ratchet(
    state: &SquareRatchetState,
    params: &SquareInitParams,
    amount: u64,
    current_slot: u64,
    actor: [u8; 32],
) -> Result<SquareRatchetPreview, SquareError> {
    if amount == 0 {
        return Err(SquareError::ZeroAmount);
    }
    if current_slot == params.birth_slot {
        return Ok(SquareRatchetPreview {
            next: *state,
            fast_n: 0,
            slow_m: 0,
            fast_bps: 0,
            slow_bps: 0,
            ratchet_bps: 0,
            counted_globally: false,
            birth_exempt: true,
        });
    }

    let counted_globally = square_counts_globally(amount, params.square_total_supply)?;
    let mut next = *state;
    let fast_n = if counted_globally {
        let before = if next.fast_slot == current_slot {
            next.fast_count
        } else {
            0
        };
        let after = before
            .checked_add(1)
            .ok_or(SquareError::ArithmeticOverflow)?;
        next.fast_slot = current_slot;
        next.fast_count = after;
        after as u64
    } else {
        0
    };

    let window = current_slot / params.slow_window_slots;
    let slow_before = if next.slow_window == window && next.slow_actor == actor {
        next.slow_count
    } else {
        0
    };
    let slow_m = slow_before
        .checked_add(1)
        .ok_or(SquareError::ArithmeticOverflow)?;
    next.slow_window = window;
    next.slow_actor = actor;
    next.slow_count = slow_m;

    let fast_bps = if counted_globally {
        square_fast_fee_bps(fast_n)?
    } else {
        0
    };
    let slow_bps = square_slow_fee_bps(slow_m)?;
    let ratchet_bps = fast_bps.max(slow_bps);

    Ok(SquareRatchetPreview {
        next,
        fast_n,
        slow_m,
        fast_bps,
        slow_bps,
        ratchet_bps,
        counted_globally,
        birth_exempt: false,
    })
}

/// Combines the `$SQUARE` quadratic floor fee with the configured Token-2022
/// transfer tax. The quadratic part floors (reference `$SQUARE` rule) and the
/// Token-2022 part rounds up (Token-2022 `TransferFee::calculate_fee` convention).
/// Conservation always holds: `net_amount + total_fee == amount`.
pub fn square_transfer_tax(
    amount: u64,
    t22_transfer_fee_bps: u16,
    preview: &SquareRatchetPreview,
) -> Result<SquareTaxBreakdown, SquareError> {
    if amount == 0 {
        return Err(SquareError::ZeroAmount);
    }
    let ratchet_fee = floor_bps(amount, preview.ratchet_bps)?;
    let t22_fee = ceil_bps(amount, t22_transfer_fee_bps)?;
    let combined = ratchet_fee
        .checked_add(t22_fee)
        .ok_or(SquareError::ArithmeticOverflow)?;
    let total_fee = combined.min(amount);
    let net_amount = amount
        .checked_sub(total_fee)
        .ok_or(SquareError::ArithmeticOverflow)?;
    Ok(SquareTaxBreakdown {
        fast_bps: preview.fast_bps,
        slow_bps: preview.slow_bps,
        ratchet_bps: preview.ratchet_bps,
        t22_transfer_fee_bps,
        ratchet_fee,
        t22_fee,
        total_fee,
        net_amount,
    })
}

/// Constant-product output with floor rounding and checked `u128` intermediates.
pub fn constant_product_out(
    amount_in: u64,
    reserve_in: u64,
    reserve_out: u64,
) -> Result<u64, SquareError> {
    if reserve_in == 0 || reserve_out == 0 {
        return Err(SquareError::EmptyPool);
    }
    if amount_in == 0 {
        return Ok(0);
    }
    let numerator = (amount_in as u128)
        .checked_mul(reserve_out as u128)
        .ok_or(SquareError::ArithmeticOverflow)?;
    let denominator = (reserve_in as u128)
        .checked_add(amount_in as u128)
        .ok_or(SquareError::ArithmeticOverflow)?;
    let value = numerator / denominator;
    u64::try_from(value).map_err(|_| SquareError::ArithmeticOverflow)
}

fn checked_mul_u64(a: u64, b: u64) -> Result<u64, SquareError> {
    let value = (a as u128)
        .checked_mul(b as u128)
        .ok_or(SquareError::ArithmeticOverflow)?;
    u64::try_from(value).map_err(|_| SquareError::ArithmeticOverflow)
}

// ---------------------------------------------------------------------------
// 2. r-freestacc Sanctum LST fair-ordering funding hook
// ---------------------------------------------------------------------------

#[derive(BorshSerialize, BorshDeserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct FundingHookParams {
    /// Pinned to `SANCTUM_STAKE_POOL_PROGRAM_ID` during validation.
    pub sanctum_stake_pool_program: [u8; 32],
    /// Share of collected square tax routed into the funding pool, in bps.
    pub funding_share_bps: u16,
    /// Require strictly increasing fair-order keys within each funding epoch.
    pub fair_ordering: bool,
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FundingState {
    pub last_epoch: u64,
    pub last_order_key: [u8; 32],
    pub has_order: bool,
    pub funding_pool_accrued: u64,
    pub treasury_accrued: u64,
    pub last_funding_side: u8,
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FundingSide {
    Quote = 0,
    Square = 1,
    Tie = 2,
}

impl FundingSide {
    fn as_u8(self) -> u8 {
        match self {
            FundingSide::Quote => 0,
            FundingSide::Square => 1,
            FundingSide::Tie => 2,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FundingSplit {
    pub to_quote: u64,
    pub to_square: u64,
    pub treasury: u64,
    pub side: FundingSide,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FundingOrderContext {
    pub epoch: u64,
    pub order_key: [u8; 32],
    pub has_order: bool,
}

/// Deterministic fair-order key for `(epoch, actor)`: SHA-256 over a domain
/// separator, the epoch in little-endian, and the actor key.
pub fn fair_order_key(epoch: u64, actor: [u8; 32]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"strategy-square:fair-order:v1");
    h.update(epoch.to_le_bytes());
    h.update(actor);
    h.finalize().into()
}

/// Validates fair ordering for a funding event. Epochs must be non-decreasing; within
/// the same epoch the fair-order key must strictly increase (rejecting replays/ties).
pub fn validate_fair_order(
    state: &FundingState,
    params: &FundingHookParams,
    epoch: u64,
    actor: [u8; 32],
) -> Result<FundingOrderContext, SquareError> {
    if !params.fair_ordering {
        return Ok(FundingOrderContext {
            epoch: state.last_epoch,
            order_key: state.last_order_key,
            has_order: state.has_order,
        });
    }
    if epoch < state.last_epoch {
        return Err(SquareError::FairOrderViolation);
    }
    let order_key = fair_order_key(epoch, actor);
    if epoch == state.last_epoch && state.has_order && order_key <= state.last_order_key {
        return Err(SquareError::FairOrderViolation);
    }
    Ok(FundingOrderContext {
        epoch,
        order_key,
        has_order: true,
    })
}

/// Splits collected square tax into a fair-ordering funding pool, routed to the
/// underweight reserve side (or split 50/50 on a tie), plus the remaining treasury.
/// Conservation: `to_quote + to_square + treasury == fee_amount`.
pub fn funding_split(
    fee_amount: u64,
    quote_reserve: u64,
    square_reserve: u64,
    params: &FundingHookParams,
) -> Result<FundingSplit, SquareError> {
    let share = floor_bps(fee_amount, params.funding_share_bps)?;
    let treasury = fee_amount
        .checked_sub(share)
        .ok_or(SquareError::ArithmeticOverflow)?;
    let (to_quote, to_square, side) = if quote_reserve < square_reserve {
        (share, 0, FundingSide::Quote)
    } else if square_reserve < quote_reserve {
        (0, share, FundingSide::Square)
    } else {
        let half = share / 2;
        let rest = share
            .checked_sub(half)
            .ok_or(SquareError::ArithmeticOverflow)?;
        (half, rest, FundingSide::Tie)
    };
    Ok(FundingSplit {
        to_quote,
        to_square,
        treasury,
        side,
    })
}

// ---------------------------------------------------------------------------
// 3. fomox402 / FOMO Capital Tower agent-payable last-bidder-wins auction state
// ---------------------------------------------------------------------------

#[derive(BorshSerialize, BorshDeserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct AuctionParams {
    pub start_secs: u32,
    pub window_secs: u32,
    pub extend_secs: u32,
    pub min_bid: u64,
    pub bid_increment_bps: u16,
    pub agent_bounty_bps: u16,
}

impl AuctionParams {
    pub fn validate(&self) -> Result<(), SquareError> {
        if self.start_secs == 0
            || self.window_secs == 0
            || self.extend_secs == 0
            || self.min_bid == 0
            || self.bid_increment_bps as u64 > BPS_DENOMINATOR
            || self.agent_bounty_bps as u64 > BPS_DENOMINATOR
        {
            return Err(SquareError::InvalidParams);
        }
        Ok(())
    }
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct AuctionState {
    pub round: u64,
    pub leader: [u8; 32],
    pub highest_bid: u64,
    pub start_ts: i64,
    pub end_ts: i64,
    pub last_bid_ts: i64,
    pub last_agent: [u8; 32],
    pub last_payment_ref: [u8; 32],
    pub bid_count: u64,
    pub pot_quote: u64,
    pub agent_bounty_paid: u64,
    pub settled: bool,
    pub winner: [u8; 32],
    pub winner_payout: u64,
}

impl AuctionState {
    pub fn new() -> Self {
        Self {
            round: 1,
            leader: [0u8; 32],
            highest_bid: 0,
            start_ts: 0,
            end_ts: 0,
            last_bid_ts: 0,
            last_agent: [0u8; 32],
            last_payment_ref: [0u8; 32],
            bid_count: 0,
            pot_quote: 0,
            agent_bounty_paid: 0,
            settled: false,
            winner: [0u8; 32],
            winner_payout: 0,
        }
    }
}

impl Default for AuctionState {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AuctionBidOutcome {
    pub accepted_bid: u64,
    pub agent_bounty: u64,
    pub pot_contribution: u64,
    pub new_leader: bool,
    pub extended: bool,
    pub next_end_ts: i64,
    pub round: u64,
}

/// Places an agent-payable last-bidder-wins bid. The bid must meet `min_bid`, outbid
/// the current leader by `bid_increment_bps`, carry a fresh `payment_ref`, and arrive
/// before `end_ts`. A record bid with less than `window_secs` remaining extends the
/// clock to at least `now_ts + extend_secs` (never shortening the existing deadline).
/// Conservation: `agent_bounty + pot_contribution == accepted_bid`.
pub fn apply_agent_bid(
    auction: &mut AuctionState,
    params: &AuctionParams,
    bidder: [u8; 32],
    agent: [u8; 32],
    payment_ref: [u8; 32],
    bid_amount: u64,
    now_ts: i64,
) -> Result<AuctionBidOutcome, SquareError> {
    if bid_amount == 0 || bid_amount < params.min_bid {
        return Err(SquareError::InvalidAuctionBid);
    }
    if payment_ref == [0u8; 32] {
        return Err(SquareError::InvalidPaymentRef);
    }
    if auction.settled {
        return Err(SquareError::AuctionEnded);
    }
    if auction.end_ts != 0 && now_ts >= auction.end_ts {
        return Err(SquareError::AuctionEnded);
    }
    if auction.bid_count > 0 && auction.last_payment_ref == payment_ref {
        return Err(SquareError::PaymentReplay);
    }
    if auction.bid_count > 0 {
        let increment = ceil_bps(auction.highest_bid, params.bid_increment_bps)?;
        let min_next = auction
            .highest_bid
            .checked_add(increment)
            .ok_or(SquareError::ArithmeticOverflow)?;
        if bid_amount <= auction.highest_bid || bid_amount < min_next {
            return Err(SquareError::InvalidAuctionBid);
        }
    }

    let agent_bounty = if agent == [0u8; 32] {
        0
    } else {
        floor_bps(bid_amount, params.agent_bounty_bps)?
    };
    let pot_contribution = bid_amount
        .checked_sub(agent_bounty)
        .ok_or(SquareError::ArithmeticOverflow)?;

    let mut next_end = if auction.end_ts == 0 {
        now_ts.saturating_add(params.start_secs as i64)
    } else {
        auction.end_ts
    };
    let remaining = next_end.saturating_sub(now_ts);
    let extended = remaining < params.window_secs as i64;
    if extended {
        let candidate = now_ts.saturating_add(params.extend_secs as i64);
        if candidate > next_end {
            next_end = candidate;
        }
    }

    let new_leader = auction.bid_count == 0 || bid_amount > auction.highest_bid;
    if auction.bid_count == 0 {
        auction.start_ts = now_ts;
    }
    auction.leader = bidder;
    auction.highest_bid = bid_amount;
    auction.end_ts = next_end;
    auction.last_bid_ts = now_ts;
    auction.last_agent = agent;
    auction.last_payment_ref = payment_ref;
    auction.bid_count = auction
        .bid_count
        .checked_add(1)
        .ok_or(SquareError::ArithmeticOverflow)?;
    auction.pot_quote = auction
        .pot_quote
        .checked_add(pot_contribution)
        .ok_or(SquareError::ArithmeticOverflow)?;
    auction.agent_bounty_paid = auction
        .agent_bounty_paid
        .checked_add(agent_bounty)
        .ok_or(SquareError::ArithmeticOverflow)?;

    Ok(AuctionBidOutcome {
        accepted_bid: bid_amount,
        agent_bounty,
        pot_contribution,
        new_leader,
        extended,
        next_end_ts: next_end,
        round: auction.round,
    })
}

/// Settles a finished last-bidder-wins round to the current leader.
pub fn settle_auction(auction: &mut AuctionState, now_ts: i64) -> Result<u64, SquareError> {
    if auction.settled {
        return Err(SquareError::AuctionEnded);
    }
    if auction.end_ts == 0 || now_ts < auction.end_ts {
        return Err(SquareError::AuctionNotEnded);
    }
    if auction.leader == [0u8; 32] {
        return Err(SquareError::NoAuctionLeader);
    }
    let payout = auction.pot_quote;
    auction.settled = true;
    auction.winner = auction.leader;
    auction.winner_payout = payout;
    auction.pot_quote = 0;
    Ok(payout)
}

// ---------------------------------------------------------------------------
// 4. HoloSol versioned Merkle-root LP contribution snapshot verifier
// ---------------------------------------------------------------------------

#[derive(BorshSerialize, BorshDeserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct LpContributionLeaf {
    pub version: u32,
    pub account: [u8; 32],
    pub contribution: u64,
    pub locked_until_slot: u64,
    pub nonce: u64,
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct LpSnapshotState {
    pub version: u32,
    pub root: [u8; 32],
    pub total_contribution: u64,
    pub slot: u64,
    pub verified_calls: u64,
    pub last_verified_contribution: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VerifiedLp {
    pub leaf_hash: [u8; 32],
    pub contribution: u64,
    pub eligible: u64,
    pub locked: bool,
}

/// Domain-separated LP contribution leaf hash.
pub fn lp_leaf_hash(leaf: &LpContributionLeaf) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"holosol-lp-contribution-v1");
    h.update([0u8]);
    h.update(leaf.version.to_le_bytes());
    h.update(leaf.account);
    h.update(leaf.contribution.to_le_bytes());
    h.update(leaf.locked_until_slot.to_le_bytes());
    h.update(leaf.nonce.to_le_bytes());
    h.finalize().into()
}

/// Domain-separated Merkle parent hash.
pub fn merkle_parent(left: &[u8; 32], right: &[u8; 32]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update([1u8]);
    h.update(left);
    h.update(right);
    h.finalize().into()
}

/// Verifies an index-ordered Merkle proof for `leaf` against `root`.
pub fn verify_lp_proof(
    root: &[u8; 32],
    leaf: &LpContributionLeaf,
    leaf_index: u32,
    proof: &[[u8; 32]],
) -> bool {
    if proof.len() > 64 {
        return false;
    }
    let mut node = lp_leaf_hash(leaf);
    let mut idx = leaf_index;
    for sibling in proof {
        if idx & 1 == 0 {
            node = merkle_parent(&node, sibling);
        } else {
            node = merkle_parent(sibling, &node);
        }
        idx >>= 1;
    }
    if idx != 0 {
        return false;
    }
    node == *root
}

/// Verifies a versioned LP contribution leaf against the market's pinned snapshot.
pub fn verify_lp_contribution(
    snapshot: &LpSnapshotState,
    leaf: &LpContributionLeaf,
    leaf_index: u32,
    proof: &[[u8; 32]],
    current_slot: u64,
) -> Result<VerifiedLp, SquareError> {
    if snapshot.version == 0 || snapshot.root == [0u8; 32] {
        return Err(SquareError::SnapshotNotConfigured);
    }
    if leaf.version != snapshot.version {
        return Err(SquareError::SnapshotVersionMismatch);
    }
    if leaf.account == [0u8; 32] {
        return Err(SquareError::InvalidLpAccount);
    }
    if leaf.contribution == 0 || leaf.contribution > snapshot.total_contribution {
        return Err(SquareError::InvalidLpContribution);
    }
    if !verify_lp_proof(&snapshot.root, leaf, leaf_index, proof) {
        return Err(SquareError::InvalidMerkleProof);
    }
    let locked = leaf.locked_until_slot > current_slot;
    let eligible = if locked { 0 } else { leaf.contribution };
    Ok(VerifiedLp {
        leaf_hash: lp_leaf_hash(leaf),
        contribution: leaf.contribution,
        eligible,
        locked,
    })
}

// ---------------------------------------------------------------------------
// Market parameters, state and trade extra
// ---------------------------------------------------------------------------

#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct SquareInitParams {
    /// Must equal `R_FREESTACC_MINT` (`pSYRpDqr...`).
    pub quote_mint: [u8; 32],
    pub square_mint: [u8; 32],
    pub quote_vault: [u8; 32],
    pub square_vault: [u8; 32],
    /// Floor price in quote base units per 1 SQUARE base unit.
    pub floor_price_quote_per_square: u64,
    pub square_total_supply: u64,
    pub t22_transfer_fee_bps: u16,
    pub slow_window_slots: u64,
    pub birth_slot: u64,
    pub funding: FundingHookParams,
    pub auction: AuctionParams,
    pub lp_snapshot_version: u32,
    pub lp_snapshot_root: [u8; 32],
    pub lp_snapshot_total: u64,
    pub lp_snapshot_slot: u64,
    pub creator_referrer: [u8; 32],
}

impl SquareInitParams {
    pub fn validate(&self) -> Result<(), SquareError> {
        let sanctum = Pubkey::from_str_const(SANCTUM_STAKE_POOL_PROGRAM_ID).to_bytes();
        if self.quote_mint != R_FREESTACC_MINT
            || self.quote_mint == self.square_mint
            || self.quote_vault == self.square_vault
            || self.floor_price_quote_per_square == 0
            || self.square_total_supply == 0
            || self.t22_transfer_fee_bps as u64 >= BPS_DENOMINATOR
            || self.slow_window_slots == 0
            || self.funding.sanctum_stake_pool_program != sanctum
            || self.funding.funding_share_bps as u64 > BPS_DENOMINATOR
        {
            return Err(SquareError::InvalidParams);
        }
        self.auction.validate()?;
        let root_zero = self.lp_snapshot_root == [0u8; 32];
        if (self.lp_snapshot_version == 0) != root_zero {
            return Err(SquareError::InvalidParams);
        }
        if self.lp_snapshot_version == 0 && self.lp_snapshot_total != 0 {
            return Err(SquareError::InvalidParams);
        }
        if self.lp_snapshot_version != 0 && self.lp_snapshot_total == 0 {
            return Err(SquareError::InvalidParams);
        }
        Ok(())
    }

    pub fn digest(&self) -> Result<[u8; 32], SquareError> {
        let enc = borsh::to_vec(self).map_err(|_| SquareError::BadInitData)?;
        let mut h = Sha256::new();
        h.update(&enc);
        Ok(h.finalize().into())
    }
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct SquareMarketState {
    pub magic: [u8; 8],
    pub market_signer: [u8; 32],
    /// Canonical bump for `[MARKET_SEED, digest(params)]`, letting the state PDA sign
    /// token transfers out of its vaults.
    pub bump: u8,
    pub params: SquareInitParams,
    pub quote_reserve: u64,
    pub square_reserve: u64,
    pub ratchet: SquareRatchetState,
    pub auction: AuctionState,
    pub funding: FundingState,
    pub lp: LpSnapshotState,
    pub rake_accrued_quote: u64,
    pub rake_accrued_square: u64,
    /// Conserved transparent stacc rake ledger denominated in quote tokens.
    pub rake_quote: settlement::RakeLedger,
    /// Conserved transparent stacc rake ledger denominated in SQUARE tokens.
    pub rake_square: settlement::RakeLedger,
    pub swaps: u64,
}

impl SquareMarketState {
    pub fn new(market_signer: [u8; 32], params: SquareInitParams) -> Self {
        let lp = LpSnapshotState {
            version: params.lp_snapshot_version,
            root: params.lp_snapshot_root,
            total_contribution: params.lp_snapshot_total,
            slot: params.lp_snapshot_slot,
            verified_calls: 0,
            last_verified_contribution: 0,
        };
        Self {
            magic: MARKET_MAGIC,
            market_signer,
            bump: 0,
            params,
            quote_reserve: 0,
            square_reserve: 0,
            ratchet: SquareRatchetState::default(),
            auction: AuctionState::new(),
            funding: FundingState::default(),
            lp,
            rake_accrued_quote: 0,
            rake_accrued_square: 0,
            rake_quote: settlement::RakeLedger::default(),
            rake_square: settlement::RakeLedger::default(),
            swaps: 0,
        }
    }
}

/// Strategy-specific `TradeRequest.extra` payload. Empty bytes decode to defaults.
#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct SquareTradeExtra {
    pub current_slot: u64,
    pub now_ts: i64,
    pub actor: [u8; 32],
    pub funding_epoch: u64,
    pub auction_bid: u64,
    pub agent: [u8; 32],
    pub payment_ref: [u8; 32],
    pub lp_leaf: Option<LpContributionLeaf>,
    pub lp_leaf_index: u32,
    pub lp_proof: Vec<[u8; 32]>,
}

pub fn decode_square_extra(bytes: &[u8]) -> Result<SquareTradeExtra, SquareError> {
    if bytes.is_empty() {
        return Ok(SquareTradeExtra::default());
    }
    SquareTradeExtra::try_from_slice(bytes).map_err(|_| SquareError::BadTradeExtra)
}

fn normalize_extra(mut extra: SquareTradeExtra, trader: Option<[u8; 32]>) -> SquareTradeExtra {
    if extra.actor == [0u8; 32] {
        if let Some(who) = trader {
            extra.actor = who;
        }
    }
    extra
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SquareSwapOutcome {
    /// Input kept by the strategy, including any quote routed to the auction pot.
    pub amount_in: u64,
    /// Output before the stacc rake split.
    pub gross_out: u64,
    /// Pre-rake amount entering `split_stacc_rake` (`net_out + rake == rake_base`).
    pub rake_base: u64,
    /// Net output sent to the trader after tax and rake.
    pub amount_out: u64,
    /// Transparent stacc rake retained for `STACC_FEE_RECIPIENT`.
    pub rake: u64,
    pub rake_recipient: &'static str,
    pub square_tax: SquareTaxBreakdown,
    pub funding: FundingSplit,
    pub auction_bid: Option<AuctionBidOutcome>,
    pub lp_verified: Option<VerifiedLp>,
    pub next_quote_reserve: u64,
    pub next_square_reserve: u64,
}

/// Shared quote and swap transition. Both `pipeline_quote` (on a clone) and
/// `pipeline_swap` call this exact function, so quotes and swaps always agree and
/// both deduct the transparent stacc rake.
#[inline(never)]
pub fn apply_swap(
    state: &mut SquareMarketState,
    input_index: u8,
    output_index: u8,
    amount_in: u64,
    extra: &SquareTradeExtra,
) -> Result<SquareSwapOutcome, SquareError> {
    if state.magic != MARKET_MAGIC {
        return Err(SquareError::InvalidMarketState);
    }
    state.params.validate()?;
    if amount_in == 0 {
        return Err(SquareError::ZeroAmount);
    }
    if input_index == output_index || input_index > 1 || output_index > 1 {
        return Err(SquareError::InvalidDirection);
    }
    if state.quote_reserve == 0 || state.square_reserve == 0 {
        return Err(SquareError::EmptyPool);
    }

    let leaf_verified = match &extra.lp_leaf {
        Some(leaf) => {
            if leaf.account != extra.actor || extra.actor == [0u8; 32] {
                return Err(SquareError::InvalidLpAccount);
            }
            Some(verify_lp_contribution(
                &state.lp,
                leaf,
                extra.lp_leaf_index,
                &extra.lp_proof,
                extra.current_slot,
            )?)
        }
        None => {
            if !extra.lp_proof.is_empty() {
                return Err(SquareError::InvalidMerkleProof);
            }
            None
        }
    };

    let preview = preview_ratchet(
        &state.ratchet,
        &state.params,
        amount_in,
        extra.current_slot,
        extra.actor,
    )?;
    let order = validate_fair_order(
        &state.funding,
        &state.params.funding,
        extra.funding_epoch,
        extra.actor,
    )?;

    if extra.auction_bid > 0 && !(input_index == 0 && output_index == 1) {
        return Err(SquareError::InvalidAuctionBid);
    }

    let mut next_auction = state.auction.clone();
    let mut auction_outcome = None;
    let mut swap_input = amount_in;
    if extra.auction_bid > 0 {
        if extra.auction_bid > amount_in {
            return Err(SquareError::InvalidAuctionBid);
        }
        if extra.actor == [0u8; 32] {
            return Err(SquareError::InvalidAuctionBid);
        }
        let outcome = apply_agent_bid(
            &mut next_auction,
            &state.params.auction,
            extra.actor,
            extra.agent,
            extra.payment_ref,
            extra.auction_bid,
            extra.now_ts,
        )?;
        auction_outcome = Some(outcome);
        swap_input = amount_in
            .checked_sub(extra.auction_bid)
            .ok_or(SquareError::ArithmeticOverflow)?;
        if swap_input == 0 {
            return Err(SquareError::ZeroQuoteOutput);
        }
    }

    let (gross_out, next_quote_reserve, next_square_reserve, tax, rake_base, net_out, rake) =
        if input_index == 0 && output_index == 1 {
            let cpmm_out =
                constant_product_out(swap_input, state.quote_reserve, state.square_reserve)?;
            let floor_max = swap_input / state.params.floor_price_quote_per_square;
            let gross = cpmm_out.min(floor_max);
            if gross == 0 {
                return Err(SquareError::ZeroQuoteOutput);
            }
            let tax = square_transfer_tax(
                gross,
                state.params.t22_transfer_fee_bps,
                &preview,
            )?;
            let mut ledger = state.rake_square;
            let (net_out, rake) = ledger
                .split_and_accrue(tax.net_amount, STACC_RAKE_BPS)
                .map_err(|_| SquareError::ArithmeticOverflow)?;
            state.rake_square = ledger;
            if net_out == 0 {
                return Err(SquareError::ZeroQuoteOutput);
            }
            let next_quote = state
                .quote_reserve
                .checked_add(swap_input)
                .ok_or(SquareError::ArithmeticOverflow)?;
            let next_square = state
                .square_reserve
                .checked_sub(net_out)
                .and_then(|v| v.checked_sub(rake))
                .ok_or(SquareError::ArithmeticOverflow)?;
            (gross, next_quote, next_square, tax, tax.net_amount, net_out, rake)
        } else {
            let tax = square_transfer_tax(
                amount_in,
                state.params.t22_transfer_fee_bps,
                &preview,
            )?;
            let net_square_in = tax.net_amount;
            if net_square_in == 0 {
                return Err(SquareError::ZeroQuoteOutput);
            }
            let cpmm_out =
                constant_product_out(net_square_in, state.square_reserve, state.quote_reserve)?;
            let floor_min =
                checked_mul_u64(net_square_in, state.params.floor_price_quote_per_square)?;
            let gross = if cpmm_out < floor_min {
                if floor_min > state.quote_reserve {
                    return Err(SquareError::InsufficientFloorLiquidity);
                }
                floor_min
            } else {
                cpmm_out
            };
            if gross == 0 {
                return Err(SquareError::ZeroQuoteOutput);
            }
            let mut ledger = state.rake_quote;
            let (net_out, rake) = ledger
                .split_and_accrue(gross, STACC_RAKE_BPS)
                .map_err(|_| SquareError::ArithmeticOverflow)?;
            state.rake_quote = ledger;
            if net_out == 0 {
                return Err(SquareError::ZeroQuoteOutput);
            }
            let next_square = state
                .square_reserve
                .checked_add(amount_in)
                .ok_or(SquareError::ArithmeticOverflow)?;
            let next_quote = state
                .quote_reserve
                .checked_sub(net_out)
                .and_then(|v| v.checked_sub(rake))
                .ok_or(SquareError::ArithmeticOverflow)?;
            (gross, next_quote, next_square, tax, gross, net_out, rake)
        };

    let funding = funding_split(
        tax.total_fee,
        state.quote_reserve,
        state.square_reserve,
        &state.params.funding,
    )?;

    state.quote_reserve = next_quote_reserve;
    state.square_reserve = next_square_reserve;
    state.ratchet = preview.next;
    state.funding.last_epoch = order.epoch;
    state.funding.last_order_key = order.order_key;
    state.funding.has_order = order.has_order;
    let funding_pool = funding
        .to_quote
        .checked_add(funding.to_square)
        .ok_or(SquareError::ArithmeticOverflow)?;
    state.funding.funding_pool_accrued = state
        .funding
        .funding_pool_accrued
        .checked_add(funding_pool)
        .ok_or(SquareError::ArithmeticOverflow)?;
    state.funding.treasury_accrued = state
        .funding
        .treasury_accrued
        .checked_add(funding.treasury)
        .ok_or(SquareError::ArithmeticOverflow)?;
    state.funding.last_funding_side = funding.side.as_u8();
    if auction_outcome.is_some() {
        state.auction = next_auction;
    }
    if let Some(verified) = leaf_verified {
        state.lp.last_verified_contribution = verified.eligible;
        state.lp.verified_calls = state
            .lp
            .verified_calls
            .checked_add(1)
            .ok_or(SquareError::ArithmeticOverflow)?;
    }
    if input_index == 0 && output_index == 1 {
        state.rake_accrued_square = state
            .rake_accrued_square
            .checked_add(rake)
            .ok_or(SquareError::ArithmeticOverflow)?;
    } else {
        state.rake_accrued_quote = state
            .rake_accrued_quote
            .checked_add(rake)
            .ok_or(SquareError::ArithmeticOverflow)?;
    }
    state.swaps = state
        .swaps
        .checked_add(1)
        .ok_or(SquareError::ArithmeticOverflow)?;

    Ok(SquareSwapOutcome {
        amount_in,
        gross_out,
        rake_base,
        amount_out: net_out,
        rake,
        rake_recipient: STACC_FEE_RECIPIENT,
        square_tax: tax,
        funding,
        auction_bid: auction_outcome,
        lp_verified: leaf_verified,
        next_quote_reserve,
        next_square_reserve,
    })
}

// ---------------------------------------------------------------------------
// PDA helpers and account handlers
// ---------------------------------------------------------------------------

pub fn market_pda(
    program_id: &Pubkey,
    params: &SquareInitParams,
) -> Result<(Pubkey, u8), SquareError> {
    let digest = params.digest()?;
    Ok(Pubkey::find_program_address(
        &[MARKET_SEED, &digest],
        program_id,
    ))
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

fn load_market(account: &AccountInfo, program_id: &Pubkey) -> Result<SquareMarketState, ProgramError> {
    if account.owner != program_id {
        return Err(SquareError::InvalidMarketState.into());
    }
    let data = account.try_borrow_data()?;
    if data.len() < 8 || data[..8] != MARKET_MAGIC {
        return Err(SquareError::InvalidMarketState.into());
    }
    let mut slice: &[u8] = &data;
    SquareMarketState::deserialize(&mut slice)
        .map_err(|_| SquareError::InvalidMarketState.into())
}

fn store_market(account: &AccountInfo, state: &SquareMarketState) -> ProgramResult {
    let enc = borsh::to_vec(state).map_err(|_| SquareError::InvalidMarketState)?;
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
        return Err(SquareError::InvalidMarketState.into());
    }
    let data = account.try_borrow_data()?;
    if data.len() < settlement::TOKEN_ACCOUNT_MIN_LEN {
        return Err(ProgramError::InvalidAccountData);
    }
    if settlement::read_token_mint(&data)? != *expected_mint {
        return Err(SquareError::InvalidMarketState.into());
    }
    if settlement::read_token_owner(&data)? != *authority {
        return Err(SquareError::InvalidMarketState.into());
    }
    Ok(())
}

fn market_seed_bytes<'a>(digest: &'a [u8; 32], bump: &'a [u8; 1]) -> [&'a [u8]; 3] {
    [MARKET_SEED, digest, bump]
}

fn process_quote(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    instruction_data: &[u8],
    disc: [u8; 8],
) -> ProgramResult {
    let req = psi::parse_instruction::<TradeRequest>(disc, instruction_data)
        .ok_or(SquareError::BadTradeRequest)?;
    if req.mode != TradeMode::ExactIn {
        return Err(SquareError::ExactOutUnsupported.into());
    }
    if accounts.len() < trade_accounts::LEN {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let state = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
    let extra = normalize_extra(decode_square_extra(&req.extra)?, req.trader);
    let mut preview_state = state;
    let outcome = apply_swap(
        &mut preview_state,
        req.input_index,
        req.output_index,
        req.amount,
        &extra,
    )?;
    let result = QuoteResult {
        amount_in: outcome.amount_in,
        amount_out: outcome.amount_out,
    };
    let encoded = borsh::to_vec(&result).map_err(|_| SquareError::BadTradeRequest)?;
    set_return_data(&encoded);
    Ok(())
}

fn process_market_info(program_id: &Pubkey, accounts: &[AccountInfo]) -> ProgramResult {
    if accounts.len() < info_accounts::LEN {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let state = load_market(&accounts[info_accounts::MARKET_STATE], program_id)?;
    let info = MarketInfo {
        mints: vec![state.params.quote_mint, state.params.square_mint],
        vaults: vec![state.params.quote_vault, state.params.square_vault],
        supports_exact_out: false,
    };
    set_return_data(&psi::encode_market_info(&info, Some(0)));
    Ok(())
}

fn process_resolve_accounts(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    instruction_data: &[u8],
    disc: [u8; 8],
) -> ProgramResult {
    let req = psi::parse_instruction::<ResolveRequest>(disc, instruction_data)
        .ok_or(SquareError::BadTradeRequest)?;
    if accounts.len() < trade_accounts::LEN {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let state = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
    if req.trade.input_index == req.trade.output_index
        || req.trade.input_index > 1
        || req.trade.output_index > 1
    {
        return Err(SquareError::InvalidDirection.into());
    }
    let out_vault = if req.trade.output_index == 0 {
        state.params.quote_vault
    } else {
        state.params.square_vault
    };
    let result = ResolveResult {
        accounts: vec![AccountRef {
            address: out_vault,
            writable: true,
        }],
        complete: true,
    };
    let encoded = borsh::to_vec(&result).map_err(|_| SquareError::BadTradeRequest)?;
    set_return_data(&encoded);
    Ok(())
}

fn process_init_market(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    instruction_data: &[u8],
) -> ProgramResult {
    let raw = psi::parse_instruction::<Vec<u8>>(psi::discriminator::INIT_MARKET, instruction_data)
        .ok_or(SquareError::BadInitData)?;
    let params =
        SquareInitParams::try_from_slice(&raw).map_err(|_| SquareError::BadInitData)?;
    params.validate()?;
    if accounts.len() < init_strategy_accounts::LEN {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let (expected, bump) = market_pda(program_id, &params)?;
    let state_acc = &accounts[init_accounts::MARKET_STATE];
    if state_acc.key != &expected {
        return Err(SquareError::InvalidMarketState.into());
    }
    let signer_key = pipeline_market_signer(program_id, state_acc.key);
    if accounts[init_accounts::MARKET_SIGNER].key != &signer_key {
        return Err(SquareError::InvalidMarketSigner.into());
    }
    let payer = &accounts[init_accounts::PAYER];
    if !payer.is_signer {
        return Err(ProgramError::MissingRequiredSignature);
    }
    let system_program = &accounts[init_accounts::SYSTEM_PROGRAM];
    if system_program.key.to_bytes() != settlement::SYSTEM_PROGRAM_ID {
        return Err(ProgramError::IncorrectProgramId);
    }
    let quote_vault_acc = &accounts[init_strategy_accounts::QUOTE_VAULT];
    let square_vault_acc = &accounts[init_strategy_accounts::SQUARE_VAULT];
    let state_key_bytes = state_acc.key.to_bytes();
    validate_vault(
        quote_vault_acc,
        &params.quote_vault,
        &params.quote_mint,
        &state_key_bytes,
    )?;
    validate_vault(
        square_vault_acc,
        &params.square_vault,
        &params.square_mint,
        &state_key_bytes,
    )?;
    let quote_reserve = {
        let data = quote_vault_acc.try_borrow_data()?;
        settlement::read_token_amount(&data)?
    };
    let square_reserve = {
        let data = square_vault_acc.try_borrow_data()?;
        settlement::read_token_amount(&data)?
    };
    let mut state = SquareMarketState::new(signer_key.to_bytes(), params);
    state.bump = bump;
    state.quote_reserve = quote_reserve;
    state.square_reserve = square_reserve;
    let enc = borsh::to_vec(&state).map_err(|_| SquareError::BadInitData)?;
    let space = enc.len();
    let lamports = Rent::get()?.minimum_balance(space);
    let digest = state.params.digest()?;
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
    msg!("strategy-square: initialized unified market");
    Ok(())
}

fn execute_swap(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    req: &SwapRequest,
) -> ProgramResult {
    if req.trade.mode != TradeMode::ExactIn {
        return Err(SquareError::ExactOutUnsupported.into());
    }
    if accounts.len() < trade_accounts::LEN + 1 {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let state_acc = &accounts[trade_accounts::MARKET_STATE];
    let mut state = load_market(state_acc, program_id)?;
    let signer = &accounts[trade_accounts::MARKET_SIGNER];
    if !signer.is_signer || signer.key.to_bytes() != state.market_signer {
        return Err(SquareError::InvalidMarketSigner.into());
    }
    let (input_index, output_index) = (req.trade.input_index, req.trade.output_index);
    let (expected_in_vault, expected_out_vault, expected_in_mint, expected_out_mint) =
        match (input_index, output_index) {
            (0, 1) => (
                state.params.quote_vault,
                state.params.square_vault,
                state.params.quote_mint,
                state.params.square_mint,
            ),
            (1, 0) => (
                state.params.square_vault,
                state.params.quote_vault,
                state.params.square_mint,
                state.params.quote_mint,
            ),
            _ => return Err(SquareError::InvalidDirection.into()),
        };
    let input_vault = &accounts[trade_accounts::INPUT_VAULT];
    let output_vault = &accounts[trade_accounts::LEN];
    if input_vault.key.to_bytes() != expected_in_vault
        || output_vault.key.to_bytes() != expected_out_vault
        || accounts[trade_accounts::INPUT_MINT].key.to_bytes() != expected_in_mint
        || accounts[trade_accounts::OUTPUT_MINT].key.to_bytes() != expected_out_mint
    {
        return Err(SquareError::InvalidMarketState.into());
    }
    let vault_balance = {
        let data = input_vault.try_borrow_data()?;
        settlement::read_token_amount(&data)?
    };
    // Rule 2 baseline includes any pending rake sitting in the same vault so only the
    // present call's arrival can ever be credited.
    let recorded_reserve = if input_index == 0 {
        state
            .quote_reserve
            .checked_add(state.rake_quote.pending)
            .ok_or(SquareError::ArithmeticOverflow)?
    } else {
        state
            .square_reserve
            .checked_add(state.rake_square.pending)
            .ok_or(SquareError::ArithmeticOverflow)?
    };
    let credited = settlement::credited_input_delta(vault_balance, recorded_reserve, req.amount_sent);
    if credited == 0 {
        return Err(SquareError::ZeroAmount.into());
    }
    let extra = normalize_extra(decode_square_extra(&req.trade.extra)?, req.trade.trader);
    let outcome = apply_swap(&mut state, input_index, output_index, credited, &extra)?;
    if outcome.amount_out < req.min_amount_out {
        return Err(SquareError::SlippageExceeded.into());
    }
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
        outcome.amount_out,
        &accounts[trade_accounts::LEN + 1..],
        signer_seeds,
    )?;
    msg!("strategy-square: swap settled; output sent to trader and stacc rake accrued");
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
    let is_quote_side = if mint_bytes == state.params.square_mint {
        if vault.key.to_bytes() != state.params.square_vault {
            return Err(SquareError::InvalidMarketState.into());
        }
        false
    } else if mint_bytes == state.params.quote_mint {
        if vault.key.to_bytes() != state.params.quote_vault {
            return Err(SquareError::InvalidMarketState.into());
        }
        true
    } else {
        return Err(SquareError::InvalidMarketState.into());
    };
    let (expected_ata, _) = Pubkey::find_program_address(
        &[
            STACC_FEE_RECIPIENT_PUBKEY.as_ref(),
            token_program.key.as_ref(),
            mint.key.as_ref(),
        ],
        &ASSOCIATED_TOKEN_PROGRAM_ID,
    );
    if rake_ata.key != &expected_ata {
        return Err(SquareError::InvalidMarketState.into());
    }
    {
        let data = rake_ata.try_borrow_data()?;
        if data.len() < settlement::TOKEN_ACCOUNT_MIN_LEN {
            return Err(ProgramError::InvalidAccountData);
        }
        if settlement::read_token_mint(&data)? != mint_bytes
            || settlement::read_token_owner(&data)? != STACC_FEE_RECIPIENT_PUBKEY.to_bytes()
        {
            return Err(SquareError::InvalidMarketState.into());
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
            return Err(SquareError::InvalidMarketState.into());
        }
    }
    let mut ledger = if is_quote_side {
        state.rake_quote
    } else {
        state.rake_square
    };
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
    if is_quote_side {
        state.rake_quote = ledger;
    } else {
        state.rake_square = ledger;
    }
    store_market(state_acc, &state)?;
    let digest = state.params.digest()?;
    let bump_seed = [state.bump];
    let seed_bytes = market_seed_bytes(&digest, &bump_seed);
    let signer_seeds: &[&[&[u8]]] = &[&seed_bytes];
    let hook_accounts = accounts
        .get(claim_accounts::LEN..)
        .ok_or(ProgramError::NotEnoughAccountKeys)?;
    settlement::invoke_transfer_checked_signed(
        token_program,
        vault,
        mint,
        rake_ata,
        state_acc,
        payout,
        hook_accounts,
        signer_seeds,
    )?;
    msg!("strategy-square: paid accrued stacc rake to recipient ATA");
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
        psi::discriminator::INIT_MARKET => {
            process_init_market(program_id, accounts, instruction_data)
        }
        psi::discriminator::MARKET_INFO => process_market_info(program_id, accounts),
        psi::discriminator::RESOLVE_ACCOUNTS => {
            process_resolve_accounts(program_id, accounts, instruction_data, disc)
        }
        psi::discriminator::QUOTE => process_quote(program_id, accounts, instruction_data, disc),
        psi::discriminator::SWAP => {
            let req = psi::parse_instruction::<SwapRequest>(disc, instruction_data)
                .ok_or(SquareError::BadTradeRequest)?;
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

    fn sample_params() -> SquareInitParams {
        SquareInitParams {
            quote_mint: R_FREESTACC_MINT,
            square_mint: [2u8; 32],
            quote_vault: [3u8; 32],
            square_vault: [4u8; 32],
            floor_price_quote_per_square: 1,
            square_total_supply: 1_000_000_000,
            t22_transfer_fee_bps: 25,
            slow_window_slots: 1_000,
            birth_slot: 10,
            funding: FundingHookParams {
                sanctum_stake_pool_program: Pubkey::from_str_const(
                    SANCTUM_STAKE_POOL_PROGRAM_ID,
                )
                .to_bytes(),
                funding_share_bps: 9_000,
                fair_ordering: true,
            },
            auction: AuctionParams {
                start_secs: 600,
                window_secs: 60,
                extend_secs: 120,
                min_bid: 10_000,
                bid_increment_bps: 500,
                agent_bounty_bps: 100,
            },
            lp_snapshot_version: 0,
            lp_snapshot_root: [0u8; 32],
            lp_snapshot_total: 0,
            lp_snapshot_slot: 0,
            creator_referrer: [0u8; 32],
        }
    }

    fn sample_state() -> SquareMarketState {
        let mut state = SquareMarketState::new([9u8; 32], sample_params());
        state.quote_reserve = 2_000_000_000;
        state.square_reserve = 1_000_000_000;
        state
    }

    fn extra_at(slot: u64, actor: [u8; 32]) -> SquareTradeExtra {
        SquareTradeExtra {
            current_slot: slot,
            actor,
            ..SquareTradeExtra::default()
        }
    }

    fn build_merkle(leaves: &[LpContributionLeaf]) -> ([u8; 32], Vec<Vec<[u8; 32]>>) {
        let mut proofs: Vec<Vec<[u8; 32]>> = vec![Vec::new(); leaves.len()];
        if leaves.is_empty() {
            return ([0u8; 32], proofs);
        }
        let mut count = 1usize;
        while count < leaves.len() {
            count *= 2;
        }
        let mut level: Vec<[u8; 32]> = leaves.iter().map(lp_leaf_hash).collect();
        while level.len() < count {
            let last = if let Some(value) = level.last() {
                *value
            } else {
                [0u8; 32]
            };
            level.push(last);
        }
        fn rec(
            level: &[[u8; 32]],
            base: usize,
            real_len: usize,
            proofs: &mut [Vec<[u8; 32]>],
        ) -> [u8; 32] {
            if level.len() == 1 {
                return level[0];
            }
            let mid = level.len() / 2;
            let left = rec(&level[..mid], base, real_len, proofs);
            let right = rec(&level[mid..], base + mid, real_len, proofs);
            for proof in proofs
                .iter_mut()
                .take((base + mid).min(real_len))
                .skip(base)
            {
                proof.push(right);
            }
            for proof in proofs
                .iter_mut()
                .take((base + level.len()).min(real_len))
                .skip(base + mid)
            {
                proof.push(left);
            }
            merkle_parent(&left, &right)
        }
        let root = rec(&level, 0, leaves.len(), &mut proofs);
        (root, proofs)
    }

    #[test]
    fn stacc_rake_is_exact_conserved_and_pinned() {
        assert_eq!(
            STACC_FEE_RECIPIENT,
            "331nEBz4i3XjyaUHVyHnpw9xBoW7D6P1qMPnUPd76Mth"
        );
        assert_eq!(STACC_RAKE_BPS, 10);
        let cases = [
            (0u64, 0u64, 0u64),
            (1, 1, 0),
            (9_999, 9_990, 9),
            (10_000, 9_990, 10),
            (1_000_000, 999_000, 1_000),
            (u64::MAX, 18_428_297_329_635_842_064, 18_446_744_073_709_551),
        ];
        for (amount_in, expected_net, expected_rake) in cases {
            let (net_out, rake) = split_stacc_rake(amount_in);
            assert_eq!((net_out, rake), (expected_net, expected_rake));
            assert_eq!(net_out + rake, amount_in);
        }
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        for _ in 0..20_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let (net_out, rake) = split_stacc_rake(x);
            assert_eq!(net_out + rake, x);
            let reference = ((x as u128 * 10u128) / 10_000u128) as u64;
            assert_eq!(rake, reference);
        }
    }

    #[test]
    fn square_quadratic_ratchets_match_reference() {
        assert_eq!(square_fast_fee_bps(0).unwrap(), 0);
        assert_eq!(square_fast_fee_bps(2).unwrap(), 0);
        assert_eq!(square_fast_fee_bps(3).unwrap(), 90);
        assert_eq!(square_fast_fee_bps(10).unwrap(), 1_000);
        assert_eq!(square_fast_fee_bps(32).unwrap(), 10_000);
        assert_eq!(square_fast_fee_bps(100).unwrap(), 10_000);
        assert_eq!(square_slow_fee_bps(6).unwrap(), 0);
        assert_eq!(square_slow_fee_bps(7).unwrap(), 98);
        assert_eq!(square_slow_fee_bps(10).unwrap(), 200);
        assert_eq!(square_slow_fee_bps(71).unwrap(), 10_000);
        assert_eq!(quadratic_max_bps(3, 7).unwrap(), 98);
        assert_eq!(quadratic_max_bps(10, 7).unwrap(), 1_000);
        assert_eq!(
            quadratic_ratchet_bps(u64::MAX, 10, 0, 10_000).unwrap(),
            10_000
        );
    }

    #[test]
    fn square_dust_and_birth_slot_are_exempt() {
        let params = sample_params();
        assert!(square_counts_globally(100_000, 1_000_000_000).unwrap());
        assert!(!square_counts_globally(99_999, 1_000_000_000).unwrap());

        let state = SquareRatchetState::default();
        let dust = preview_ratchet(&state, &params, 99_999, 100, [5u8; 32]).unwrap();
        assert!(!dust.counted_globally);
        assert_eq!(dust.fast_n, 0);
        assert_eq!(dust.ratchet_bps, 0);
        assert_eq!(dust.next.slow_count, 1);

        let birth = preview_ratchet(&state, &params, 1_000_000, 10, [5u8; 32]).unwrap();
        assert!(birth.birth_exempt);
        assert_eq!(birth.ratchet_bps, 0);
        assert_eq!(birth.next, state);
    }

    #[test]
    fn ratchet_state_tracks_slot_and_actor_windows() {
        let params = sample_params();
        let mut state = SquareRatchetState::default();
        let actor = [7u8; 32];
        for i in 1..=10u64 {
            let p = preview_ratchet(&state, &params, 1_000_000, 100, actor).unwrap();
            assert_eq!(p.fast_n, i);
            assert_eq!(p.slow_m, i);
            state = p.next;
        }
        assert_eq!(state.fast_slot, 100);
        assert_eq!(state.fast_count, 10);
        assert_eq!(state.slow_actor, actor);
        assert_eq!(state.slow_count, 10);

        let next_slot = preview_ratchet(&state, &params, 1_000_000, 101, actor).unwrap();
        assert_eq!(next_slot.fast_n, 1);
        assert_eq!(next_slot.slow_m, 11);
        assert_eq!(next_slot.fast_bps, 0);
        assert_eq!(next_slot.slow_bps, 242);

        let other_actor = [8u8; 32];
        let other = preview_ratchet(&state, &params, 1_000_000, 101, other_actor).unwrap();
        assert_eq!(other.slow_m, 1);
        assert_eq!(other.slow_bps, 0);

        let next_week = preview_ratchet(&state, &params, 1_000_000, 1_000, actor).unwrap();
        assert_eq!(next_week.slow_m, 1);
        assert_eq!(next_week.slow_bps, 0);
    }

    #[test]
    fn square_tax_conserves_and_mixes_floor_and_ceil_rounding() {
        let params = sample_params();
        let preview = SquareRatchetPreview {
            next: SquareRatchetState::default(),
            fast_n: 3,
            slow_m: 7,
            fast_bps: 90,
            slow_bps: 98,
            ratchet_bps: 98,
            counted_globally: true,
            birth_exempt: false,
        };
        let t = square_transfer_tax(1_000_003, 25, &preview).unwrap();
        assert_eq!(t.ratchet_fee, 9_800);
        assert_eq!(t.t22_fee, 2_501);
        assert_eq!(t.total_fee, 12_301);
        assert_eq!(t.net_amount + t.total_fee, 1_000_003);
        let capped = square_transfer_tax(100, 10_000, &preview).unwrap();
        assert_eq!(capped.total_fee, 100);
        assert_eq!(capped.net_amount, 0);
        assert_eq!(params.t22_transfer_fee_bps, 25);
    }

    #[test]
    fn funding_split_conserves_and_routes_to_underweight_reserve() {
        let params = sample_params().funding;
        let quote_side = funding_split(1_000_000, 100, 200, &params).unwrap();
        assert_eq!(quote_side.to_quote + quote_side.to_square + quote_side.treasury, 1_000_000);
        assert_eq!(quote_side.to_quote, 900_000);
        assert_eq!(quote_side.to_square, 0);
        assert_eq!(quote_side.treasury, 100_000);
        assert_eq!(quote_side.side, FundingSide::Quote);

        let square_side = funding_split(1_000_000, 200, 100, &params).unwrap();
        assert_eq!(square_side.to_square, 900_000);
        assert_eq!(square_side.side, FundingSide::Square);

        let tie = funding_split(1_000_001, 200, 200, &params).unwrap();
        assert_eq!(tie.side, FundingSide::Tie);
        assert_eq!(tie.to_quote + tie.to_square + tie.treasury, 1_000_001);
        assert!(tie.to_quote.abs_diff(tie.to_square) <= 1);
    }

    #[test]
    fn fair_order_key_is_monotonic_within_epoch() {
        let params = sample_params().funding;
        let mut state = FundingState::default();
        let first = validate_fair_order(&state, &params, 5, [1u8; 32]).unwrap();
        state.last_epoch = first.epoch;
        state.last_order_key = first.order_key;
        state.has_order = true;
        assert_eq!(
            validate_fair_order(&state, &params, 5, [1u8; 32]).unwrap_err(),
            SquareError::FairOrderViolation
        );
        assert_eq!(
            validate_fair_order(&state, &params, 4, [2u8; 32]).unwrap_err(),
            SquareError::FairOrderViolation
        );
        let next = validate_fair_order(&state, &params, 6, [1u8; 32]).unwrap();
        assert!(next.has_order);
        assert_eq!(next.epoch, 6);
        assert_ne!(fair_order_key(5, [1u8; 32]), fair_order_key(6, [1u8; 32]));
    }

    #[test]
    fn auction_agent_payable_last_bidder_wins_and_extends() {
        let params = sample_params().auction;
        let mut auction = AuctionState::new();
        let bidder_a = [11u8; 32];
        let agent = [22u8; 32];
        let first = apply_agent_bid(
            &mut auction,
            &params,
            bidder_a,
            agent,
            [1u8; 32],
            10_000,
            1_000,
        )
        .unwrap();
        assert!(first.new_leader);
        assert!(!first.extended);
        assert_eq!(first.agent_bounty, 100);
        assert_eq!(first.pot_contribution, 9_900);
        assert_eq!(first.agent_bounty + first.pot_contribution, first.accepted_bid);
        assert_eq!(auction.end_ts, 1_600);
        assert_eq!(auction.leader, bidder_a);

        let second = apply_agent_bid(
            &mut auction,
            &params,
            [12u8; 32],
            agent,
            [2u8; 32],
            15_000,
            1_550,
        )
        .unwrap();
        assert!(second.new_leader);
        assert!(second.extended);
        assert_eq!(second.next_end_ts, 1_670);
        assert_eq!(auction.leader, [12u8; 32]);
        assert_eq!(auction.agent_bounty_paid, 250);

        assert_eq!(
            apply_agent_bid(
                &mut auction,
                &params,
                [13u8; 32],
                agent,
                [2u8; 32],
                20_000,
                1_560,
            )
            .unwrap_err(),
            SquareError::PaymentReplay
        );
        assert_eq!(
            apply_agent_bid(
                &mut auction,
                &params,
                [13u8; 32],
                agent,
                [3u8; 32],
                15_001,
                1_560,
            )
            .unwrap_err(),
            SquareError::InvalidAuctionBid
        );
        assert_eq!(
            apply_agent_bid(
                &mut auction,
                &params,
                [13u8; 32],
                agent,
                [3u8; 32],
                22_500,
                1_670,
            )
            .unwrap_err(),
            SquareError::AuctionEnded
        );
        assert_eq!(
            settle_auction(&mut auction, 1_669).unwrap_err(),
            SquareError::AuctionNotEnded
        );
        let payout = settle_auction(&mut auction, 1_670).unwrap();
        assert_eq!(payout, auction.winner_payout);
        assert_eq!(auction.winner, [12u8; 32]);
        assert!(auction.settled);
        assert_eq!(auction.pot_quote, 0);
    }

    #[test]
    fn holosol_versioned_merkle_proof_verifies_and_detects_tampering() {
        let leaves: Vec<LpContributionLeaf> = (0..4u32)
            .map(|i| LpContributionLeaf {
                version: 3,
                account: [10 + i as u8; 32],
                contribution: 1_000_000 + i as u64 * 100_000,
                locked_until_slot: if i == 2 { 5_000 } else { 0 },
                nonce: i as u64 + 1,
            })
            .collect();
        let (root, proofs) = build_merkle(&leaves);
        let snapshot = LpSnapshotState {
            version: 3,
            root,
            total_contribution: 5_000_000,
            slot: 100,
            verified_calls: 0,
            last_verified_contribution: 0,
        };
        for (i, leaf) in leaves.iter().enumerate() {
            let verified =
                verify_lp_contribution(&snapshot, leaf, i as u32, &proofs[i], 1_000).unwrap();
            assert_eq!(verified.contribution, leaf.contribution);
            if i == 2 {
                assert!(verified.locked);
                assert_eq!(verified.eligible, 0);
            } else {
                assert!(!verified.locked);
                assert_eq!(verified.eligible, leaf.contribution);
            }
        }

        let mut wrong_version = leaves[0];
        wrong_version.version = 4;
        assert_eq!(
            verify_lp_contribution(&snapshot, &wrong_version, 0, &proofs[0], 1_000).unwrap_err(),
            SquareError::SnapshotVersionMismatch
        );
        let mut tampered = leaves[0];
        tampered.contribution += 1;
        assert_eq!(
            verify_lp_contribution(&snapshot, &tampered, 0, &proofs[0], 1_000).unwrap_err(),
            SquareError::InvalidMerkleProof
        );
        let mut bad_index_proof = proofs[0].clone();
        bad_index_proof[0][0] ^= 1;
        assert_eq!(
            verify_lp_contribution(&snapshot, &leaves[0], 0, &bad_index_proof, 1_000).unwrap_err(),
            SquareError::InvalidMerkleProof
        );
        assert_eq!(
            verify_lp_contribution(&snapshot, &leaves[0], 1, &proofs[0], 1_000).unwrap_err(),
            SquareError::InvalidMerkleProof
        );
    }

    #[test]
    fn quote_and_swap_share_transition_and_deduct_rake_both_directions() {
        let mut state = sample_state();
        let extra = extra_at(100, [5u8; 32]);

        let mut quote_clone = state.clone();
        let quoted = apply_swap(&mut quote_clone, 0, 1, 1_000_000, &extra).unwrap();
        let swapped = apply_swap(&mut state, 0, 1, 1_000_000, &extra).unwrap();
        assert_eq!(quoted, swapped);
        assert_eq!(quoted.rake_recipient, STACC_FEE_RECIPIENT);
        assert_eq!(quoted.amount_out + quoted.rake, quoted.rake_base);
        assert_eq!(
            quoted.rake,
            ((quoted.rake_base as u128 * 10) / 10_000) as u64
        );
        assert!(quoted.rake > 0);
        assert_eq!(state.rake_accrued_square, quoted.rake);
        assert_eq!(state.swaps, 1);

        let extra2 = extra_at(101, [6u8; 32]);
        let out2 = apply_swap(&mut state, 1, 0, 500_000, &extra2).unwrap();
        assert_eq!(out2.amount_out + out2.rake, out2.rake_base);
        assert!(out2.rake > 0);
        assert_eq!(state.rake_accrued_quote, out2.rake);
        assert_eq!(state.swaps, 2);
    }

    #[test]
    fn floor_price_bounds_both_directions() {
        let mut params = sample_params();
        params.floor_price_quote_per_square = 3;
        let mut state = SquareMarketState::new([9u8; 32], params);
        state.quote_reserve = 2_000_000;
        state.square_reserve = 1_000_000;
        let extra = extra_at(100, [5u8; 32]);

        let sell = apply_swap(&mut state.clone(), 1, 0, 100_000, &extra).unwrap();
        let net_square = sell.square_tax.net_amount;
        assert_eq!(sell.gross_out, net_square * 3);
        assert_eq!(sell.amount_out + sell.rake, sell.rake_base);

        let buy = apply_swap(&mut state.clone(), 0, 1, 300_000, &extra).unwrap();
        assert_eq!(buy.gross_out, 100_000);
        let after_sq_tax = buy.square_tax.net_amount;
        let implied_price = 300_000 / after_sq_tax.max(1);
        assert!(implied_price >= 3);

        let mut thin = state.clone();
        thin.quote_reserve = 100_000;
        assert_eq!(
            apply_swap(&mut thin, 1, 0, 100_000, &extra).unwrap_err(),
            SquareError::InsufficientFloorLiquidity
        );
    }

    #[test]
    fn swap_updates_funding_ratchet_and_auction_bid() {
        let mut state = sample_state();
        let mut extra = extra_at(100, [5u8; 32]);
        extra.funding_epoch = 7;
        extra.now_ts = 1_000;
        extra.auction_bid = 100_000;
        extra.agent = [22u8; 32];
        extra.payment_ref = [44u8; 32];

        let out = apply_swap(&mut state, 0, 1, 1_000_000, &extra).unwrap();
        let bid = out.auction_bid.unwrap();
        assert_eq!(bid.accepted_bid, 100_000);
        assert_eq!(bid.agent_bounty + bid.pot_contribution, 100_000);
        assert_eq!(state.auction.pot_quote, bid.pot_contribution);
        assert_eq!(state.auction.leader, extra.actor);
        assert_eq!(state.funding.last_epoch, 7);
        assert!(state.funding.has_order);
        assert_eq!(
            out.funding.to_quote + out.funding.to_square + out.funding.treasury,
            out.square_tax.total_fee
        );
        assert_eq!(
            state.funding.funding_pool_accrued + state.funding.treasury_accrued,
            out.square_tax.total_fee
        );
        assert_eq!(state.ratchet.slow_actor, extra.actor);
        assert_eq!(state.ratchet.slow_count, 1);
        assert!(out.rake > 0);
    }

    #[test]
    fn swap_verifies_lp_snapshot_leaf_proof() {
        let leaves: Vec<LpContributionLeaf> = (0..2u32)
            .map(|i| LpContributionLeaf {
                version: 1,
                account: [30 + i as u8; 32],
                contribution: 500_000,
                locked_until_slot: 0,
                nonce: 1,
            })
            .collect();
        let (root, proofs) = build_merkle(&leaves);
        let mut params = sample_params();
        params.lp_snapshot_version = 1;
        params.lp_snapshot_root = root;
        params.lp_snapshot_total = 1_000_000;
        params.lp_snapshot_slot = 100;
        let mut state = SquareMarketState::new([9u8; 32], params);
        state.quote_reserve = 2_000_000_000;
        state.square_reserve = 1_000_000_000;

        let mut extra = extra_at(1_000, leaves[0].account);
        extra.lp_leaf = Some(leaves[0]);
        extra.lp_leaf_index = 0;
        extra.lp_proof = proofs[0].clone();
        let out = apply_swap(&mut state, 0, 1, 1_000_000, &extra).unwrap();
        let verified = out.lp_verified.unwrap();
        assert_eq!(verified.eligible, 500_000);
        assert_eq!(state.lp.verified_calls, 1);
        assert_eq!(state.lp.last_verified_contribution, 500_000);

        let mut bad = extra.clone();
        bad.lp_proof[0][0] ^= 1;
        assert_eq!(
            apply_swap(&mut state.clone(), 0, 1, 1_000_000, &bad).unwrap_err(),
            SquareError::InvalidMerkleProof
        );
        let mut wrong_account = extra.clone();
        wrong_account.actor = [99u8; 32];
        wrong_account.lp_leaf = Some(leaves[0]);
        assert_eq!(
            apply_swap(&mut state.clone(), 0, 1, 1_000_000, &wrong_account).unwrap_err(),
            SquareError::InvalidLpAccount
        );
    }

    #[test]
    fn params_validation_pins_references_and_rejects_bad_config() {
        let good = sample_params();
        assert_eq!(good.validate(), Ok(()));
        let mut bad_quote = good.clone();
        bad_quote.quote_mint = [99u8; 32];
        assert_eq!(bad_quote.validate(), Err(SquareError::InvalidParams));

        let mut bad_sanctum = good.clone();
        bad_sanctum.funding.sanctum_stake_pool_program = [99u8; 32];
        assert_eq!(bad_sanctum.validate(), Err(SquareError::InvalidParams));

        let mut bad_floor = good.clone();
        bad_floor.floor_price_quote_per_square = 0;
        assert_eq!(bad_floor.validate(), Err(SquareError::InvalidParams));

        let mut bad_snapshot = good.clone();
        bad_snapshot.lp_snapshot_version = 1;
        assert_eq!(bad_snapshot.validate(), Err(SquareError::InvalidParams));

        assert_eq!(good.auction.validate(), Ok(()));
        let mut bad_auction = good.auction;
        bad_auction.min_bid = 0;
        assert_eq!(bad_auction.validate(), Err(SquareError::InvalidParams));
    }

    #[test]
    fn empty_pool_and_bad_direction_are_refused() {
        let mut state = sample_state();
        state.quote_reserve = 0;
        let extra = SquareTradeExtra::default();
        assert_eq!(
            apply_swap(&mut state, 0, 1, 1_000_000, &extra).unwrap_err(),
            SquareError::EmptyPool
        );
        let mut state2 = sample_state();
        assert_eq!(
            apply_swap(&mut state2, 0, 0, 1_000_000, &extra).unwrap_err(),
            SquareError::InvalidDirection
        );
        assert_eq!(decode_square_extra(&[]).unwrap(), SquareTradeExtra::default());
        assert_eq!(
            decode_square_extra(&[1, 2, 3]).unwrap_err(),
            SquareError::BadTradeExtra
        );
    }

    fn trade_request(
        mode: TradeMode,
        input_index: u8,
        output_index: u8,
        amount: u64,
        extra: Vec<u8>,
    ) -> TradeRequest {
        TradeRequest {
            mode,
            input_index,
            output_index,
            amount,
            trader: Some([5u8; 32]),
            extra,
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

    fn state_with_reserves(
        program_id: &Pubkey,
        params: SquareInitParams,
        quote_reserve: u64,
        square_reserve: u64,
    ) -> (Pubkey, Pubkey, SquareMarketState) {
        let (state_key, bump) = market_pda(program_id, &params).expect("market pda");
        let market_signer = pipeline_market_signer(program_id, &state_key);
        let mut state = SquareMarketState::new(market_signer.to_bytes(), params);
        state.bump = bump;
        state.quote_reserve = quote_reserve;
        state.square_reserve = square_reserve;
        (state_key, market_signer, state)
    }

    fn swap_request(
        input_index: u8,
        output_index: u8,
        amount_sent: u64,
        extra: Vec<u8>,
    ) -> SwapRequest {
        SwapRequest {
            trade: trade_request(
                TradeMode::ExactIn,
                input_index,
                output_index,
                amount_sent,
                extra,
            ),
            amount_sent,
            min_amount_out: 1,
        }
    }

    #[allow(clippy::type_complexity)]
    fn swap_accounts(
        program_id: &Pubkey,
        params: &SquareInitParams,
        state_key: Pubkey,
        market_signer: Pubkey,
        state_bytes: Vec<u8>,
        input_index: u8,
        input_vault_balance: u64,
        output_vault_balance: u64,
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
        let (in_mint, out_mint, in_vault, out_vault) = if input_index == 0 {
            (
                params.quote_mint,
                params.square_mint,
                params.quote_vault,
                params.square_vault,
            )
        } else {
            (
                params.square_mint,
                params.quote_mint,
                params.square_vault,
                params.quote_vault,
            )
        };
        let hook_program = Pubkey::new_from_array([60u8; 32]);
        let keys = vec![
            market_signer,
            state_key,
            Pubkey::new_from_array([50u8; 32]),
            Pubkey::new_from_array([51u8; 32]),
            Pubkey::new_from_array([52u8; 32]),
            Pubkey::new_from_array(in_vault),
            Pubkey::new_from_array(in_mint),
            Pubkey::new_from_array(out_mint),
            token_program,
            token_program,
            Pubkey::new_from_array(out_vault),
            hook_program,
        ];
        let mut owners = vec![system_program; 12];
        owners[trade_accounts::MARKET_STATE] = *program_id;
        owners[trade_accounts::TRADER_INPUT] = token_program;
        owners[trade_accounts::TRADER_OUTPUT] = token_program;
        owners[trade_accounts::INPUT_VAULT] = token_program;
        owners[trade_accounts::INPUT_MINT] = token_program;
        owners[trade_accounts::OUTPUT_MINT] = token_program;
        owners[trade_accounts::LEN] = token_program;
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
            token_account_data(out_mint, [0u8; 32], 0),
            token_account_data(in_mint, state_key.to_bytes(), input_vault_balance),
            mint_data(6),
            mint_data(6),
            vec![],
            vec![],
            token_account_data(out_mint, state_key.to_bytes(), output_vault_balance),
            vec![],
        ];
        (keys, owners, is_signer, is_writable, lamports, data)
    }

    #[test]
    fn init_market_creates_pda_and_validates_pda_owned_vaults() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = sample_params();
        let (state_key, bump) = market_pda(&program_id, &params).expect("market pda");
        let market_signer = pipeline_market_signer(&program_id, &state_key);
        let system_program = Pubkey::new_from_array(settlement::SYSTEM_PROGRAM_ID);
        let payer = Pubkey::new_from_array([40u8; 32]);
        let quote_vault = Pubkey::new_from_array(params.quote_vault);
        let square_vault = Pubkey::new_from_array(params.square_vault);
        let keys = [
            market_signer,
            state_key,
            payer,
            system_program,
            quote_vault,
            square_vault,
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
            token_account_data(params.quote_mint, state_key.to_bytes(), 500_000),
            token_account_data(params.square_mint, state_key.to_bytes(), 5_000_000),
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
        // Payer is only debited for rent; it is never allocated or reassigned.
        assert!(out[init_accounts::PAYER].is_empty());
        let mut slice: &[u8] = &out[init_accounts::MARKET_STATE];
        let state = SquareMarketState::deserialize(&mut slice).expect("state decode");
        assert_eq!(state.magic, MARKET_MAGIC);
        assert_eq!(state.market_signer, market_signer.to_bytes());
        assert_eq!(state.bump, bump);
        assert_eq!(state.quote_reserve, 500_000);
        assert_eq!(state.square_reserve, 5_000_000);
        assert_eq!(state.rake_quote, settlement::RakeLedger::default());
        assert_eq!(state.rake_square, settlement::RakeLedger::default());

        // A vault whose token authority is not the market_state PDA is rejected.
        let mut bad_data = vec![
            vec![],
            vec![0u8; 4096],
            vec![],
            vec![],
            token_account_data(params.quote_mint, [99u8; 32], 500_000),
            token_account_data(params.square_mint, state_key.to_bytes(), 5_000_000),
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
        assert_eq!(bad_result, Err(SquareError::InvalidMarketState.into()));
    }

    #[test]
    fn swap_buy_reads_real_vault_applies_rule2_accrues_ledger_and_updates_reserves() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = sample_params();
        let (state_key, market_signer, state) =
            state_with_reserves(&program_id, params.clone(), 2_000_000_000, 1_000_000_000);
        let extra = extra_at(100, [5u8; 32]);
        let expected = apply_swap(&mut state.clone(), 0, 1, 1_000_000, &extra).unwrap();
        let state_bytes = borsh::to_vec(&state).expect("encode state");
        let (keys, owners, is_signer, is_writable, mut lamports, mut data) = swap_accounts(
            &program_id,
            &params,
            state_key,
            market_signer,
            state_bytes,
            0,
            2_001_000_000,
            1_000_000_000,
        );
        let req = swap_request(0, 1, 1_000_000, borsh::to_vec(&extra).expect("extra"));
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
        let after = SquareMarketState::deserialize(&mut slice).expect("state decode");
        assert_eq!(after.swaps, 1);
        assert_eq!(after.quote_reserve, expected.next_quote_reserve);
        assert_eq!(after.square_reserve, expected.next_square_reserve);
        assert_eq!(after.rake_square.accrued_total, expected.rake);
        assert_eq!(after.rake_square.pending, expected.rake);
        assert_eq!(after.rake_square.paid_total, 0);
        assert_eq!(after.rake_quote, settlement::RakeLedger::default());
        assert_eq!(after.rake_accrued_square, expected.rake);
        assert_eq!(
            after.rake_square.paid_total + after.rake_square.pending,
            after.rake_square.accrued_total
        );
    }

    #[test]
    fn swap_sell_applies_rule1_rule2_and_quote_rake() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = sample_params();
        let (state_key, market_signer, state) =
            state_with_reserves(&program_id, params.clone(), 2_000_000_000, 1_000_000_000);
        let extra = extra_at(101, [6u8; 32]);
        let expected = apply_swap(&mut state.clone(), 1, 0, 500_000, &extra).unwrap();
        let state_bytes = borsh::to_vec(&state).expect("encode state");
        let (keys, owners, is_signer, is_writable, mut lamports, mut data) = swap_accounts(
            &program_id,
            &params,
            state_key,
            market_signer,
            state_bytes,
            1,
            1_000_500_000,
            2_000_000_000,
        );
        let req = swap_request(1, 0, 500_000, borsh::to_vec(&extra).expect("extra"));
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
        let after = SquareMarketState::deserialize(&mut slice).expect("state decode");
        assert_eq!(after.swaps, 1);
        assert_eq!(after.quote_reserve, expected.next_quote_reserve);
        assert_eq!(after.square_reserve, expected.next_square_reserve);
        assert_eq!(after.rake_quote.accrued_total, expected.rake);
        assert_eq!(after.rake_quote.pending, expected.rake);
        assert_eq!(after.rake_quote.paid_total, 0);
        assert_eq!(after.rake_square, settlement::RakeLedger::default());
        assert_eq!(after.rake_accrued_quote, expected.rake);
    }

    #[test]
    fn swap_donation_beyond_amount_sent_is_not_credited() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = sample_params();
        let (state_key, market_signer, state) =
            state_with_reserves(&program_id, params.clone(), 2_000_000_000, 1_000_000_000);
        let extra = extra_at(100, [5u8; 32]);
        let expected = apply_swap(&mut state.clone(), 0, 1, 1_000_000, &extra).unwrap();
        let state_bytes = borsh::to_vec(&state).expect("encode state");
        // 2_000_000_000 reserve + 1_000_000 sent + 777_777 donated directly.
        let (keys, owners, is_signer, is_writable, mut lamports, mut data) = swap_accounts(
            &program_id,
            &params,
            state_key,
            market_signer,
            state_bytes,
            0,
            2_001_777_777,
            1_000_000_000,
        );
        let req = swap_request(0, 1, 1_000_000, borsh::to_vec(&extra).expect("extra"));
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
        let after = SquareMarketState::deserialize(&mut slice).expect("state decode");
        assert_eq!(after.quote_reserve, expected.next_quote_reserve);
        assert_eq!(after.quote_reserve, 2_001_000_000);
    }

    #[test]
    fn claim_stacc_rake_pays_accrued_rake_to_recipient_ata_with_cei() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = sample_params();
        let (state_key, bump) = market_pda(&program_id, &params).expect("market pda");
        let market_signer = pipeline_market_signer(&program_id, &state_key);
        let token_program = Pubkey::new_from_array([6u8; 32]);
        let square_mint = Pubkey::new_from_array(params.square_mint);
        let square_vault = Pubkey::new_from_array(params.square_vault);
        let (rake_ata_key, _) = Pubkey::find_program_address(
            &[
                STACC_FEE_RECIPIENT_PUBKEY.as_ref(),
                token_program.as_ref(),
                square_mint.as_ref(),
            ],
            &ASSOCIATED_TOKEN_PROGRAM_ID,
        );
        let mut state = SquareMarketState::new(market_signer.to_bytes(), params.clone());
        state.bump = bump;
        state.square_reserve = 4_000_000;
        state.rake_square = settlement::RakeLedger {
            accrued_total: 1_000,
            paid_total: 0,
            pending: 1_000,
        };
        let state_bytes = borsh::to_vec(&state).expect("encode state");
        let keys = vec![state_key, square_vault, rake_ata_key, square_mint, token_program];
        let owners = vec![program_id, token_program, token_program, token_program, program_id];
        let is_signer = vec![false; 5];
        let is_writable = vec![true, true, true, false, false];
        let mut lamports = vec![1_000_000_000u64; 5];
        let mut data = vec![
            state_bytes,
            token_account_data(state.params.square_mint, state_key.to_bytes(), 4_001_000),
            token_account_data(
                state.params.square_mint,
                STACC_FEE_RECIPIENT_PUBKEY.to_bytes(),
                0,
            ),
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
        let after = SquareMarketState::deserialize(&mut slice).expect("state decode");
        assert_eq!(after.rake_square.pending, 0);
        assert_eq!(after.rake_square.paid_total, 1_000);
        assert_eq!(after.rake_square.accrued_total, 1_000);
        assert_eq!(
            after.rake_square.paid_total + after.rake_square.pending,
            after.rake_square.accrued_total
        );
        assert_eq!(after.square_reserve, 4_000_000);

        // A non-ATA destination or recipient-owned mismatch is rejected.
        let mut bad_data = vec![
            borsh::to_vec(&state).expect("encode state"),
            token_account_data(state.params.square_mint, state_key.to_bytes(), 4_001_000),
            token_account_data(state.params.square_mint, [77u8; 32], 0),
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
        assert_eq!(bad_result, Err(SquareError::InvalidMarketState.into()));

        // The quote-side ledger claims against the quote vault and ATA.
        let quote_mint = Pubkey::new_from_array(params.quote_mint);
        let quote_vault = Pubkey::new_from_array(params.quote_vault);
        let (quote_ata_key, _) = Pubkey::find_program_address(
            &[
                STACC_FEE_RECIPIENT_PUBKEY.as_ref(),
                token_program.as_ref(),
                quote_mint.as_ref(),
            ],
            &ASSOCIATED_TOKEN_PROGRAM_ID,
        );
        let mut quote_state = SquareMarketState::new(market_signer.to_bytes(), params);
        quote_state.bump = bump;
        quote_state.quote_reserve = 3_000_000;
        quote_state.rake_quote = settlement::RakeLedger {
            accrued_total: 2_500,
            paid_total: 0,
            pending: 2_500,
        };
        let quote_keys = vec![state_key, quote_vault, quote_ata_key, quote_mint, token_program];
        let mut quote_data = vec![
            borsh::to_vec(&quote_state).expect("encode state"),
            token_account_data(quote_state.params.quote_mint, state_key.to_bytes(), 3_002_500),
            token_account_data(
                quote_state.params.quote_mint,
                STACC_FEE_RECIPIENT_PUBKEY.to_bytes(),
                0,
            ),
            mint_data(6),
            vec![],
        ];
        let mut quote_lamports = vec![1_000_000_000u64; 5];
        let (quote_result, quote_out) = run_instruction(
            &quote_keys,
            &owners,
            &is_signer,
            &is_writable,
            &mut quote_lamports,
            &mut quote_data,
            &program_id,
            &ix,
        );
        assert_eq!(quote_result, Ok(()));
        let mut slice: &[u8] = &quote_out[claim_accounts::MARKET_STATE];
        let quote_after = SquareMarketState::deserialize(&mut slice).expect("state decode");
        assert_eq!(quote_after.rake_quote.pending, 0);
        assert_eq!(quote_after.rake_quote.paid_total, 2_500);
        assert_eq!(quote_after.rake_square, settlement::RakeLedger::default());
    }

    #[test]
    fn instruction_dispatch_info_resolve_quote_and_errors() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = sample_params();
        let (state_key, market_signer, state) =
            state_with_reserves(&program_id, params.clone(), 2_000_000_000, 1_000_000_000);
        let state_bytes = borsh::to_vec(&state).expect("encode state");

        let info_data = psi::instruction_data(psi::discriminator::MARKET_INFO, &());
        let mut info_lamports = vec![1_000_000_000u64; 1];
        let mut info_data_buf = vec![state_bytes.clone()];
        let (info_res, _) = run_instruction(
            &[state_key],
            &[program_id],
            &[false],
            &[false],
            &mut info_lamports,
            &mut info_data_buf,
            &program_id,
            &info_data,
        );
        assert_eq!(info_res, Ok(()));

        let (keys, owners, _signers, is_writable, mut lamports, mut data) = swap_accounts(
            &program_id,
            &params,
            state_key,
            market_signer,
            state_bytes,
            0,
            2_001_000_000,
            1_000_000_000,
        );
        let no_signers = vec![false; keys.len()];
        let extra = extra_at(100, [5u8; 32]);
        let extra_bytes = borsh::to_vec(&extra).expect("extra");
        let quote_req = trade_request(TradeMode::ExactIn, 0, 1, 1_000_000, extra_bytes);
        let quote_data = psi::instruction_data(psi::discriminator::QUOTE, &quote_req);
        let (quote_res, _) = run_instruction(
            &keys,
            &owners,
            &no_signers,
            &is_writable,
            &mut lamports,
            &mut data,
            &program_id,
            &quote_data,
        );
        assert_eq!(quote_res, Ok(()));

        let resolve_req = ResolveRequest {
            trade: quote_req,
            round: 0,
        };
        let resolve_data = psi::instruction_data(psi::discriminator::RESOLVE_ACCOUNTS, &resolve_req);
        let (resolve_res, _) = run_instruction(
            &keys,
            &owners,
            &no_signers,
            &is_writable,
            &mut lamports,
            &mut data,
            &program_id,
            &resolve_data,
        );
        assert_eq!(resolve_res, Ok(()));

        let exact_out = trade_request(TradeMode::ExactOut, 0, 1, 1_000_000, Vec::new());
        let exact_out_data = psi::instruction_data(psi::discriminator::QUOTE, &exact_out);
        assert_eq!(
            process_instruction(&program_id, &[], &exact_out_data),
            Err(SquareError::ExactOutUnsupported.into())
        );
        assert_eq!(
            process_instruction(&program_id, &[], &[0u8; 4]),
            Err(ProgramError::InvalidInstructionData)
        );
    }

    #[test]
    fn metadata_pins_verified_refs_rake_and_placeholder_status() {
        let metadata = include_str!("../metadata.json");
        assert!(metadata.contains("pipeline-strategy-metadata/1"));
        assert!(metadata.contains(R_FREESTACC_MINT_ID));
        assert!(metadata.contains(SANCTUM_STAKE_POOL_PROGRAM_ID));
        assert!(metadata.contains(STACC_FEE_RECIPIENT));
        assert!(metadata.contains("\"bps\": 10"));
        assert!(metadata.contains("\"audits\": 0"));
        assert!(metadata.contains("UNVERIFIED_SPEC_PLACEHOLDER"));
        assert!(metadata.contains("net_out + rake == amount_in"));
    }
}
