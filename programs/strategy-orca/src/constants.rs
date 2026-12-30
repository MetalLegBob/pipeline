// SPDX-License-Identifier: Apache-2.0
//! Program IDs, discriminators, and Orca Whirlpool constants.

/// Canonical Orca Whirlpool program ID:
/// `whirLbMiicVdio4qvUfM5KAg6Ct8VwpYzGff3uctyCc`
pub const CANONICAL_WHIRLPOOL_PROGRAM_ID: [u8; 32] = [14, 3, 104, 95, 142, 144, 144, 83, 228, 88, 18, 28, 102, 245, 167, 106, 237, 199, 112, 106, 161, 28, 130, 248, 170, 149, 42, 143, 43, 120, 121, 169];

/// Canonical Orca mainnet `WhirlpoolsConfig`:
/// `2LecshUwdy9xi7meFgHtFJQNSKk4KdTrcpvaB56dP2NQ`
pub const CANONICAL_MAINNET_CONFIG: [u8; 32] = [19, 228, 65, 248, 57, 19, 202, 104, 176, 99, 79, 176, 37, 253, 234, 168, 135, 55, 232, 65, 16, 209, 37, 94, 53, 123, 51, 119, 221, 238, 28, 205];

/// Grandfathered `stacc` Orca `WhirlpoolsConfig` authority (`384` configs, `1,832` pools):
/// `12Nqk2jyA3XNe3rPxAaLFixytmohnMrBfCsdwrCfWNm2`
pub const STACC_WHIRLPOOL_CONFIG_AUTHORITY_STR: &str =
    "12Nqk2jyA3XNe3rPxAaLFixytmohnMrBfCsdwrCfWNm2";

/// Target protocol fee rate (1 bp of LP trading fee, vs legacy 2500 = 25% of LP fee).
pub const STACC_TARGET_PROTOCOL_FEE_RATE: u16 = 1;

/// Placeholder program ID for `strategy-orca` until deployed with a dedicated program keypair.
/// Callers pass the deployed program ID at runtime through `program_id`.
pub const DEFAULT_STRATEGY_PROGRAM_ID_STR: &str = "orcaStr111111111111111111111111111111111111";

/// System Program (`11111111111111111111111111111111`).
pub const SYSTEM_PROGRAM_ID: [u8; 32] = [0u8; 32];

/// SPL Token Program (`TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA`).
pub const TOKEN_PROGRAM_ID: [u8; 32] = [
    6, 221, 246, 225, 215, 101, 161, 147, 217, 203, 225, 70, 206, 235, 121, 172, 28, 180, 133, 237,
    95, 91, 55, 145, 58, 140, 245, 133, 126, 255, 0, 169,
];

/// SPL Token-2022 Program (`TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb`).
pub const TOKEN_2022_PROGRAM_ID: [u8; 32] = [
    6, 221, 246, 225, 238, 117, 143, 222, 24, 66, 93, 188, 228, 108, 205, 218, 182, 26, 252, 77,
    131, 185, 13, 39, 254, 189, 249, 40, 216, 161, 139, 252,
];

/// SPL Associated Token Account Program (`ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL`).
pub const ASSOCIATED_TOKEN_PROGRAM_ID: [u8; 32] = [
    140, 151, 37, 143, 78, 36, 137, 241, 187, 61, 16, 41, 20, 142, 13, 131, 11, 90, 19, 153, 218,
    255, 16, 132, 4, 142, 123, 216, 219, 233, 248, 89,
];

/// SPL Memo Program (`MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr`).
pub const MEMO_PROGRAM_ID: [u8; 32] = [
    5, 74, 83, 90, 153, 41, 33, 6, 77, 36, 232, 113, 96, 218, 56, 124, 124, 53, 181, 221, 188,
    146, 187, 129, 228, 31, 168, 64, 65, 5, 68, 141,
];

/// PDA seed for `OrcaMarketState` accounts owned by this strategy.
pub const MARKET_SEED: &[u8] = b"orca-market";

/// Anchor account discriminator: `sha256("account:OrcaMarketState")[..8]`.
pub const ORCA_MARKET_DISCRIMINATOR: [u8; 8] = [177, 36, 210, 50, 42, 44, 76, 147];

