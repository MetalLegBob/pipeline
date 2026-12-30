// SPDX-License-Identifier: Apache-2.0
//! Pipeline strategy modeling the composable 12x12 N*N Matrix across all
//! staccDOTsol Solana mainnet offerings:
//! Toro, Orca (384 grandfathered configs / 1,832 pools, 1 bp protocol fee target),
//! Permissionless-LST, Fomo3D, LP-Gobbler/lp-zap, SexiCurves, BlenderVaults/delta-LP,
//! 100x.broker (+-100x hooked + dnvault), Gacha-VRF, TokenWrap++, SlotReferenceFee
//! dual ratchet and the Deferred Geometric Referral Tree.
//!
//! The strategy implements exactly the five `pipeline-strategy-interface`
//! instructions, composes routes by pair or bitmask with a conservative 25 bps
//! composite fee cap and monotonic sequential output, and rejects unknown bits,
//! empty routes and duplicate legs. Production paths contain zero unwrap calls.

pub mod settlement;
pub mod stacc_rake;
use borsh::{BorshDeserialize, BorshSerialize};
use pipeline_strategy_interface::{
    self as psi, info_accounts, init_accounts, trade_accounts, AccountRef, MarketInfo, QuoteResult,
    ResolveRequest, ResolveResult, SwapRequest, TradeMode, TradeRequest, BPS_DENOMINATOR,
};
use sha2::{Digest, Sha256};
use settlement::RakeLedger;
use solana_account_info::AccountInfo;
use solana_cpi::{invoke_signed, set_return_data};
use solana_msg::msg;
use solana_program_error::{ProgramError, ProgramResult};
use solana_pubkey::Pubkey;
use solana_sysvar::{rent::Rent, Sysvar};

#[cfg(not(feature = "no-entrypoint"))]
use solana_program_entrypoint::entrypoint;

/// Matrix dimension: 12 offerings on each axis, 144 directed pairs.
pub const MATRIX_DIM: usize = 12;
pub const MATRIX_LEGS: usize = MATRIX_DIM;
/// Conservative composite route fee cap in basis points.
pub const MAX_MATRIX_FEE_BPS: u16 = 25;
/// Valid bit range for a 12-leg route bitmask.
pub const MAX_ROUTE_BITS: u16 = (1u16 << MATRIX_DIM) - 1;
pub const MARKET_MAGIC: [u8; 8] = *b"NXNMTX01";
pub const MARKET_SEED: &[u8] = b"nxn-matrix-market";
pub const MAX_T22_TRANSFER_FEE_BPS: u16 = 10_000;
pub const SLOW_HIT_SCALE: u64 = 1_000;
pub const FAST_REPEAT_MIN: u32 = 3;

/// Verified `@staccoverflow` mainnet fee recipient wallet.
pub const STACC_FEE_RECIPIENT: Pubkey =
    Pubkey::from_str_const(stacc_rake::STACC_FEE_RECIPIENT);
/// Associated Token Account program (`ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL`).
pub const ASSOCIATED_TOKEN_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL");

/// Strategy-specific accounts passed after `pipeline_init_market`'s fixed accounts.
/// One writable vault account follows for each mint in `NxnInitParams.mints`, in order.
/// Each vault is owned (token authority) by the `market_state` PDA.
pub mod init_strategy_accounts {
    pub const VAULTS_START: usize = pipeline_strategy_interface::init_accounts::LEN;
}

/// Strategy-specific accounts of `pipeline_swap`.
pub mod swap_strategy_accounts {
    /// Writable output vault, owned (token authority) by the `market_state` PDA.
    /// Trailing accounts after this one are forwarded to `transfer_checked` as hook accounts.
    pub const OUTPUT_VAULT: usize = pipeline_strategy_interface::trade_accounts::LEN;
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

pub const TORO_PROGRAM_ID: &str = "toroWtvp7DNVwSBp3RiYf3g8yydrmRUgmmvfHkwBbqG";
pub const TOROSOL_V2_PROGRAM_ID: &str = "54LiNvF98vqGxZvwsMtLiHrioJa779hWidbfWUBYaGNC";
pub const ORCA_WHIRLPOOL_PROGRAM_ID: &str = "whirLbMiicVdio4qvUfM5KAg6Ct8VwpYzGff3uctyCc";
pub const ORCA_CONFIG_AUTHORITY_ID: &str = "12Nqk2jyA3XNe3rPxAaLFixytmohnMrBfCsdwrCfWNm2";
pub const ORCA_GRANDFATHERED_CONFIGS: usize = 384;
pub const ORCA_GRANDFATHERED_POOLS: usize = 1_832;
pub const ORCA_PROTOCOL_FEE_TARGET_BPS: u16 = 1;
pub const PERMISSIONLESS_LST_PROGRAM_ID: &str = "5f7YRhNMtZxAANQQV4B78keMFGiz8gTvAHA4p3Dj3kLp";
pub const FOMO3D_SITE: &str = "https://lastbidwins.fun";
pub const LP_GOBBLER_PROGRAM_ID: &str = "9D2CVzKrvB8MYXZhZzRS3a7BdDBbdzVKqFd82QnVVzjA";
pub const SEXICURVES_PROGRAM_ID: &str = "EnbEwqDBTaUPNAfncLM7b1R9mxod1CmLp4ULNxFoNF1Q";
pub const BLENDER_VAULTS_PROGRAM_ID: &str = "8gyrzcYivmXj4itFgTTbXbdnusVUQRQ6AyqhQvqo8XXQ";
pub const BLENDER_VENUE_PROGRAM_ID: &str = "9ENg28pf5XrzQb9syLZyb9VWmUT4widnNyR3aaCN43k7";
pub const BLENDER_BINARY_PROGRAM_ID: &str = "55U6wiXKCSjh8YzN1hmcaag2cEmRKW7NXGVpC15dKwen";
pub const HOOKED_100X_BROKER_REF: &str = "hooked-ngu +-100x power-leverage pairs + dnvault";
pub const GACHA_VRF_PROGRAM_ID: &str = "DwSZhGWAdrAp3Tu7FDpXnainQKpXkW5bozG681gAXpL5";
pub const CC_VRF_PROGRAM_ID: &str = "ccvrfu3fSpbnPLiUqdWAt85Zn9nq96ekwGTbHqGtdgQ";
pub const TOKEN_WRAP_PROGRAM_ID: &str = "TwRapQCDhWkZRrDaHfZGuHxkZ91gHDRkyuzNqeU5MgR";
pub const ISOTOPE_LAUNCH_PROGRAM_ID: &str = "LNCHrLBqZpUmvvB7Nn5VZbdD5mW9WVWdU1Hs2k9bKqm";
pub const ISOTOPE_VE_PROGRAM_ID: &str = "VEEgcPaDDxbc3WBCTfkMLUxrhUzaiofJxw3Gh2RjFFT";
pub const RENT_FLOAT_DEV_RECIPIENT: &str = "WzMaL78srutrF6CsxEkWuhMaDF5HZA6jNRaEPengqpb";
pub const FANTASTICAL_INTEROP_REF: &str =
    "MetalLegBob/fantastical-finance-factory (MOTION/ZIG/ZAG Conversion Vault + 24-pool lattice)";

pub const MIN_REFERRAL_RATIO_BPS: u16 = 1_000;
pub const MAX_REFERRAL_RATIO_BPS: u16 = 7_500;
pub const DEFAULT_REFERRAL_RATIO_BPS: u16 = 5_000;
pub const MAX_INLINE_REFERRAL_DEPTH: u8 = 8;
pub const MAX_ANCESTOR_WALK: usize = 64;

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NxnError {
    BadInitData = 8000,
    BadTradeRequest = 8001,
    InvalidMarketState = 8002,
    InvalidMarketSigner = 8003,
    InvalidParams = 8004,
    ExactOutUnsupported = 8005,
    InvalidPair = 8006,
    InvalidLegMask = 8007,
    EmptyRoute = 8008,
    DuplicateLeg = 8009,
    FeeCapExceeded = 8010,
    ZeroAmount = 8011,
    InvalidAmount = 8012,
    SlippageExceeded = 8013,
    ArithmeticOverflow = 8014,
    ZeroQuoteOutput = 8015,
    InvalidSlotRefConfig = 8016,
    InvalidReferralConfig = 8017,
    InvalidExtra = 8018,
}

impl From<NxnError> for ProgramError {
    fn from(error: NxnError) -> Self {
        ProgramError::Custom(error as u32)
    }
}

/// One of the 12 staccDOTsol Solana mainnet offerings modeled on the N*N Matrix.
#[repr(u8)]
#[derive(BorshSerialize, BorshDeserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[borsh(use_discriminant = true)]
pub enum MatrixLeg {
    Toro = 0,
    Orca = 1,
    PermissionlessLst = 2,
    Fomo3d = 3,
    LpGobbler = 4,
    SexiCurves = 5,
    BlenderVaults = 6,
    Hooked100x = 7,
    GachaVrf = 8,
    TokenWrapPlusPlus = 9,
    SlotReferenceFee = 10,
    DeferredReferralTree = 11,
}

impl MatrixLeg {
    pub const ALL: [MatrixLeg; MATRIX_LEGS] = [
        MatrixLeg::Toro,
        MatrixLeg::Orca,
        MatrixLeg::PermissionlessLst,
        MatrixLeg::Fomo3d,
        MatrixLeg::LpGobbler,
        MatrixLeg::SexiCurves,
        MatrixLeg::BlenderVaults,
        MatrixLeg::Hooked100x,
        MatrixLeg::GachaVrf,
        MatrixLeg::TokenWrapPlusPlus,
        MatrixLeg::SlotReferenceFee,
        MatrixLeg::DeferredReferralTree,
    ];

    pub fn index(self) -> usize {
        self as usize
    }

    pub fn from_index(index: u8) -> Option<Self> {
        match index {
            0 => Some(MatrixLeg::Toro),
            1 => Some(MatrixLeg::Orca),
            2 => Some(MatrixLeg::PermissionlessLst),
            3 => Some(MatrixLeg::Fomo3d),
            4 => Some(MatrixLeg::LpGobbler),
            5 => Some(MatrixLeg::SexiCurves),
            6 => Some(MatrixLeg::BlenderVaults),
            7 => Some(MatrixLeg::Hooked100x),
            8 => Some(MatrixLeg::GachaVrf),
            9 => Some(MatrixLeg::TokenWrapPlusPlus),
            10 => Some(MatrixLeg::SlotReferenceFee),
            11 => Some(MatrixLeg::DeferredReferralTree),
            _ => None,
        }
    }

    pub fn bit(self) -> u16 {
        1u16 << (self as u8)
    }

    pub fn name(self) -> &'static str {
        match self {
            MatrixLeg::Toro => "Toro / ToroSOL v2",
            MatrixLeg::Orca => "Orca Whirlpools (384 configs / 1832 pools)",
            MatrixLeg::PermissionlessLst => "Permissionless-LST",
            MatrixLeg::Fomo3d => "Fomo3D / Last Bid Wins",
            MatrixLeg::LpGobbler => "LP-Gobbler / lp-zap",
            MatrixLeg::SexiCurves => "SexiCurves",
            MatrixLeg::BlenderVaults => "BlenderVaults / delta-LP",
            MatrixLeg::Hooked100x => "100x.broker (+-100x hooked + dnvault)",
            MatrixLeg::GachaVrf => "Gacha-VRF (cc-vrf)",
            MatrixLeg::TokenWrapPlusPlus => "TokenWrap++ / OnlyKings / SOLs4Rent",
            MatrixLeg::SlotReferenceFee => "SlotReferenceFee dual ratchet",
            MatrixLeg::DeferredReferralTree => "Deferred Geometric Referral Tree",
        }
    }

