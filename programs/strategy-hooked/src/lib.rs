// SPDX-License-Identifier: Apache-2.0
//! Pipeline strategy for `100x.broker` (`hooked-ngu`): dual `+100x` UP/LONG and `-100x`
//! DOWN/SHORT power-leverage pairs on Meteora DBC curves quoted in r-freestacc, plus
//! `dnvault` delta-neutral Raydium CLMM LP hedging sized to `X_exposure / 100`.
//!
//! Math is ported verbatim from `hooked-ngu/programs/hooked/src/math.rs` and fee/venue
//! constants from `hooked-ngu/programs/hooked/src/consts.rs`. All five oracle kinds are
//! represented with their exact discriminants and venue programs.

pub mod settlement;
pub mod stacc_rake;
use borsh::{BorshDeserialize, BorshSerialize};
use pipeline_strategy_interface::{
    self as psi, info_accounts, init_accounts, trade_accounts, AccountRef, MarketInfo, QuoteResult,
    ResolveRequest, ResolveResult, SwapRequest, TradeMode, TradeRequest,
};
use crate::settlement::RakeLedger;
use crate::stacc_rake::{STACC_FEE_RECIPIENT, STACC_RAKE_BPS};
use sha2::{Digest, Sha256};
use solana_account_info::AccountInfo;
use solana_cpi::{invoke_signed, set_return_data};
use solana_program_error::{ProgramError, ProgramResult};
use solana_pubkey::Pubkey;
use solana_sysvar::rent::Rent;
use solana_sysvar::Sysvar;

#[cfg(not(feature = "no-entrypoint"))]
use solana_program_entrypoint::entrypoint;

// ---------------------------------------------------------------------------
// Core constants (exact ports from hooked-ngu/programs/hooked/src/consts.rs)
// ---------------------------------------------------------------------------

pub const TOKENKEG_PROGRAM_ID: &str = "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA";
pub const TOKEN_2022_PROGRAM_ID: &str = "TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb";
pub const DBC_PROGRAM_ID: &str = "dbcij3LWUppWqq96dh6gJWwBifmcGfLSB5D4DuSMaqN";

/// r-freestacc quote mint used by every 100x.broker market.
pub const QUOTE_MINT_ID: &str = "pSYRpDqr847kB2nD5ZhjcPsHLV2ZpUxweXm1MwiSTcc";
pub const QUOTE_MINT: [u8; 32] = [
    12, 39, 45, 164, 252, 93, 93, 142, 214, 15, 49, 163, 111, 186, 38, 18, 60, 11, 222, 212,
    148, 171, 185, 156, 53, 175, 49, 34, 101, 105, 251, 241,
];

pub const DBC: [u8; 32] = [
    9, 96, 12, 165, 36, 247, 177, 183, 214, 204, 177, 195, 151, 58, 160, 51, 13, 25, 3, 218,
    96, 28, 201, 181, 222, 227, 198, 98, 180, 202, 209, 73,
];
pub const DBC_PROGRAM: [u8; 32] = DBC;
pub const METEORA_DBC: [u8; 32] = DBC;

pub const RAYDIUM_CLMM_PROGRAM_ID: &str = "CAMMCzo5YL8w4VFF8KVHrK22GGUsp5VTaW7grrKgrWqK";
pub const PUMPSWAP_PROGRAM_ID: &str = "pAMMBay6oceH9fJKBRHGP5D4bD4sWpmSwMn52FMfXEA";
pub const RAYDIUM_CPMM_PROGRAM_ID: &str = "CPMMoo8L3F4NbTegBCKVNunggL7H1ZpdTHKxQB5qKP1C";
pub const METEORA_DAMM_V2_PROGRAM_ID: &str = "cpamdpZCGKUy5JxQXB4dcpGPiikHawvSWAd6mEn1sGG";
pub const METEORA_DLMM_PROGRAM_ID: &str = "LBUZKhRxPF3XUpBCjp4YzTKgLccjZhTSDM9YuVaPwxo";

pub const RAYDIUM_CLMM: [u8; 32] = [
    165, 213, 202, 158, 4, 207, 93, 181, 144, 183, 20, 186, 47, 227, 44, 177, 89, 19, 63, 193,
    193, 146, 183, 34, 87, 253, 7, 211, 156, 176, 64, 30,
];
pub const PUMPSWAP: [u8; 32] = [
    12, 20, 222, 252, 130, 94, 198, 118, 148, 37, 8, 24, 187, 101, 64, 101, 244, 41, 141, 49,
    86, 213, 113, 180, 212, 248, 9, 12, 24, 233, 168, 99,
];
pub const RAYDIUM_CPMM: [u8; 32] = [
    169, 42, 90, 139, 79, 41, 89, 82, 132, 37, 80, 170, 147, 253, 91, 149, 181, 172, 230, 168,
    235, 146, 12, 147, 148, 46, 67, 105, 12, 32, 236, 115,
];
pub const METEORA_DAMM_V2: [u8; 32] = [
    9, 45, 33, 53, 101, 122, 21, 156, 43, 135, 212, 182, 106, 112, 219, 142, 151, 82, 56, 159,
    247, 106, 175, 32, 108, 237, 6, 58, 56, 249, 90, 237,
];
pub const METEORA_DLMM: [u8; 32] = [
    4, 233, 225, 47, 188, 132, 232, 38, 201, 50, 204, 233, 226, 100, 12, 206, 21, 89, 12, 28,
    98, 115, 176, 146, 87, 8, 186, 59, 133, 32, 176, 188,
];

pub const WSOL_QUOTE_MINT: [u8; 32] = [
    6, 155, 136, 87, 254, 171, 129, 132, 251, 104, 127, 99, 70, 24, 192, 53, 218, 196, 57, 220,
    26, 235, 59, 85, 152, 160, 240, 0, 0, 0, 0, 1,
];
pub const USDC: [u8; 32] = [
    198, 250, 122, 243, 190, 219, 173, 58, 61, 101, 243, 106, 171, 201, 116, 49, 177, 187, 228,
    194, 210, 246, 224, 228, 124, 166, 2, 3, 69, 47, 93, 97,
];
pub const USDT: [u8; 32] = [
    206, 1, 14, 96, 175, 237, 178, 39, 23, 189, 99, 25, 47, 84, 20, 90, 63, 150, 90, 51, 187,
    130, 210, 199, 2, 158, 178, 206, 30, 32, 130, 100,
];
pub const DEV_ATA: [u8; 32] = [
    78, 221, 175, 193, 238, 11, 243, 91, 205, 183, 201, 79, 184, 246, 63, 106, 71, 225, 167,
    161, 200, 89, 136, 65, 240, 238, 155, 131, 132, 234, 146, 162,
];

/// Power leverage applied to every rebalance. Fixed for all markets.
pub const LEVERAGE: u128 = 100;
/// Fee taken on redemption, stays in the vaults (see FUNDING_SHARE_BPS).
pub const REDEEM_FEE_BPS: u128 = 400;
/// Share of the mechanism's cut of every fee sent to the smaller vault.
pub const FUNDING_SHARE_BPS: u128 = 9_000;
pub const BPS: u128 = 10_000;

/// Every fee the program collects splits three ways: mech / burn / dev.
pub const MECH_BPS: u128 = 6_000;
pub const BURN_BPS: u128 = 3_000;
pub const DEV_BPS: u128 = 1_000;

/// `Market.oracle_kind` discriminants, exact from hooked-ngu.
pub const KIND_RAYDIUM_CLMM: u8 = 0;
pub const KIND_PUMPSWAP: u8 = 1;
pub const KIND_RAYDIUM_CPMM: u8 = 2;
pub const KIND_METEORA_DAMM_V2: u8 = 3;
pub const KIND_METEORA_DLMM: u8 = 4;
pub const KIND_MAX: u8 = 4;

// Meteora DBC TransferHookPool layout offsets.
pub const DBC_SWAP2_HOOK_DISC: [u8; 8] = [183, 93, 153, 40, 24, 230, 194, 151];
pub const DBC_POOL_DISC: [u8; 8] = [237, 219, 184, 23, 42, 189, 169, 35];
pub const DBC_POOL_LEN: usize = 424;
pub const DBC_POOL_BASE_MINT: usize = 136;
pub const DBC_POOL_BASE_VAULT: usize = 168;
pub const DBC_POOL_QUOTE_VAULT: usize = 200;
pub const DBC_POOL_SQRT_PRICE: usize = 280;

// dnvault delta-neutral Raydium CLMM LP hedge constants.
pub const DNVAULT_LEVERAGE: u128 = LEVERAGE;
pub const DNVAULT_REDEEM_FEE_BPS: u128 = REDEEM_FEE_BPS;
pub const DNVAULT_SHARE_DECIMALS: u8 = 9;
pub const STAKE_POOL_PROGRAM_ID: &str = "SzoSoRxsrL9sbFcwpbjbH5bRrzuvFtuytZTeuqZCfQ6";
pub const STAKE_POOL: [u8; 32] = [
    6, 168, 224, 50, 106, 247, 114, 111, 184, 90, 104, 152, 25, 129, 191, 60, 101, 3, 10, 135,
    34, 252, 20, 35, 168, 113, 171, 71, 105, 84, 247, 203,
];

pub const ONE_Q64: u128 = 1u128 << 64;
pub const ONE_Q63: u64 = 1u64 << 63;
/// ln(1.0001) * 2^64 (exact from hooked-ngu math.rs).
pub const LN_1_0001_Q64: u128 = 1_844_582_179_799_040;
/// ln(2) * 2^64.
pub const LN2_Q64: u128 = 12_786_308_645_202_655_659;

