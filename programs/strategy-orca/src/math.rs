// SPDX-License-Identifier: Apache-2.0
//! Clean-room Apache-2.0 Q64.64 and U256 concentrated-liquidity swap math
//! matching Orca Whirlpool rounding semantics.

use crate::constants::{
    FEE_RATE_MUL_VALUE, MAX_SQRT_PRICE_X64, MAX_SWAP_ITERATIONS, MAX_TICK_INDEX,
    MIN_SQRT_PRICE_X64, MIN_TICK_INDEX, NO_EXPLICIT_SQRT_PRICE_LIMIT,
};
use crate::error::OrcaStrategyError;
use crate::whirlpool_layout::TickArrayView;

pub const Q64_RESOLUTION: u32 = 64;
pub const Q64_MASK: u128 = 0xFFFF_FFFF_FFFF_FFFF;

const LOG_B_2_X32: i128 = 59_543_866_431_248i128;
const BIT_PRECISION: u32 = 14;
const LOG_B_P_ERR_MARGIN_LOWER_X64: i128 = 184_467_440_737_095_516i128;
const LOG_B_P_ERR_MARGIN_UPPER_X64: i128 = 15_793_534_762_490_258_745i128;

/// Unsigned 256-bit integer stored as 4 little-endian 64-bit limbs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct U256 {
    pub limbs: [u64; 4],
}

impl U256 {
    pub const ZERO: Self = Self { limbs: [0; 4] };

    pub fn from_u128(v: u128) -> Self {
        Self {
            limbs: [v as u64, (v >> 64) as u64, 0, 0],
        }
    }

    pub fn is_zero(&self) -> bool {
        self.limbs == [0; 4]
    }

    pub fn cmp_u256(&self, other: &Self) -> core::cmp::Ordering {
        for i in (0..4).rev() {
            match self.limbs[i].cmp(&other.limbs[i]) {
                core::cmp::Ordering::Equal => continue,
                ord => return ord,
            }
        }
        core::cmp::Ordering::Equal
    }

    pub fn add_checked(&self, rhs: &Self) -> Result<Self, OrcaStrategyError> {
        let mut out = [0u64; 4];
        let mut carry = 0u128;
        for i in 0..4 {
            let sum = self.limbs[i] as u128 + rhs.limbs[i] as u128 + carry;
            out[i] = sum as u64;
            carry = sum >> 64;
        }
        if carry != 0 {
            return Err(OrcaStrategyError::MathOverflow);
        }
        Ok(Self { limbs: out })
    }

    pub fn sub_checked(&self, rhs: &Self) -> Result<Self, OrcaStrategyError> {
        let mut out = [0u64; 4];
        let mut borrow = 0i128;
        for i in 0..4 {
            let diff = self.limbs[i] as i128 - rhs.limbs[i] as i128 - borrow;
            if diff < 0 {
                out[i] = (diff + (1i128 << 64)) as u64;
                borrow = 1;
            } else {
                out[i] = diff as u64;
                borrow = 0;
            }
        }
        if borrow != 0 {
            return Err(OrcaStrategyError::MathOverflow);
        }
        Ok(Self { limbs: out })
    }

    pub fn mul_u128(a: u128, b: u128) -> Self {
        let a_lo = a as u64 as u128;
        let a_hi = (a >> 64) as u64 as u128;
        let b_lo = b as u64 as u128;
        let b_hi = (b >> 64) as u64 as u128;

        let p0 = a_lo * b_lo;
        let p1 = a_lo * b_hi;
        let p2 = a_hi * b_lo;
        let p3 = a_hi * b_hi;

        let mut out = [0u64; 4];
        out[0] = p0 as u64;

        let mid = (p0 >> 64) + (p1 as u64 as u128) + (p2 as u64 as u128);
        out[1] = mid as u64;

        let hi = (mid >> 64) + (p1 >> 64) + (p2 >> 64) + (p3 as u64 as u128);
        out[2] = hi as u64;

        out[3] = ((hi >> 64) + (p3 >> 64)) as u64;
        Self { limbs: out }
    }

    pub fn checked_shl_word(&self) -> Result<Self, OrcaStrategyError> {
        if self.limbs[3] != 0 {
            return Err(OrcaStrategyError::MathOverflow);
        }
        Ok(Self {
            limbs: [0, self.limbs[0], self.limbs[1], self.limbs[2]],
        })
    }

