// SPDX-License-Identifier: Apache-2.0
//! Zero-unsafe bounds-checked parsers and validators for Orca Whirlpool accounts.
//!
//! Layouts match `programs/whirlpool/src/state/{whirlpool,config,fee_tier,tick,fixed_tick_array,dynamic_tick_array}.rs`.

use crate::constants::{
    DYNAMIC_TICK_ARRAY_DISCRIMINATOR, DYNAMIC_TICK_ARRAY_MIN_LEN, DYNAMIC_TICK_DATA_LEN,
    DYNAMIC_TICK_INIT_LEN, FEE_TIER_DISCRIMINATOR, FEE_TIER_LEN, FIXED_TICK_ARRAY_DISCRIMINATOR,
    FIXED_TICK_ARRAY_LEN, FIXED_TICK_LEN, MAX_TICK_INDEX, MIN_SQRT_PRICE_X64, MIN_TICK_INDEX,
    MAX_SQRT_PRICE_X64, TICK_ARRAY_SIZE, TICK_ARRAY_SIZE_USIZE, WHIRLPOOLS_CONFIG_DISCRIMINATOR,
    WHIRLPOOLS_CONFIG_LEN, WHIRLPOOL_DISCRIMINATOR, WHIRLPOOL_LEN,
};
use crate::error::OrcaStrategyError;
use crate::state::{AdapterMode, ConfigPolicy};

fn read_u16_le(data: &[u8], offset: usize) -> Result<u16, OrcaStrategyError> {
    let bytes: [u8; 2] = data
        .get(offset..offset + 2)
        .and_then(|s| s.try_into().ok())
        .ok_or(OrcaStrategyError::InvalidWhirlpoolLayout)?;
    Ok(u16::from_le_bytes(bytes))
}

fn read_i32_le(data: &[u8], offset: usize) -> Result<i32, OrcaStrategyError> {
    let bytes: [u8; 4] = data
        .get(offset..offset + 4)
        .and_then(|s| s.try_into().ok())
        .ok_or(OrcaStrategyError::InvalidTickArrayLayout)?;
    Ok(i32::from_le_bytes(bytes))
}

fn read_u128_le(data: &[u8], offset: usize) -> Result<u128, OrcaStrategyError> {
    let bytes: [u8; 16] = data
        .get(offset..offset + 16)
        .and_then(|s| s.try_into().ok())
        .ok_or(OrcaStrategyError::InvalidWhirlpoolLayout)?;
    Ok(u128::from_le_bytes(bytes))
}

fn read_i128_le(data: &[u8], offset: usize) -> Result<i128, OrcaStrategyError> {
    let bytes: [u8; 16] = data
        .get(offset..offset + 16)
        .and_then(|s| s.try_into().ok())
        .ok_or(OrcaStrategyError::InvalidTickArrayLayout)?;
    Ok(i128::from_le_bytes(bytes))
}

fn read_pubkey(data: &[u8], offset: usize) -> Result<[u8; 32], OrcaStrategyError> {
    data.get(offset..offset + 32)
        .and_then(|s| s.try_into().ok())
        .ok_or(OrcaStrategyError::InvalidWhirlpoolLayout)
}

/// Decoded subset of Orca's `Whirlpool` account needed for verification and quoting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WhirlpoolAccount {
    pub whirlpools_config: [u8; 32],
    pub bump: u8,
    pub tick_spacing: u16,
    pub fee_tier_index: u16,
    pub fee_rate: u16,
    pub protocol_fee_rate: u16,
    pub liquidity: u128,
    pub sqrt_price: u128,
    pub tick_current_index: i32,
    pub token_mint_a: [u8; 32],
    pub token_vault_a: [u8; 32],
    pub token_mint_b: [u8; 32],
    pub token_vault_b: [u8; 32],
    /// Stored in `reward_infos[0].extension` (offset `269 + 64 = 333`).
    pub reward_authority: [u8; 32],
}