pub const MARKET_MAGIC: [u8; 8] = *b"HOOKEDV1";
pub const MARKET_SEED: &[u8] = b"hooked-market";

/// Strategy-specific accounts passed after the fixed accounts in
/// `pipeline_init_market`: the three market vaults held by the `market_state` PDA.
/// Any additional accounts (mints, token programs) are allowed and ignored.
pub mod init_extra_accounts {
    pub const QUOTE_VAULT: usize = 0;
    pub const LONG_VAULT: usize = 1;
    pub const SHORT_VAULT: usize = 2;
    pub const LEN: usize = 3;
}

/// Accounts for `settlement::CLAIM_STACC_RAKE_DISC`:
/// `[market_state, quote_vault, quote_mint, rake_recipient_ata, token_program, ...hooks]`.
pub mod claim_accounts {
    pub const MARKET_STATE: usize = 0;
    pub const QUOTE_VAULT: usize = 1;
    pub const QUOTE_MINT: usize = 2;
    pub const RAKE_RECIPIENT_ATA: usize = 3;
    pub const TOKEN_PROGRAM: usize = 4;
    pub const LEN: usize = 5;
}

// ---------------------------------------------------------------------------
// Oracle kinds and dual +/-100x sides
// ---------------------------------------------------------------------------

/// The five supported oracle venues for 100x.broker markets.
#[repr(u8)]
#[derive(BorshSerialize, BorshDeserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[borsh(use_discriminant = true)]
pub enum OracleKind {
    /// 0: Raydium CLMM observation ring plus pool tick fallback.
    RaydiumClmm = 0,
    /// 1: PumpSwap Pool base/quote vaults plus virtual quote reserves.
    PumpSwap = 1,
    /// 2: Raydium CPMM PoolState token_0/token_1 vaults.
    RaydiumCpmm = 2,
    /// 3: Meteora DAMM v2 Pool sqrt_price.
    MeteoraDammV2 = 3,
    /// 4: Meteora DLMM LbPair active_id and bin_step.
    MeteoraDlmm = 4,
}

impl OracleKind {
    pub const ALL: [OracleKind; 5] = [
        OracleKind::RaydiumClmm,
        OracleKind::PumpSwap,
        OracleKind::RaydiumCpmm,
        OracleKind::MeteoraDammV2,
        OracleKind::MeteoraDlmm,
    ];

    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    pub fn from_u8(kind: u8) -> Result<Self, HookedError> {
        match kind {
            KIND_RAYDIUM_CLMM => Ok(OracleKind::RaydiumClmm),
            KIND_PUMPSWAP => Ok(OracleKind::PumpSwap),
            KIND_RAYDIUM_CPMM => Ok(OracleKind::RaydiumCpmm),
            KIND_METEORA_DAMM_V2 => Ok(OracleKind::MeteoraDammV2),
            KIND_METEORA_DLMM => Ok(OracleKind::MeteoraDlmm),
            _ => Err(HookedError::InvalidOracleKind),
        }
    }

    pub const fn program_id(self) -> [u8; 32] {
        match self {
            OracleKind::RaydiumClmm => RAYDIUM_CLMM,
            OracleKind::PumpSwap => PUMPSWAP,
            OracleKind::RaydiumCpmm => RAYDIUM_CPMM,
            OracleKind::MeteoraDammV2 => METEORA_DAMM_V2,
            OracleKind::MeteoraDlmm => METEORA_DLMM,
        }
    }

    pub const fn program_id_str(self) -> &'static str {
        match self {
            OracleKind::RaydiumClmm => RAYDIUM_CLMM_PROGRAM_ID,
            OracleKind::PumpSwap => PUMPSWAP_PROGRAM_ID,
            OracleKind::RaydiumCpmm => RAYDIUM_CPMM_PROGRAM_ID,
            OracleKind::MeteoraDammV2 => METEORA_DAMM_V2_PROGRAM_ID,
            OracleKind::MeteoraDlmm => METEORA_DLMM_PROGRAM_ID,
        }
    }
}

impl TryFrom<u8> for OracleKind {
    type Error = HookedError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        OracleKind::from_u8(value)
    }
}

/// Dual power-leverage side: `+100x` UP/LONG and `-100x` DOWN/SHORT.
#[repr(u8)]
#[derive(BorshSerialize, BorshDeserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[borsh(use_discriminant = true)]
pub enum Side {
    LongPlus100x = 0,
    ShortMinus100x = 1,
}

impl Side {
    pub const ALL: [Side; 2] = [Side::LongPlus100x, Side::ShortMinus100x];

    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    pub fn from_u8(side: u8) -> Result<Self, HookedError> {
        match side {
            0 => Ok(Side::LongPlus100x),
            1 => Ok(Side::ShortMinus100x),
            _ => Err(HookedError::InvalidParams),
        }
    }

    pub const fn opposite(self) -> Self {
        match self {
            Side::LongPlus100x => Side::ShortMinus100x,
            Side::ShortMinus100x => Side::LongPlus100x,
        }
    }

    pub const fn is_long(self) -> bool {
        matches!(self, Side::LongPlus100x)
    }

    pub const fn is_short(self) -> bool {
        matches!(self, Side::ShortMinus100x)
    }
}

/// True for quote-like oracle pair mints (WSOL, USDC, USDT) from hooked-ngu venue.rs.
pub fn is_quote_like_mint(mint: &[u8; 32]) -> bool {
    mint == &WSOL_QUOTE_MINT || mint == &USDC || mint == &USDT
}

// ---------------------------------------------------------------------------
// Exact fixed-point math (ports of hooked-ngu/programs/hooked/src/math.rs)
// ---------------------------------------------------------------------------

/// Fixed-point `floor(exp(-y) * 2^64)` for `y` in Q64.
pub fn exp_neg_q64(y: u128) -> u128 {
    // exp(-44) < 2^-63
    if y >= 44 * ONE_Q64 {
        return 0;
    }
    let k = y / LN2_Q64;
    let r = y - k * LN2_Q64;
    let mut term: u128 = ONE_Q64;
    let mut sum: i128 = ONE_Q64 as i128;
    let mut n: u128 = 1;
    while n <= 22 {
        term = ((term * r) >> 64) / n;
        if term == 0 {
            break;
        }
        if n & 1 == 1 {
            sum -= term as i128;
        } else {
            sum += term as i128;
        }
        n += 1;
    }
    let s = if sum < 0 { 0 } else { sum as u128 };
    if k >= 128 {
        0
    } else {
        s >> k
    }
}

/// Fraction the losing side keeps, `1.0001^(-leverage * |du|)`, as Q64.
/// `du_q32_abs` is `|delta_tick|` in Q32.
pub fn keep_factor_q64(du_q32_abs: u64, leverage: u128) -> u128 {
    let y = (du_q32_abs as u128)
        .saturating_mul(leverage)
        .saturating_mul(LN_1_0001_Q64)
        >> 32;
    exp_neg_q64(y)
}

/// `floor(balance * (1 - keep))`: what the losing vault pays to the winner.
pub fn loss_amount(balance: u64, keep_q64: u128) -> u64 {
    let keep = if keep_q64 > ONE_Q64 { ONE_Q64 } else { keep_q64 };
    (((balance as u128) * (ONE_Q64 - keep)) >> 64) as u64
}

/// Q63 * Q64 -> Q63.
pub fn mul_q63_q64(a_q63: u64, b_q64: u128) -> u64 {
    let b = if b_q64 > ONE_Q64 { ONE_Q64 } else { b_q64 };
    (((a_q63 as u128) * b) >> 64) as u64
}

pub fn isqrt(n: u128) -> u128 {
    if n < 2 {
        return n;
    }
    let mut x = 1u128 << ((128 - n.leading_zeros() + 1) / 2);
    loop {
        let y = (x + n / x) >> 1;
        if y >= x {
            return x;
        }
        x = y;
    }
}

/// `sqrt(keep)` as Q64, keep in Q63 (< 1.0).
pub fn sqrt_keep_q64(keep_q63: u64) -> u128 {
    isqrt((keep_q63 as u128) << 65)
}

/// `floor(s0 * sqrt_keep / 2^64)`, exact for `s0 < 2^96` and `sqrt_keep <= 2^64`.
pub fn scale_sqrt_price(s0: u128, sqrt_keep_q64: u128) -> u128 {
    let hi = s0 >> 64;
    let lo = s0 & (u64::MAX as u128);
    hi * sqrt_keep_q64 + ((lo * sqrt_keep_q64) >> 64)
}

/// `(target / s1)^2` as Q63, saturating at 1.0.
pub fn remaining_keep_q63(target: u128, s1: u128) -> u64 {
    if target >= s1 {
        return ONE_Q63;
    }
    let z = target.leading_zeros().min(64);
    let den = s1 >> (64 - z);
    if den == 0 {
        return ONE_Q63;
    }
    let r = (target << z) / den;
    ((r * r) >> 65) as u64
}

/// `a * b / c` with a 128-bit intermediate.
pub fn mul_div(a: u64, b: u64, c: u64) -> Option<u64> {
    if c == 0 {
        return None;
    }
    u64::try_from((a as u128) * (b as u128) / (c as u128)).ok()
}

// ---------------------------------------------------------------------------
// Symmetric zero-sum loser -> winner vault settlement
// ---------------------------------------------------------------------------

/// Result of a power-leverage vault rebalance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VaultSettlement {
    pub long_vault: u64,
    pub short_vault: u64,
    pub keep_long_q63: u64,
    pub keep_short_q63: u64,
    pub keep_q64: u128,
    pub loss: u64,
    pub winner: Option<Side>,
    pub loser: Option<Side>,
    pub total_vaults: u128,
}