    pub fn shl_word(&self) -> Self {
        Self {
            limbs: [0, self.limbs[0], self.limbs[1], self.limbs[2]],
        }
    }

    pub fn shr_bits(&self, shift: u32) -> Self {
        if shift >= 256 {
            return Self::ZERO;
        }
        let word_shift = (shift / 64) as usize;
        let bit_shift = shift % 64;
        let mut out = [0u64; 4];
        for i in 0..4 {
            let src = i + word_shift;
            if src < 4 {
                out[i] = self.limbs[src] >> bit_shift;
                if bit_shift > 0 && src + 1 < 4 {
                    out[i] |= self.limbs[src + 1] << (64 - bit_shift);
                }
            }
        }
        Self { limbs: out }
    }

    pub fn bit_len(&self) -> u32 {
        for i in (0..4).rev() {
            if self.limbs[i] != 0 {
                return (i as u32) * 64 + (64 - self.limbs[i].leading_zeros());
            }
        }
        0
    }

    pub fn get_bit(&self, idx: u32) -> bool {
        let word = (idx / 64) as usize;
        let bit = idx % 64;
        ((self.limbs[word] >> bit) & 1) != 0
    }

    pub fn set_bit(&mut self, idx: u32) {
        let word = (idx / 64) as usize;
        let bit = idx % 64;
        self.limbs[word] |= 1u64 << bit;
    }

    pub fn shl1_with_bit(&mut self, bit: bool) {
        let mut carry = if bit { 1u64 } else { 0u64 };
        for limb in &mut self.limbs {
            let next_carry = *limb >> 63;
            *limb = (*limb << 1) | carry;
            carry = next_carry;
        }
    }

    /// Exact unsigned 256-bit restoring division `(quotient, remainder)`.
    pub fn div_rem(&self, divisor: &Self) -> Result<(Self, Self), OrcaStrategyError> {
        if divisor.is_zero() {
            return Err(OrcaStrategyError::DivideByZero);
        }
        if self.cmp_u256(divisor) == core::cmp::Ordering::Less {
            return Ok((Self::ZERO, *self));
        }
        // Fast path when both fit in u128.
        if self.limbs[2] == 0 && self.limbs[3] == 0 && divisor.limbs[2] == 0 && divisor.limbs[3] == 0
        {
            let a = (self.limbs[0] as u128) | ((self.limbs[1] as u128) << 64);
            let b = (divisor.limbs[0] as u128) | ((divisor.limbs[1] as u128) << 64);
            return Ok((Self::from_u128(a / b), Self::from_u128(a % b)));
        }
        let mut q = Self::ZERO;
        let mut r = Self::ZERO;
        let top = self.bit_len();
        for i in (0..top).rev() {
            r.shl1_with_bit(self.get_bit(i));
            if r.cmp_u256(divisor) != core::cmp::Ordering::Less {
                r = r.sub_checked(divisor)?;
                q.set_bit(i);
            }
        }
        Ok((q, r))
    }

    pub fn div_round_up_if(
        &self,
        divisor: &Self,
        round_up: bool,
    ) -> Result<Self, OrcaStrategyError> {
        let (q, r) = self.div_rem(divisor)?;
        if round_up && !r.is_zero() {
            q.add_checked(&Self::from_u128(1))
        } else {
            Ok(q)
        }
    }

    pub fn try_into_u128(&self) -> Result<u128, OrcaStrategyError> {
        if self.limbs[2] != 0 || self.limbs[3] != 0 {
            return Err(OrcaStrategyError::MathOverflow);
        }
        Ok((self.limbs[0] as u128) | ((self.limbs[1] as u128) << 64))
    }
}

pub fn checked_mul_div(a: u128, b: u128, denom: u128) -> Result<u128, OrcaStrategyError> {
    if denom == 0 {
        return Err(OrcaStrategyError::DivideByZero);
    }
    let prod = U256::mul_u128(a, b);
    let (q, _) = prod.div_rem(&U256::from_u128(denom))?;
    q.try_into_u128()
}

pub fn checked_mul_div_round_up(a: u128, b: u128, denom: u128) -> Result<u128, OrcaStrategyError> {
    if denom == 0 {
        return Err(OrcaStrategyError::DivideByZero);
    }
    let prod = U256::mul_u128(a, b);
    let q = prod.div_round_up_if(&U256::from_u128(denom), true)?;
    q.try_into_u128()
}