impl WhirlpoolAccount {
    pub fn decode(data: &[u8]) -> Result<Self, OrcaStrategyError> {
        if data.len() < WHIRLPOOL_LEN {
            return Err(OrcaStrategyError::InvalidWhirlpoolLayout);
        }
        if data[0..8] != WHIRLPOOL_DISCRIMINATOR {
            return Err(OrcaStrategyError::InvalidWhirlpoolLayout);
        }
        let whirlpools_config = read_pubkey(data, 8)?;
        let bump = data[40];
        let tick_spacing = read_u16_le(data, 41)?;
        let fee_tier_index = read_u16_le(data, 43)?;
        let fee_rate = read_u16_le(data, 45)?;
        let protocol_fee_rate = read_u16_le(data, 47)?;
        let liquidity = read_u128_le(data, 49)?;
        let sqrt_price = read_u128_le(data, 65)?;
        let tick_current_index = read_i32_le(data, 81)
            .map_err(|_| OrcaStrategyError::InvalidWhirlpoolLayout)?;
        // protocol_fee_owed_a: 85..93, protocol_fee_owed_b: 93..101
        let token_mint_a = read_pubkey(data, 101)?;
        let token_vault_a = read_pubkey(data, 133)?;
        // fee_growth_global_a: 165..181
        let token_mint_b = read_pubkey(data, 181)?;
        let token_vault_b = read_pubkey(data, 213)?;
        // fee_growth_global_b: 245..261, reward_last_updated_timestamp: 261..269
        // reward_infos[0]: mint(269..301), vault(301..333), extension(333..365)
        let reward_authority = read_pubkey(data, 333)?;

        if tick_spacing == 0 {
            return Err(OrcaStrategyError::InvalidTickSpacing);
        }
        if !(MIN_SQRT_PRICE_X64..=MAX_SQRT_PRICE_X64).contains(&sqrt_price) {
            return Err(OrcaStrategyError::SqrtPriceOutOfBounds);
        }
        if !(MIN_TICK_INDEX..=MAX_TICK_INDEX).contains(&tick_current_index) {
            return Err(OrcaStrategyError::InvalidWhirlpoolLayout);
        }
        if token_mint_a >= token_mint_b {
            return Err(OrcaStrategyError::WrongMintOrder);
        }

        Ok(Self {
            whirlpools_config,
            bump,
            tick_spacing,
            fee_tier_index,
            fee_rate,
            protocol_fee_rate,
            liquidity,
            sqrt_price,
            tick_current_index,
            token_mint_a,
            token_vault_a,
            token_mint_b,
            token_vault_b,
            reward_authority,
        })
    }

    pub fn is_adaptive_fee_pool(&self) -> bool {
        self.fee_tier_index != self.tick_spacing
    }
}

/// Decoded Orca `WhirlpoolsConfig` account (108 bytes).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WhirlpoolsConfigAccount {
    pub fee_authority: [u8; 32],
    pub collect_protocol_fees_authority: [u8; 32],
    pub reward_emissions_super_authority: [u8; 32],
    pub default_protocol_fee_rate: u16,
    pub feature_flags: u16,
}

impl WhirlpoolsConfigAccount {
    pub fn decode(data: &[u8]) -> Result<Self, OrcaStrategyError> {
        if data.len() < WHIRLPOOLS_CONFIG_LEN {
            return Err(OrcaStrategyError::InvalidConfigLayout);
        }
        if data[0..8] != WHIRLPOOLS_CONFIG_DISCRIMINATOR {
            return Err(OrcaStrategyError::InvalidConfigLayout);
        }
        Ok(Self {
            fee_authority: read_pubkey(data, 8)
                .map_err(|_| OrcaStrategyError::InvalidConfigLayout)?,
            collect_protocol_fees_authority: read_pubkey(data, 40)
                .map_err(|_| OrcaStrategyError::InvalidConfigLayout)?,
            reward_emissions_super_authority: read_pubkey(data, 72)
                .map_err(|_| OrcaStrategyError::InvalidConfigLayout)?,
            default_protocol_fee_rate: read_u16_le(data, 104)
                .map_err(|_| OrcaStrategyError::InvalidConfigLayout)?,
            feature_flags: read_u16_le(data, 106)
                .map_err(|_| OrcaStrategyError::InvalidConfigLayout)?,
        })
    }
}