/// Moves `loss_amount(loser, keep)` from the loser vault to the winner vault, conserving
/// the combined vault balance exactly.
pub fn settle_loser_to_winner(
    loser_balance: u64,
    winner_balance: u64,
    keep_q64: u128,
) -> Result<(u64, u64, u64), HookedError> {
    let loss = loss_amount(loser_balance, keep_q64);
    let loser_after = loser_balance
        .checked_sub(loss)
        .ok_or(HookedError::ArithmeticOverflow)?;
    let winner_after = winner_balance
        .checked_add(loss)
        .ok_or(HookedError::ArithmeticOverflow)?;
    Ok((loss, loser_after, winner_after))
}

/// Applies one TWAP log-price change to both vaults. Positive `du_q32` (price up) makes the
/// short side lose to the long side; negative `du_q32` makes the long side lose to the short
/// side. The loser's remaining keep factor is multiplied by the same `keep_factor_q64`.
pub fn settle_rebalance(
    long_vault: u64,
    short_vault: u64,
    keep_long_q63: u64,
    keep_short_q63: u64,
    du_q32: i64,
    leverage: u128,
) -> Result<VaultSettlement, HookedError> {
    if leverage == 0 {
        return Err(HookedError::InvalidParams);
    }
    let mut out = VaultSettlement {
        long_vault,
        short_vault,
        keep_long_q63,
        keep_short_q63,
        keep_q64: ONE_Q64,
        loss: 0,
        winner: None,
        loser: None,
        total_vaults: long_vault as u128 + short_vault as u128,
    };
    if du_q32 == 0 {
        return Ok(out);
    }
    let keep = keep_factor_q64(du_q32.unsigned_abs(), leverage);
    out.keep_q64 = keep;
    if du_q32 > 0 {
        // Price up: short loses to long.
        let (loss, short_after, long_after) =
            settle_loser_to_winner(short_vault, long_vault, keep)?;
        out.loss = loss;
        out.short_vault = short_after;
        out.long_vault = long_after;
        out.loser = Some(Side::ShortMinus100x);
        out.winner = Some(Side::LongPlus100x);
        out.keep_short_q63 = mul_q63_q64(keep_short_q63, keep);
    } else {
        // Price down: long loses to short.
        let (loss, long_after, short_after) =
            settle_loser_to_winner(long_vault, short_vault, keep)?;
        out.loss = loss;
        out.long_vault = long_after;
        out.short_vault = short_after;
        out.loser = Some(Side::LongPlus100x);
        out.winner = Some(Side::ShortMinus100x);
        out.keep_long_q63 = mul_q63_q64(keep_long_q63, keep);
    }
    out.total_vaults = out.long_vault as u128 + out.short_vault as u128;
    Ok(out)
}

// ---------------------------------------------------------------------------
// Fee split (60/30/10 mech/burn/dev) and redemption
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FeeSplit {
    pub mech: u64,
    pub burn: u64,
    pub dev: u64,
}

/// Exact `split_fee` from hooked-ngu processor.rs: burn and dev are floored shares, and
/// mech receives the remainder so `mech + burn + dev == fee` for every input.
pub fn split_fee(fee: u64) -> FeeSplit {
    let burn = ((fee as u128) * BURN_BPS / BPS) as u64;
    let dev = ((fee as u128) * DEV_BPS / BPS) as u64;
    let mech = fee.saturating_sub(burn).saturating_sub(dev);
    FeeSplit { mech, burn, dev }
}

/// Tuple form kept for callers of the original strategy hook.
pub fn split_hooked_fee(fee: u64) -> (u64, u64, u64) {
    let s = split_fee(fee);
    (s.mech, s.burn, s.dev)
}

/// Share of the mechanism cut sent to the smaller vault.
pub fn funding_share(fee: u64) -> u64 {
    ((fee as u128) * FUNDING_SHARE_BPS / BPS) as u64
}