/// Orca Whirlpool Anchor account discriminators (`sha256("account:<Name>")[..8]`).
pub const WHIRLPOOL_DISCRIMINATOR: [u8; 8] = [63, 149, 209, 12, 225, 128, 99, 9];
pub const WHIRLPOOLS_CONFIG_DISCRIMINATOR: [u8; 8] = [157, 20, 49, 224, 217, 87, 193, 254];
pub const FEE_TIER_DISCRIMINATOR: [u8; 8] = [56, 75, 159, 76, 142, 68, 190, 105];
pub const FIXED_TICK_ARRAY_DISCRIMINATOR: [u8; 8] = [69, 97, 189, 190, 110, 7, 66, 187];
pub const DYNAMIC_TICK_ARRAY_DISCRIMINATOR: [u8; 8] = [17, 216, 246, 142, 225, 199, 218, 56];

/// Orca Whirlpool `swap_v2` discriminator: `sha256("global:swap_v2")[..8]`.
pub const ORCA_SWAP_V2_DISCRIMINATOR: [u8; 8] = [43, 4, 237, 11, 26, 201, 30, 98];

/// Orca Whirlpool math and state bounds.
pub const MIN_TICK_INDEX: i32 = -443_636;
pub const MAX_TICK_INDEX: i32 = 443_636;
pub const TICK_ARRAY_SIZE: i32 = 88;
pub const TICK_ARRAY_SIZE_USIZE: usize = 88;
pub const FULL_RANGE_ONLY_TICK_SPACING_THRESHOLD: u16 = 32_768;

pub const MIN_SQRT_PRICE_X64: u128 = 4_295_048_016;
pub const MAX_SQRT_PRICE_X64: u128 = 79_226_673_515_401_279_992_447_579_055;
pub const NO_EXPLICIT_SQRT_PRICE_LIMIT: u128 = 0;

/// Fee rate is hundredths of a basis point (denominator 1_000_000). Max is 60_000 (6.00%).
pub const MAX_FEE_RATE: u16 = 60_000;
pub const FEE_RATE_MUL_VALUE: u128 = 1_000_000;

/// Protocol fee rate is basis points of the swap fee (denominator 10_000). Max is 2_500 (25%).
pub const MAX_PROTOCOL_FEE_RATE: u16 = 2_500;
pub const PROTOCOL_FEE_RATE_MUL_VALUE: u128 = 10_000;

/// Fixed Orca account sizes.
pub const WHIRLPOOL_LEN: usize = 8 + 261 + 384; // 653 bytes
pub const WHIRLPOOLS_CONFIG_LEN: usize = 8 + 96 + 4; // 108 bytes
pub const FEE_TIER_LEN: usize = 8 + 32 + 4; // 44 bytes
pub const FIXED_TICK_LEN: usize = 113;
pub const FIXED_TICK_ARRAY_LEN: usize = 8 + 36 + (FIXED_TICK_LEN * TICK_ARRAY_SIZE_USIZE); // 9988 bytes
pub const DYNAMIC_TICK_DATA_LEN: usize = 112;
pub const DYNAMIC_TICK_INIT_LEN: usize = 1 + DYNAMIC_TICK_DATA_LEN; // 113 bytes
pub const DYNAMIC_TICK_ARRAY_MIN_LEN: usize = 8 + 4 + 32 + 16 + TICK_ARRAY_SIZE_USIZE; // 148 bytes
pub const DYNAMIC_TICK_ARRAY_MAX_LEN: usize =
    8 + 4 + 32 + 16 + (DYNAMIC_TICK_INIT_LEN * TICK_ARRAY_SIZE_USIZE); // 10004 bytes

/// SPL Token / Token-2022 constants.
pub const TOKEN_ACCOUNT_MIN_LEN: usize = 165;
pub const MINT_BASE_LEN: usize = 82;
pub const TOKEN_2022_ACCOUNT_TYPE_OFFSET: usize = 165;
pub const TOKEN_2022_TLV_START_OFFSET: usize = 166;
pub const TOKEN_2022_ACCOUNT_TYPE_MINT: u8 = 1;
pub const EXT_TYPE_UNINITIALIZED: u16 = 0;
pub const EXT_TYPE_TRANSFER_FEE_CONFIG: u16 = 1;
pub const EXT_TYPE_TRANSFER_HOOK: u16 = 14;
pub const TRANSFER_FEE_CONFIG_DATA_LEN: usize = 108;
pub const TRANSFER_HOOK_DATA_LEN: usize = 64;
pub const MAX_TRANSFER_FEE_BPS: u16 = 10_000;

/// Maximum swap iterations across ticks to bound compute on-chain.
pub const MAX_SWAP_ITERATIONS: usize = 512;

/// True if `program_id` is SPL Token or SPL Token-2022.
pub fn is_token_program(program_id: &[u8; 32]) -> bool {
    *program_id == TOKEN_PROGRAM_ID || *program_id == TOKEN_2022_PROGRAM_ID
}