/// Decoded Orca `FeeTier` account (44 bytes).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FeeTierAccount {
    pub whirlpools_config: [u8; 32],
    pub tick_spacing: u16,
    pub default_fee_rate: u16,
}

impl FeeTierAccount {
    pub fn decode(data: &[u8]) -> Result<Self, OrcaStrategyError> {
        if data.len() < FEE_TIER_LEN {
            return Err(OrcaStrategyError::InvalidConfigLayout);
        }
        if data[0..8] != FEE_TIER_DISCRIMINATOR {
            return Err(OrcaStrategyError::InvalidConfigLayout);
        }
        let tick_spacing = read_u16_le(data, 40)
            .map_err(|_| OrcaStrategyError::InvalidConfigLayout)?;
        if tick_spacing == 0 {
            return Err(OrcaStrategyError::InvalidTickSpacing);
        }
        Ok(Self {
            whirlpools_config: read_pubkey(data, 8)
                .map_err(|_| OrcaStrategyError::InvalidConfigLayout)?,
            tick_spacing,
            default_fee_rate: read_u16_le(data, 42)
                .map_err(|_| OrcaStrategyError::InvalidConfigLayout)?,
        })
    }
}

/// Enforces `ConfigPolicy` against live `Whirlpool` and optional `WhirlpoolsConfig` accounts.
pub fn verify_pool_against_policy(
    mode: AdapterMode,
    policy: &ConfigPolicy,
    pool_owner: &[u8; 32],
    pool: &WhirlpoolAccount,
    config_info: Option<(&[u8; 32], &[u8; 32], &WhirlpoolsConfigAccount)>,
) -> Result<(), OrcaStrategyError> {
    policy.validate(mode)?;

    if *pool_owner != policy.expected_whirlpool_program {
        return Err(OrcaStrategyError::WrongProgramOwner);
    }

    if pool.is_adaptive_fee_pool() {
        return Err(OrcaStrategyError::UnsupportedAdaptiveFeePool);
    }

    if pool.tick_spacing < policy.min_tick_spacing
        || pool.tick_spacing > policy.max_tick_spacing
    {
        return Err(OrcaStrategyError::TickSpacingOutOfBounds);
    }

    if pool.fee_rate > policy.max_fee_rate {
        return Err(OrcaStrategyError::FeeRateOutOfBounds);
    }

    if pool.protocol_fee_rate > policy.max_protocol_fee_rate {
        return Err(OrcaStrategyError::ProtocolFeeRateOutOfBounds);
    }

    if policy.pins_config(mode) && pool.whirlpools_config != policy.expected_config {
        return Err(OrcaStrategyError::ConfigMismatch);
    }

    if let Some(expected_reward_auth) = policy.expected_reward_authority {
        if pool.reward_authority != expected_reward_auth {
            return Err(OrcaStrategyError::RewardAuthorityMismatch);
        }
    }

    let needs_config_account = policy.pins_config(mode)
        || policy.expected_fee_authority.is_some()
        || policy.expected_protocol_fee_authority.is_some()
        || policy.expected_reward_super_authority.is_some();

    if needs_config_account {
        let (cfg_key, cfg_owner, cfg) = config_info.ok_or(OrcaStrategyError::ConfigMismatch)?;
        if *cfg_owner != policy.expected_whirlpool_program {
            return Err(OrcaStrategyError::WrongProgramOwner);
        }
        if *cfg_key != pool.whirlpools_config {
            return Err(OrcaStrategyError::ConfigMismatch);
        }
        if let Some(expected) = policy.expected_fee_authority {
            if cfg.fee_authority != expected {
                return Err(OrcaStrategyError::ConfigAuthorityMismatch);
            }
        }
        if let Some(expected) = policy.expected_protocol_fee_authority {
            if cfg.collect_protocol_fees_authority != expected {
                return Err(OrcaStrategyError::ConfigAuthorityMismatch);
            }
        }
        if let Some(expected) = policy.expected_reward_super_authority {
            if cfg.reward_emissions_super_authority != expected {
                return Err(OrcaStrategyError::ConfigAuthorityMismatch);
            }
        }
    }

    Ok(())
}

