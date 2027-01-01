// SPDX-License-Identifier: Apache-2.0
//! Pipeline strategy adapter for Orca Whirlpools.
//!
//! Supports two explicit operating modes:
//! 1. `AdapterMode::Canonical`: thin adapter over canonical Orca Whirlpools
//!    (`whirLbMiicVdio4qvUfM5KAg6Ct8VwpYzGff3uctyCc`).
//! 2. `AdapterMode::PinnedConfig`: strictly pins `pool.whirlpools_config == expected_config`
//!    along with authority, tick-spacing, fee-rate, protocol-fee-rate, reward-authority,
//!    and optional access-guard checks (compatible with custom `stacc`-controlled
//!    `WhirlpoolsConfig` deployments or Whirlpool-layout fork program IDs).

pub mod stacc_rake;
pub mod constants;
pub mod cpi;
pub mod error;
pub mod math;
pub mod processor;
pub mod state;
pub mod token2022;
pub mod whirlpool_layout;

#[cfg(not(feature = "no-entrypoint"))]
use solana_account_info::AccountInfo;
#[cfg(not(feature = "no-entrypoint"))]
use solana_program_entrypoint::entrypoint;
#[cfg(not(feature = "no-entrypoint"))]
use solana_program_error::ProgramResult;
#[cfg(not(feature = "no-entrypoint"))]
use solana_pubkey::Pubkey;

#[cfg(not(feature = "no-entrypoint"))]
entrypoint!(process_entrypoint);