    /// Conservative per-leg routing envelope in basis points. This deliberately
    /// overprices every hop so composed quotes are monotonic and never optimistic.
    pub fn conservative_fee_bps(self) -> u16 {
        match self {
            MatrixLeg::Toro => 5,
            MatrixLeg::Orca => 1,
            MatrixLeg::PermissionlessLst => 1,
            MatrixLeg::Fomo3d => 5,
            MatrixLeg::LpGobbler => 1,
            MatrixLeg::SexiCurves => 2,
            MatrixLeg::BlenderVaults => 2,
            MatrixLeg::Hooked100x => 5,
            MatrixLeg::GachaVrf => 5,
            MatrixLeg::TokenWrapPlusPlus => 1,
            MatrixLeg::SlotReferenceFee => 10,
            MatrixLeg::DeferredReferralTree => 1,
        }
    }

    pub fn supports_exact_out(self) -> bool {
        false
    }

    pub fn mainnet_references(self) -> &'static [&'static str] {
        match self {
            MatrixLeg::Toro => &[TORO_PROGRAM_ID, TOROSOL_V2_PROGRAM_ID],
            MatrixLeg::Orca => &[
                ORCA_WHIRLPOOL_PROGRAM_ID,
                ORCA_CONFIG_AUTHORITY_ID,
            ],
            MatrixLeg::PermissionlessLst => &[PERMISSIONLESS_LST_PROGRAM_ID],
            MatrixLeg::Fomo3d => &[FOMO3D_SITE],
            MatrixLeg::LpGobbler => &[LP_GOBBLER_PROGRAM_ID],
            MatrixLeg::SexiCurves => &[SEXICURVES_PROGRAM_ID],
            MatrixLeg::BlenderVaults => &[
                BLENDER_VAULTS_PROGRAM_ID,
                BLENDER_VENUE_PROGRAM_ID,
                BLENDER_BINARY_PROGRAM_ID,
            ],
            MatrixLeg::Hooked100x => &[HOOKED_100X_BROKER_REF],
            MatrixLeg::GachaVrf => &[GACHA_VRF_PROGRAM_ID, CC_VRF_PROGRAM_ID],
            MatrixLeg::TokenWrapPlusPlus => &[
                TOKEN_WRAP_PROGRAM_ID,
                ISOTOPE_LAUNCH_PROGRAM_ID,
                ISOTOPE_VE_PROGRAM_ID,
                RENT_FLOAT_DEV_RECIPIENT,
            ],
            MatrixLeg::SlotReferenceFee => &[FANTASTICAL_INTEROP_REF],
            MatrixLeg::DeferredReferralTree => &[FANTASTICAL_INTEROP_REF],
        }
    }

    /// Primary on-chain program reference, when the offering exposes a complete
    /// base58 address. Mechanisms without a single program return `None`.
    pub fn primary_program_address(self) -> Option<[u8; 32]> {
        let reference = match self {
            MatrixLeg::Toro => TORO_PROGRAM_ID,
            MatrixLeg::Orca => ORCA_WHIRLPOOL_PROGRAM_ID,
            MatrixLeg::PermissionlessLst => PERMISSIONLESS_LST_PROGRAM_ID,
            MatrixLeg::Fomo3d => return None,
            MatrixLeg::LpGobbler => LP_GOBBLER_PROGRAM_ID,
            MatrixLeg::SexiCurves => SEXICURVES_PROGRAM_ID,
            MatrixLeg::BlenderVaults => BLENDER_VAULTS_PROGRAM_ID,
            MatrixLeg::Hooked100x => return None,
            MatrixLeg::GachaVrf => GACHA_VRF_PROGRAM_ID,
            MatrixLeg::TokenWrapPlusPlus => TOKEN_WRAP_PROGRAM_ID,
            MatrixLeg::SlotReferenceFee => return None,
            MatrixLeg::DeferredReferralTree => return None,
        };
        decode_pubkey(reference)
    }
}