/// Floor division for signed integers (matches Orca `math::floor_division`).
pub fn floor_division(dividend: i32, divisor: i32) -> i32 {
    let q = dividend / divisor;
    let r = dividend % divisor;
    if r < 0 {
        q - 1
    } else {
        q
    }
}

/// Exact port of Orca's `Tick::check_is_valid_start_tick`.
pub fn check_is_valid_start_tick(tick_index: i32, tick_spacing: u16) -> bool {
    if tick_spacing == 0 {
        return false;
    }
    let ticks_in_array = match TICK_ARRAY_SIZE.checked_mul(tick_spacing as i32) {
        Some(v) => v,
        None => return false,
    };
    if !(MIN_TICK_INDEX..=MAX_TICK_INDEX).contains(&tick_index) {
        if tick_index > MIN_TICK_INDEX {
            return false;
        }
        let min_array_start_index =
            MIN_TICK_INDEX - (MIN_TICK_INDEX % ticks_in_array + ticks_in_array);
        return tick_index == min_array_start_index;
    }
    tick_index % ticks_in_array == 0
}

/// Exact port of Orca's `Tick::check_is_usable_tick`.
pub fn check_is_usable_tick(tick_index: i32, tick_spacing: u16) -> bool {
    if tick_spacing == 0 || !(MIN_TICK_INDEX..=MAX_TICK_INDEX).contains(&tick_index) {
        return false;
    }
    tick_index % tick_spacing as i32 == 0
}

/// Exact port of Orca's `sparse_swap::get_start_tick_indexes`.
pub fn start_tick_indexes_for_swap(
    tick_current_index: i32,
    tick_spacing: u16,
    a_to_b: bool,
) -> Vec<i32> {
    if tick_spacing == 0 {
        return Vec::new();
    }
    let tick_spacing_i32 = tick_spacing as i32;
    let ticks_in_array = TICK_ARRAY_SIZE * tick_spacing_i32;
    let start_tick_index_base =
        floor_division(tick_current_index, ticks_in_array) * ticks_in_array;
    let offsets = if a_to_b {
        [0, -1, -2]
    } else {
        let shifted =
            tick_current_index + tick_spacing_i32 >= start_tick_index_base + ticks_in_array;
        if shifted {
            [1, 2, 3]
        } else {
            [0, 1, 2]
        }
    };
    offsets
        .iter()
        .filter_map(|&o| {
            let start = start_tick_index_base.checked_add(o * ticks_in_array)?;
            check_is_valid_start_tick(start, tick_spacing).then_some(start)
        })
        .collect()
}

/// Minimal decoded tick state needed for swap quoting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TickEntry {
    pub initialized: bool,
    pub liquidity_net: i128,
    pub liquidity_gross: u128,
}

/// Unified read-only view over `FixedTickArray`, `DynamicTickArray`, or an uninitialized array.
#[derive(Clone, Debug)]
pub enum TickArrayView<'a> {
    Fixed {
        start_tick_index: i32,
        whirlpool: [u8; 32],
        ticks_data: &'a [u8],
    },
    Dynamic {
        start_tick_index: i32,
        whirlpool: [u8; 32],
        tick_bitmap: u128,
        ticks_data: &'a [u8],
    },
    Uninitialized {
        start_tick_index: i32,
    },
}