fn div_round_up_if_u128(n: u128, d: u128, round_up: bool) -> Result<u128, OrcaStrategyError> {
    if d == 0 {
        return Err(OrcaStrategyError::DivideByZero);
    }
    let q = n / d;
    let r = n % d;
    if round_up && r != 0 {
        q.checked_add(1).ok_or(OrcaStrategyError::MathOverflow)
    } else {
        Ok(q)
    }
}

fn mul_shift_96(n0: u128, n1: u128) -> Result<u128, OrcaStrategyError> {
    U256::mul_u128(n0, n1).shr_bits(96).try_into_u128()
}

/// Exact Q64.64 sqrt price from tick index, matching Orca's `tick_math.rs`.
pub fn sqrt_price_from_tick_index(tick: i32) -> Result<u128, OrcaStrategyError> {
    if !(MIN_TICK_INDEX..=MAX_TICK_INDEX).contains(&tick) {
        return Err(OrcaStrategyError::SqrtPriceOutOfBounds);
    }
    if tick >= 0 {
        let mut ratio: u128 = if tick & 1 != 0 {
            79_232_123_823_359_799_118_286_999_567
        } else {
            79_228_162_514_264_337_593_543_950_336
        };
        const POS_TABLE: [(i32, u128); 18] = [
            (2, 79_236_085_330_515_764_027_303_304_731),
            (4, 79_244_008_939_048_815_603_706_035_061),
            (8, 79_259_858_533_276_714_757_314_932_305),
            (16, 79_291_567_232_598_584_799_939_703_904),
            (32, 79_355_022_692_464_371_645_785_046_466),
            (64, 79_482_085_999_252_804_386_437_311_141),
            (128, 79_736_823_300_114_093_921_829_183_326),
            (256, 80_248_749_790_819_932_309_965_073_892),
            (512, 81_282_483_887_344_747_381_513_967_011),
            (1024, 83_390_072_131_320_151_908_154_831_281),
            (2048, 87_770_609_709_833_776_024_991_924_138),
            (4096, 97_234_110_755_111_693_312_479_820_773),
            (8192, 119_332_217_159_966_728_226_237_229_890),
            (16384, 179_736_315_981_702_064_433_883_588_727),
            (32768, 407_748_233_172_238_350_107_850_275_304),
            (65536, 2_098_478_828_474_011_932_436_660_412_517),
            (131072, 55_581_415_166_113_811_149_459_800_483_533),
            (262144, 38_992_368_544_603_139_932_233_054_999_993_551),
        ];
        for (bit, factor) in POS_TABLE {
            if tick & bit != 0 {
                ratio = mul_shift_96(ratio, factor)?;
            }
        }
        Ok(ratio >> 32)
    } else {
        let abs_tick = tick.unsigned_abs();
        let mut ratio: u128 = if abs_tick & 1 != 0 {
            18_445_821_805_675_392_311
        } else {
            18_446_744_073_709_551_616
        };
        const NEG_TABLE: [(u32, u128); 18] = [
            (2, 18_444_899_583_751_176_498),
            (4, 18_443_055_278_223_354_162),
            (8, 18_439_367_220_385_604_838),
            (16, 18_431_993_317_065_449_817),
            (32, 18_417_254_355_718_160_513),
            (64, 18_387_811_781_193_591_352),
            (128, 18_329_067_761_203_520_168),
            (256, 18_212_142_134_806_087_854),
            (512, 17_980_523_815_641_551_639),
            (1024, 17_526_086_738_831_147_013),
            (2048, 16_651_378_430_235_024_244),
            (4096, 15_030_750_278_693_429_944),
            (8192, 12_247_334_978_882_834_399),
            (16384, 8_131_365_268_884_726_200),
            (32768, 3_584_323_654_723_342_297),
            (65536, 696_457_651_847_595_233),
            (131072, 26_294_789_957_452_057),
            (262144, 37_481_735_321_082),
        ];
        for (bit, factor) in NEG_TABLE {
            if abs_tick & bit != 0 {
                ratio = (ratio
                    .checked_mul(factor)
                    .ok_or(OrcaStrategyError::MathOverflow)?)
                    >> 64;
            }
        }
        Ok(ratio)
    }
}