/// Decodes a base58 Solana address into 32 bytes without panicking.
pub fn decode_pubkey(base58: &str) -> Option<[u8; 32]> {
    const ALPHABET: &[u8; 58] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
    let mut out = [0u8; 32];
    for byte in base58.bytes() {
        let mut value = match ALPHABET.iter().position(|&c| c == byte) {
            Some(index) => index as u32,
            None => return None,
        };
        for slot in out.iter_mut().rev() {
            let acc = (*slot as u32) * 58 + value;
            *slot = (acc & 0xFF) as u8;
            value = acc >> 8;
        }
        if value != 0 {
            return None;
        }
    }
    Some(out)
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct PairRoute {
    pub from: MatrixLeg,
    pub to: MatrixLeg,
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouteSelection {
    Pair(PairRoute),
    Bitmask(u16),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PairComposition {
    pub from: MatrixLeg,
    pub to: MatrixLeg,
    pub fee_bps: u16,
    pub same_leg: bool,
}

/// Validates a route bitmask: non-empty and limited to the 12 defined legs.
pub fn validate_mask(mask: u16) -> Result<u16, NxnError> {
    if mask == 0 {
        return Err(NxnError::EmptyRoute);
    }
    if mask & !MAX_ROUTE_BITS != 0 {
        return Err(NxnError::InvalidLegMask);
    }
    Ok(mask)
}

pub fn validate_fee_cap(fee_cap_bps: u16) -> Result<(), NxnError> {
    if fee_cap_bps == 0 || fee_cap_bps > MAX_MATRIX_FEE_BPS {
        return Err(NxnError::InvalidParams);
    }
    Ok(())
}

/// Conservative fee for a bitmask route, rejecting any composition above `fee_cap_bps`.
pub fn compose_fee_bps(mask: u16, fee_cap_bps: u16) -> Result<u16, NxnError> {
    validate_fee_cap(fee_cap_bps)?;
    validate_mask(mask)?;
    let mut total = 0u16;
    for leg in MatrixLeg::ALL {
        if mask & leg.bit() != 0 {
            total = total
                .checked_add(leg.conservative_fee_bps())
                .ok_or(NxnError::ArithmeticOverflow)?;
            if total > fee_cap_bps {
                return Err(NxnError::FeeCapExceeded);
            }
        }
    }
    Ok(total)
}

/// Conservative fee for an explicit leg sequence. Duplicate legs are rejected.
/// A diagonal pair uses `compose_pair` instead, because `[A, A]` is two sequential
/// hops through the same leg while a duplicated route list is invalid.
pub fn compose_route_legs(legs: &[MatrixLeg], fee_cap_bps: u16) -> Result<(u16, u16), NxnError> {
    validate_fee_cap(fee_cap_bps)?;
    if legs.is_empty() {
        return Err(NxnError::EmptyRoute);
    }
    let mut mask = 0u16;
    let mut total = 0u16;
    for &leg in legs {
        if mask & leg.bit() != 0 {
            return Err(NxnError::DuplicateLeg);
        }
        mask |= leg.bit();
        total = total
            .checked_add(leg.conservative_fee_bps())
            .ok_or(NxnError::ArithmeticOverflow)?;
        if total > fee_cap_bps {
            return Err(NxnError::FeeCapExceeded);
        }
    }
    Ok((mask, total))
}

/// Composes a directed pair (both diagonal and cross pairs are valid).
pub fn compose_pair(
    from: MatrixLeg,
    to: MatrixLeg,
    fee_cap_bps: u16,
) -> Result<PairComposition, NxnError> {
    validate_fee_cap(fee_cap_bps)?;
    let fee_bps = from
        .conservative_fee_bps()
        .checked_add(to.conservative_fee_bps())
        .ok_or(NxnError::ArithmeticOverflow)?;
    if fee_bps > fee_cap_bps {
        return Err(NxnError::FeeCapExceeded);
    }
    Ok(PairComposition {
        from,
        to,
        fee_bps,
        same_leg: from == to,
    })
}

/// Returns the `(row, column)` pair in the 12x12 matrix, rejecting out of range legs.
pub fn pair_at(row: u8, column: u8) -> Result<PairRoute, NxnError> {
    let from = MatrixLeg::from_index(row).ok_or(NxnError::InvalidPair)?;
    let to = MatrixLeg::from_index(column).ok_or(NxnError::InvalidPair)?;
    Ok(PairRoute { from, to })
}

pub fn validate_route_selection(
    selection: RouteSelection,
    fee_cap_bps: u16,
) -> Result<(), NxnError> {
    match selection {
        RouteSelection::Pair(pair) => {
            let _ = compose_pair(pair.from, pair.to, fee_cap_bps)?;
        }
        RouteSelection::Bitmask(mask) => {
            let _ = compose_fee_bps(mask, fee_cap_bps)?;
        }
    }
    Ok(())
}

/// Resolves a route selection into `(mask, leg sequence, conservative fee bps)`.
pub fn resolve_route(
    selection: RouteSelection,
    fee_cap_bps: u16,
) -> Result<(u16, Vec<MatrixLeg>, u16), NxnError> {
    match selection {
        RouteSelection::Pair(pair) => {
            let composition = compose_pair(pair.from, pair.to, fee_cap_bps)?;
            let mask = pair.from.bit() | pair.to.bit();
            Ok((mask, vec![pair.from, pair.to], composition.fee_bps))
        }
        RouteSelection::Bitmask(mask) => {
            let fee = compose_fee_bps(mask, fee_cap_bps)?;
            let mut legs = Vec::new();
            for leg in MatrixLeg::ALL {
                if mask & leg.bit() != 0 {
                    legs.push(leg);
                }
            }
            Ok((mask, legs, fee))
        }
    }
}

/// `ceil(amount * bps / 10_000)` with checked `u128` intermediates.
pub fn ceil_bps(amount: u64, bps: u16) -> Result<u64, NxnError> {
    if amount == 0 || bps == 0 {
        return Ok(0);
    }
    let num = (amount as u128)
        .checked_mul(bps as u128)
        .ok_or(NxnError::ArithmeticOverflow)?;
    let value = num.div_ceil(BPS_DENOMINATOR as u128);
    u64::try_from(value).map_err(|_| NxnError::ArithmeticOverflow)
}

/// Applies a sequence of per-leg basis point fees with ceiling rounding. The
/// output is monotonic: adding another fee can never increase the result.
pub fn apply_fee_schedule(amount_in: u64, schedule: &[u16]) -> Result<u64, NxnError> {
    if amount_in == 0 {
        return Err(NxnError::ZeroAmount);
    }
    let mut current = amount_in;
    for &bps in schedule {
        let fee = ceil_bps(current, bps)?;
        current = current
            .checked_sub(fee)
            .ok_or(NxnError::ArithmeticOverflow)?;
        if current == 0 {
            return Err(NxnError::ZeroQuoteOutput);
        }
    }
    Ok(current)
}

pub fn quote_leg_sequence(
    amount_in: u64,
    legs: &[MatrixLeg],
    fee_cap_bps: u16,
) -> Result<QuoteResult, NxnError> {
    let _ = compose_route_legs(legs, fee_cap_bps)?;
    let mut schedule = Vec::with_capacity(legs.len());
    for leg in legs {
        schedule.push(leg.conservative_fee_bps());
    }
    let amount_out = apply_fee_schedule(amount_in, &schedule)?;
    Ok(QuoteResult {
        amount_in,
        amount_out,
    })
}

pub fn quote_pair(
    amount_in: u64,
    from: MatrixLeg,
    to: MatrixLeg,
    fee_cap_bps: u16,
) -> Result<QuoteResult, NxnError> {
    let _ = compose_pair(from, to, fee_cap_bps)?;
    let schedule = [from.conservative_fee_bps(), to.conservative_fee_bps()];
    let amount_out = apply_fee_schedule(amount_in, &schedule)?;
    Ok(QuoteResult {
        amount_in,
        amount_out,
    })
}

/// Parses optional route override bytes in `TradeRequest.extra`:
/// empty means market default, 2 bytes is a little-endian bitmask, and 3 bytes
/// with tag `1` is an explicit `(from, to)` pair.
pub fn parse_route_override(extra: &[u8]) -> Result<Option<RouteSelection>, NxnError> {
    match extra.len() {
        0 => Ok(None),
        2 => {
            let mask = u16::from_le_bytes([extra[0], extra[1]]);
            let _ = validate_mask(mask)?;
            Ok(Some(RouteSelection::Bitmask(mask)))
        }
        3 => {
            if extra[0] != 1 {
                return Err(NxnError::InvalidExtra);
            }
            let from = MatrixLeg::from_index(extra[1]).ok_or(NxnError::InvalidPair)?;
            let to = MatrixLeg::from_index(extra[2]).ok_or(NxnError::InvalidPair)?;
            Ok(Some(RouteSelection::Pair(PairRoute { from, to })))
        }
        _ => Err(NxnError::InvalidExtra),
    }
}

/// SlotReferenceFee dual quadratic repetition ratchet configuration.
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
    pub fn default_nxn() -> Self {
        Self {
            base_bps: 1,
            cap_bps: 10,
            fast_free_references: 1,
            fast_floor_bps: 1,
            slow_free_references: 16,
            slow_floor_bps: 1,
            slow_window_slots: 150,
            min_reference_amount: 100_000,
        }
    }

    pub fn validate(&self) -> Result<(), NxnError> {
        if self.cap_bps == 0
            || self.cap_bps > MAX_MATRIX_FEE_BPS
            || self.base_bps > self.cap_bps
            || self.fast_floor_bps > self.cap_bps
            || self.slow_floor_bps > self.cap_bps
            || self.slow_window_slots == 0
        {
            return Err(NxnError::InvalidSlotRefConfig);
        }
        Ok(())
    }
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RatchetState {
    pub last_slot: u64,
    pub fast_slot_hits: u32,
    pub slow_milli_hits: u64,
}

/// Evaluates the dual ratchet: fast global up/hit with bystander immunity and
/// slow per-actor down/time, bounded by `[base_bps, cap_bps]` with dust immunity.
pub fn evaluate_slot_ref_fee(
    cfg: &SlotRefConfig,
    global: RatchetState,
    actor: RatchetState,
    amount: u64,
    current_slot: u64,
) -> Result<(u16, RatchetState, RatchetState), NxnError> {
    cfg.validate()?;
    if amount < cfg.min_reference_amount {
        return Ok((cfg.base_bps, global, actor));
    }

    let mut next_global = global;
    if current_slot > next_global.last_slot {
        next_global.last_slot = current_slot;
        next_global.fast_slot_hits = 1;
    } else {
        next_global.fast_slot_hits = next_global.fast_slot_hits.saturating_add(1);
    }

    let mut next_actor = actor;
    if current_slot > next_actor.last_slot {
        let dt = current_slot.saturating_sub(next_actor.last_slot);
        let decay = dt
            .saturating_mul(SLOW_HIT_SCALE)
            / cfg.slow_window_slots.max(1);
        next_actor.slow_milli_hits = next_actor.slow_milli_hits.saturating_sub(decay);
        next_actor.fast_slot_hits = 1;
        next_actor.last_slot = current_slot;
    } else {
        next_actor.fast_slot_hits = next_actor.fast_slot_hits.saturating_add(1);
    }
    next_actor.slow_milli_hits = next_actor
        .slow_milli_hits
        .saturating_add(SLOW_HIT_SCALE);

    let fast_bps = if next_actor.fast_slot_hits >= FAST_REPEAT_MIN
        && next_global.fast_slot_hits > cfg.fast_free_references
    {
        let n = (next_global.fast_slot_hits - cfg.fast_free_references) as u128;
        let add = n
            .saturating_mul(n)
            .saturating_mul(cfg.fast_floor_bps as u128);
        (cfg.base_bps as u128)
            .saturating_add(add)
            .min(cfg.cap_bps as u128) as u16
    } else {
        cfg.base_bps
    };

    let slow_hits = next_actor.slow_milli_hits / SLOW_HIT_SCALE;
    let slow_bps = if slow_hits > cfg.slow_free_references as u64 {
        let m = (slow_hits - cfg.slow_free_references as u64) as u128;
        let add = m
            .saturating_mul(m)
            .saturating_mul(cfg.slow_floor_bps as u128);
        (cfg.base_bps as u128)
            .saturating_add(add)
            .min(cfg.cap_bps as u128) as u16
    } else {
        cfg.base_bps
    };

    let fee_bps = fast_bps.max(slow_bps).clamp(cfg.base_bps, cfg.cap_bps);
    Ok((fee_bps, next_global, next_actor))
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReferralConfig {
    pub ratio_bps: u16,
    pub route_fee_cap_bps: u16,
    pub creator_share_bps: u16,
    pub inline_max_depth: u8,
    pub passthrough_on_integrator: bool,
    pub paused: bool,
}

impl ReferralConfig {
    pub fn default_nxn() -> Self {
        Self {
            ratio_bps: DEFAULT_REFERRAL_RATIO_BPS,
            route_fee_cap_bps: MAX_MATRIX_FEE_BPS,
            creator_share_bps: 0,
            inline_max_depth: MAX_INLINE_REFERRAL_DEPTH,
            passthrough_on_integrator: false,
            paused: false,
        }
    }

    pub fn validate(&self) -> Result<(), NxnError> {
        validate_referral_ratio(self.ratio_bps)?;
        if self.route_fee_cap_bps == 0
            || self.route_fee_cap_bps > MAX_MATRIX_FEE_BPS
            || self.creator_share_bps > 5_000
            || self.inline_max_depth > MAX_INLINE_REFERRAL_DEPTH
        {
            return Err(NxnError::InvalidReferralConfig);
        }
        Ok(())
    }
}

pub fn validate_referral_ratio(ratio_bps: u16) -> Result<(), NxnError> {
    if !(MIN_REFERRAL_RATIO_BPS..=MAX_REFERRAL_RATIO_BPS).contains(&ratio_bps) {
        return Err(NxnError::InvalidReferralConfig);
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReferralSplit {
    pub earn: u64,
    pub forward: u64,
    pub dust: u64,
}

/// Exact single-step deferred geometric split: `earn = floor(pending * ratio / 10_000)`.
/// If `earn == 0` the whole remainder flushes to dust; at a root node (`has_parent == false`)
/// the remainder also flushes to dust. Always conserves `earn + forward + dust == pending`.
pub fn split_geometric(
    pending: u64,
    ratio_bps: u16,
    has_parent: bool,
) -> Result<ReferralSplit, NxnError> {
    validate_referral_ratio(ratio_bps)?;
    if pending == 0 {
        return Ok(ReferralSplit {
            earn: 0,
            forward: 0,
            dust: 0,
        });
    }
    let earn_u128 = (pending as u128)
        .checked_mul(ratio_bps as u128)
        .ok_or(NxnError::ArithmeticOverflow)?
        / BPS_DENOMINATOR as u128;
    let earn = u64::try_from(earn_u128).map_err(|_| NxnError::ArithmeticOverflow)?;
    if earn == 0 {
        return Ok(ReferralSplit {
            earn: 0,
            forward: 0,
            dust: pending,
        });
    }
    let remainder = pending
        .checked_sub(earn)
        .ok_or(NxnError::ArithmeticOverflow)?;
    if has_parent {
        Ok(ReferralSplit {
            earn,
            forward: remainder,
            dust: 0,
        })
    } else {
        Ok(ReferralSplit {
            earn,
            forward: 0,
            dust: remainder,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InlineReferralSplit {
    pub payouts: Vec<u64>,
    pub dust: u64,
}

pub fn split_inline_geometric(
    fee: u64,
    ratio_bps: u16,
    depth: u8,
) -> Result<InlineReferralSplit, NxnError> {
    validate_referral_ratio(ratio_bps)?;
    if depth > MAX_INLINE_REFERRAL_DEPTH {
        return Err(NxnError::InvalidReferralConfig);
    }
    let mut payouts = Vec::new();
    let mut remaining = fee;
    let mut dust = 0u64;
    for _ in 0..depth {
        if remaining == 0 {
            break;
        }
        let earn_u128 = (remaining as u128)
            .checked_mul(ratio_bps as u128)
            .ok_or(NxnError::ArithmeticOverflow)?
            / BPS_DENOMINATOR as u128;
        let earn = u64::try_from(earn_u128).map_err(|_| NxnError::ArithmeticOverflow)?;
        if earn == 0 {
            dust = dust
                .checked_add(remaining)
                .ok_or(NxnError::ArithmeticOverflow)?;
            remaining = 0;
            break;
        }
        payouts.push(earn);
        remaining = remaining
            .checked_sub(earn)
            .ok_or(NxnError::ArithmeticOverflow)?;
    }
    dust = dust
        .checked_add(remaining)
        .ok_or(NxnError::ArithmeticOverflow)?;
    Ok(InlineReferralSplit { payouts, dust })
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReferralLedger {
    pub claimable: u64,
    pub pending_upstream: u64,
    pub total_earned: u64,
    pub total_claimed: u64,
    pub total_forwarded: u64,
    pub total_dust: u64,
}

/// O(1) deferred referral credit: only increments `pending_upstream`.
pub fn credit_deferred(ledger: &mut ReferralLedger, amount: u64) -> Result<(), NxnError> {
    ledger.pending_upstream = ledger
        .pending_upstream
        .checked_add(amount)
        .ok_or(NxnError::ArithmeticOverflow)?;
    Ok(())
}

/// Permissionless crank step: moves one geometric hop from `pending_upstream`
/// into `claimable` (earn), upstream (forward) or dust (root/dust short-circuit).
pub fn crank_referral_step(
    ledger: &mut ReferralLedger,
    ratio_bps: u16,
    has_parent: bool,
) -> Result<ReferralSplit, NxnError> {
    let pending = ledger.pending_upstream;
    let split = split_geometric(pending, ratio_bps, has_parent)?;
    ledger.pending_upstream = split.forward;
    ledger.claimable = ledger
        .claimable
        .checked_add(split.earn)
        .ok_or(NxnError::ArithmeticOverflow)?;
    ledger.total_earned = ledger
        .total_earned
        .checked_add(split.earn)
        .ok_or(NxnError::ArithmeticOverflow)?;
    ledger.total_forwarded = ledger
        .total_forwarded
        .checked_add(split.forward)
        .ok_or(NxnError::ArithmeticOverflow)?;
    ledger.total_dust = ledger
        .total_dust
        .checked_add(split.dust)
        .ok_or(NxnError::ArithmeticOverflow)?;
    Ok(split)
}

/// CEI pull claim: debits `claimable` before any transfer happens.
pub fn claim_referral(ledger: &mut ReferralLedger, amount: u64) -> Result<u64, NxnError> {
    if amount == 0 {
        return Err(NxnError::ZeroAmount);
    }
    if amount > ledger.claimable {
        return Err(NxnError::InvalidAmount);
    }
    ledger.claimable = ledger
        .claimable
        .checked_sub(amount)
        .ok_or(NxnError::ArithmeticOverflow)?;
    ledger.total_claimed = ledger
        .total_claimed
        .checked_add(amount)
        .ok_or(NxnError::ArithmeticOverflow)?;
    Ok(amount)
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReferralNode {
    pub authority: [u8; 32],
    pub parent: [u8; 32],
    pub bind_seq: u64,
    pub bind_slot: u64,
    pub depth: u32,
}

/// Validates strict monotonic bind ordering for a new node under an optional parent.
pub fn validate_bind(
    parent: Option<&ReferralNode>,
    child_seq: u64,
    child_slot: u64,
) -> Result<(), NxnError> {
    if child_seq == 0 {
        return Err(NxnError::InvalidReferralConfig);
    }
    if let Some(node) = parent {
        if node.bind_seq == 0 || node.bind_seq >= child_seq || node.bind_slot > child_slot {
            return Err(NxnError::InvalidReferralConfig);
        }
    }
    Ok(())
}

/// Validates an ancestor walk ordered parent first: strictly decreasing bind_seq,
/// non-increasing bind_slot, unique authorities, and bounded to 64 supplied nodes.
pub fn validate_ancestor_chain(
    ancestors: &[ReferralNode],
    child_authority: &[u8; 32],
    child_seq: u64,
) -> Result<(), NxnError> {
    if ancestors.len() > MAX_ANCESTOR_WALK || child_seq == 0 {
        return Err(NxnError::InvalidReferralConfig);
    }
    let mut previous_seq = child_seq;
    for (index, node) in ancestors.iter().enumerate() {
        if &node.authority == child_authority {
            return Err(NxnError::InvalidReferralConfig);
        }
        if ancestors[..index]
            .iter()
            .any(|prior| prior.authority == node.authority)
        {
            return Err(NxnError::InvalidReferralConfig);
        }
        if node.bind_seq == 0 || node.bind_seq >= previous_seq {
            return Err(NxnError::InvalidReferralConfig);
        }
        if index > 0 && node.bind_slot > ancestors[index - 1].bind_slot {
            return Err(NxnError::InvalidReferralConfig);
        }
        previous_seq = node.bind_seq;
    }
    Ok(())
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct NxnInitParams {
    pub mints: Vec<[u8; 32]>,
    pub vaults: Vec<[u8; 32]>,
    pub route: RouteSelection,
    pub fee_cap_bps: u16,
    pub t22_transfer_fee_bps: u16,
    pub slot_ref: SlotRefConfig,
    pub referral: ReferralConfig,
}

impl NxnInitParams {
    pub fn validate(&self) -> Result<(), NxnError> {
        if self.mints.len() < psi::MIN_MARKET_MINTS
            || self.mints.len() > psi::MAX_MARKET_MINTS
            || self.vaults.len() != self.mints.len()
            || self.t22_transfer_fee_bps as u64 >= BPS_DENOMINATOR
        {
            return Err(NxnError::InvalidParams);
        }
        for i in 0..self.mints.len() {
            for j in (i + 1)..self.mints.len() {
                if self.mints[i] == self.mints[j] || self.vaults[i] == self.vaults[j] {
                    return Err(NxnError::InvalidParams);
                }
            }
        }
        validate_fee_cap(self.fee_cap_bps)?;
        self.slot_ref.validate()?;
        self.referral.validate()?;
        validate_route_selection(self.route, self.fee_cap_bps)
    }

    pub fn digest(&self) -> Result<[u8; 32], NxnError> {
        let encoded = borsh::to_vec(self).map_err(|_| NxnError::BadInitData)?;
        let mut hasher = Sha256::new();
        hasher.update(&encoded);
        Ok(hasher.finalize().into())
    }
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct NxnMarketState {
    pub magic: [u8; 8],
    pub market_signer: [u8; 32],
    /// Canonical bump for `[MARKET_SEED, digest(params)]`, letting the state PDA sign
    /// token transfers out of its vaults.
    pub bump: u8,
    pub params: NxnInitParams,
    pub swap_count: u64,
    pub total_in: u64,
    pub total_out: u64,
    pub global_ratchet: RatchetState,
    /// Recorded unencumbered reserve of each vault, indexed by mint index.
    pub reserves: Vec<u64>,
    /// Conserved transparent stacc rake ledger per vault/mint, indexed by mint index.
    pub rakes: Vec<RakeLedger>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NxnQuote {
    pub net_in: u64,
    pub amount_out: u64,
    pub route_fee_bps: u16,
    pub slot_ref_bps: u16,
    pub route_mask: u16,
    pub next_global_ratchet: RatchetState,
}

/// Deterministic quote shared by `pipeline_quote` and `pipeline_swap`.
pub fn quote_nxn_swap(
    state: &NxnMarketState,
    actor_ratchet: RatchetState,
    input_index: u8,
    output_index: u8,
    amount: u64,
    current_slot: u64,
    route_override: Option<RouteSelection>,
) -> Result<NxnQuote, NxnError> {
    state.params.validate()?;
    if amount == 0 {
        return Err(NxnError::ZeroAmount);
    }
    let mint_count = state.params.mints.len();
    let input = input_index as usize;
    let output = output_index as usize;
    if input == output || input >= mint_count || output >= state.params.vaults.len() {
        return Err(NxnError::InvalidPair);
    }

    let t22_fee = ceil_bps(amount, state.params.t22_transfer_fee_bps)?;
    let net_in = amount
        .checked_sub(t22_fee)
        .ok_or(NxnError::ArithmeticOverflow)?;
    if net_in == 0 {
        return Err(NxnError::ZeroQuoteOutput);
    }

    let selection = match route_override {
        Some(route) => route,
        None => state.params.route,
    };
    let (route_mask, legs, envelope_fee) = resolve_route(selection, state.params.fee_cap_bps)?;

    let mut schedule = Vec::with_capacity(legs.len());
    let mut route_fee_bps = envelope_fee;
    let mut slot_ref_bps = 0u16;
    let mut next_global = state.global_ratchet;
    let mut next_actor = actor_ratchet;
    for leg in legs {
        if leg == MatrixLeg::SlotReferenceFee {
            let (dynamic_bps, updated_global, updated_actor) = evaluate_slot_ref_fee(
                &state.params.slot_ref,
                next_global,
                next_actor,
                net_in,
                current_slot,
            )?;
            next_global = updated_global;
            next_actor = updated_actor;
            slot_ref_bps = slot_ref_bps.max(dynamic_bps);
            route_fee_bps = route_fee_bps
                .checked_sub(leg.conservative_fee_bps())
                .and_then(|value| value.checked_add(dynamic_bps))
                .ok_or(NxnError::ArithmeticOverflow)?;
            if route_fee_bps > state.params.fee_cap_bps {
                return Err(NxnError::FeeCapExceeded);
            }
            schedule.push(dynamic_bps);
        } else {
            schedule.push(leg.conservative_fee_bps());
        }
    }

    let amount_out = apply_fee_schedule(net_in, &schedule)?;
    Ok(NxnQuote {
        net_in,
        amount_out,
        route_fee_bps,
        slot_ref_bps,
        route_mask,
        next_global_ratchet: next_global,
    })
}

pub fn market_pda(
    program_id: &Pubkey,
    params: &NxnInitParams,
) -> Result<(Pubkey, u8), NxnError> {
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

fn load_market(
    account: &AccountInfo,
    program_id: &Pubkey,
) -> Result<NxnMarketState, ProgramError> {
    if account.owner != program_id {
        return Err(NxnError::InvalidMarketState.into());
    }
    let data = account.try_borrow_data()?;
    if data.len() < 8 || data[..8] != MARKET_MAGIC {
        return Err(NxnError::InvalidMarketState.into());
    }
    let mut slice: &[u8] = &data;
    NxnMarketState::deserialize(&mut slice)
        .map_err(|_| NxnError::InvalidMarketState.into())
}

fn store_market(account: &AccountInfo, state: &NxnMarketState) -> ProgramResult {
    let enc = borsh::to_vec(state).map_err(|_| NxnError::InvalidMarketState)?;
    let mut dst = account.try_borrow_mut_data()?;
    if dst.len() < enc.len() {
        return Err(ProgramError::AccountDataTooSmall);
    }
    dst[..enc.len()].copy_from_slice(&enc);
    Ok(())
}

fn market_seed_bytes<'a>(digest: &'a [u8; 32], bump: &'a [u8; 1]) -> [&'a [u8]; 3] {
    [MARKET_SEED, digest, bump]
}

/// Validates that `account` is the expected token account, holds `expected_mint`, and is
/// owned by `authority` (the `market_state` PDA owns every strategy vault).
fn validate_vault(
    account: &AccountInfo,
    expected_key: &[u8; 32],
    expected_mint: &[u8; 32],
    authority: &[u8; 32],
) -> ProgramResult {
    if account.key.to_bytes() != *expected_key {
        return Err(NxnError::InvalidMarketState.into());
    }
    let data = account.try_borrow_data()?;
    if data.len() < settlement::TOKEN_ACCOUNT_MIN_LEN {
        return Err(ProgramError::InvalidAccountData);
    }
    if settlement::read_token_mint(&data)? != *expected_mint {
        return Err(NxnError::InvalidMarketState.into());
    }
    if settlement::read_token_owner(&data)? != *authority {
        return Err(NxnError::InvalidMarketState.into());
    }
    Ok(())
}

fn process_init_market(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    instruction_data: &[u8],
) -> ProgramResult {
    let raw = psi::parse_instruction::<Vec<u8>>(psi::discriminator::INIT_MARKET, instruction_data)
        .ok_or(NxnError::BadInitData)?;
    let params =
        NxnInitParams::try_from_slice(&raw).map_err(|_| NxnError::BadInitData)?;
    params.validate()?;
    if accounts.len() < init_accounts::LEN {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let mint_count = params.mints.len();
    if accounts.len() < init_strategy_accounts::VAULTS_START + mint_count {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let (expected_state, bump) = market_pda(program_id, &params)?;
    let state_acc = &accounts[init_accounts::MARKET_STATE];
    if state_acc.key != &expected_state {
        return Err(NxnError::InvalidMarketState.into());
    }
    let expected_signer = pipeline_market_signer(program_id, state_acc.key);
    if accounts[init_accounts::MARKET_SIGNER].key != &expected_signer {
        return Err(NxnError::InvalidMarketSigner.into());
    }
    let payer = &accounts[init_accounts::PAYER];
    let system_program = &accounts[init_accounts::SYSTEM_PROGRAM];
    if system_program.key.to_bytes() != settlement::SYSTEM_PROGRAM_ID {
        return Err(ProgramError::IncorrectProgramId);
    }
    let state_key_bytes = state_acc.key.to_bytes();
    let mut reserves = Vec::with_capacity(mint_count);
    for i in 0..mint_count {
        let vault_acc = &accounts[init_strategy_accounts::VAULTS_START + i];
        validate_vault(
            vault_acc,
            &params.vaults[i],
            &params.mints[i],
            &state_key_bytes,
        )?;
        let balance = {
            let data = vault_acc.try_borrow_data()?;
            settlement::read_token_amount(&data)?
        };
        reserves.push(balance);
    }
    let state = NxnMarketState {
        magic: MARKET_MAGIC,
        market_signer: expected_signer.to_bytes(),
        bump,
        params,
        swap_count: 0,
        total_in: 0,
        total_out: 0,
        global_ratchet: RatchetState::default(),
        reserves,
        rakes: vec![RakeLedger::default(); mint_count],
    };
    let enc = borsh::to_vec(&state).map_err(|_| NxnError::BadInitData)?;
    let space = enc.len();
    let lamports = Rent::get()?.minimum_balance(space);
    let bump_seed = [bump];
    let digest = state.params.digest()?;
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
    msg!("strategy-nxn: initialized 12x12 matrix market");
    Ok(())
}

fn process_swap(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    req: &SwapRequest,
) -> ProgramResult {
    if req.trade.mode != TradeMode::ExactIn {
        return Err(NxnError::ExactOutUnsupported.into());
    }
    if accounts.len() < swap_strategy_accounts::OUTPUT_VAULT + 1 {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let state_acc = &accounts[trade_accounts::MARKET_STATE];
    let mut state = load_market(state_acc, program_id)?;
    let signer = &accounts[trade_accounts::MARKET_SIGNER];
    if !signer.is_signer || signer.key.to_bytes() != state.market_signer {
        return Err(NxnError::InvalidMarketSigner.into());
    }
    let mint_count = state.params.mints.len();
    if state.params.vaults.len() != mint_count
        || state.reserves.len() != mint_count
        || state.rakes.len() != mint_count
    {
        return Err(NxnError::InvalidMarketState.into());
    }
    let input_idx = req.trade.input_index as usize;
    let output_idx = req.trade.output_index as usize;
    if input_idx == output_idx || input_idx >= mint_count || output_idx >= mint_count {
        return Err(NxnError::InvalidPair.into());
    }
    let input_vault = &accounts[trade_accounts::INPUT_VAULT];
    let output_vault = &accounts[swap_strategy_accounts::OUTPUT_VAULT];
    if input_vault.key.to_bytes() != state.params.vaults[input_idx]
        || output_vault.key.to_bytes() != state.params.vaults[output_idx]
        || accounts[trade_accounts::INPUT_MINT].key.to_bytes() != state.params.mints[input_idx]
        || accounts[trade_accounts::OUTPUT_MINT].key.to_bytes() != state.params.mints[output_idx]
    {
        return Err(NxnError::InvalidMarketState.into());
    }
    let vault_balance = {
        let data = input_vault.try_borrow_data()?;
        settlement::read_token_amount(&data)?
    };
    // Rule 2 baseline includes any pending rake sitting in the same vault so only the
    // present call's arrival can ever be credited.
    let recorded_reserve = state.reserves[input_idx]
        .checked_add(state.rakes[input_idx].pending)
        .ok_or(NxnError::ArithmeticOverflow)?;
    let credited =
        settlement::credited_input_delta(vault_balance, recorded_reserve, req.amount_sent);
    let override_route = parse_route_override(&req.trade.extra)?;
    let quote = quote_nxn_swap(
        &state,
        RatchetState::default(),
        req.trade.input_index,
        req.trade.output_index,
        credited,
        state.global_ratchet.last_slot,
        override_route,
    )?;
    if quote.amount_out < req.min_amount_out {
        return Err(NxnError::SlippageExceeded.into());
    }
    let gross_out = quote.amount_out;
    // Conserved in-kind stacc rake via the output vault's RakeLedger: net_out + rake == gross_out.
    let mut ledger = state.rakes[output_idx];
    let (net_out, _rake) = ledger.split_and_accrue(gross_out, stacc_rake::STACC_RAKE_BPS)?;
    state.rakes[output_idx] = ledger;
    let next_in_reserve = state.reserves[input_idx]
        .checked_add(credited)
        .ok_or(NxnError::ArithmeticOverflow)?;
    let next_out_reserve = state.reserves[output_idx]
        .checked_sub(gross_out)
        .ok_or(ProgramError::InsufficientFunds)?;
    state.reserves[input_idx] = next_in_reserve;
    state.reserves[output_idx] = next_out_reserve;
    state.swap_count = state
        .swap_count
        .checked_add(1)
        .ok_or(NxnError::ArithmeticOverflow)?;
    state.total_in = state
        .total_in
        .checked_add(credited)
        .ok_or(NxnError::ArithmeticOverflow)?;
    state.total_out = state
        .total_out
        .checked_add(gross_out)
        .ok_or(NxnError::ArithmeticOverflow)?;
    state.global_ratchet = quote.next_global_ratchet;

    // Effects before interactions: persist reserves and rake before the transfer CPI.
    store_market(state_acc, &state)?;
    let digest = state.params.digest()?;
    let bump_seed = [state.bump];
    let seed_bytes = market_seed_bytes(&digest, &bump_seed);
    let signer_seeds: &[&[&[u8]]] = &[&seed_bytes];
    settlement::invoke_transfer_checked_signed(
        &accounts[trade_accounts::OUTPUT_TOKEN_PROGRAM],
        output_vault,
        &accounts[trade_accounts::OUTPUT_MINT],
        &accounts[trade_accounts::TRADER_OUTPUT],
        state_acc,
        net_out,
        &accounts[swap_strategy_accounts::OUTPUT_VAULT + 1..],
        signer_seeds,
    )?;
    msg!("strategy-nxn: swap settled through composed route; rake accrued");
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
    let mint_count = state.params.mints.len();
    if state.params.vaults.len() != mint_count || state.rakes.len() != mint_count {
        return Err(NxnError::InvalidMarketState.into());
    }
    let mint_bytes = mint.key.to_bytes();
    let mut mint_index: Option<usize> = None;
    for i in 0..mint_count {
        if state.params.mints[i] == mint_bytes {
            mint_index = Some(i);
            break;
        }
    }
    let mint_index = mint_index.ok_or(NxnError::InvalidMarketState)?;
    if vault.key.to_bytes() != state.params.vaults[mint_index] {
        return Err(NxnError::InvalidMarketState.into());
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
        return Err(NxnError::InvalidMarketState.into());
    }
    {
        let data = rake_ata.try_borrow_data()?;
        if data.len() < settlement::TOKEN_ACCOUNT_MIN_LEN {
            return Err(ProgramError::InvalidAccountData);
        }
        if settlement::read_token_mint(&data)? != mint_bytes
            || settlement::read_token_owner(&data)? != STACC_FEE_RECIPIENT.to_bytes()
        {
            return Err(NxnError::InvalidMarketState.into());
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
            return Err(NxnError::InvalidMarketState.into());
        }
    }
    let mut ledger = state.rakes[mint_index];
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
    state.rakes[mint_index] = ledger;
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
    msg!("strategy-nxn: paid accrued stacc rake to recipient ATA");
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
            let state = load_market(&accounts[info_accounts::MARKET_STATE], program_id)?;
            let info = MarketInfo {
                mints: state.params.mints.clone(),
                vaults: state.params.vaults.clone(),
                supports_exact_out: false,
            };
            set_return_data(&psi::encode_market_info(&info, Some(0)));
            Ok(())
        }
        psi::discriminator::RESOLVE_ACCOUNTS => {
            let request = psi::parse_instruction::<ResolveRequest>(disc, instruction_data)
                .ok_or(NxnError::BadTradeRequest)?;
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let state = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            state.params.validate()?;
            let input = request.trade.input_index as usize;
            let output = request.trade.output_index as usize;
            if input == output
                || input >= state.params.mints.len()
                || output >= state.params.vaults.len()
            {
                return Err(NxnError::InvalidPair.into());
            }
            let override_route = parse_route_override(&request.trade.extra)?;
            let selection = match override_route {
                Some(route) => route,
                None => state.params.route,
            };
            let (mask, _, _) = resolve_route(selection, state.params.fee_cap_bps)?;
            let out_vault = *state
                .params
                .vaults
                .get(output)
                .ok_or(NxnError::InvalidPair)?;
            let mut resolved = vec![AccountRef {
                address: out_vault,
                writable: true,
            }];
            for leg in MatrixLeg::ALL {
                if mask & leg.bit() != 0 {
                    if let Some(address) = leg.primary_program_address() {
                        if !resolved.iter().any(|item| item.address == address) {
                            resolved.push(AccountRef {
                                address,
                                writable: false,
                            });
                        }
                    }
                }
            }
            let result = ResolveResult {
                accounts: resolved,
                complete: true,
            };
            let encoded =
                borsh::to_vec(&result).map_err(|_| NxnError::BadTradeRequest)?;
            set_return_data(&encoded);
            Ok(())
        }
        psi::discriminator::QUOTE => {
            let request = psi::parse_instruction::<TradeRequest>(disc, instruction_data)
                .ok_or(NxnError::BadTradeRequest)?;
            if request.mode != TradeMode::ExactIn {
                return Err(NxnError::ExactOutUnsupported.into());
            }
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let state = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            let override_route = parse_route_override(&request.extra)?;
            let quote = quote_nxn_swap(
                &state,
                RatchetState::default(),
                request.input_index,
                request.output_index,
                request.amount,
                state.global_ratchet.last_slot,
                override_route,
            )?;
            // Rule 1: pipeline_quote returns exact post-rake net, matching pipeline_swap.
            let (amount_out, _rake) = stacc_rake::split_stacc_rake(quote.amount_out);
            let result = QuoteResult {
                amount_in: request.amount,
                amount_out,
            };
            let encoded =
                borsh::to_vec(&result).map_err(|_| NxnError::BadTradeRequest)?;
            set_return_data(&encoded);
            Ok(())
        }
        psi::discriminator::SWAP => {
            let request = psi::parse_instruction::<SwapRequest>(disc, instruction_data)
                .ok_or(NxnError::BadTradeRequest)?;
            if request.trade.mode != TradeMode::ExactIn {
                return Err(NxnError::ExactOutUnsupported.into());
            }
            if accounts.len() < swap_strategy_accounts::OUTPUT_VAULT + 1 {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            process_swap(program_id, accounts, &request)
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

    const AMOUNT: u64 = 1_000_000_000;

    fn sample_params(route: RouteSelection, fee_cap_bps: u16) -> NxnInitParams {
        NxnInitParams {
            mints: vec![[1u8; 32], [2u8; 32]],
            vaults: vec![[3u8; 32], [4u8; 32]],
            route,
            fee_cap_bps,
            t22_transfer_fee_bps: 0,
            slot_ref: SlotRefConfig::default_nxn(),
            referral: ReferralConfig::default_nxn(),
        }
    }

    fn sample_state(
        route: RouteSelection,
        fee_cap_bps: u16,
        t22_transfer_fee_bps: u16,
    ) -> NxnMarketState {
        let mut params = sample_params(route, fee_cap_bps);
        params.t22_transfer_fee_bps = t22_transfer_fee_bps;
        let mint_count = params.mints.len();
        NxnMarketState {
            magic: MARKET_MAGIC,
            market_signer: [5u8; 32],
            bump: 255,
            params,
            swap_count: 0,
            total_in: 0,
            total_out: 0,
            global_ratchet: RatchetState::default(),
            reserves: vec![0u64; mint_count],
            rakes: vec![RakeLedger::default(); mint_count],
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

    #[test]
    fn matrix_has_twelve_legs_and_valid_metadata() {
        assert_eq!(MATRIX_DIM, 12);
        assert_eq!(MatrixLeg::ALL.len(), 12);
        for (index, leg) in MatrixLeg::ALL.iter().enumerate() {
            assert_eq!(leg.index(), index);
            assert_eq!(MatrixLeg::from_index(index as u8), Some(*leg));
            assert_eq!(leg.bit(), 1u16 << index);
            assert!(!leg.name().is_empty());
            assert!(!leg.mainnet_references().is_empty());
            assert!(!leg.supports_exact_out());
        }
        assert_eq!(MatrixLeg::from_index(12), None);
        assert_eq!(MatrixLeg::from_index(255), None);
        assert_eq!(
            decode_pubkey(TORO_PROGRAM_ID),
            MatrixLeg::Toro.primary_program_address()
        );
        assert!(decode_pubkey(TORO_PROGRAM_ID).is_some());
        assert!(decode_pubkey(ORCA_WHIRLPOOL_PROGRAM_ID).is_some());
        assert!(decode_pubkey(LP_GOBBLER_PROGRAM_ID).is_some());
        assert!(decode_pubkey(SEXICURVES_PROGRAM_ID).is_some());
        assert!(decode_pubkey(BLENDER_VAULTS_PROGRAM_ID).is_some());
        assert!(decode_pubkey(GACHA_VRF_PROGRAM_ID).is_some());
        assert!(decode_pubkey(TOKEN_WRAP_PROGRAM_ID).is_some());
        assert!(decode_pubkey(FOMO3D_SITE).is_none());
    }

    #[test]
    fn pairwise_12x12_diagonal_and_all_cross_pairs() {
        for row in 0..MATRIX_DIM as u8 {
            for column in 0..MATRIX_DIM as u8 {
                let pair = pair_at(row, column).unwrap();
                let from = MatrixLeg::from_index(row).unwrap();
                let to = MatrixLeg::from_index(column).unwrap();
                assert_eq!(pair.from, from);
                assert_eq!(pair.to, to);

                let composition = compose_pair(from, to, MAX_MATRIX_FEE_BPS).unwrap();
                assert_eq!(composition.same_leg, from == to);
                assert_eq!(
                    composition.fee_bps,
                    from.conservative_fee_bps() + to.conservative_fee_bps()
                );
                assert!(composition.fee_bps <= MAX_MATRIX_FEE_BPS);

                let quoted = quote_pair(AMOUNT, from, to, MAX_MATRIX_FEE_BPS).unwrap();
                assert!(quoted.amount_out > 0);
                assert!(quoted.amount_out < AMOUNT);
                assert_eq!(quoted.amount_in, AMOUNT);

                let single = quote_leg_sequence(AMOUNT, &[from], MAX_MATRIX_FEE_BPS).unwrap();
                assert!(
                    quoted.amount_out <= single.amount_out,
                    "adding leg {to:?} after {from:?} must not increase output"
                );
            }
        }
    }

    #[test]
    fn key_cross_pairs_have_expected_conservative_fees() {
        let expected = [
            (MatrixLeg::Toro, MatrixLeg::Orca, 6u16),
            (MatrixLeg::Orca, MatrixLeg::PermissionlessLst, 2),
            (MatrixLeg::Toro, MatrixLeg::TokenWrapPlusPlus, 6),
            (MatrixLeg::LpGobbler, MatrixLeg::BlenderVaults, 3),
            (MatrixLeg::Fomo3d, MatrixLeg::Hooked100x, 10),
            (MatrixLeg::SexiCurves, MatrixLeg::GachaVrf, 7),
            (MatrixLeg::GachaVrf, MatrixLeg::DeferredReferralTree, 6),
            (MatrixLeg::TokenWrapPlusPlus, MatrixLeg::SlotReferenceFee, 11),
            (MatrixLeg::BlenderVaults, MatrixLeg::SlotReferenceFee, 12),
            (MatrixLeg::SlotReferenceFee, MatrixLeg::SlotReferenceFee, 20),
        ];
        for (from, to, fee) in expected {
            let composition = compose_pair(from, to, MAX_MATRIX_FEE_BPS).unwrap();
            assert_eq!(composition.fee_bps, fee, "{from:?} -> {to:?}");
            let quoted = quote_pair(AMOUNT, from, to, MAX_MATRIX_FEE_BPS).unwrap();
            assert!(quoted.amount_out < AMOUNT);
        }

        // Equal pair through the market quote path for a representative cross pair.
        let state = sample_state(
            RouteSelection::Bitmask(MatrixLeg::Orca.bit()),
            MAX_MATRIX_FEE_BPS,
            0,
        );
        let override_route = RouteSelection::Pair(PairRoute {
            from: MatrixLeg::Toro,
            to: MatrixLeg::Orca,
        });
        let quote = quote_nxn_swap(
            &state,
            RatchetState::default(),
            0,
            1,
            AMOUNT,
            10,
            Some(override_route),
        )
        .unwrap();
        let direct = quote_pair(
            AMOUNT,
            MatrixLeg::Toro,
            MatrixLeg::Orca,
            MAX_MATRIX_FEE_BPS,
        )
        .unwrap();
        assert_eq!(quote.amount_out, direct.amount_out);
        assert_eq!(quote.route_fee_bps, 6);
        assert_eq!(
            quote.route_mask,
            MatrixLeg::Toro.bit() | MatrixLeg::Orca.bit()
        );
    }

    #[test]
    fn conservative_fee_cap_is_enforced() {
        assert_eq!(validate_fee_cap(0), Err(NxnError::InvalidParams));
        assert_eq!(validate_fee_cap(26), Err(NxnError::InvalidParams));
        assert_eq!(validate_fee_cap(25), Ok(()));

        assert_eq!(
            compose_fee_bps(MAX_ROUTE_BITS, MAX_MATRIX_FEE_BPS),
            Err(NxnError::FeeCapExceeded)
        );
        let exact_cap_mask = MatrixLeg::Toro.bit()
            | MatrixLeg::Fomo3d.bit()
            | MatrixLeg::Hooked100x.bit()
            | MatrixLeg::GachaVrf.bit()
            | MatrixLeg::TokenWrapPlusPlus.bit()
            | MatrixLeg::Orca.bit()
            | MatrixLeg::PermissionlessLst.bit()
            | MatrixLeg::SexiCurves.bit();
        assert_eq!(
            compose_fee_bps(exact_cap_mask, MAX_MATRIX_FEE_BPS),
            Ok(25)
        );
        let over_cap_mask = exact_cap_mask | MatrixLeg::LpGobbler.bit();
        assert_eq!(
            compose_fee_bps(over_cap_mask, MAX_MATRIX_FEE_BPS),
            Err(NxnError::FeeCapExceeded)
        );

        assert_eq!(
            compose_pair(MatrixLeg::Toro, MatrixLeg::Orca, 5),
            Err(NxnError::FeeCapExceeded)
        );
        assert_eq!(
            compose_pair(MatrixLeg::Toro, MatrixLeg::Orca, 6)
                .unwrap()
                .fee_bps,
            6
        );
        assert_eq!(
            compose_pair(MatrixLeg::Orca, MatrixLeg::PermissionlessLst, 1),
            Err(NxnError::FeeCapExceeded)
        );

        let mut params = sample_params(RouteSelection::Bitmask(MAX_ROUTE_BITS), 25);
        assert_eq!(params.validate(), Err(NxnError::FeeCapExceeded));
        params.route = RouteSelection::Bitmask(MatrixLeg::Orca.bit());
        assert_eq!(params.validate(), Ok(()));

        let state = sample_state(
            RouteSelection::Bitmask(MatrixLeg::Orca.bit()),
            MAX_MATRIX_FEE_BPS,
            0,
        );
        assert_eq!(
            quote_nxn_swap(
                &state,
                RatchetState::default(),
                0,
                1,
                AMOUNT,
                10,
                Some(RouteSelection::Bitmask(MAX_ROUTE_BITS)),
            )
            .unwrap_err(),
            NxnError::FeeCapExceeded
        );
        assert_eq!(
            quote_leg_sequence(
                AMOUNT,
                &[
                    MatrixLeg::Toro,
                    MatrixLeg::Fomo3d,
                    MatrixLeg::Hooked100x,
                    MatrixLeg::GachaVrf,
                    MatrixLeg::SlotReferenceFee,
                ],
                MAX_MATRIX_FEE_BPS,
            )
            .unwrap_err(),
            NxnError::FeeCapExceeded
        );
    }

    #[test]
    fn composition_is_monotonic_as_legs_are_added() {
        let legs = [
            MatrixLeg::Orca,
            MatrixLeg::PermissionlessLst,
            MatrixLeg::TokenWrapPlusPlus,
            MatrixLeg::SexiCurves,
            MatrixLeg::BlenderVaults,
            MatrixLeg::LpGobbler,
            MatrixLeg::Toro,
        ];
        let mut previous_out = AMOUNT;
        let mut previous_fee = 0u16;
        for len in 1..=legs.len() {
            let slice = &legs[..len];
            let (_mask, fee) = compose_route_legs(slice, MAX_MATRIX_FEE_BPS).unwrap();
            assert!(fee >= previous_fee);
            let quote = quote_leg_sequence(AMOUNT, slice, MAX_MATRIX_FEE_BPS).unwrap();
            assert!(quote.amount_out <= previous_out);
            assert!(quote.amount_out > 0);
            previous_out = quote.amount_out;
            previous_fee = fee;
        }

        let state = sample_state(
            RouteSelection::Bitmask(MatrixLeg::Orca.bit()),
            MAX_MATRIX_FEE_BPS,
            0,
        );
        let masks = [
            MatrixLeg::Orca.bit(),
            MatrixLeg::Orca.bit() | MatrixLeg::TokenWrapPlusPlus.bit(),
            MatrixLeg::Orca.bit()
                | MatrixLeg::TokenWrapPlusPlus.bit()
                | MatrixLeg::Toro.bit()
                | MatrixLeg::SlotReferenceFee.bit(),
        ];
        let mut last_quote = quote_nxn_swap(
            &state,
            RatchetState::default(),
            0,
            1,
            AMOUNT,
            25,
            Some(RouteSelection::Bitmask(masks[0])),
        )
        .unwrap();
        for mask in masks.iter().skip(1) {
            let quote = quote_nxn_swap(
                &state,
                RatchetState::default(),
                0,
                1,
                AMOUNT,
                25,
                Some(RouteSelection::Bitmask(*mask)),
            )
            .unwrap();
            assert!(quote.route_fee_bps >= last_quote.route_fee_bps);
            assert!(quote.amount_out <= last_quote.amount_out);
            last_quote = quote;
        }
    }

    #[test]
    fn invalid_and_duplicate_legs_are_rejected() {
        assert_eq!(pair_at(12, 0), Err(NxnError::InvalidPair));
        assert_eq!(pair_at(0, 12), Err(NxnError::InvalidPair));
        assert_eq!(validate_mask(0), Err(NxnError::EmptyRoute));
        assert_eq!(validate_mask(1u16 << 12), Err(NxnError::InvalidLegMask));
        assert_eq!(validate_mask(u16::MAX), Err(NxnError::InvalidLegMask));
        assert_eq!(compose_fee_bps(0, 25), Err(NxnError::EmptyRoute));
        assert_eq!(
            compose_fee_bps(1u16 << 12, 25),
            Err(NxnError::InvalidLegMask)
        );
        assert_eq!(
            compose_route_legs(&[], 25).unwrap_err(),
            NxnError::EmptyRoute
        );
        assert_eq!(
            compose_route_legs(&[MatrixLeg::Toro, MatrixLeg::Toro], 25).unwrap_err(),
            NxnError::DuplicateLeg
        );
        assert_eq!(
            compose_route_legs(
                &[
                    MatrixLeg::Orca,
                    MatrixLeg::TokenWrapPlusPlus,
                    MatrixLeg::Orca
                ],
                25,
            )
            .unwrap_err(),
            NxnError::DuplicateLeg
        );

        assert_eq!(parse_route_override(&[]).unwrap(), None);
        assert_eq!(
            parse_route_override(&[1, 0]).unwrap(),
            Some(RouteSelection::Bitmask(1))
        );
        assert_eq!(
            parse_route_override(&[1, 0, 1]).unwrap(),
            Some(RouteSelection::Pair(PairRoute {
                from: MatrixLeg::Toro,
                to: MatrixLeg::Orca,
            }))
        );
        assert_eq!(
            parse_route_override(&[2, 0, 0]).unwrap_err(),
            NxnError::InvalidExtra
        );
        assert_eq!(
            parse_route_override(&[1, 12, 0]).unwrap_err(),
            NxnError::InvalidPair
        );
        assert_eq!(
            parse_route_override(&[1, 0, 12]).unwrap_err(),
            NxnError::InvalidPair
        );
        assert_eq!(
            parse_route_override(&[0, 0]).unwrap_err(),
            NxnError::EmptyRoute
        );
        assert_eq!(
            parse_route_override(&[1, 2, 3, 4]).unwrap_err(),
            NxnError::InvalidExtra
        );

        let state = sample_state(
            RouteSelection::Bitmask(MatrixLeg::Orca.bit()),
            MAX_MATRIX_FEE_BPS,
            0,
        );
        assert_eq!(
            quote_nxn_swap(
                &state,
                RatchetState::default(),
                0,
                0,
                AMOUNT,
                1,
                None,
            )
            .unwrap_err(),
            NxnError::InvalidPair
        );
        assert_eq!(
            quote_nxn_swap(
                &state,
                RatchetState::default(),
                0,
                2,
                AMOUNT,
                1,
                None,
            )
            .unwrap_err(),
            NxnError::InvalidPair
        );
        assert_eq!(
            quote_nxn_swap(
                &state,
                RatchetState::default(),
                0,
                1,
                0,
                1,
                None,
            )
            .unwrap_err(),
            NxnError::ZeroAmount
        );
    }

    #[test]
    fn slot_reference_fee_dual_ratchet_behavior() {
        let cfg = SlotRefConfig::default_nxn();
        assert_eq!(cfg.validate(), Ok(()));

        let mut bad = cfg;
        bad.cap_bps = 26;
        assert_eq!(bad.validate(), Err(NxnError::InvalidSlotRefConfig));
        let mut bad_base = cfg;
        bad_base.base_bps = 11;
        assert_eq!(bad_base.validate(), Err(NxnError::InvalidSlotRefConfig));
        let mut bad_window = cfg;
        bad_window.slow_window_slots = 0;
        assert_eq!(bad_window.validate(), Err(NxnError::InvalidSlotRefConfig));

        let global = RatchetState {
            last_slot: 100,
            fast_slot_hits: 10,
            slow_milli_hits: 0,
        };
        let (bystander_bps, _, _) = evaluate_slot_ref_fee(
            &cfg,
            global,
            RatchetState::default(),
            500_000,
            100,
        )
        .unwrap();
        assert_eq!(bystander_bps, cfg.base_bps);

        let (dust_bps, dust_global, dust_actor) = evaluate_slot_ref_fee(
            &cfg,
            global,
            RatchetState::default(),
            cfg.min_reference_amount - 1,
            100,
        )
        .unwrap();
        assert_eq!(dust_bps, cfg.base_bps);
        assert_eq!(dust_global, global);
        assert_eq!(dust_actor, RatchetState::default());

        let repeat_actor = RatchetState {
            last_slot: 100,
            fast_slot_hits: 2,
            slow_milli_hits: 2 * SLOW_HIT_SCALE,
        };
        let (repeat_bps, _, _) =
            evaluate_slot_ref_fee(&cfg, global, repeat_actor, 500_000, 100).unwrap();
        assert!(repeat_bps > cfg.base_bps);
        assert!(repeat_bps <= cfg.cap_bps);

        let hot_actor = RatchetState {
            last_slot: 100,
            fast_slot_hits: 1,
            slow_milli_hits: 30 * SLOW_HIT_SCALE,
        };
        let (hot_bps, _, actor_after_hot) =
            evaluate_slot_ref_fee(&cfg, global, hot_actor, 500_000, 101).unwrap();
        let (cool_bps, _, _) =
            evaluate_slot_ref_fee(&cfg, global, actor_after_hot, 500_000, 10_000).unwrap();
        assert!(cool_bps < hot_bps);
    }

    #[test]
    fn deferred_geometric_referral_tree_behavior() {
        let config = ReferralConfig::default_nxn();
        assert_eq!(config.validate(), Ok(()));
        let mut bad_ratio = config;
        bad_ratio.ratio_bps = 999;
        assert_eq!(
            bad_ratio.validate(),
            Err(NxnError::InvalidReferralConfig)
        );
        bad_ratio.ratio_bps = 7_501;
        assert_eq!(
            bad_ratio.validate(),
            Err(NxnError::InvalidReferralConfig)
        );
        let mut bad_depth = config;
        bad_depth.inline_max_depth = 9;
        assert_eq!(
            bad_depth.validate(),
            Err(NxnError::InvalidReferralConfig)
        );
        let mut bad_creator = config;
        bad_creator.creator_share_bps = 5_001;
        assert_eq!(
            bad_creator.validate(),
            Err(NxnError::InvalidReferralConfig)
        );

        let split = split_geometric(100, 5_000, true).unwrap();
        assert_eq!(
            split,
            ReferralSplit {
                earn: 50,
                forward: 50,
                dust: 0
            }
        );
        let root_split = split_geometric(100, 5_000, false).unwrap();
        assert_eq!(
            root_split,
            ReferralSplit {
                earn: 50,
                forward: 0,
                dust: 50
            }
        );
        let dust_split = split_geometric(1, 5_000, true).unwrap();
        assert_eq!(
            dust_split,
            ReferralSplit {
                earn: 0,
                forward: 0,
                dust: 1
            }
        );
        for pending in [0u64, 1, 2, 7, 99, 1_000, 1_234_567] {
            for ratio in [1_000u16, 5_000, 7_500] {
                for has_parent in [false, true] {
                    let split = split_geometric(pending, ratio, has_parent).unwrap();
                    assert_eq!(split.earn + split.forward + split.dust, pending);
                }
            }
        }

        let inline = split_inline_geometric(100, 5_000, 8).unwrap();
        assert_eq!(inline.payouts, vec![50, 25, 12, 6, 3, 2, 1]);
        assert_eq!(inline.dust, 1);
        assert_eq!(
            inline.payouts.iter().sum::<u64>() + inline.dust,
            100
        );
        let shallow = split_inline_geometric(100, 5_000, 4).unwrap();
        assert_eq!(shallow.payouts, vec![50, 25, 12, 6]);
        assert_eq!(shallow.dust, 7);
        assert_eq!(
            split_inline_geometric(100, 5_000, 9).unwrap_err(),
            NxnError::InvalidReferralConfig
        );

        let mut ledger = ReferralLedger::default();
        credit_deferred(&mut ledger, 100).unwrap();
        assert_eq!(ledger.pending_upstream, 100);
        let first = crank_referral_step(&mut ledger, 5_000, true).unwrap();
        assert_eq!(first.earn, 50);
        assert_eq!(first.forward, 50);
        assert_eq!(ledger.claimable, 50);
        assert_eq!(ledger.pending_upstream, 50);
        assert_eq!(ledger.total_earned, 50);
        assert_eq!(ledger.total_forwarded, 50);
        let _ = crank_referral_step(&mut ledger, 5_000, true).unwrap();
        assert_eq!(ledger.claimable, 75);
        assert_eq!(ledger.pending_upstream, 25);
        let claimed = claim_referral(&mut ledger, 30).unwrap();
        assert_eq!(claimed, 30);
        assert_eq!(ledger.claimable, 45);
        assert_eq!(ledger.total_claimed, 30);
        assert_eq!(
            claim_referral(&mut ledger, 46).unwrap_err(),
            NxnError::InvalidAmount
        );
        assert_eq!(claim_referral(&mut ledger, 45).unwrap(), 45);
        assert_eq!(ledger.claimable, 0);

        let mut root_ledger = ReferralLedger::default();
        credit_deferred(&mut root_ledger, 3).unwrap();
        let root_step = crank_referral_step(&mut root_ledger, 5_000, false).unwrap();
        assert_eq!(root_step.earn, 1);
        assert_eq!(root_step.forward, 0);
        assert_eq!(root_step.dust, 2);
        assert_eq!(root_ledger.total_dust, 2);

        let parent = ReferralNode {
            authority: [1u8; 32],
            parent: [0u8; 32],
            bind_seq: 5,
            bind_slot: 10,
            depth: 0,
        };
        assert_eq!(validate_bind(Some(&parent), 6, 11), Ok(()));
        assert_eq!(
            validate_bind(Some(&parent), 5, 11),
            Err(NxnError::InvalidReferralConfig)
        );
        assert_eq!(
            validate_bind(Some(&parent), 4, 11),
            Err(NxnError::InvalidReferralConfig)
        );
        assert_eq!(
            validate_bind(Some(&parent), 6, 9),
            Err(NxnError::InvalidReferralConfig)
        );
        assert_eq!(
            validate_bind(None, 0, 1),
            Err(NxnError::InvalidReferralConfig)
        );

        let grandparent = ReferralNode {
            authority: [2u8; 32],
            parent: [0u8; 32],
            bind_seq: 4,
            bind_slot: 9,
            depth: 1,
        };
        let child_authority = [9u8; 32];
        assert_eq!(
            validate_ancestor_chain(&[parent, grandparent], &child_authority, 6),
            Ok(())
        );
        assert_eq!(
            validate_ancestor_chain(&[grandparent, parent], &child_authority, 6),
            Err(NxnError::InvalidReferralConfig)
        );
        assert_eq!(
            validate_ancestor_chain(&[parent, parent], &child_authority, 6),
            Err(NxnError::InvalidReferralConfig)
        );
        assert_eq!(
            validate_ancestor_chain(&[parent], &parent.authority, 6),
            Err(NxnError::InvalidReferralConfig)
        );
        let many = vec![grandparent; MAX_ANCESTOR_WALK + 1];
        assert_eq!(
            validate_ancestor_chain(&many, &child_authority, 6),
            Err(NxnError::InvalidReferralConfig)
        );
    }

    #[test]
    fn market_quote_t22_slot_ref_and_validation() {
        let state = sample_state(
            RouteSelection::Bitmask(MatrixLeg::Orca.bit()),
            MAX_MATRIX_FEE_BPS,
            0,
        );
        let quote = quote_nxn_swap(
            &state,
            RatchetState::default(),
            0,
            1,
            1_000_000,
            1,
            None,
        )
        .unwrap();
        assert_eq!(quote.net_in, 1_000_000);
        assert_eq!(quote.amount_out, 999_900);
        assert_eq!(quote.route_fee_bps, 1);
        assert_eq!(quote.route_mask, MatrixLeg::Orca.bit());

        let t22_state = sample_state(
            RouteSelection::Bitmask(MatrixLeg::Orca.bit()),
            MAX_MATRIX_FEE_BPS,
            100,
        );
        let t22_quote = quote_nxn_swap(
            &t22_state,
            RatchetState::default(),
            0,
            1,
            1_000_000,
            1,
            None,
        )
        .unwrap();
        assert_eq!(t22_quote.net_in, 990_000);
        assert_eq!(t22_quote.amount_out, 989_901);

        let slot_pair = RouteSelection::Pair(PairRoute {
            from: MatrixLeg::Toro,
            to: MatrixLeg::SlotReferenceFee,
        });
        let slot_quote = quote_nxn_swap(
            &state,
            RatchetState::default(),
            0,
            1,
            1_000_000,
            1,
            Some(slot_pair),
        )
        .unwrap();
        assert_eq!(slot_quote.route_fee_bps, 6);
        assert_eq!(slot_quote.slot_ref_bps, 1);
        assert_eq!(slot_quote.amount_out, 999_400);

        let mut params = sample_params(
            RouteSelection::Bitmask(MatrixLeg::Orca.bit()),
            MAX_MATRIX_FEE_BPS,
        );
        assert_eq!(params.validate(), Ok(()));

        let mut duplicate_mints = params.clone();
        duplicate_mints.mints = vec![[1u8; 32], [1u8; 32]];
        assert_eq!(duplicate_mints.validate(), Err(NxnError::InvalidParams));

        let mut duplicate_vaults = params.clone();
        duplicate_vaults.vaults = vec![[3u8; 32], [3u8; 32]];
        assert_eq!(duplicate_vaults.validate(), Err(NxnError::InvalidParams));

        let mut too_few = params.clone();
        too_few.mints = vec![[1u8; 32]];
        too_few.vaults = vec![[3u8; 32]];
        assert_eq!(too_few.validate(), Err(NxnError::InvalidParams));

        let mut bad_t22 = params.clone();
        bad_t22.t22_transfer_fee_bps = 10_000;
        assert_eq!(bad_t22.validate(), Err(NxnError::InvalidParams));

        let mut bad_cap = params.clone();
        bad_cap.fee_cap_bps = 26;
        assert_eq!(bad_cap.validate(), Err(NxnError::InvalidParams));

        let baseline_digest = params.digest().unwrap();
        params.route = RouteSelection::Bitmask(MatrixLeg::Toro.bit());
        assert_ne!(params.digest().unwrap(), baseline_digest);
        let pid = Pubkey::new_from_array([7u8; 32]);
        let (pda, _bump) = market_pda(&pid, &params).unwrap();
        assert_eq!(pda, market_pda(&pid, &params).unwrap().0);
    }

    #[test]
    fn instruction_dispatch_rejects_short_and_unknown_data() {
        let pid = Pubkey::new_from_array([7u8; 32]);
        assert!(process_instruction(&pid, &[], &[0u8; 4]).is_err());
        assert!(process_instruction(&pid, &[], &[9u8; 8]).is_err());

        let request = TradeRequest {
            mode: TradeMode::ExactIn,
            input_index: 0,
            output_index: 1,
            amount: 1_000,
            trader: None,
            extra: Vec::new(),
        };
        let data = psi::instruction_data(psi::discriminator::QUOTE, &request);
        assert_eq!(
            process_instruction(&pid, &[], &data),
            Err(ProgramError::NotEnoughAccountKeys)
        );

        let exact_out = TradeRequest {
            mode: TradeMode::ExactOut,
            input_index: 0,
            output_index: 1,
            amount: 1_000,
            trader: None,
            extra: Vec::new(),
        };
        let data = psi::instruction_data(psi::discriminator::QUOTE, &exact_out);
        assert_eq!(
            process_instruction(&pid, &[], &data),
            Err(NxnError::ExactOutUnsupported.into())
        );
    }

    fn market_params() -> NxnInitParams {
        sample_params(
            RouteSelection::Bitmask(MatrixLeg::Orca.bit()),
            MAX_MATRIX_FEE_BPS,
        )
    }

    #[test]
    fn init_market_creates_pda_and_validates_pda_owned_vaults() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = market_params();
        let (state_key, bump) = market_pda(&program_id, &params).expect("market pda");
        let market_signer = pipeline_market_signer(&program_id, &state_key);
        let system_program = Pubkey::new_from_array(settlement::SYSTEM_PROGRAM_ID);
        let payer = Pubkey::new_from_array([40u8; 32]);
        let vault0 = Pubkey::new_from_array(params.vaults[0]);
        let vault1 = Pubkey::new_from_array(params.vaults[1]);
        let keys = [market_signer, state_key, payer, system_program, vault0, vault1];
        let owners = [system_program; 6];
        let is_signer = [true, false, true, false, false, false];
        let is_writable = [false, true, true, false, true, true];
        let mut lamports = [1_000_000_000u64; 6];
        let mut data = vec![
            vec![],
            vec![0u8; 4096],
            vec![],
            vec![],
            token_account_data(params.mints[0], state_key.to_bytes(), 500_000),
            token_account_data(params.mints[1], state_key.to_bytes(), 5_000_000),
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
        let mut slice: &[u8] = &out[init_accounts::MARKET_STATE];
        let state = NxnMarketState::deserialize(&mut slice).expect("state decode");
        assert_eq!(state.magic, MARKET_MAGIC);
        assert_eq!(state.market_signer, market_signer.to_bytes());
        assert_eq!(state.bump, bump);
        assert_eq!(state.reserves, vec![500_000u64, 5_000_000]);
        assert_eq!(state.rakes.len(), 2);
        assert_eq!(state.rakes[0], RakeLedger::default());
        assert_eq!(state.rakes[1], RakeLedger::default());

        // A vault whose token authority is not the market_state PDA is rejected.
        let mut bad_data = vec![
            vec![],
            vec![0u8; 4096],
            vec![],
            vec![],
            token_account_data(params.mints[0], [99u8; 32], 500_000),
            token_account_data(params.mints[1], state_key.to_bytes(), 5_000_000),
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
        assert_eq!(bad_result, Err(NxnError::InvalidMarketState.into()));
    }

    fn swap_fixture(params: &NxnInitParams, program_id: &Pubkey) -> (Pubkey, Pubkey, Vec<u8>) {
        let (state_key, bump) = market_pda(program_id, params).expect("market pda");
        let market_signer = pipeline_market_signer(program_id, &state_key);
        let state = NxnMarketState {
            magic: MARKET_MAGIC,
            market_signer: market_signer.to_bytes(),
            bump,
            params: params.clone(),
            swap_count: 0,
            total_in: 0,
            total_out: 0,
            global_ratchet: RatchetState::default(),
            reserves: vec![500_000, 5_000_000],
            rakes: vec![RakeLedger::default(); 2],
        };
        (state_key, market_signer, borsh::to_vec(&state).expect("encode state"))
    }

    fn swap_accounts(
        program_id: &Pubkey,
        params: &NxnInitParams,
        state_key: Pubkey,
        market_signer: Pubkey,
        state_bytes: Vec<u8>,
        vault_balance: u64,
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
        let mint0 = Pubkey::new_from_array(params.mints[0]);
        let mint1 = Pubkey::new_from_array(params.mints[1]);
        let vault0 = Pubkey::new_from_array(params.vaults[0]);
        let vault1 = Pubkey::new_from_array(params.vaults[1]);
        let trader = Pubkey::new_from_array([50u8; 32]);
        let trader_input = Pubkey::new_from_array([51u8; 32]);
        let trader_output = Pubkey::new_from_array([52u8; 32]);
        let hook_program = Pubkey::new_from_array([60u8; 32]);
        let keys = vec![
            market_signer,
            state_key,
            trader,
            trader_input,
            trader_output,
            vault0,
            mint0,
            mint1,
            token_program,
            token_program,
            vault1,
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
        is_writable[swap_strategy_accounts::OUTPUT_VAULT] = true;
        let lamports = vec![1_000_000_000u64; 12];
        let data = vec![
            vec![],
            state_bytes,
            vec![],
            vec![],
            token_account_data(params.mints[1], [0u8; 32], 0),
            token_account_data(params.mints[0], state_key.to_bytes(), vault_balance),
            vec![],
            mint_data(6),
            vec![],
            vec![],
            token_account_data(params.mints[1], state_key.to_bytes(), 5_000_000),
            vec![],
        ];
        (keys, owners, is_signer, is_writable, lamports, data)
    }

    #[test]
    fn swap_reads_real_vault_credits_accrues_rake_and_updates_reserves() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = market_params();
        let (state_key, market_signer, state_bytes) = swap_fixture(&params, &program_id);
        // Recorded input reserve = 500_000; router sends 1_000_000 -> vault holds 1_500_000.
        let (keys, owners, is_signer, is_writable, mut lamports, mut data) = swap_accounts(
            &program_id,
            &params,
            state_key,
            market_signer,
            state_bytes,
            1_500_000,
        );
        let req = SwapRequest {
            trade: TradeRequest {
                mode: TradeMode::ExactIn,
                input_index: 0,
                output_index: 1,
                amount: 1_000_000,
                trader: Some([8u8; 32]),
                extra: Vec::new(),
            },
            amount_sent: 1_000_000,
            min_amount_out: 1,
        };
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
        let state = NxnMarketState::deserialize(&mut slice).expect("state decode");
        // Orca 1 bps: fee = ceil(1_000_000 / 10_000) = 100 -> gross_out = 999_900.
        // Rake = floor(999_900 * 5 / 10_000) = 499; net_out = 999_401.
        assert_eq!(state.reserves[0], 1_500_000);
        assert_eq!(state.reserves[1], 4_000_100);
        assert_eq!(state.swap_count, 1);
        assert_eq!(state.total_in, 1_000_000);
        assert_eq!(state.total_out, 999_900);
        assert_eq!(state.rakes[0], RakeLedger::default());
        assert_eq!(state.rakes[1].accrued_total, 499);
        assert_eq!(state.rakes[1].pending, 499);
        assert_eq!(state.rakes[1].paid_total, 0);
        assert_eq!(
            state.rakes[1].paid_total + state.rakes[1].pending,
            state.rakes[1].accrued_total
        );
    }

    #[test]
    fn swap_donation_beyond_amount_sent_is_not_credited() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = market_params();
        let (state_key, market_signer, state_bytes) = swap_fixture(&params, &program_id);
        // 500_000 reserve + 1_000_000 sent + 777_777 donated directly.
        let (keys, owners, is_signer, is_writable, mut lamports, mut data) = swap_accounts(
            &program_id,
            &params,
            state_key,
            market_signer,
            state_bytes,
            2_277_777,
        );
        let req = SwapRequest {
            trade: TradeRequest {
                mode: TradeMode::ExactIn,
                input_index: 0,
                output_index: 1,
                amount: 1_000_000,
                trader: None,
                extra: Vec::new(),
            },
            amount_sent: 1_000_000,
            min_amount_out: 1,
        };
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
        let state = NxnMarketState::deserialize(&mut slice).expect("state decode");
        assert_eq!(state.total_in, 1_000_000);
        assert_eq!(state.reserves[0], 1_500_000);
    }

    #[test]
    fn claim_stacc_rake_pays_accrued_rake_to_recipient_ata_with_cei() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = market_params();
        let (state_key, bump) = market_pda(&program_id, &params).expect("market pda");
        let market_signer = pipeline_market_signer(&program_id, &state_key);
        let token_program = Pubkey::new_from_array([6u8; 32]);
        let mint = Pubkey::new_from_array(params.mints[1]);
        let vault = Pubkey::new_from_array(params.vaults[1]);
        let (rake_ata_key, _) = Pubkey::find_program_address(
            &[
                STACC_FEE_RECIPIENT.as_ref(),
                token_program.as_ref(),
                mint.as_ref(),
            ],
            &ASSOCIATED_TOKEN_PROGRAM_ID,
        );
        let state = NxnMarketState {
            magic: MARKET_MAGIC,
            market_signer: market_signer.to_bytes(),
            bump,
            params: params.clone(),
            swap_count: 0,
            total_in: 0,
            total_out: 0,
            global_ratchet: RatchetState::default(),
            reserves: vec![500_000, 4_000_100],
            rakes: vec![
                RakeLedger::default(),
                RakeLedger {
                    accrued_total: 499,
                    paid_total: 0,
                    pending: 499,
                },
            ],
        };
        let state_bytes = borsh::to_vec(&state).expect("encode state");
        let keys = vec![state_key, vault, rake_ata_key, mint, token_program];
        let owners = vec![program_id, token_program, token_program, token_program, program_id];
        let is_signer = vec![false; 5];
        let is_writable = vec![true, true, true, false, false];
        let mut lamports = vec![1_000_000_000u64; 5];
        let mut data = vec![
            state_bytes,
            token_account_data(params.mints[1], state_key.to_bytes(), 4_001_000),
            token_account_data(params.mints[1], STACC_FEE_RECIPIENT.to_bytes(), 0),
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
        let after = NxnMarketState::deserialize(&mut slice).expect("state decode");
        assert_eq!(after.rakes[1].pending, 0);
        assert_eq!(after.rakes[1].paid_total, 499);
        assert_eq!(after.rakes[1].accrued_total, 499);
        assert_eq!(
            after.rakes[1].paid_total + after.rakes[1].pending,
            after.rakes[1].accrued_total
        );
        assert_eq!(after.reserves[1], 4_000_100);

        // A recipient-owned mismatch is rejected.
        let mut bad_data = vec![
            borsh::to_vec(&state).expect("encode state"),
            token_account_data(params.mints[1], state_key.to_bytes(), 4_001_000),
            token_account_data(params.mints[1], [77u8; 32], 0),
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
        assert_eq!(bad_result, Err(NxnError::InvalidMarketState.into()));
    }
}