impl<'a> TickArrayView<'a> {
    /// Verifies owner, discriminator, layout bounds, `whirlpool` match, and `start_tick_index`.
    pub fn decode_and_verify(
        data: &'a [u8],
        owner: &[u8; 32],
        expected_program: &[u8; 32],
        expected_whirlpool: &[u8; 32],
        tick_spacing: u16,
    ) -> Result<Self, OrcaStrategyError> {
        if *owner != *expected_program {
            return Err(OrcaStrategyError::WrongProgramOwner);
        }
        if data.len() < 8 {
            return Err(OrcaStrategyError::InvalidTickArrayLayout);
        }
        let disc = &data[0..8];
        if disc == FIXED_TICK_ARRAY_DISCRIMINATOR {
            if data.len() != FIXED_TICK_ARRAY_LEN {
                return Err(OrcaStrategyError::InvalidTickArrayLayout);
            }
            let start_tick_index = read_i32_le(data, 8)?;
            let whirlpool = read_pubkey(data, 9956)
                .map_err(|_| OrcaStrategyError::InvalidTickArrayLayout)?;
            if whirlpool != *expected_whirlpool {
                return Err(OrcaStrategyError::TickArrayWhirlpoolMismatch);
            }
            if !check_is_valid_start_tick(start_tick_index, tick_spacing) {
                return Err(OrcaStrategyError::InvalidStartTick);
            }
            Ok(Self::Fixed {
                start_tick_index,
                whirlpool,
                ticks_data: &data[12..9956],
            })
        } else if disc == DYNAMIC_TICK_ARRAY_DISCRIMINATOR {
            if data.len() < DYNAMIC_TICK_ARRAY_MIN_LEN {
                return Err(OrcaStrategyError::InvalidTickArrayLayout);
            }
            let start_tick_index = read_i32_le(data, 8)?;
            let whirlpool =
                read_pubkey(data, 12).map_err(|_| OrcaStrategyError::InvalidTickArrayLayout)?;
            if whirlpool != *expected_whirlpool {
                return Err(OrcaStrategyError::TickArrayWhirlpoolMismatch);
            }
            if !check_is_valid_start_tick(start_tick_index, tick_spacing) {
                return Err(OrcaStrategyError::InvalidStartTick);
            }
            let tick_bitmap = read_u128_le(data, 44)
                .map_err(|_| OrcaStrategyError::InvalidTickArrayLayout)?;
            // Upper 40 bits (88..128) must be zero.
            if (tick_bitmap >> TICK_ARRAY_SIZE_USIZE) != 0 {
                return Err(OrcaStrategyError::InvalidTickArrayLayout);
            }
            let init_count = tick_bitmap.count_ones() as usize;
            let expected_len = 60
                + init_count * DYNAMIC_TICK_INIT_LEN
                + (TICK_ARRAY_SIZE_USIZE - init_count);
            if data.len() < expected_len {
                return Err(OrcaStrategyError::InvalidTickArrayLayout);
            }
            Ok(Self::Dynamic {
                start_tick_index,
                whirlpool,
                tick_bitmap,
                ticks_data: &data[60..],
            })
        } else {
            Err(OrcaStrategyError::InvalidTickArrayLayout)
        }
    }

    pub fn start_tick_index(&self) -> i32 {
        match self {
            Self::Fixed {
                start_tick_index, ..
            }
            | Self::Dynamic {
                start_tick_index, ..
            }
            | Self::Uninitialized { start_tick_index } => *start_tick_index,
        }
    }

    pub fn in_search_range(&self, tick_index: i32, tick_spacing: u16, shifted: bool) -> bool {
        let mut lower = self.start_tick_index();
        let mut upper = self.start_tick_index() + TICK_ARRAY_SIZE * tick_spacing as i32;
        if shifted {
            lower -= tick_spacing as i32;
            upper -= tick_spacing as i32;
        }
        tick_index >= lower && tick_index < upper
    }

    pub fn tick_offset(&self, tick_index: i32, tick_spacing: u16) -> Result<isize, OrcaStrategyError> {
        if tick_spacing == 0 {
            return Err(OrcaStrategyError::InvalidTickSpacing);
        }
        Ok(floor_division(tick_index - self.start_tick_index(), tick_spacing as i32) as isize)
    }