#[cfg(not(feature = "no-entrypoint"))]
pub fn process_entrypoint(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    instruction_data: &[u8],
) -> ProgramResult {
    processor::process_instruction(program_id, accounts, instruction_data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::constants::*;
    use crate::error::OrcaStrategyError;
    use crate::math::*;
    use crate::state::*;
    use crate::token2022::*;
    use crate::whirlpool_layout::*;
    use pipeline_strategy_interface as psi;
    use sha2::{Digest, Sha256};
    use solana_pubkey::Pubkey;

    fn make_whirlpool_bytes(
        config: [u8; 32],
        tick_spacing: u16,
        fee_tier_index: u16,
        fee_rate: u16,
        protocol_fee_rate: u16,
        liquidity: u128,
        sqrt_price: u128,
        tick_current_index: i32,
        mint_a: [u8; 32],
        mint_b: [u8; 32],
        reward_authority: [u8; 32],
    ) -> Vec<u8> {
        let mut buf = vec![0u8; WHIRLPOOL_LEN];
        buf[0..8].copy_from_slice(&WHIRLPOOL_DISCRIMINATOR);
        buf[8..40].copy_from_slice(&config);
        buf[40] = 255;
        buf[41..43].copy_from_slice(&tick_spacing.to_le_bytes());
        buf[43..45].copy_from_slice(&fee_tier_index.to_le_bytes());
        buf[45..47].copy_from_slice(&fee_rate.to_le_bytes());
        buf[47..49].copy_from_slice(&protocol_fee_rate.to_le_bytes());
        buf[49..65].copy_from_slice(&liquidity.to_le_bytes());
        buf[65..81].copy_from_slice(&sqrt_price.to_le_bytes());
        buf[81..85].copy_from_slice(&tick_current_index.to_le_bytes());
        buf[101..133].copy_from_slice(&mint_a);
        buf[133..165].copy_from_slice(&[3u8; 32]);
        buf[181..213].copy_from_slice(&mint_b);
        buf[213..245].copy_from_slice(&[4u8; 32]);
        buf[333..365].copy_from_slice(&reward_authority);
        buf
    }

    fn make_config_bytes(
        fee_auth: [u8; 32],
        proto_auth: [u8; 32],
        reward_super: [u8; 32],
        default_proto_fee: u16,
    ) -> Vec<u8> {
        let mut buf = vec![0u8; WHIRLPOOLS_CONFIG_LEN];
        buf[0..8].copy_from_slice(&WHIRLPOOLS_CONFIG_DISCRIMINATOR);
        buf[8..40].copy_from_slice(&fee_auth);
        buf[40..72].copy_from_slice(&proto_auth);
        buf[72..104].copy_from_slice(&reward_super);
        buf[104..106].copy_from_slice(&default_proto_fee.to_le_bytes());
        buf
    }

    fn make_fixed_tick_array(
        start_tick_index: i32,
        whirlpool: [u8; 32],
        tick_spacing: u16,
        ticks: &[(i32, i128, u128)],
    ) -> Vec<u8> {
        let mut buf = vec![0u8; FIXED_TICK_ARRAY_LEN];
        buf[0..8].copy_from_slice(&FIXED_TICK_ARRAY_DISCRIMINATOR);
        buf[8..12].copy_from_slice(&start_tick_index.to_le_bytes());
        for &(tick_idx, liq_net, liq_gross) in ticks {
            let offset = ((tick_idx - start_tick_index) / tick_spacing as i32) as usize;
            let base = 12 + offset * FIXED_TICK_LEN;
            buf[base] = 1;
            buf[base + 1..base + 17].copy_from_slice(&liq_net.to_le_bytes());
            buf[base + 17..base + 33].copy_from_slice(&liq_gross.to_le_bytes());
        }
        buf[9956..9988].copy_from_slice(&whirlpool);
        buf
    }

    fn make_dynamic_tick_array(
        start_tick_index: i32,
        whirlpool: [u8; 32],
        tick_spacing: u16,
        ticks: &[(i32, i128, u128)],
    ) -> Vec<u8> {
        let mut bitmap = 0u128;
        let mut map = std::collections::BTreeMap::<usize, (i128, u128)>::new();
        for &(tick_idx, liq_net, liq_gross) in ticks {
            let offset = ((tick_idx - start_tick_index) / tick_spacing as i32) as usize;
            bitmap |= 1u128 << offset;
            map.insert(offset, (liq_net, liq_gross));
        }
        let mut buf = Vec::with_capacity(DYNAMIC_TICK_ARRAY_MIN_LEN + map.len() * DYNAMIC_TICK_DATA_LEN);
        buf.extend_from_slice(&DYNAMIC_TICK_ARRAY_DISCRIMINATOR);
        buf.extend_from_slice(&start_tick_index.to_le_bytes());
        buf.extend_from_slice(&whirlpool);
        buf.extend_from_slice(&bitmap.to_le_bytes());
        for offset in 0..TICK_ARRAY_SIZE_USIZE {
            if let Some(&(liq_net, liq_gross)) = map.get(&offset) {
                buf.push(1);
                buf.extend_from_slice(&liq_net.to_le_bytes());
                buf.extend_from_slice(&liq_gross.to_le_bytes());
                buf.extend_from_slice(&[0u8; 80]); // fee/reward growth outside
            } else {
                buf.push(0);
            }
        }
        buf
    }

    fn make_token2022_mint_with_transfer_fee(
        older_epoch: u64,
        older_max: u64,
        older_bps: u16,
        newer_epoch: u64,
        newer_max: u64,
        newer_bps: u16,
        hook_program: Option<[u8; 32]>,
    ) -> Vec<u8> {
        let mut buf = vec![0u8; TOKEN_2022_TLV_START_OFFSET];
        buf[44] = 6; // decimals
        buf[45] = 1; // initialized
        buf[TOKEN_2022_ACCOUNT_TYPE_OFFSET] = TOKEN_2022_ACCOUNT_TYPE_MINT;
        // TransferFeeConfig TLV (type=1, len=108)
        buf.extend_from_slice(&EXT_TYPE_TRANSFER_FEE_CONFIG.to_le_bytes());
        buf.extend_from_slice(&(TRANSFER_FEE_CONFIG_DATA_LEN as u16).to_le_bytes());
        let mut ext = vec![0u8; TRANSFER_FEE_CONFIG_DATA_LEN];
        ext[72..80].copy_from_slice(&older_epoch.to_le_bytes());
        ext[80..88].copy_from_slice(&older_max.to_le_bytes());
        ext[88..90].copy_from_slice(&older_bps.to_le_bytes());
        ext[90..98].copy_from_slice(&newer_epoch.to_le_bytes());
        ext[98..106].copy_from_slice(&newer_max.to_le_bytes());
        ext[106..108].copy_from_slice(&newer_bps.to_le_bytes());
        buf.extend_from_slice(&ext);
        if let Some(hp) = hook_program {
            buf.extend_from_slice(&EXT_TYPE_TRANSFER_HOOK.to_le_bytes());
            buf.extend_from_slice(&(TRANSFER_HOOK_DATA_LEN as u16).to_le_bytes());
            buf.extend_from_slice(&[0u8; 32]); // authority
            buf.extend_from_slice(&hp);
        }
        buf
    }

    #[test]
    fn constants_and_discriminators_match_verified_addresses() {
        assert_eq!(
            bs58::encode(CANONICAL_WHIRLPOOL_PROGRAM_ID).into_string(),
            "whirLbMiicVdio4qvUfM5KAg6Ct8VwpYzGff3uctyCc"
        );
        assert_eq!(
            bs58::encode(CANONICAL_MAINNET_CONFIG).into_string(),
            "2LecshUwdy9xi7meFgHtFJQNSKk4KdTrcpvaB56dP2NQ"
        );
        assert_eq!(
            bs58::encode(TOKEN_PROGRAM_ID).into_string(),
            "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA"
        );
        assert_eq!(
            bs58::encode(TOKEN_2022_PROGRAM_ID).into_string(),
            "TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb"
        );
        assert_eq!(
            bs58::encode(ASSOCIATED_TOKEN_PROGRAM_ID).into_string(),
            "ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL"
        );
        assert_eq!(
            bs58::encode(MEMO_PROGRAM_ID).into_string(),
            "MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr"
        );
        assert_eq!(ORCA_MARKET_DISCRIMINATOR, compute_market_discriminator());
        assert_eq!(
            ORCA_SWAP_V2_DISCRIMINATOR,
            Sha256::digest(b"global:swap_v2")[..8]
        );
        assert_eq!(
            WHIRLPOOL_DISCRIMINATOR,
            Sha256::digest(b"account:Whirlpool")[..8]
        );
        assert_eq!(
            WHIRLPOOLS_CONFIG_DISCRIMINATOR,
            Sha256::digest(b"account:WhirlpoolsConfig")[..8]
        );
        assert_eq!(
            FIXED_TICK_ARRAY_DISCRIMINATOR,
            Sha256::digest(b"account:TickArray")[..8]
        );
        assert_eq!(
            DYNAMIC_TICK_ARRAY_DISCRIMINATOR,
            Sha256::digest(b"account:DynamicTickArray")[..8]
        );
    }

    #[test]
    fn tick_math_round_trip_and_bounds() {
        assert_eq!(sqrt_price_from_tick_index(0).unwrap(), 1u128 << 64);
        assert_eq!(
            sqrt_price_from_tick_index(MIN_TICK_INDEX).unwrap(),
            MIN_SQRT_PRICE_X64
        );
        assert_eq!(
            sqrt_price_from_tick_index(MAX_TICK_INDEX).unwrap(),
            MAX_SQRT_PRICE_X64
        );
        for tick in [
            MIN_TICK_INDEX,
            -250_000,
            -44_363,
            -11_264,
            -1,
            0,
            1,
            64,
            12_345,
            250_000,
            MAX_TICK_INDEX,
        ] {
            let sp = sqrt_price_from_tick_index(tick).unwrap();
            let recovered = tick_index_from_sqrt_price(sp).unwrap();
            assert_eq!(recovered, tick, "round-trip failed for tick {tick}");
        }
        assert_eq!(
            sqrt_price_from_tick_index(MIN_TICK_INDEX - 1),
            Err(OrcaStrategyError::SqrtPriceOutOfBounds)
        );
        assert_eq!(
            sqrt_price_from_tick_index(MAX_TICK_INDEX + 1),
            Err(OrcaStrategyError::SqrtPriceOutOfBounds)
        );
        assert_eq!(
            tick_index_from_sqrt_price(MIN_SQRT_PRICE_X64 - 1),
            Err(OrcaStrategyError::SqrtPriceOutOfBounds)
        );
        assert_eq!(
            tick_index_from_sqrt_price(MAX_SQRT_PRICE_X64 + 1),
            Err(OrcaStrategyError::SqrtPriceOutOfBounds)
        );
    }

    #[test]
    fn u256_arithmetic_and_overflow_guards() {
        let a = u128::MAX;
        let b = 2u128;
        let prod = U256::mul_u128(a, b);
        assert_eq!(prod.div_rem(&U256::from_u128(2)).unwrap().0.try_into_u128().unwrap(), a);
        assert!(prod.try_into_u128().is_err());
        assert_eq!(
            checked_mul_div(100, 3, 2).unwrap(),
            150
        );
        assert_eq!(
            checked_mul_div_round_up(100, 1, 3).unwrap(),
            34
        );
        assert_eq!(
            checked_mul_div(10, 1, 0),
            Err(OrcaStrategyError::DivideByZero)
        );
        assert_eq!(
            checked_mul_div(u128::MAX, u128::MAX, 1),
            Err(OrcaStrategyError::MathOverflow)
        );
    }

    #[test]
    fn q64_swap_step_exact_in_and_exact_out_with_fee_rounding() {
        let sp = 1u128 << 64; // price = 1.0
        let target_down = sqrt_price_from_tick_index(-128).unwrap();
        let target_up = sqrt_price_from_tick_index(128).unwrap();
        let liquidity = 1_000_000_000u128;
        let fee_rate = 3_000u32; // 30 bps (0.30%)

        // ExactIn a_to_b
        let step_in = compute_swap_step(
            1_000_000,
            fee_rate,
            liquidity,
            sp,
            target_down,
            true,
            true,
        )
        .unwrap();
        assert_eq!(step_in.amount_in + step_in.fee_amount, 1_000_000);
        assert!(step_in.fee_amount >= 3_000);
        assert!(step_in.amount_out > 0 && step_in.amount_out < 1_000_000);
        assert!(step_in.next_price < sp && step_in.next_price >= target_down);

        // ExactOut b_to_a
        let step_out = compute_swap_step(
            500_000,
            fee_rate,
            liquidity,
            sp,
            target_up,
            false,
            false,
        )
        .unwrap();
        assert_eq!(step_out.amount_out, 500_000);
        assert!(step_out.fee_amount > 0);
        assert!(step_out.amount_in > 500_000);
        assert!(step_out.next_price > sp && step_out.next_price <= target_up);

        // Fee rate >= 1_000_000 rejected
        assert_eq!(
            compute_swap_step(100, FEE_RATE_MUL_VALUE as u32, liquidity, sp, target_down, true, true),
            Err(OrcaStrategyError::FeeRateOutOfBounds)
        );
    }

    #[test]
    fn multi_tick_array_swap_crosses_fixed_and_dynamic_arrays_identically() {
        let wp = [9u8; 32];
        let ts = 64u16;
        let liq = 10_000_000u128;
        let sp = 1u128 << 64; // tick 0
        // Array 0 covers [0, 5632), initialize upper tick 64 with -liq/2 so crossing drops liquidity in half.
        let fixed_bytes = make_fixed_tick_array(0, wp, ts, &[(64, -(liq as i128 / 2), liq / 2)]);
        let dyn_bytes = make_dynamic_tick_array(0, wp, ts, &[(64, -(liq as i128 / 2), liq / 2)]);
        let arr_fixed = TickArrayView::decode_and_verify(
            &fixed_bytes,
            &CANONICAL_WHIRLPOOL_PROGRAM_ID,
            &CANONICAL_WHIRLPOOL_PROGRAM_ID,
            &wp,
            ts,
        )
        .unwrap();
        let arr_dyn = TickArrayView::decode_and_verify(
            &dyn_bytes,
            &CANONICAL_WHIRLPOOL_PROGRAM_ID,
            &CANONICAL_WHIRLPOOL_PROGRAM_ID,
            &wp,
            ts,
        )
        .unwrap();

        let q_fixed = quote_whirlpool_swap(
            liq,
            sp,
            0,
            ts,
            3_000,
            &[arr_fixed.clone()],
            100_000,
            0,
            true,
            false,
        )
        .unwrap();
        let q_dyn = quote_whirlpool_swap(
            liq,
            sp,
            0,
            ts,
            3_000,
            &[arr_dyn],
            100_000,
            0,
            true,
            false,
        )
        .unwrap();
        assert_eq!(q_fixed, q_dyn);
        assert!(q_fixed.next_tick_index >= 64);
        assert_eq!(q_fixed.next_liquidity, liq / 2);

        // ExactOut round-trip consistency check (a_to_b crossing from tick 0 into negative array).
        let neg_bytes = make_fixed_tick_array(-(TICK_ARRAY_SIZE * ts as i32), wp, ts, &[]);
        let arr_neg = TickArrayView::decode_and_verify(
            &neg_bytes,
            &CANONICAL_WHIRLPOOL_PROGRAM_ID,
            &CANONICAL_WHIRLPOOL_PROGRAM_ID,
            &wp,
            ts,
        )
        .unwrap();
        let q_in = quote_whirlpool_swap(
            liq,
            sp,
            0,
            ts,
            3_000,
            &[arr_fixed.clone(), arr_neg.clone()],
            20_000,
            0,
            true,
            true,
        )
        .unwrap();
        let q_out = quote_whirlpool_swap(
            liq,
            sp,
            0,
            ts,
            3_000,
            &[arr_fixed, arr_neg],
            q_in.amount_out,
            0,
            false,
            true,
        )
        .unwrap();
        assert!(q_out.amount_in <= q_in.amount_in + 2 && q_out.amount_in + 2 >= q_in.amount_in);
    }

    #[test]
    fn zero_liquidity_slippage_and_direction_guards() {
        let wp = [7u8; 32];
        let empty = make_fixed_tick_array(0, wp, 64, &[]);
        let view = TickArrayView::decode_and_verify(
            &empty,
            &CANONICAL_WHIRLPOOL_PROGRAM_ID,
            &CANONICAL_WHIRLPOOL_PROGRAM_ID,
            &wp,
            64,
        )
        .unwrap();
        let sp = 1u128 << 64;

        // Zero liquidity pool refuses trade.
        assert_eq!(
            quote_whirlpool_swap(0, sp, 0, 64, 3_000, &[view.clone()], 1_000, 0, true, true),
            Err(OrcaStrategyError::ZeroLiquidity)
        );
        // Zero tradable amount refused.
        assert_eq!(
            quote_whirlpool_swap(1_000_000, sp, 0, 64, 3_000, &[view.clone()], 0, 0, true, true),
            Err(OrcaStrategyError::ZeroTradableAmount)
        );
        // Wrong sqrt_price_limit direction refused.
        assert_eq!(
            quote_whirlpool_swap(
                1_000_000,
                sp,
                0,
                64,
                3_000,
                &[view.clone()],
                1_000,
                sp + 1,
                true,
                true
            ),
            Err(OrcaStrategyError::InvalidSqrtPriceLimitDirection)
        );
        // ExactOut beyond available liquidity fails with InsufficientLiquidity.
        assert_eq!(
            quote_whirlpool_swap(
                1_000,
                sp,
                0,
                64,
                3_000,
                &[view],
                u64::MAX / 2,
                0,
                false,
                true
            ),
            Err(OrcaStrategyError::InsufficientLiquidity)
        );
    }

    #[test]
    fn tick_array_pda_matches_orca_reference_test() {
        let wp_prog = Pubkey::new_from_array(CANONICAL_WHIRLPOOL_PROGRAM_ID);
        let wp = Pubkey::from_str_const("HJPjoWUrhoZzkNfRpHuieeFk9WcZWjwy6PBjZ81ngndJ");
        let pdas = processor::expected_tick_array_pdas(&wp_prog, &wp, -11_264, 64, true).unwrap();
        assert_eq!(pdas[0].0, -11_264);
        assert_eq!(
            pdas[0].1.to_string(),
            "81T5kNuPRkyVzhwbe2RpKR7wmQpGJ7RBkGPdTqyfa5vq"
        );
        // Negative left-edge array rule from Orca Tick::check_is_valid_start_tick.
        assert!(check_is_valid_start_tick(-444_928, 64));
        assert!(!check_is_valid_start_tick(444_928, 64));
    }

    #[test]
    fn tick_array_rejects_wrong_owner_discriminator_and_whirlpool() {
        let wp = [1u8; 32];
        let other_wp = [2u8; 32];
        let valid = make_fixed_tick_array(0, wp, 64, &[]);
        assert_eq!(
            TickArrayView::decode_and_verify(
                &valid,
                &[9u8; 32],
                &CANONICAL_WHIRLPOOL_PROGRAM_ID,
                &wp,
                64
            )
            .unwrap_err(),
            OrcaStrategyError::WrongProgramOwner
        );
        assert_eq!(
            TickArrayView::decode_and_verify(
                &valid,
                &CANONICAL_WHIRLPOOL_PROGRAM_ID,
                &CANONICAL_WHIRLPOOL_PROGRAM_ID,
                &other_wp,
                64
            )
            .unwrap_err(),
            OrcaStrategyError::TickArrayWhirlpoolMismatch
        );
        let mut bad_disc = valid.clone();
        bad_disc[0] ^= 0xff;
        assert_eq!(
            TickArrayView::decode_and_verify(
                &bad_disc,
                &CANONICAL_WHIRLPOOL_PROGRAM_ID,
                &CANONICAL_WHIRLPOOL_PROGRAM_ID,
                &wp,
                64
            )
            .unwrap_err(),
            OrcaStrategyError::InvalidTickArrayLayout
        );
        let mut bad_start = make_fixed_tick_array(32, wp, 64, &[]);
        bad_start[9956..9988].copy_from_slice(&wp);
        assert_eq!(
            TickArrayView::decode_and_verify(
                &bad_start,
                &CANONICAL_WHIRLPOOL_PROGRAM_ID,
                &CANONICAL_WHIRLPOOL_PROGRAM_ID,
                &wp,
                64
            )
            .unwrap_err(),
            OrcaStrategyError::InvalidStartTick
        );
    }

    #[test]
    fn whirlpools_config_pinning_and_bounds_enforcement() {
        let stacc_cfg = [10u8; 32];
        let rogue_cfg = [11u8; 32];
        let custom_prog = [20u8; 32];
        let stacc_auth = [30u8; 32];
        let rogue_auth = [31u8; 32];
        let reward_auth = [40u8; 32];
        let mint_a = [1u8; 32];
        let mint_b = [2u8; 32];

        let policy = ConfigPolicy {
            expected_config: stacc_cfg,
            expected_whirlpool_program: custom_prog,
            expected_fee_authority: Some(stacc_auth),
            expected_protocol_fee_authority: Some(stacc_auth),
            expected_reward_super_authority: Some(stacc_auth),
            expected_reward_authority: Some(reward_auth),
            min_tick_spacing: 8,
            max_tick_spacing: 128,
            max_fee_rate: 10_000, // 1.00%
            max_protocol_fee_rate: 2_000,
            access_guard: Some([50u8; 32]),
        };

        let good_pool_bytes = make_whirlpool_bytes(
            stacc_cfg, 64, 64, 3_000, 1_000, 1_000_000, 1u128 << 64, 0, mint_a, mint_b, reward_auth,
        );
        let good_pool = WhirlpoolAccount::decode(&good_pool_bytes).unwrap();
        let good_cfg = WhirlpoolsConfigAccount::decode(&make_config_bytes(
            stacc_auth, stacc_auth, stacc_auth, 1_000,
        ))
        .unwrap();

        // Happy path passes.
        assert!(verify_pool_against_policy(
            AdapterMode::PinnedConfig,
            &policy,
            &custom_prog,
            &good_pool,
            Some((&stacc_cfg, &custom_prog, &good_cfg)),
        )
        .is_ok());

        // Mismatched config rejected.
        let mut rogue_pool = good_pool.clone();
        rogue_pool.whirlpools_config = rogue_cfg;
        assert_eq!(
            verify_pool_against_policy(
                AdapterMode::PinnedConfig,
                &policy,
                &custom_prog,
                &rogue_pool,
                Some((&rogue_cfg, &custom_prog, &good_cfg)),
            ),
            Err(OrcaStrategyError::ConfigMismatch)
        );

        // Wrong owner program rejected.
        assert_eq!(
            verify_pool_against_policy(
                AdapterMode::PinnedConfig,
                &policy,
                &CANONICAL_WHIRLPOOL_PROGRAM_ID,
                &good_pool,
                Some((&stacc_cfg, &custom_prog, &good_cfg)),
            ),
            Err(OrcaStrategyError::WrongProgramOwner)
        );

        // Wrong config fee_authority rejected.
        let bad_cfg = WhirlpoolsConfigAccount::decode(&make_config_bytes(
            rogue_auth, stacc_auth, stacc_auth, 1_000,
        ))
        .unwrap();
        assert_eq!(
            verify_pool_against_policy(
                AdapterMode::PinnedConfig,
                &policy,
                &custom_prog,
                &good_pool,
                Some((&stacc_cfg, &custom_prog, &bad_cfg)),
            ),
            Err(OrcaStrategyError::ConfigAuthorityMismatch)
        );

        // Wrong reward authority rejected.
        let mut bad_reward_pool = good_pool.clone();
        bad_reward_pool.reward_authority = rogue_auth;
        assert_eq!(
            verify_pool_against_policy(
                AdapterMode::PinnedConfig,
                &policy,
                &custom_prog,
                &bad_reward_pool,
                Some((&stacc_cfg, &custom_prog, &good_cfg)),
            ),
            Err(OrcaStrategyError::RewardAuthorityMismatch)
        );

        // Tick-spacing and fee-tier bound rejections.
        let mut bad_ts = good_pool.clone();
        bad_ts.tick_spacing = 4;
        bad_ts.fee_tier_index = 4;
        assert_eq!(
            verify_pool_against_policy(
                AdapterMode::PinnedConfig,
                &policy,
                &custom_prog,
                &bad_ts,
                Some((&stacc_cfg, &custom_prog, &good_cfg)),
            ),
            Err(OrcaStrategyError::TickSpacingOutOfBounds)
        );
        let mut bad_fee = good_pool.clone();
        bad_fee.fee_rate = 10_001;
        assert_eq!(
            verify_pool_against_policy(
                AdapterMode::PinnedConfig,
                &policy,
                &custom_prog,
                &bad_fee,
                Some((&stacc_cfg, &custom_prog, &good_cfg)),
            ),
            Err(OrcaStrategyError::FeeRateOutOfBounds)
        );
        let mut bad_pfee = good_pool.clone();
        bad_pfee.protocol_fee_rate = 2_001;
        assert_eq!(
            verify_pool_against_policy(
                AdapterMode::PinnedConfig,
                &policy,
                &custom_prog,
                &bad_pfee,
                Some((&stacc_cfg, &custom_prog, &good_cfg)),
            ),
            Err(OrcaStrategyError::ProtocolFeeRateOutOfBounds)
        );

        // Adaptive fee pool rejected cleanly (prevents quote/swap divergence).
        let mut adaptive = good_pool.clone();
        adaptive.fee_tier_index = 128; // != tick_spacing (64)
        assert_eq!(
            verify_pool_against_policy(
                AdapterMode::PinnedConfig,
                &policy,
                &custom_prog,
                &adaptive,
                Some((&stacc_cfg, &custom_prog, &good_cfg)),
            ),
            Err(OrcaStrategyError::UnsupportedAdaptiveFeePool)
        );

        // Canonical mode rejects non-canonical program ID.
        let mut bad_canon = ConfigPolicy::canonical_unpinned();
        bad_canon.expected_whirlpool_program = custom_prog;
        assert_eq!(
            bad_canon.validate(AdapterMode::Canonical),
            Err(OrcaStrategyError::CanonicalProgramMismatch)
        );

        // Policy digest differs for canonical vs pinned (prevents PDA squatting).
        let canon = InitParams {
            mode: AdapterMode::Canonical,
            policy: ConfigPolicy::canonical_unpinned(),
        };
        let pinned = InitParams {
            mode: AdapterMode::PinnedConfig,
            policy,
        };
        assert_ne!(canon.policy_digest(), pinned.policy_digest());
    }

    #[test]
    fn stacc_1bp_protocol_fee_tier_and_partial_role_config_pinning() {
        let cfg_addr = [77u8; 32];
        let fee_auth = [88u8; 32];
        let other_super = [99u8; 32];
        let policy = ConfigPolicy {
            expected_config: cfg_addr,
            expected_whirlpool_program: CANONICAL_WHIRLPOOL_PROGRAM_ID,
            expected_fee_authority: Some(fee_auth),
            expected_protocol_fee_authority: Some(fee_auth),
            expected_reward_super_authority: None, // mirrors the 15 partial-role configs
            expected_reward_authority: None,
            min_tick_spacing: 1,
            max_tick_spacing: 128,
            max_fee_rate: 10_000,
            max_protocol_fee_rate: STACC_TARGET_PROTOCOL_FEE_RATE, // 1 bp of LP fee
            access_guard: None,
        };
        let cfg = WhirlpoolsConfigAccount::decode(&make_config_bytes(
            fee_auth,
            fee_auth,
            other_super,
            STACC_TARGET_PROTOCOL_FEE_RATE,
        ))
        .unwrap();
        let pool_1bp = WhirlpoolAccount::decode(&make_whirlpool_bytes(
            cfg_addr,
            1,
            1,
            100, // 1 bp LP fee
            STACC_TARGET_PROTOCOL_FEE_RATE,
            5_000_000,
            1u128 << 64,
            0,
            [1u8; 32],
            [2u8; 32],
            other_super,
        ))
        .unwrap();
        assert!(verify_pool_against_policy(
            AdapterMode::PinnedConfig,
            &policy,
            &CANONICAL_WHIRLPOOL_PROGRAM_ID,
            &pool_1bp,
            Some((&cfg_addr, &CANONICAL_WHIRLPOOL_PROGRAM_ID, &cfg)),
        )
        .is_ok());
        // Legacy 2500 bp (25% of LP fee) rejected under 1-bp pinned policy.
        let mut legacy_2500 = pool_1bp.clone();
        legacy_2500.protocol_fee_rate = 2_500;
        assert_eq!(
            verify_pool_against_policy(
                AdapterMode::PinnedConfig,
                &policy,
                &CANONICAL_WHIRLPOOL_PROGRAM_ID,
                &legacy_2500,
                Some((&cfg_addr, &CANONICAL_WHIRLPOOL_PROGRAM_ID, &cfg)),
            ),
            Err(OrcaStrategyError::ProtocolFeeRateOutOfBounds)
        );
    }

    #[test]
    fn token2022_transfer_fee_and_hook_detection() {
        let mint = make_token2022_mint_with_transfer_fee(10, 5_000, 100, 20, 1_000, 250, None);
        let f_old = parse_transfer_fee_for_epoch(&mint, &TOKEN_2022_PROGRAM_ID, 15)
            .unwrap()
            .unwrap();
        assert_eq!(f_old.transfer_fee_basis_points, 100);
        let f_new = parse_transfer_fee_for_epoch(&mint, &TOKEN_2022_PROGRAM_ID, 20)
            .unwrap()
            .unwrap();
        assert_eq!(f_new.transfer_fee_basis_points, 250);
        assert_eq!(f_new.maximum_fee, 1_000);

        // Excluded & included round-trip with cap.
        let (net, fee) = f_new.calculate_fee_excluded(10_000).unwrap();
        assert_eq!((net, fee), (9_750, 250));
        let (gross, inv_fee) = f_new.calculate_fee_included(9_750).unwrap();
        assert_eq!((gross, inv_fee), (10_000, 250));
        let (capped_net, capped_fee) = f_new.calculate_fee_excluded(1_000_000).unwrap();
        assert_eq!((capped_net, capped_fee), (999_000, 1_000));

        // 100% transfer fee edge case (Orca maximum_fee fix).
        let hundred_pct = TransferFeeParams {
            epoch: 0,
            maximum_fee: 500,
            transfer_fee_basis_points: MAX_TRANSFER_FEE_BPS,
        };
        assert_eq!(hundred_pct.calculate_fee_included(1_000).unwrap(), (1_500, 500));

        // Active transfer hook detection.
        let hooked = make_token2022_mint_with_transfer_fee(0, 0, 0, 0, 0, 0, Some([42u8; 32]));
        assert_eq!(
            detect_active_transfer_hook(&hooked, &TOKEN_2022_PROGRAM_ID).unwrap(),
            Some([42u8; 32])
        );
        assert_eq!(
            detect_active_transfer_hook(&mint, &TOKEN_2022_PROGRAM_ID).unwrap(),
            None
        );
        assert_eq!(
            parse_transfer_fee_for_epoch(&mint, &TOKEN_PROGRAM_ID, 20).unwrap(),
            None
        );
    }

    #[test]
    fn state_and_extra_borsh_round_trip_and_unknown_disc_rejected() {
        let policy = ConfigPolicy::canonical_unpinned();
        let digest = policy.digest();
        let init = InitParams {
            mode: AdapterMode::Canonical,
            policy: policy.clone(),
        };
        let encoded = borsh::to_vec(&init).unwrap();
        assert_eq!(InitParams::decode(&encoded).unwrap(), init);

        let extra = OrcaSwapExtra {
            sqrt_price_limit: 1u128 << 64,
        };
        assert_eq!(OrcaSwapExtra::decode(&[]).unwrap().sqrt_price_limit, 0);
        assert_eq!(
            OrcaSwapExtra::decode(&borsh::to_vec(&extra).unwrap()).unwrap(),
            extra
        );

        let state = OrcaMarketState {
            mode: AdapterMode::Canonical,
            whirlpool: [1u8; 32],
            whirlpool_program: CANONICAL_WHIRLPOOL_PROGRAM_ID,
            whirlpools_config: CANONICAL_MAINNET_CONFIG,
            mint_a: [2u8; 32],
            mint_b: [3u8; 32],
            orca_vault_a: [4u8; 32],
            orca_vault_b: [5u8; 32],
            adapter_vault_a: [6u8; 32],
            adapter_vault_b: [7u8; 32],
            token_program_a: TOKEN_PROGRAM_ID,
            token_program_b: TOKEN_2022_PROGRAM_ID,
            tick_spacing: 64,
            fee_tier_index: 64,
            market_signer: [8u8; 32],
            dust_a: 12,
            dust_b: 34,
            policy,
            policy_digest: digest,
            bump: 254,
        };
        let raw = state.serialize_with_discriminator();
        assert_eq!(
            OrcaMarketState::deserialize_with_discriminator(&raw).unwrap(),
            state
        );
        let mut corrupted = raw.clone();
        corrupted[0] ^= 1;
        assert_eq!(
            OrcaMarketState::deserialize_with_discriminator(&corrupted).unwrap_err(),
            OrcaStrategyError::InvalidMarketDiscriminator
        );

        // Unknown discriminator rejected cleanly by dispatcher.
        let pid = Pubkey::new_from_array([99u8; 32]);
        assert_eq!(
            processor::process_instruction(&pid, &[], &[0u8; 8]),
            Err(solana_program_error::ProgramError::InvalidInstructionData)
        );
        // Verify pipeline-strategy-interface discriminator compatibility.
        let req = psi::ResolveRequest {
            trade: psi::TradeRequest {
                mode: psi::TradeMode::ExactIn,
                input_index: 0,
                output_index: 1,
                amount: 1000,
                trader: None,
                extra: vec![],
            },
            round: 0,
        };
        let wire = psi::instruction_data(psi::discriminator::RESOLVE_ACCOUNTS, &req);
        assert_eq!(
            psi::parse_instruction::<psi::ResolveRequest>(
                psi::discriminator::RESOLVE_ACCOUNTS,
                &wire
            ),
            Some(req)
        );
    }
}