/// Fee on a redemption payout, floored exactly like hooked-ngu redeem.
pub fn redeem_fee(gross: u64, fee_bps: u16) -> u64 {
    let bps = fee_bps as u128;
    let capped = if bps > BPS { BPS } else { bps };
    ((gross as u128) * capped / BPS) as u64
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RedeemBreakdown {
    pub gross: u64,
    pub fee: u64,
    pub payout: u64,
    pub mech: u64,
    pub burn: u64,
    pub dev: u64,
    pub funding_to_other: u64,
    pub own_after: u64,
    pub other_after: u64,
}

/// Exact pro-rata redemption from hooked-ngu: `gross = balance * amount / circulating`,
/// `fee = gross * REDEEM_FEE_BPS / BPS`, payout = `gross - fee`, fee split 60/30/10,
/// and `FUNDING_SHARE_BPS` of mech moves to the smaller vault when it is smaller after
/// payout, burn, and dev leave.
pub fn quote_redeem(
    balance: u64,
    other_balance: u64,
    amount: u64,
    circulating: u64,
) -> Result<RedeemBreakdown, HookedError> {
    quote_redeem_with_bps(
        balance,
        other_balance,
        amount,
        circulating,
        REDEEM_FEE_BPS as u16,
    )
}

pub fn quote_redeem_with_bps(
    balance: u64,
    other_balance: u64,
    amount: u64,
    circulating: u64,
    fee_bps: u16,
) -> Result<RedeemBreakdown, HookedError> {
    if amount == 0 {
        return Err(HookedError::ZeroAmount);
    }
    if circulating == 0 || amount > circulating {
        return Err(HookedError::ExceedsCirculating);
    }
    let gross_u128 = (balance as u128)
        .checked_mul(amount as u128)
        .ok_or(HookedError::ArithmeticOverflow)?
        / circulating as u128;
    let gross = u64::try_from(gross_u128).map_err(|_| HookedError::ArithmeticOverflow)?;
    let fee = redeem_fee(gross, fee_bps);
    let payout = gross
        .checked_sub(fee)
        .ok_or(HookedError::ArithmeticOverflow)?;
    let split = split_fee(fee);
    let own_before_mech = balance
        .checked_sub(payout)
        .and_then(|v| v.checked_sub(split.burn))
        .and_then(|v| v.checked_sub(split.dev))
        .ok_or(HookedError::ArithmeticOverflow)?;
    let fund = funding_share(split.mech);
    let funding_to_other = if fund > 0 && other_balance < own_before_mech {
        fund
    } else {
        0
    };
    let own_after = own_before_mech
        .checked_sub(funding_to_other)
        .ok_or(HookedError::ArithmeticOverflow)?;
    let other_after = other_balance
        .checked_add(funding_to_other)
        .ok_or(HookedError::ArithmeticOverflow)?;
    Ok(RedeemBreakdown {
        gross,
        fee,
        payout,
        mech: split.mech,
        burn: split.burn,
        dev: split.dev,
        funding_to_other,
        own_after,
        other_after,
    })
}

// ---------------------------------------------------------------------------
// dnvault delta-neutral Raydium CLMM LP hedge sizing
// ---------------------------------------------------------------------------

/// DOWN pot value needed to hedge `x_exposure` at `leverage`, rounded up so the vault
/// never under-hedges (`ceil(x_exposure / leverage)`).
pub fn dnvault_hedge_size(x_exposure: u64, leverage: u128) -> Result<u64, HookedError> {
    if leverage == 0 {
        return Err(HookedError::InvalidParams);
    }
    let size = (x_exposure as u128).div_ceil(leverage);
    u64::try_from(size).map_err(|_| HookedError::ArithmeticOverflow)
}

/// dnvault hedge size at the canonical `100x` power leverage.
pub fn dnvault_hedge_size_default(x_exposure: u64) -> Result<u64, HookedError> {
    dnvault_hedge_size(x_exposure, DNVAULT_LEVERAGE)
}

/// Gross DOWN pot share for `held` DOWN tokens out of `circulating` supply.
pub fn dnvault_down_value_gross(pot: u64, held: u64, circulating: u64) -> Result<u64, HookedError> {
    if circulating == 0 {
        return Ok(0);
    }
    let v = (pot as u128)
        .checked_mul(held as u128)
        .ok_or(HookedError::ArithmeticOverflow)?
        / circulating as u128;
    u64::try_from(v).map_err(|_| HookedError::ArithmeticOverflow)
}

/// Net DOWN value after the 400 bps cash-out fee, as valued by dnvault.
pub fn dnvault_down_value_net(pot: u64, held: u64, circulating: u64) -> Result<u64, HookedError> {
    let gross = dnvault_down_value_gross(pot, held, circulating)?;
    let keep_bps = BPS - DNVAULT_REDEEM_FEE_BPS;
    let net = (gross as u128) * keep_bps / BPS;
    u64::try_from(net).map_err(|_| HookedError::ArithmeticOverflow)
}

// ---------------------------------------------------------------------------
// Pipeline strategy state and five interface instructions
// ---------------------------------------------------------------------------

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookedError {
    BadInitData = 7800,
    BadTradeRequest = 7801,
    InvalidMarketState = 7802,
    InvalidMarketSigner = 7803,
    InvalidParams = 7804,
    ExactOutUnsupported = 7805,
    ZeroAmount = 7806,
    InvalidOracleKind = 7807,
    ExceedsCirculating = 7808,
    ArithmeticOverflow = 7809,
    InvalidVault = 7810,
    InvalidTokenAccount = 7811,
    InsufficientOutput = 7812,
}

impl From<HookedError> for ProgramError {
    fn from(e: HookedError) -> Self {
        ProgramError::Custom(e as u32)
    }
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct HookedParams {
    pub quote_mint: [u8; 32],
    pub long_mint: [u8; 32],
    pub short_mint: [u8; 32],
    pub quote_vault: [u8; 32],
    pub long_vault: [u8; 32],
    pub short_vault: [u8; 32],
    pub oracle_kind: OracleKind,
    pub leverage: u16,
    pub redeem_fee_bps: u16,
}

impl HookedParams {
    pub fn validate(&self) -> Result<(), HookedError> {
        if self.quote_mint != QUOTE_MINT {
            return Err(HookedError::InvalidParams);
        }
        if self.quote_mint == self.long_mint
            || self.quote_mint == self.short_mint
            || self.long_mint == self.short_mint
        {
            return Err(HookedError::InvalidParams);
        }
        if self.leverage == 0
            || self.leverage as u128 > LEVERAGE
            || self.redeem_fee_bps as u128 > BPS
        {
            return Err(HookedError::InvalidParams);
        }
        Ok(())
    }

    pub fn digest(&self) -> Result<[u8; 32], HookedError> {
        let enc = borsh::to_vec(self).map_err(|_| HookedError::BadInitData)?;
        let mut h = Sha256::new();
        h.update(&enc);
        Ok(h.finalize().into())
    }
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct HookedState {
    pub magic: [u8; 8],
    pub market_signer: [u8; 32],
    pub params: HookedParams,
    pub quote_vault_balance: u64,
    pub long_vault_balance: u64,
    pub short_vault_balance: u64,
    pub keep_long_q63: u64,
    pub keep_short_q63: u64,
    pub last_twap_q32: i64,
    pub total_fees_collected: u64,
    pub rake_ledger: RakeLedger,
}

impl HookedState {
    pub fn new(market_signer: [u8; 32], params: HookedParams) -> Self {
        Self {
            magic: MARKET_MAGIC,
            market_signer,
            params,
            quote_vault_balance: 0,
            long_vault_balance: 0,
            short_vault_balance: 0,
            keep_long_q63: ONE_Q63,
            keep_short_q63: ONE_Q63,
            last_twap_q32: 0,
            total_fees_collected: 0,
            rake_ledger: RakeLedger::default(),
        }
    }

    pub fn vault_balance(&self, index: u8) -> Option<u64> {
        match index {
            0 => Some(self.quote_vault_balance),
            1 => Some(self.long_vault_balance),
            2 => Some(self.short_vault_balance),
            _ => None,
        }
    }

    pub fn vault_address(&self, index: u8) -> Option<[u8; 32]> {
        match index {
            0 => Some(self.params.quote_vault),
            1 => Some(self.params.long_vault),
            2 => Some(self.params.short_vault),
            _ => None,
        }
    }
}

pub fn market_pda(program_id: &Pubkey, params: &HookedParams) -> Result<(Pubkey, u8), HookedError> {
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

fn load_market(account: &AccountInfo, program_id: &Pubkey) -> Result<HookedState, ProgramError> {
    if account.owner != program_id {
        return Err(HookedError::InvalidMarketState.into());
    }
    let data = account.try_borrow_data()?;
    if data.len() < 8 || data[..8] != MARKET_MAGIC {
        return Err(HookedError::InvalidMarketState.into());
    }
    HookedState::try_from_slice(&data).map_err(|_| HookedError::InvalidMarketState.into())
}

fn store_market(account: &AccountInfo, state: &HookedState) -> ProgramResult {
    let enc = borsh::to_vec(state).map_err(|_| HookedError::InvalidMarketState)?;
    let mut dst = account.try_borrow_mut_data()?;
    if dst.len() < enc.len() {
        return Err(ProgramError::AccountDataTooSmall);
    }
    dst[..enc.len()].copy_from_slice(&enc);
    Ok(())
}

/// Detailed result shared by `pipeline_quote` and `pipeline_swap` (Rule 1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QuoteBreakdown {
    /// Net quote returned to the trader (after the conserved `stacc_rake`).
    pub quote: QuoteResult,
    /// Gross output before the `stacc_rake` split.
    pub gross_out: u64,
    /// Conserved `stacc_rake` retained in the quote vault.
    pub rake: u64,
}

/// Exact quote for the pipeline trade graph, including the conserved STACC rake:
/// - quote (0) -> long (1) or short (2): entry at par, less the STACC rake.
/// - long (1) or short (2) -> quote (0): redemption pays `amount - redeem fee`,
///   less the STACC rake.
pub fn quote_trade_detailed(
    state: &HookedState,
    input_index: u8,
    output_index: u8,
    amount: u64,
) -> Result<QuoteBreakdown, HookedError> {
    if amount == 0 {
        return Err(HookedError::ZeroAmount);
    }
    if input_index == output_index || input_index > 2 || output_index > 2 {
        return Err(HookedError::BadTradeRequest);
    }
    let gross_out = match (input_index, output_index) {
        (0, 1) | (0, 2) => amount,
        (1, 0) | (2, 0) => {
            let fee = redeem_fee(amount, state.params.redeem_fee_bps);
            amount.saturating_sub(fee)
        }
        _ => return Err(HookedError::BadTradeRequest),
    };
    let mut ledger = RakeLedger::default();
    let (net_out, rake) = ledger
        .split_and_accrue(gross_out, STACC_RAKE_BPS)
        .map_err(|_| HookedError::ArithmeticOverflow)?;
    Ok(QuoteBreakdown {
        quote: QuoteResult {
            amount_in: amount,
            amount_out: net_out,
        },
        gross_out,
        rake,
    })
}

/// Exact quote for the pipeline trade graph, including the conserved STACC rake.
pub fn quote_trade(
    state: &HookedState,
    input_index: u8,
    output_index: u8,
    amount: u64,
) -> Result<QuoteResult, HookedError> {
    Ok(quote_trade_detailed(state, input_index, output_index, amount)?.quote)
}

fn apply_quoted_to_state(
    state: &mut HookedState,
    input_index: u8,
    output_index: u8,
    quoted: &QuoteResult,
) -> Result<(), HookedError> {
    match input_index {
        0 => {
            state.quote_vault_balance = state
                .quote_vault_balance
                .saturating_add(quoted.amount_in);
        }
        1 => {
            state.long_vault_balance = state
                .long_vault_balance
                .saturating_add(quoted.amount_in);
        }
        2 => {
            state.short_vault_balance = state
                .short_vault_balance
                .saturating_add(quoted.amount_in);
        }
        _ => return Err(HookedError::BadTradeRequest),
    }
    match output_index {
        0 => {
            state.quote_vault_balance = state
                .quote_vault_balance
                .saturating_sub(quoted.amount_out);
        }
        1 => {
            state.long_vault_balance = state
                .long_vault_balance
                .saturating_sub(quoted.amount_out);
        }
        2 => {
            state.short_vault_balance = state
                .short_vault_balance
                .saturating_sub(quoted.amount_out);
        }
        _ => return Err(HookedError::BadTradeRequest),
    }
    if input_index != 0 {
        let fee = quoted.amount_in.saturating_sub(quoted.amount_out);
        state.total_fees_collected = state.total_fees_collected.saturating_add(fee);
    }
    Ok(())
}

pub fn apply_swap_to_state(
    state: &mut HookedState,
    input_index: u8,
    output_index: u8,
    amount: u64,
) -> Result<QuoteResult, HookedError> {
    let quoted = quote_trade(state, input_index, output_index, amount)?;
    apply_quoted_to_state(state, input_index, output_index, &quoted)?;
    Ok(quoted)
}

fn minimum_rent_balance(space: usize) -> Result<u64, ProgramError> {
    #[cfg(target_os = "solana")]
    {
        Ok(Rent::get()?.minimum_balance(space))
    }
    #[cfg(not(target_os = "solana"))]
    {
        let rent = match Rent::get() {
            Ok(rent) => rent,
            Err(_) => Rent::default(),
        };
        Ok(rent.minimum_balance(space))
    }
}

fn validate_market_vaults(
    state_key: &Pubkey,
    params: &HookedParams,
    extra: &[AccountInfo],
) -> ProgramResult {
    let vaults = [params.quote_vault, params.long_vault, params.short_vault];
    for expected in vaults {
        let expected_key = Pubkey::new_from_array(expected);
        let vault = extra
            .iter()
            .find(|account| *account.key == expected_key)
            .ok_or(ProgramError::NotEnoughAccountKeys)?;
        let data = vault.try_borrow_data()?;
        if data.len() < settlement::TOKEN_ACCOUNT_MIN_LEN {
            return Err(HookedError::InvalidVault.into());
        }
        let owner = settlement::read_token_owner(&data)?;
        if owner != state_key.to_bytes() {
            return Err(HookedError::InvalidVault.into());
        }
    }
    Ok(())
}

fn is_market_state_for(program_id: &Pubkey, account: &AccountInfo) -> bool {
    if account.owner != program_id {
        return false;
    }
    match account.try_borrow_data() {
        Ok(data) => data.len() >= 8 && data[..8] == MARKET_MAGIC,
        Err(_) => false,
    }
}

fn authority_matches(account: &AccountInfo, expected_owner: &[u8; 32]) -> bool {
    let Ok(data) = account.try_borrow_data() else {
        return false;
    };
    if data.len() < settlement::TOKEN_ACCOUNT_MIN_LEN {
        return false;
    }
    match settlement::read_token_owner(&data) {
        Ok(owner) => owner == *expected_owner,
        Err(_) => false,
    }
}

fn is_token_program_key(key: &Pubkey) -> bool {
    *key == Pubkey::from_str_const(TOKENKEG_PROGRAM_ID)
        || *key == Pubkey::from_str_const(TOKEN_2022_PROGRAM_ID)
}

fn process_claim_rake(program_id: &Pubkey, accounts: &[AccountInfo]) -> ProgramResult {
    let mut market_idx = None;
    if accounts
        .first()
        .map_or(false, |a| is_market_state_for(program_id, a))
    {
        market_idx = Some(0);
    }
    if market_idx.is_none() {
        for (index, account) in accounts.iter().enumerate() {
            if is_market_state_for(program_id, account) {
                market_idx = Some(index);
                break;
            }
        }
    }
    let market_idx = market_idx.ok_or(HookedError::InvalidMarketState)?;
    let market_state = &accounts[market_idx];
    let mut st = load_market(market_state, program_id)?;
    let (expected_state, bump) = market_pda(program_id, &st.params)?;
    if market_state.key != &expected_state {
        return Err(HookedError::InvalidMarketState.into());
    }
    let quote_vault_key = Pubkey::new_from_array(st.params.quote_vault);
    let quote_mint_key = Pubkey::new_from_array(st.params.quote_mint);
    let quote_vault_idx = accounts
        .iter()
        .position(|account| *account.key == quote_vault_key)
        .ok_or(ProgramError::NotEnoughAccountKeys)?;
    let quote_mint_idx = accounts
        .iter()
        .position(|account| *account.key == quote_mint_key)
        .ok_or(ProgramError::NotEnoughAccountKeys)?;
    let recipient_bytes = Pubkey::from_str_const(STACC_FEE_RECIPIENT).to_bytes();
    let mut recipient_idx = None;
    if let Some(candidate) = accounts.get(claim_accounts::RAKE_RECIPIENT_ATA) {
        if *candidate.key != quote_vault_key
            && *candidate.key != quote_mint_key
            && *candidate.key != *market_state.key
            && authority_matches(candidate, &recipient_bytes)
        {
            recipient_idx = Some(claim_accounts::RAKE_RECIPIENT_ATA);
        }
    }
    if recipient_idx.is_none() {
        for (index, account) in accounts.iter().enumerate() {
            if index == market_idx || index == quote_vault_idx || index == quote_mint_idx {
                continue;
            }
            if *account.key == quote_vault_key
                || *account.key == quote_mint_key
                || *account.key == *market_state.key
            {
                continue;
            }
            if authority_matches(account, &recipient_bytes) {
                recipient_idx = Some(index);
                break;
            }
        }
    }
    let recipient_idx = recipient_idx.ok_or(HookedError::InvalidTokenAccount)?;
    let vault_token_program_key = *accounts[quote_vault_idx].owner;
    let mut token_program_idx = None;
    if let Some(candidate) = accounts.get(claim_accounts::TOKEN_PROGRAM) {
        if *candidate.key == vault_token_program_key || is_token_program_key(candidate.key) {
            token_program_idx = Some(claim_accounts::TOKEN_PROGRAM);
        }
    }
    if token_program_idx.is_none() {
        token_program_idx = accounts.iter().position(|account| {
            *account.key == vault_token_program_key || is_token_program_key(account.key)
        });
    }
    let token_program_idx = token_program_idx.ok_or(ProgramError::NotEnoughAccountKeys)?;
    let standard_layout = market_idx == claim_accounts::MARKET_STATE
        && quote_vault_idx == claim_accounts::QUOTE_VAULT
        && quote_mint_idx == claim_accounts::QUOTE_MINT
        && recipient_idx == claim_accounts::RAKE_RECIPIENT_ATA
        && token_program_idx == claim_accounts::TOKEN_PROGRAM;
    let hook_accounts: Vec<AccountInfo> = if standard_layout {
        accounts
            .get(claim_accounts::LEN..)
            .map_or_else(Vec::new, |slice| slice.to_vec())
    } else {
        accounts
            .iter()
            .enumerate()
            .filter(|(index, _)| {
                *index != market_idx
                    && *index != quote_vault_idx
                    && *index != quote_mint_idx
                    && *index != recipient_idx
                    && *index != token_program_idx
            })
            .map(|(_, account)| account.clone())
            .collect()
    };
    let mut ledger = st.rake_ledger;
    let amount = ledger
        .take_claimable()
        .map_err(|_| HookedError::ArithmeticOverflow)?;
    if amount == 0 {
        return Ok(());
    }
    st.rake_ledger = ledger;
    st.quote_vault_balance = st.quote_vault_balance.saturating_sub(amount);
    store_market(market_state, &st)?;
    let digest = st.params.digest()?;
    let bump_arr = [bump];
    let seeds: [&[u8]; 3] = [MARKET_SEED, &digest, &bump_arr];
    let signer_seeds: [&[&[u8]]; 1] = [&seeds];
    settlement::invoke_transfer_checked_signed(
        &accounts[token_program_idx],
        &accounts[quote_vault_idx],
        &accounts[quote_mint_idx],
        &accounts[recipient_idx],
        market_state,
        amount,
        &hook_accounts,
        &signer_seeds,
    )?;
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
            let raw = psi::parse_instruction::<Vec<u8>>(disc, instruction_data)
                .ok_or(HookedError::BadInitData)?;
            let params = HookedParams::try_from_slice(&raw)
                .map_err(|_| HookedError::BadInitData)?;
            params.validate()?;
            if accounts.len() < init_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let digest = params.digest()?;
            let (expected, bump) = market_pda(program_id, &params)?;
            let state_acc = &accounts[init_accounts::MARKET_STATE];
            if state_acc.key != &expected {
                return Err(HookedError::InvalidMarketState.into());
            }
            let signer = pipeline_market_signer(program_id, state_acc.key);
            if accounts[init_accounts::MARKET_SIGNER].key != &signer {
                return Err(HookedError::InvalidMarketSigner.into());
            }
            let payer = &accounts[init_accounts::PAYER];
            let system_program = &accounts[init_accounts::SYSTEM_PROGRAM];
            if system_program.key.to_bytes() != settlement::SYSTEM_PROGRAM_ID {
                return Err(HookedError::InvalidParams.into());
            }
            if payer.key == state_acc.key {
                return Err(HookedError::InvalidParams.into());
            }
            let extra = accounts
                .get(init_accounts::LEN..)
                .ok_or(ProgramError::NotEnoughAccountKeys)?;
            validate_market_vaults(state_acc.key, &params, extra)?;
            let already_initialized = {
                let data = state_acc.try_borrow_data()?;
                state_acc.owner == program_id
                    && data.len() >= 8
                    && data[..8] == MARKET_MAGIC
            };
            if already_initialized {
                return Err(ProgramError::AccountAlreadyInitialized);
            }
            let st = HookedState::new(signer.to_bytes(), params);
            let enc = borsh::to_vec(&st).map_err(|_| HookedError::BadInitData)?;
            let space = enc.len() as u64;
            let min_rent = minimum_rent_balance(enc.len())?;
            let current_lamports = state_acc.lamports();
            if current_lamports < min_rent {
                let diff = min_rent - current_lamports;
                invoke_signed(
                    &settlement::build_system_transfer_ix(payer.key, state_acc.key, diff),
                    &[
                        payer.clone(),
                        state_acc.clone(),
                        system_program.clone(),
                    ],
                    &[],
                )?;
            }
            let bump_arr = [bump];
            let seeds: [&[u8]; 3] = [MARKET_SEED, &digest, &bump_arr];
            let signer_seeds: [&[&[u8]]; 1] = [&seeds];
            invoke_signed(
                &settlement::build_system_allocate_ix(state_acc.key, space),
                &[state_acc.clone(), system_program.clone()],
                &signer_seeds,
            )?;
            invoke_signed(
                &settlement::build_system_assign_ix(state_acc.key, program_id),
                &[state_acc.clone(), system_program.clone()],
                &signer_seeds,
            )?;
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
                mints: vec![
                    st.params.quote_mint,
                    st.params.long_mint,
                    st.params.short_mint,
                ],
                vaults: vec![
                    st.params.quote_vault,
                    st.params.long_vault,
                    st.params.short_vault,
                ],
                supports_exact_out: false,
            };
            set_return_data(&psi::encode_market_info(&info, Some(0)));
            Ok(())
        }
        psi::discriminator::RESOLVE_ACCOUNTS => {
            let req = psi::parse_instruction::<ResolveRequest>(disc, instruction_data)
                .ok_or(HookedError::BadTradeRequest)?;
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let st = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            let out_vault = st
                .vault_address(req.trade.output_index)
                .ok_or(HookedError::BadTradeRequest)?;
            let enc = borsh::to_vec(&ResolveResult {
                accounts: vec![AccountRef {
                    address: out_vault,
                    writable: true,
                }],
                complete: true,
            })
            .map_err(|_| HookedError::BadTradeRequest)?;
            set_return_data(&enc);
            Ok(())
        }
        psi::discriminator::QUOTE => {
            let req = psi::parse_instruction::<TradeRequest>(disc, instruction_data)
                .ok_or(HookedError::BadTradeRequest)?;
            if req.mode != TradeMode::ExactIn {
                return Err(HookedError::ExactOutUnsupported.into());
            }
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let st = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            let out = quote_trade(&st, req.input_index, req.output_index, req.amount)?;
            let enc = borsh::to_vec(&out).map_err(|_| HookedError::BadTradeRequest)?;
            set_return_data(&enc);
            Ok(())
        }
        psi::discriminator::SWAP => {
            let req = psi::parse_instruction::<SwapRequest>(disc, instruction_data)
                .ok_or(HookedError::BadTradeRequest)?;
            if req.trade.mode != TradeMode::ExactIn {
                return Err(HookedError::ExactOutUnsupported.into());
            }
            if accounts.len() < trade_accounts::LEN + 1 {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let market_state = &accounts[trade_accounts::MARKET_STATE];
            let mut st = load_market(market_state, program_id)?;
            let (expected_state, bump) = market_pda(program_id, &st.params)?;
            if market_state.key != &expected_state {
                return Err(HookedError::InvalidMarketState.into());
            }
            let signer = &accounts[trade_accounts::MARKET_SIGNER];
            if !signer.is_signer || signer.key.to_bytes() != st.market_signer {
                return Err(HookedError::InvalidMarketSigner.into());
            }
            let input_index = req.trade.input_index;
            let output_index = req.trade.output_index;
            if input_index == output_index || input_index > 2 || output_index > 2 {
                return Err(HookedError::BadTradeRequest.into());
            }
            let input_vault_expected = st
                .vault_address(input_index)
                .ok_or(HookedError::BadTradeRequest)?;
            let input_vault = &accounts[trade_accounts::INPUT_VAULT];
            if input_vault.key.to_bytes() != input_vault_expected {
                return Err(HookedError::InvalidVault.into());
            }
            let vault_bal = {
                let data = input_vault.try_borrow_data()?;
                settlement::read_token_amount(&data)?
            };
            let recorded_reserve = st
                .vault_balance(input_index)
                .ok_or(HookedError::BadTradeRequest)?;
            let credited = settlement::credited_input_delta(
                vault_bal,
                recorded_reserve,
                req.amount_sent,
            );
            if credited == 0 {
                return Err(HookedError::ZeroAmount.into());
            }
            let detailed = quote_trade_detailed(&st, input_index, output_index, credited)?;
            if detailed.quote.amount_out < req.min_amount_out {
                return Err(HookedError::InsufficientOutput.into());
            }
            let mut ledger = st.rake_ledger;
            let (net_out, _rake) = ledger
                .split_and_accrue(detailed.gross_out, STACC_RAKE_BPS)
                .map_err(|_| HookedError::ArithmeticOverflow)?;
            if net_out != detailed.quote.amount_out {
                return Err(HookedError::ArithmeticOverflow.into());
            }
            let quoted = QuoteResult {
                amount_in: detailed.quote.amount_in,
                amount_out: net_out,
            };
            let output_vault = accounts
                .get(trade_accounts::LEN)
                .ok_or(ProgramError::NotEnoughAccountKeys)?;
            let output_vault_expected = st
                .vault_address(output_index)
                .ok_or(HookedError::BadTradeRequest)?;
            if output_vault.key.to_bytes() != output_vault_expected {
                return Err(HookedError::InvalidVault.into());
            }
            apply_quoted_to_state(&mut st, input_index, output_index, &quoted)?;
            st.rake_ledger = ledger;
            store_market(market_state, &st)?;
            let hook_accounts: &[AccountInfo] = match accounts.get(trade_accounts::LEN + 1..) {
                Some(hooks) => hooks,
                None => &[],
            };
            let digest = st.params.digest()?;
            let bump_arr = [bump];
            let seeds: [&[u8]; 3] = [MARKET_SEED, &digest, &bump_arr];
            let signer_seeds: [&[&[u8]]; 1] = [&seeds];
            settlement::invoke_transfer_checked_signed(
                &accounts[trade_accounts::OUTPUT_TOKEN_PROGRAM],
                output_vault,
                &accounts[trade_accounts::OUTPUT_MINT],
                &accounts[trade_accounts::TRADER_OUTPUT],
                market_state,
                net_out,
                hook_accounts,
                &signer_seeds,
            )?;
            Ok(())
        }
        settlement::CLAIM_STACC_RAKE_DISC => process_claim_rake(program_id, accounts),
        _ => Err(ProgramError::InvalidInstructionData),
    }
}

#[cfg(not(feature = "no-entrypoint"))]
entrypoint!(process_instruction);

#[cfg(test)]
mod tests {
    use super::*;

    fn f(q: u128) -> f64 {
        q as f64 / ONE_Q64 as f64
    }

    #[test]
    fn exp_matches_f64_and_saturates() {
        for &y in &[
            0.0, 1e-9, 1e-4, 0.01, 0.3, 0.69, 0.7, 1.0, 2.5, 5.0, 10.0, 20.0, 40.0,
        ] {
            let yq = (y * ONE_Q64 as f64) as u128;
            let got = f(exp_neg_q64(yq));
            let want = (-y as f64).exp();
            assert!(
                (got - want).abs() <= want * 1e-12 + 1e-18,
                "y={y} got={got} want={want}"
            );
        }
        assert_eq!(exp_neg_q64(44 * ONE_Q64), 0);
    }

    #[test]
    fn keep_factor_matches_hooked_ngu_l100() {
        let ticks: f64 = 1.01f64.ln() / 1.0001f64.ln();
        let du = (ticks * 4_294_967_296.0) as u64;
        let k = f(keep_factor_q64(du, LEVERAGE));
        let want = (1.0f64 / 1.01).powi(100);
        assert!((k - want).abs() < 1e-9, "k={k} want={want}");
    }

    #[test]
    fn loss_and_keep_math_exact() {
        assert_eq!(loss_amount(1_000_000, ONE_Q64), 0);
        assert_eq!(loss_amount(1_000_000, 0), 1_000_000);
        assert_eq!(loss_amount(1_000_000, ONE_Q64 / 4), 750_000);
        assert_eq!(mul_q63_q64(ONE_Q63, ONE_Q64 / 2), ONE_Q63 / 2);
        assert_eq!(mul_q63_q64(ONE_Q63, ONE_Q64 * 2), ONE_Q63);
    }

    #[test]
    fn sqrt_and_remaining_keep_paths() {
        let k = ONE_Q63 / 4;
        let s = sqrt_keep_q64(k);
        assert!((f(s) - 0.5).abs() < 1e-15);
        let s0: u128 = 91_396_790_948_438_988;
        let t = scale_sqrt_price(s0, s);
        assert!(((t as f64) / (s0 as f64) - 0.5).abs() < 1e-8);
        assert_eq!(remaining_keep_q63(t, t), ONE_Q63);
        let s1 = (s0 as f64 * (0.5f64).sqrt()) as u128;
        let rem = remaining_keep_q63(t, s1) as f64 / ONE_Q63 as f64;
        assert!((rem - 0.5).abs() < 1e-6, "rem={rem}");
    }

    #[test]
    fn isqrt_bounds() {
        for n in [0u128, 1, 2, 3, 4, 15, 16, 17, 1 << 100, u128::MAX] {
            let r = isqrt(n);
            assert!(r * r <= n);
            assert!((r + 1).checked_mul(r + 1).map_or(true, |v| v > n));
        }
    }

    #[test]
    fn plus_and_minus_100x_symmetry() {
        let du_mag: u64 = 1_234_567_890;
        let plus = settle_rebalance(
            10_000_000,
            10_000_000,
            ONE_Q63,
            ONE_Q63,
            du_mag as i64,
            LEVERAGE,
        )
        .expect("plus settlement");
        let minus = settle_rebalance(
            10_000_000,
            10_000_000,
            ONE_Q63,
            ONE_Q63,
            -(du_mag as i64),
            LEVERAGE,
        )
        .expect("minus settlement");
        assert_eq!(plus.keep_q64, minus.keep_q64);
        assert_eq!(plus.loss, minus.loss);
        assert_eq!(plus.winner, Some(Side::LongPlus100x));
        assert_eq!(plus.loser, Some(Side::ShortMinus100x));
        assert_eq!(minus.winner, Some(Side::ShortMinus100x));
        assert_eq!(minus.loser, Some(Side::LongPlus100x));
        assert_eq!(plus.long_vault, minus.short_vault);
        assert_eq!(plus.short_vault, minus.long_vault);
        assert_eq!(plus.keep_long_q63, minus.keep_short_q63);
        assert_eq!(plus.keep_short_q63, minus.keep_long_q63);
        assert_eq!(plus.long_vault as u128 + plus.short_vault as u128, 20_000_000);
        assert_eq!(minus.long_vault as u128 + minus.short_vault as u128, 20_000_000);
    }

    #[test]
    fn zero_sum_settlement_conserves_total_vaults() {
        for &du in &[-4_000_000_000i64, -500_000_000, -1, 0, 1, 500_000_000, 4_000_000_000] {
            for &(long_bal, short_bal) in &[
                (1_000_000u64, 1_000_000u64),
                (123_456_789, 987_654_321),
                (u32::MAX as u64, 7),
            ] {
                let out = settle_rebalance(
                    long_bal,
                    short_bal,
                    ONE_Q63,
                    ONE_Q63,
                    du,
                    LEVERAGE,
                )
                .expect("settlement");
                let before = long_bal as u128 + short_bal as u128;
                let after = out.long_vault as u128 + out.short_vault as u128;
                assert_eq!(before, after, "du={du}");
                assert_eq!(out.total_vaults, before);
                if du > 0 {
                    assert_eq!(
                        out.long_vault as u128,
                        long_bal as u128 + out.loss as u128
                    );
                    assert_eq!(
                        out.short_vault as u128,
                        short_bal as u128 - out.loss as u128
                    );
                    assert_eq!(out.winner, Some(Side::LongPlus100x));
                } else if du < 0 {
                    assert_eq!(
                        out.short_vault as u128,
                        short_bal as u128 + out.loss as u128
                    );
                    assert_eq!(
                        out.long_vault as u128,
                        long_bal as u128 - out.loss as u128
                    );
                    assert_eq!(out.winner, Some(Side::ShortMinus100x));
                } else {
                    assert_eq!(out.loss, 0);
                    assert_eq!(out.long_vault, long_bal);
                    assert_eq!(out.short_vault, short_bal);
                }
            }
        }
    }

    #[test]
    fn all_five_oracle_kinds_map_exactly() {
        assert_eq!(OracleKind::ALL.len(), 5);
        assert_eq!(OracleKind::RaydiumClmm.as_u8(), 0);
        assert_eq!(OracleKind::PumpSwap.as_u8(), 1);
        assert_eq!(OracleKind::RaydiumCpmm.as_u8(), 2);
        assert_eq!(OracleKind::MeteoraDammV2.as_u8(), 3);
        assert_eq!(OracleKind::MeteoraDlmm.as_u8(), 4);
        for kind in OracleKind::ALL {
            assert_eq!(OracleKind::from_u8(kind.as_u8()).ok(), Some(kind));
            assert_eq!(OracleKind::try_from(kind.as_u8()).ok(), Some(kind));
            assert_eq!(
                Pubkey::from_str_const(kind.program_id_str()).to_bytes(),
                kind.program_id()
            );
        }
        assert_eq!(OracleKind::RaydiumClmm.program_id(), RAYDIUM_CLMM);
        assert_eq!(OracleKind::PumpSwap.program_id(), PUMPSWAP);
        assert_eq!(OracleKind::RaydiumCpmm.program_id(), RAYDIUM_CPMM);
        assert_eq!(OracleKind::MeteoraDammV2.program_id(), METEORA_DAMM_V2);
        assert_eq!(OracleKind::MeteoraDlmm.program_id(), METEORA_DLMM);
        assert_eq!(
            OracleKind::from_u8(KIND_MAX + 1),
            Err(HookedError::InvalidOracleKind)
        );
        assert_eq!(KIND_RAYDIUM_CLMM, 0);
        assert_eq!(KIND_PUMPSWAP, 1);
        assert_eq!(KIND_RAYDIUM_CPMM, 2);
        assert_eq!(KIND_METEORA_DAMM_V2, 3);
        assert_eq!(KIND_METEORA_DLMM, 4);
    }

    #[test]
    fn quote_mint_and_side_constants_match_spec() {
        assert_eq!(
            Pubkey::from_str_const(QUOTE_MINT_ID).to_bytes(),
            QUOTE_MINT
        );
        assert_eq!(
            Pubkey::from_str_const(DBC_PROGRAM_ID).to_bytes(),
            DBC
        );
        assert_eq!(Side::LongPlus100x.as_u8(), 0);
        assert_eq!(Side::ShortMinus100x.as_u8(), 1);
        assert_eq!(Side::LongPlus100x.opposite(), Side::ShortMinus100x);
        assert_eq!(Side::ShortMinus100x.opposite(), Side::LongPlus100x);
        assert!(Side::LongPlus100x.is_long());
        assert!(Side::ShortMinus100x.is_short());
    }

    #[test]
    fn sixty_thirty_ten_fee_split_is_conserved() {
        for &fee in &[
            0u64,
            1,
            2,
            3,
            9,
            10,
            999,
            4_000,
            10_000,
            1_000_000,
            12_345_678,
            u64::MAX,
        ] {
            let s = split_fee(fee);
            assert_eq!(
                s.mech as u128 + s.burn as u128 + s.dev as u128,
                fee as u128
            );
            assert_eq!(split_hooked_fee(fee), (s.mech, s.burn, s.dev));
        }
        let s = split_fee(12_345_678);
        assert_eq!(s.burn, 3_703_703);
        assert_eq!(s.dev, 1_234_567);
        assert_eq!(s.mech, 7_407_408);
    }

    #[test]
    fn redeem_fee_and_shares_conserve() {
        let r = quote_redeem(1_000_000, 500_000, 100_000, 1_000_000)
            .expect("redeem breakdown");
        assert_eq!(r.gross, 100_000);
        assert_eq!(r.fee, 4_000);
        assert_eq!(r.payout, 96_000);
        assert_eq!((r.mech, r.burn, r.dev), (2_400, 1_200, 400));
        assert_eq!(r.funding_to_other, 2_160);
        assert_eq!(r.own_after, 900_240);
        assert_eq!(r.other_after, 502_160);
        // Everything conserved: vault balances + payout + burn + dev.
        assert_eq!(
            r.own_after as u128
                + r.other_after as u128
                + r.payout as u128
                + r.burn as u128
                + r.dev as u128,
            1_500_000u128
        );
        // When the other vault is not smaller, no funding transfer is made.
        let r2 = quote_redeem(1_000_000, 2_000_000, 100_000, 1_000_000)
            .expect("redeem breakdown");
        assert_eq!(r2.funding_to_other, 0);
        assert_eq!(r2.other_after, 2_000_000);
        assert_eq!(
            r2.own_after as u128
                + r2.other_after as u128
                + r2.payout as u128
                + r2.burn as u128
                + r2.dev as u128,
            3_000_000u128
        );
        assert_eq!(
            quote_redeem(1_000, 0, 0, 1_000),
            Err(HookedError::ZeroAmount)
        );
        assert_eq!(
            quote_redeem(1_000, 0, 1_001, 1_000),
            Err(HookedError::ExceedsCirculating)
        );
    }

    #[test]
    fn dnvault_hedge_size_rounds_up() {
        assert_eq!(dnvault_hedge_size(0, LEVERAGE).ok(), Some(0));
        assert_eq!(dnvault_hedge_size(1, LEVERAGE).ok(), Some(1));
        assert_eq!(dnvault_hedge_size(99, LEVERAGE).ok(), Some(1));
        assert_eq!(dnvault_hedge_size(100, LEVERAGE).ok(), Some(1));
        assert_eq!(dnvault_hedge_size(101, LEVERAGE).ok(), Some(2));
        assert_eq!(dnvault_hedge_size(100_000, LEVERAGE).ok(), Some(1_000));
        assert_eq!(dnvault_hedge_size(100_001, LEVERAGE).ok(), Some(1_001));
        assert_eq!(dnvault_hedge_size_default(50_050).ok(), Some(501));
        assert_eq!(
            dnvault_hedge_size(100, 0),
            Err(HookedError::InvalidParams)
        );
        let max = dnvault_hedge_size(u64::MAX, LEVERAGE).expect("max hedge size");
        assert_eq!(max as u128, (u64::MAX as u128).div_ceil(LEVERAGE));
    }

    #[test]
    fn dnvault_down_value_applies_redeem_fee() {
        assert_eq!(dnvault_down_value_gross(1_000_000, 100_000, 1_000_000).ok(), Some(100_000));
        assert_eq!(dnvault_down_value_net(1_000_000, 100_000, 1_000_000).ok(), Some(96_000));
        assert_eq!(dnvault_down_value_gross(1_000_000, 100_000, 0).ok(), Some(0));
    }

    #[test]
    fn pipeline_quote_applies_redeem_fee_on_exit() {
        let params = HookedParams {
            quote_mint: QUOTE_MINT,
            long_mint: [1u8; 32],
            short_mint: [2u8; 32],
            quote_vault: [3u8; 32],
            long_vault: [4u8; 32],
            short_vault: [5u8; 32],
            oracle_kind: OracleKind::MeteoraDammV2,
            leverage: LEVERAGE as u16,
            redeem_fee_bps: REDEEM_FEE_BPS as u16,
        };
        assert_eq!(params.validate(), Ok(()));
        let state = HookedState::new([9u8; 32], params);
        let buy = quote_trade(&state, 0, 1, 10_000).expect("buy quote");
        assert_eq!(buy.amount_in, 10_000);
        assert_eq!(buy.amount_out, 9_990);
        let sell = quote_trade(&state, 1, 0, 10_000).expect("sell quote");
        assert_eq!(sell.amount_in, 10_000);
        assert_eq!(sell.amount_out, 9_591);
        let sell_short = quote_trade(&state, 2, 0, 10_000).expect("short exit quote");
        assert_eq!(sell_short.amount_out, 9_591);
        let detailed = quote_trade_detailed(&state, 1, 0, 10_000).expect("detailed quote");
        assert_eq!(detailed.gross_out, 9_600);
        assert_eq!(detailed.rake, 9);
        assert_eq!(detailed.quote.amount_out + detailed.rake, detailed.gross_out);
        assert_eq!(
            quote_trade(&state, 1, 2, 10_000),
            Err(HookedError::BadTradeRequest)
        );
        assert_eq!(
            quote_trade(&state, 0, 1, 0),
            Err(HookedError::ZeroAmount)
        );
    }

    fn sample_params() -> HookedParams {
        HookedParams {
            quote_mint: QUOTE_MINT,
            long_mint: [1u8; 32],
            short_mint: [2u8; 32],
            quote_vault: [3u8; 32],
            long_vault: [4u8; 32],
            short_vault: [5u8; 32],
            oracle_kind: OracleKind::MeteoraDammV2,
            leverage: LEVERAGE as u16,
            redeem_fee_bps: REDEEM_FEE_BPS as u16,
        }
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
        signers: &[bool],
        writable: &[bool],
        initial_data: &[Vec<u8>],
        initial_lamports: &[u64],
        program_id: &Pubkey,
        instruction_data: &[u8],
    ) -> (ProgramResult, Vec<Vec<u8>>, Vec<u64>) {
        let count = keys.len();
        if owners.len() != count
            || signers.len() != count
            || writable.len() != count
            || initial_data.len() != count
            || initial_lamports.len() != count
        {
            return (
                Err(ProgramError::InvalidArgument),
                Vec::new(),
                Vec::new(),
            );
        }
        let mut buffers = initial_data.to_vec();
        let mut lamports = initial_lamports.to_vec();
        let result;
        {
            let mut lamport_iter = lamports.iter_mut();
            let mut buffer_iter = buffers.iter_mut();
            let mut infos: Vec<AccountInfo> = Vec::with_capacity(count);
            for index in 0..count {
                let lamport = match lamport_iter.next() {
                    Some(value) => value,
                    None => {
                        return (
                            Err(ProgramError::InvalidArgument),
                            Vec::new(),
                            Vec::new(),
                        )
                    }
                };
                let buffer = match buffer_iter.next() {
                    Some(value) => value,
                    None => {
                        return (
                            Err(ProgramError::InvalidArgument),
                            Vec::new(),
                            Vec::new(),
                        )
                    }
                };
                infos.push(AccountInfo::new(
                    &keys[index],
                    signers[index],
                    writable[index],
                    lamport,
                    buffer.as_mut_slice(),
                    &owners[index],
                    false,
                ));
            }
            result = process_instruction(program_id, &infos, instruction_data);
        }
        (result, buffers, lamports)
    }

    #[test]
    fn init_market_creates_pda_and_validates_market_owned_vaults() {
        let program_id = Pubkey::new_from_array([42u8; 32]);
        let params = sample_params();
        let (state_key, _) = market_pda(&program_id, &params).expect("market pda");
        let signer_key = pipeline_market_signer(&program_id, &state_key);
        let system_key = Pubkey::new_from_array(settlement::SYSTEM_PROGRAM_ID);
        let payer_key = Pubkey::new_from_array([6u8; 32]);
        let token_program = Pubkey::new_from_array([99u8; 32]);
        let vault_keys = [
            Pubkey::new_from_array(params.quote_vault),
            Pubkey::new_from_array(params.long_vault),
            Pubkey::new_from_array(params.short_vault),
        ];
        let raw_params = borsh::to_vec(&params).expect("params bytes");
        let ix = psi::instruction_data(psi::discriminator::INIT_MARKET, &raw_params);
        let keys = vec![
            signer_key,
            state_key,
            payer_key,
            system_key,
            vault_keys[0],
            vault_keys[1],
            vault_keys[2],
        ];
        let owners = vec![
            system_key,
            program_id,
            system_key,
            system_key,
            token_program,
            token_program,
            token_program,
        ];
        let signers = vec![true, false, true, false, false, false, false];
        let writable = vec![false, true, true, false, true, true, true];
        let data = vec![
            Vec::new(),
            vec![0u8; 512],
            Vec::new(),
            Vec::new(),
            token_account_data(params.quote_mint, state_key.to_bytes(), 0),
            token_account_data(params.long_mint, state_key.to_bytes(), 0),
            token_account_data(params.short_mint, state_key.to_bytes(), 0),
        ];
        let lamports = vec![0, 0, 1_000_000_000, 0, 0, 0, 0];
        let (result, out, _) = run_instruction(
            &keys, &owners, &signers, &writable, &data, &lamports, &program_id, &ix,
        );
        assert_eq!(result, Ok(()));
        let mut slice = out[1].as_slice();
        let state = HookedState::deserialize(&mut slice).expect("state decode");
        assert_eq!(state.magic, MARKET_MAGIC);
        assert_eq!(state.market_signer, signer_key.to_bytes());
        assert_eq!(state.params, params);
        assert_eq!(state.rake_ledger, RakeLedger::default());

        let mut bad_data = data.clone();
        bad_data[4] = token_account_data(params.quote_mint, [7u8; 32], 0);
        let (bad, _, _) = run_instruction(
            &keys, &owners, &signers, &writable, &bad_data, &lamports, &program_id, &ix,
        );
        assert_eq!(bad, Err(HookedError::InvalidVault.into()));
    }

    #[test]
    fn swap_reads_vault_credits_quote_rake_and_transfers_output() {
        let program_id = Pubkey::new_from_array([42u8; 32]);
        let params = sample_params();
        let (state_key, _) = market_pda(&program_id, &params).expect("market pda");
        let signer_key = pipeline_market_signer(&program_id, &state_key);
        let system_key = Pubkey::new_from_array(settlement::SYSTEM_PROGRAM_ID);
        let token_program = Pubkey::new_from_array([99u8; 32]);
        let mut state = HookedState::new(signer_key.to_bytes(), params);
        state.quote_vault_balance = 1_000_000;
        state.long_vault_balance = 1_000_000;
        state.short_vault_balance = 1_000_000;
        let state_bytes = borsh::to_vec(&state).expect("state bytes");
        let input_vault_key = Pubkey::new_from_array(params.quote_vault);
        let output_vault_key = Pubkey::new_from_array(params.long_vault);
        let quote_mint_key = Pubkey::new_from_array(params.quote_mint);
        let long_mint_key = Pubkey::new_from_array(params.long_mint);
        let trader = Pubkey::new_from_array([20u8; 32]);
        let trader_input = Pubkey::new_from_array([21u8; 32]);
        let trader_output = Pubkey::new_from_array([22u8; 32]);
        let hook_account = Pubkey::new_from_array([30u8; 32]);
        let keys = vec![
            signer_key,
            state_key,
            trader,
            trader_input,
            trader_output,
            input_vault_key,
            quote_mint_key,
            long_mint_key,
            token_program,
            token_program,
            output_vault_key,
            hook_account,
        ];
        let owners = vec![
            system_key,
            program_id,
            system_key,
            token_program,
            token_program,
            token_program,
            token_program,
            token_program,
            system_key,
            system_key,
            token_program,
            system_key,
        ];
        let signers = vec![
            true, false, false, false, false, false, false, false, false, false, false, false,
        ];
        let writable = vec![
            false, true, false, true, true, true, false, false, false, false, true, false,
        ];
        let mut input_data = token_account_data(
            params.quote_mint,
            state_key.to_bytes(),
            1_000_000 + 10_000,
        );
        input_data.resize(165, 0);
        let data = vec![
            Vec::new(),
            state_bytes,
            Vec::new(),
            token_account_data(params.quote_mint, trader.to_bytes(), 0),
            token_account_data(params.long_mint, trader.to_bytes(), 0),
            input_data,
            mint_data(6),
            mint_data(6),
            Vec::new(),
            Vec::new(),
            token_account_data(params.long_mint, state_key.to_bytes(), 1_000_000),
            Vec::new(),
        ];
        let lamports = vec![0u64; keys.len()];
        let request = SwapRequest {
            trade: TradeRequest {
                mode: TradeMode::ExactIn,
                input_index: 0,
                output_index: 1,
                amount: 10_000,
                trader: None,
                extra: Vec::new(),
            },
            amount_sent: 10_000,
            min_amount_out: 0,
        };
        let ix = psi::instruction_data(psi::discriminator::SWAP, &request);
        let (result, out, _) = run_instruction(
            &keys, &owners, &signers, &writable, &data, &lamports, &program_id, &ix,
        );
        assert_eq!(result, Ok(()));
        let state = HookedState::try_from_slice(&out[1]).expect("state decode");
        assert_eq!(state.quote_vault_balance, 1_010_000);
        assert_eq!(state.long_vault_balance, 990_010);
        assert_eq!(state.rake_ledger.accrued_total, 10);
        assert_eq!(state.rake_ledger.paid_total, 0);
        assert_eq!(state.rake_ledger.pending, 10);
        assert_eq!(state.rake_ledger.paid_total + state.rake_ledger.pending, state.rake_ledger.accrued_total);
    }

    #[test]
    fn claim_stacc_rake_pays_recipient_and_uses_cei() {
        let program_id = Pubkey::new_from_array([42u8; 32]);
        let params = sample_params();
        let (state_key, _) = market_pda(&program_id, &params).expect("market pda");
        let signer_key = pipeline_market_signer(&program_id, &state_key);
        let system_key = Pubkey::new_from_array(settlement::SYSTEM_PROGRAM_ID);
        let token_program = Pubkey::new_from_array([99u8; 32]);
        let mut state = HookedState::new(signer_key.to_bytes(), params);
        state.quote_vault_balance = 1_000_010;
        state.rake_ledger = RakeLedger {
            accrued_total: 10,
            paid_total: 0,
            pending: 10,
        };
        let state_bytes = borsh::to_vec(&state).expect("state bytes");
        let quote_vault_key = Pubkey::new_from_array(params.quote_vault);
        let quote_mint_key = Pubkey::new_from_array(params.quote_mint);
        let recipient_key = Pubkey::new_from_array([40u8; 32]);
        let recipient_pubkey = Pubkey::from_str_const(STACC_FEE_RECIPIENT).to_bytes();
        let keys = vec![
            state_key,
            quote_vault_key,
            quote_mint_key,
            recipient_key,
            token_program,
        ];
        let owners = vec![
            program_id,
            token_program,
            token_program,
            token_program,
            system_key,
        ];
        let signers = vec![false; 5];
        let writable = vec![true, true, false, true, false];
        let data = vec![
            state_bytes,
            token_account_data(params.quote_mint, state_key.to_bytes(), 1_000_010),
            mint_data(6),
            token_account_data(params.quote_mint, recipient_pubkey, 0),
            Vec::new(),
        ];
        let lamports = vec![0u64; 5];
        let ix = settlement::CLAIM_STACC_RAKE_DISC.to_vec();
        let (result, out, _) = run_instruction(
            &keys, &owners, &signers, &writable, &data, &lamports, &program_id, &ix,
        );
        assert_eq!(result, Ok(()));
        let state = HookedState::try_from_slice(&out[0]).expect("state decode");
        assert_eq!(state.rake_ledger.accrued_total, 10);
        assert_eq!(state.rake_ledger.paid_total, 10);
        assert_eq!(state.rake_ledger.pending, 0);
        assert_eq!(state.quote_vault_balance, 1_000_000);
    }
}