/// Exact floor tick index from Q64.64 sqrt price, matching Orca's `tick_math.rs`.
pub fn tick_index_from_sqrt_price(sqrt_price_x64: u128) -> Result<i32, OrcaStrategyError> {
    if !(MIN_SQRT_PRICE_X64..=MAX_SQRT_PRICE_X64).contains(&sqrt_price_x64) {
        return Err(OrcaStrategyError::SqrtPriceOutOfBounds);
    }
    let msb: u32 = 128 - sqrt_price_x64.leading_zeros() - 1;
    let log2p_integer_x32 = (msb as i128 - 64) << 32;

    let mut bit: i128 = 0x8000_0000_0000_0000i128;
    let mut precision = 0u32;
    let mut log2p_fraction_x64 = 0i128;

    let mut r = if msb >= 64 {
        sqrt_price_x64 >> (msb - 63)
    } else {
        sqrt_price_x64 << (63 - msb)
    };

    while bit > 0 && precision < BIT_PRECISION {
        r = r
            .checked_mul(r)
            .ok_or(OrcaStrategyError::MathOverflow)?;
        let is_r_more_than_two = r >> 127;
        r >>= 63 + is_r_more_than_two as u32;
        log2p_fraction_x64 += bit * is_r_more_than_two as i128;
        bit >>= 1;
        precision += 1;
    }

    let log2p_x32 = log2p_integer_x32 + (log2p_fraction_x64 >> 32);
    let logbp_x64 = log2p_x32
        .checked_mul(LOG_B_2_X32)
        .ok_or(OrcaStrategyError::MathOverflow)?;

    let tick_low: i32 = i32::try_from((logbp_x64 - LOG_B_P_ERR_MARGIN_LOWER_X64) >> 64)
        .map_err(|_| OrcaStrategyError::MathOverflow)?;
    let tick_high: i32 = i32::try_from((logbp_x64 + LOG_B_P_ERR_MARGIN_UPPER_X64) >> 64)
        .map_err(|_| OrcaStrategyError::MathOverflow)?;

    if tick_low == tick_high {
        Ok(tick_low.clamp(MIN_TICK_INDEX, MAX_TICK_INDEX))
    } else {
        let clamped_high = tick_high.clamp(MIN_TICK_INDEX, MAX_TICK_INDEX);
        let actual_high_price = sqrt_price_from_tick_index(clamped_high)?;
        if actual_high_price <= sqrt_price_x64 {
            Ok(clamped_high)
        } else {
            Ok(tick_low.clamp(MIN_TICK_INDEX, MAX_TICK_INDEX))
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AmountDeltaU64 {
    Valid(u64),
    ExceedsMax,
}

impl AmountDeltaU64 {
    pub fn lte(self, other: u64) -> bool {
        match self {
            Self::Valid(v) => v <= other,
            Self::ExceedsMax => false,
        }
    }
}

fn increasing_order(p0: u128, p1: u128) -> (u128, u128) {
    if p0 > p1 {
        (p1, p0)
    } else {
        (p0, p1)
    }
}

pub fn try_get_amount_delta_a(
    sqrt_price_0: u128,
    sqrt_price_1: u128,
    liquidity: u128,
    round_up: bool,
) -> Result<AmountDeltaU64, OrcaStrategyError> {
    let (lower, upper) = increasing_order(sqrt_price_0, sqrt_price_1);
    if lower == 0 || upper == 0 {
        return Err(OrcaStrategyError::DivideByZero);
    }
    let diff = upper - lower;
    if liquidity == 0 || diff == 0 {
        return Ok(AmountDeltaU64::Valid(0));
    }
    let numerator = U256::mul_u128(liquidity, diff).checked_shl_word()?;
    let denominator = U256::mul_u128(upper, lower);
    let q = numerator.div_round_up_if(&denominator, round_up)?;
    match q.try_into_u128() {
        Ok(v) if v <= u64::MAX as u128 => Ok(AmountDeltaU64::Valid(v as u64)),
        _ => Ok(AmountDeltaU64::ExceedsMax),
    }
}

pub fn get_amount_delta_a(
    sqrt_price_0: u128,
    sqrt_price_1: u128,
    liquidity: u128,
    round_up: bool,
) -> Result<u64, OrcaStrategyError> {
    match try_get_amount_delta_a(sqrt_price_0, sqrt_price_1, liquidity, round_up)? {
        AmountDeltaU64::Valid(v) => Ok(v),
        AmountDeltaU64::ExceedsMax => Err(OrcaStrategyError::TokenMaxExceeded),
    }
}

pub fn try_get_amount_delta_b(
    sqrt_price_0: u128,
    sqrt_price_1: u128,
    liquidity: u128,
    round_up: bool,
) -> Result<AmountDeltaU64, OrcaStrategyError> {
    let (lower, upper) = increasing_order(sqrt_price_0, sqrt_price_1);
    let diff = upper - lower;
    if liquidity == 0 || diff == 0 {
        return Ok(AmountDeltaU64::Valid(0));
    }
    if let Some(p) = liquidity.checked_mul(diff) {
        let mut result = (p >> Q64_RESOLUTION) as u64;
        if round_up && (p & Q64_MASK) > 0 {
            if result == u64::MAX {
                return Ok(AmountDeltaU64::ExceedsMax);
            }
            result += 1;
        }
        Ok(AmountDeltaU64::Valid(result))
    } else {
        Ok(AmountDeltaU64::ExceedsMax)
    }
}

pub fn get_amount_delta_b(
    sqrt_price_0: u128,
    sqrt_price_1: u128,
    liquidity: u128,
    round_up: bool,
) -> Result<u64, OrcaStrategyError> {
    match try_get_amount_delta_b(sqrt_price_0, sqrt_price_1, liquidity, round_up)? {
        AmountDeltaU64::Valid(v) => Ok(v),
        AmountDeltaU64::ExceedsMax => Err(OrcaStrategyError::TokenMaxExceeded),
    }
}

pub fn get_next_sqrt_price_from_a_round_up(
    sqrt_price: u128,
    liquidity: u128,
    amount: u64,
    amount_specified_is_input: bool,
) -> Result<u128, OrcaStrategyError> {
    if amount == 0 {
        return Ok(sqrt_price);
    }
    if liquidity == 0 {
        return Err(OrcaStrategyError::ZeroLiquidity);
    }
    let product = U256::mul_u128(sqrt_price, amount as u128);
    let numerator = U256::mul_u128(liquidity, sqrt_price).checked_shl_word()?;
    let liquidity_shift_left = U256::from_u128(liquidity).shl_word();

    let denominator = if amount_specified_is_input {
        liquidity_shift_left.add_checked(&product)?
    } else {
        if liquidity_shift_left.cmp_u256(&product) != core::cmp::Ordering::Greater {
            return Err(OrcaStrategyError::DivideByZero);
        }
        liquidity_shift_left.sub_checked(&product)?
    };
    let price = numerator
        .div_round_up_if(&denominator, true)?
        .try_into_u128()?;
    if !(MIN_SQRT_PRICE_X64..=MAX_SQRT_PRICE_X64).contains(&price) {
        return Err(OrcaStrategyError::SqrtPriceOutOfBounds);
    }
    Ok(price)
}

pub fn get_next_sqrt_price_from_b_round_down(
    sqrt_price: u128,
    liquidity: u128,
    amount: u64,
    amount_specified_is_input: bool,
) -> Result<u128, OrcaStrategyError> {
    if amount == 0 {
        return Ok(sqrt_price);
    }
    if liquidity == 0 {
        return Err(OrcaStrategyError::ZeroLiquidity);
    }
    let amount_x64 = (amount as u128) << Q64_RESOLUTION;
    let delta = div_round_up_if_u128(amount_x64, liquidity, !amount_specified_is_input)?;
    let price = if amount_specified_is_input {
        sqrt_price
            .checked_add(delta)
            .ok_or(OrcaStrategyError::SqrtPriceOutOfBounds)?
    } else {
        sqrt_price
            .checked_sub(delta)
            .ok_or(OrcaStrategyError::SqrtPriceOutOfBounds)?
    };
    if !(MIN_SQRT_PRICE_X64..=MAX_SQRT_PRICE_X64).contains(&price) {
        return Err(OrcaStrategyError::SqrtPriceOutOfBounds);
    }
    Ok(price)
}

pub fn get_next_sqrt_price(
    sqrt_price: u128,
    liquidity: u128,
    amount: u64,
    amount_specified_is_input: bool,
    a_to_b: bool,
) -> Result<u128, OrcaStrategyError> {
    if amount_specified_is_input == a_to_b {
        get_next_sqrt_price_from_a_round_up(sqrt_price, liquidity, amount, amount_specified_is_input)
    } else {
        get_next_sqrt_price_from_b_round_down(
            sqrt_price,
            liquidity,
            amount,
            amount_specified_is_input,
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SwapStepComputation {
    pub amount_in: u64,
    pub amount_out: u64,
    pub next_price: u128,
    pub fee_amount: u64,
}

/// Exact single-step Q64.64 swap computation matching Orca's `math/swap_math.rs`.
pub fn compute_swap_step(
    amount_remaining: u64,
    fee_rate: u32,
    liquidity: u128,
    sqrt_price_current: u128,
    sqrt_price_target: u128,
    amount_specified_is_input: bool,
    a_to_b: bool,
) -> Result<SwapStepComputation, OrcaStrategyError> {
    if fee_rate as u128 >= FEE_RATE_MUL_VALUE {
        return Err(OrcaStrategyError::FeeRateOutOfBounds);
    }

    let initial_fixed = if a_to_b == amount_specified_is_input {
        try_get_amount_delta_a(
            sqrt_price_current,
            sqrt_price_target,
            liquidity,
            amount_specified_is_input,
        )?
    } else {
        try_get_amount_delta_b(
            sqrt_price_current,
            sqrt_price_target,
            liquidity,
            amount_specified_is_input,
        )?
    };

    let amount_calc = if amount_specified_is_input {
        let v = checked_mul_div(
            amount_remaining as u128,
            FEE_RATE_MUL_VALUE - fee_rate as u128,
            FEE_RATE_MUL_VALUE,
        )?;
        u64::try_from(v).map_err(|_| OrcaStrategyError::MathOverflow)?
    } else {
        amount_remaining
    };

    let next_sqrt_price = if initial_fixed.lte(amount_calc) {
        sqrt_price_target
    } else {
        get_next_sqrt_price(
            sqrt_price_current,
            liquidity,
            amount_calc,
            amount_specified_is_input,
            a_to_b,
        )?
    };

    let is_max_swap = next_sqrt_price == sqrt_price_target;
    let amount_unfixed_delta = if a_to_b == amount_specified_is_input {
        get_amount_delta_b(
            sqrt_price_current,
            next_sqrt_price,
            liquidity,
            !amount_specified_is_input,
        )?
    } else {
        get_amount_delta_a(
            sqrt_price_current,
            next_sqrt_price,
            liquidity,
            !amount_specified_is_input,
        )?
    };

    let amount_fixed_delta = if !is_max_swap || matches!(initial_fixed, AmountDeltaU64::ExceedsMax) {
        if a_to_b == amount_specified_is_input {
            get_amount_delta_a(
                sqrt_price_current,
                next_sqrt_price,
                liquidity,
                amount_specified_is_input,
            )?
        } else {
            get_amount_delta_b(
                sqrt_price_current,
                next_sqrt_price,
                liquidity,
                amount_specified_is_input,
            )?
        }
    } else {
        match initial_fixed {
            AmountDeltaU64::Valid(v) => v,
            AmountDeltaU64::ExceedsMax => unreachable!(),
        }
    };

    let (amount_in, mut amount_out) = if amount_specified_is_input {
        (amount_fixed_delta, amount_unfixed_delta)
    } else {
        (amount_unfixed_delta, amount_fixed_delta)
    };

    if !amount_specified_is_input && amount_out > amount_remaining {
        amount_out = amount_remaining;
    }

    let fee_amount = if amount_specified_is_input && !is_max_swap {
        amount_remaining
            .checked_sub(amount_in)
            .ok_or(OrcaStrategyError::MathOverflow)?
    } else {
        let f = checked_mul_div_round_up(
            amount_in as u128,
            fee_rate as u128,
            FEE_RATE_MUL_VALUE - fee_rate as u128,
        )?;
        u64::try_from(f).map_err(|_| OrcaStrategyError::MathOverflow)?
    };

    Ok(SwapStepComputation {
        amount_in,
        amount_out,
        next_price: next_sqrt_price,
        fee_amount,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WhirlpoolQuote {
    /// Total input consumed by Orca (including LP fee, before any Token-2022 transfer fee).
    pub amount_in: u64,
    /// Total output delivered by Orca (before any Token-2022 transfer fee).
    pub amount_out: u64,
    pub fee_amount: u64,
    pub next_sqrt_price: u128,
    pub next_tick_index: i32,
    pub next_liquidity: u128,
}

fn find_next_init_tick(
    arrays: &[TickArrayView<'_>],
    curr_tick_index: i32,
    tick_spacing: u16,
    a_to_b: bool,
    start_array_idx: usize,
) -> Result<(usize, i32, bool), OrcaStrategyError> {
    let mut array_index = start_array_idx;
    let mut curr_tick = curr_tick_index;
    while array_index < arrays.len() {
        let arr = &arrays[array_index];
        if let Some(next_tick) = arr.get_next_init_tick_index(curr_tick, tick_spacing, a_to_b)? {
            return Ok((array_index, next_tick, true));
        }
        let next_array_edge = if a_to_b {
            if arr.is_min_tick_array() {
                return Ok((array_index, MIN_TICK_INDEX, false));
            }
            arr.start_tick_index() - 1
        } else {
            if arr.is_max_tick_array(tick_spacing) {
                return Ok((array_index, MAX_TICK_INDEX, false));
            }
            arr.start_tick_index() + crate::constants::TICK_ARRAY_SIZE * tick_spacing as i32 - 1
        };
        if array_index + 1 >= arrays.len() {
            let boundary = if a_to_b {
                arr.start_tick_index().max(MIN_TICK_INDEX)
            } else {
                next_array_edge.clamp(MIN_TICK_INDEX, MAX_TICK_INDEX)
            };
            return Ok((array_index, boundary, false));
        }
        curr_tick = next_array_edge;
        array_index += 1;
    }
    Err(OrcaStrategyError::InvalidTickArraySequence)
}

fn apply_liquidity_net(
    curr_liquidity: u128,
    liquidity_net: i128,
    a_to_b: bool,
) -> Result<u128, OrcaStrategyError> {
    let delta = if a_to_b {
        liquidity_net
            .checked_neg()
            .ok_or(OrcaStrategyError::MathOverflow)?
    } else {
        liquidity_net
    };
    if delta >= 0 {
        curr_liquidity
            .checked_add(delta as u128)
            .ok_or(OrcaStrategyError::MathOverflow)
    } else {
        curr_liquidity
            .checked_sub(delta.unsigned_abs())
            .ok_or(OrcaStrategyError::MathOverflow)
    }
}

/// Multi-tick-array exact Q64.64 Whirlpool swap quoter.
#[allow(clippy::too_many_arguments)]
pub fn quote_whirlpool_swap(
    initial_liquidity: u128,
    initial_sqrt_price: u128,
    initial_tick_index: i32,
    tick_spacing: u16,
    fee_rate: u16,
    arrays: &[TickArrayView<'_>],
    amount: u64,
    sqrt_price_limit: u128,
    amount_specified_is_input: bool,
    a_to_b: bool,
) -> Result<WhirlpoolQuote, OrcaStrategyError> {
    if amount == 0 {
        return Err(OrcaStrategyError::ZeroTradableAmount);
    }
    if tick_spacing == 0 {
        return Err(OrcaStrategyError::InvalidTickSpacing);
    }
    if arrays.is_empty() {
        return Err(OrcaStrategyError::InvalidTickArraySequence);
    }
    if !(MIN_SQRT_PRICE_X64..=MAX_SQRT_PRICE_X64).contains(&initial_sqrt_price) {
        return Err(OrcaStrategyError::SqrtPriceOutOfBounds);
    }
    let adjusted_limit = if sqrt_price_limit == NO_EXPLICIT_SQRT_PRICE_LIMIT {
        if a_to_b {
            MIN_SQRT_PRICE_X64
        } else {
            MAX_SQRT_PRICE_X64
        }
    } else {
        sqrt_price_limit
    };
    if !(MIN_SQRT_PRICE_X64..=MAX_SQRT_PRICE_X64).contains(&adjusted_limit) {
        return Err(OrcaStrategyError::SqrtPriceOutOfBounds);
    }
    if (a_to_b && adjusted_limit >= initial_sqrt_price)
        || (!a_to_b && adjusted_limit <= initial_sqrt_price)
    {
        return Err(OrcaStrategyError::InvalidSqrtPriceLimitDirection);
    }

    let mut amount_remaining = amount;
    let mut amount_calculated: u64 = 0;
    let mut fee_sum: u64 = 0;
    let mut curr_sqrt_price = initial_sqrt_price;
    let mut curr_tick_index = initial_tick_index;
    let mut curr_liquidity = initial_liquidity;
    let mut curr_array_index = 0usize;
    let mut saw_positive_liquidity = curr_liquidity > 0;
    let mut iterations = 0usize;

    while amount_remaining > 0 && adjusted_limit != curr_sqrt_price {
        iterations += 1;
        if iterations > MAX_SWAP_ITERATIONS {
            return Err(OrcaStrategyError::MaxSwapIterationsExceeded);
        }

        let (next_array_index, next_tick_index, has_init_tick) = find_next_init_tick(
            arrays,
            curr_tick_index,
            tick_spacing,
            a_to_b,
            curr_array_index,
        )?;
        let next_tick_sqrt_price = sqrt_price_from_tick_index(next_tick_index)?;
        let sqrt_price_target = if (a_to_b && next_tick_sqrt_price < adjusted_limit)
            || (!a_to_b && next_tick_sqrt_price > adjusted_limit)
        {
            adjusted_limit
        } else {
            next_tick_sqrt_price
        };

        let step = compute_swap_step(
            amount_remaining,
            fee_rate as u32,
            curr_liquidity,
            curr_sqrt_price,
            sqrt_price_target,
            amount_specified_is_input,
            a_to_b,
        )?;

        if amount_specified_is_input {
            amount_remaining = amount_remaining
                .checked_sub(step.amount_in)
                .and_then(|v| v.checked_sub(step.fee_amount))
                .ok_or(OrcaStrategyError::MathOverflow)?;
            amount_calculated = amount_calculated
                .checked_add(step.amount_out)
                .ok_or(OrcaStrategyError::MathOverflow)?;
        } else {
            amount_remaining = amount_remaining
                .checked_sub(step.amount_out)
                .ok_or(OrcaStrategyError::MathOverflow)?;
            amount_calculated = amount_calculated
                .checked_add(step.amount_in)
                .and_then(|v| v.checked_add(step.fee_amount))
                .ok_or(OrcaStrategyError::MathOverflow)?;
        }

        fee_sum = fee_sum
            .checked_add(step.fee_amount)
            .ok_or(OrcaStrategyError::MathOverflow)?;

        if step.next_price == next_tick_sqrt_price {
            if has_init_tick {
                let tick_opt = arrays[next_array_index]
                    .get_tick(next_tick_index, tick_spacing)
                    .ok();
                if let Some(tick) = tick_opt {
                    if tick.initialized {
                        curr_liquidity =
                            apply_liquidity_net(curr_liquidity, tick.liquidity_net, a_to_b)?;
                        if curr_liquidity > 0 {
                            saw_positive_liquidity = true;
                        }
                    }
                }
            }
            let edge_index = if a_to_b {
                next_tick_index.saturating_sub(1).max(MIN_TICK_INDEX)
            } else {
                next_tick_index
            };
            curr_tick_index = edge_index;
            curr_array_index = next_array_index;
            curr_sqrt_price = step.next_price;
            // Stop cleanly once we hit the end of the supplied tick arrays or global bounds.
            if (!has_init_tick && next_array_index + 1 >= arrays.len())
                || (a_to_b && next_tick_index == MIN_TICK_INDEX)
                || (!a_to_b && next_tick_index == MAX_TICK_INDEX)
            {
                break;
            }
        } else if step.next_price != curr_sqrt_price {
            curr_tick_index = tick_index_from_sqrt_price(step.next_price)?;
            curr_sqrt_price = step.next_price;
        } else {
            break;
        }
    }

    if !saw_positive_liquidity {
        return Err(OrcaStrategyError::ZeroLiquidity);
    }

    let (amount_in, amount_out) = if amount_specified_is_input {
        let consumed = amount
            .checked_sub(amount_remaining)
            .ok_or(OrcaStrategyError::MathOverflow)?;
        (consumed, amount_calculated)
    } else {
        if amount_remaining > 0 {
            return Err(OrcaStrategyError::InsufficientLiquidity);
        }
        (amount_calculated, amount)
    };

    Ok(WhirlpoolQuote {
        amount_in,
        amount_out,
        fee_amount: fee_sum,
        next_sqrt_price: curr_sqrt_price,
        next_tick_index: curr_tick_index,
        next_liquidity: curr_liquidity,
    })
}