    fn tick_at_offset(&self, offset: usize) -> Result<TickEntry, OrcaStrategyError> {
        if offset >= TICK_ARRAY_SIZE_USIZE {
            return Err(OrcaStrategyError::TickNotFound);
        }
        match self {
            Self::Uninitialized { .. } => Ok(TickEntry::default()),
            Self::Fixed { ticks_data, .. } => {
                let base = offset * FIXED_TICK_LEN;
                let initialized = ticks_data
                    .get(base)
                    .copied()
                    .ok_or(OrcaStrategyError::InvalidTickArrayLayout)?
                    != 0;
                let liquidity_net = read_i128_le(ticks_data, base + 1)?;
                let liquidity_gross = read_u128_le(ticks_data, base + 17)
                    .map_err(|_| OrcaStrategyError::InvalidTickArrayLayout)?;
                Ok(TickEntry {
                    initialized,
                    liquidity_net,
                    liquidity_gross,
                })
            }
            Self::Dynamic {
                tick_bitmap,
                ticks_data,
                ..
            } => {
                let mask = (1u128 << offset) - 1;
                let init_before = (tick_bitmap & mask).count_ones() as usize;
                let uninit_before = offset - init_before;
                let byte_offset =
                    init_before * DYNAMIC_TICK_INIT_LEN + uninit_before;
                let tag = ticks_data
                    .get(byte_offset)
                    .copied()
                    .ok_or(OrcaStrategyError::InvalidTickArrayLayout)?;
                let is_bit_set = (tick_bitmap & (1u128 << offset)) != 0;
                match (tag, is_bit_set) {
                    (0, false) => Ok(TickEntry::default()),
                    (1, true) => {
                        if byte_offset + 1 + DYNAMIC_TICK_DATA_LEN > ticks_data.len() {
                            return Err(OrcaStrategyError::InvalidTickArrayLayout);
                        }
                        let liquidity_net = read_i128_le(ticks_data, byte_offset + 1)?;
                        let liquidity_gross = read_u128_le(ticks_data, byte_offset + 17)
                            .map_err(|_| OrcaStrategyError::InvalidTickArrayLayout)?;
                        Ok(TickEntry {
                            initialized: true,
                            liquidity_net,
                            liquidity_gross,
                        })
                    }
                    _ => Err(OrcaStrategyError::InvalidTickArrayLayout),
                }
            }
        }
    }

    pub fn get_tick(&self, tick_index: i32, tick_spacing: u16) -> Result<TickEntry, OrcaStrategyError> {
        if !self.in_search_range(tick_index, tick_spacing, false)
            || !check_is_usable_tick(tick_index, tick_spacing)
        {
            return Err(OrcaStrategyError::TickNotFound);
        }
        let offset = self.tick_offset(tick_index, tick_spacing)?;
        if offset < 0 {
            return Err(OrcaStrategyError::TickNotFound);
        }
        self.tick_at_offset(offset as usize)
    }

    pub fn get_next_init_tick_index(
        &self,
        tick_index: i32,
        tick_spacing: u16,
        a_to_b: bool,
    ) -> Result<Option<i32>, OrcaStrategyError> {
        if !self.in_search_range(tick_index, tick_spacing, !a_to_b) {
            return Err(OrcaStrategyError::InvalidTickArraySequence);
        }
        let mut curr_offset = self.tick_offset(tick_index, tick_spacing)? as i32;
        if !a_to_b {
            curr_offset += 1;
        }
        match self {
            Self::Uninitialized { .. } => Ok(None),
            Self::Fixed {
                start_tick_index,
                ticks_data,
                ..
            } => {
                while (0..TICK_ARRAY_SIZE).contains(&curr_offset) {
                    let base = curr_offset as usize * FIXED_TICK_LEN;
                    let init = ticks_data
                        .get(base)
                        .copied()
                        .ok_or(OrcaStrategyError::InvalidTickArrayLayout)?;
                    if init != 0 {
                        return Ok(Some(curr_offset * tick_spacing as i32 + *start_tick_index));
                    }
                    curr_offset = if a_to_b {
                        curr_offset - 1
                    } else {
                        curr_offset + 1
                    };
                }
                Ok(None)
            }
            Self::Dynamic {
                start_tick_index,
                tick_bitmap,
                ..
            } => {
                while (0..TICK_ARRAY_SIZE).contains(&curr_offset) {
                    if (tick_bitmap & (1u128 << curr_offset)) != 0 {
                        return Ok(Some(curr_offset * tick_spacing as i32 + *start_tick_index));
                    }
                    curr_offset = if a_to_b {
                        curr_offset - 1
                    } else {
                        curr_offset + 1
                    };
                }
                Ok(None)
            }
        }
    }

    pub fn is_min_tick_array(&self) -> bool {
        self.start_tick_index() <= MIN_TICK_INDEX
    }

    pub fn is_max_tick_array(&self, tick_spacing: u16) -> bool {
        self.start_tick_index() + TICK_ARRAY_SIZE * (tick_spacing as i32) > MAX_TICK_INDEX
    }
}
