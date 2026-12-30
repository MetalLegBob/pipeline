// SPDX-License-Identifier: Apache-2.0
//! ToroSOL v3 Atlas carry and surface math for the Toro Protocol strategy crate.
//!
//! References:
//! - Toro Protocol program: `toroWtvp7DNVwSBp3RiYf3g8yydrmRUgmmvfHkwBbqG`
//! - ToroSOL mint: `Gmd2K22WVRjhMH7eFfAWNa2y782zKSgHcgd8Gd457Mzt`
//! - Sanctum stake pool program: `SP12tWFxD9oJsVWNavTTBZvMbA6gkAmxtVgxdqvyvhY`
//!
//! This module is pure host/SBF portable math with checked `u128` intermediates and
//! zero unwrap calls. It supplies:
//! 1. [`v3_calm_preset`]: 0 bps calm floor with the PR #1508 quadratic bot ratchet.
//! 2. [`ClmmAndDeadzone`]: tight-vs-wide break-even deadzone sizing math.
//! 3. [`triangle_closure_bps`]: net-of-fee 3-pool arb cycle closure detector.
//! 4. [`cross_lst_dislocation_bps`]: DEX price vs Sanctum stake-pool NAV dislocation.
//! 5. [`BlenderInterop`]: conserved hedge ratio hook with `f_lp + f_perp == 10000`.
//! 6. [`T22_NATIVE_METADATA_FLAG`]: Token-2022 native metadata flag.

use crate::SlotRefConfig;
use pipeline_strategy_interface::BPS_DENOMINATOR;
use solana_program_error::ProgramError;

/// Toro Protocol mainnet program ID.
pub const TORO_PROTOCOL_PROGRAM_ID: &str = "toroWtvp7DNVwSBp3RiYf3g8yydrmRUgmmvfHkwBbqG";
/// ToroSOL v3 mint.
pub const TOROSOL_MINT: &str = "Gmd2K22WVRjhMH7eFfAWNa2y782zKSgHcgd8Gd457Mzt";
/// Sanctum stake-pool program backing ToroSOL NAV reads.
pub const SANCTUM_STAKE_POOL_PROGRAM_ID: &str = "SP12tWFxD9oJsVWNavTTBZvMbA6gkAmxtVgxdqvyvhY";
/// Calm market base fee floor for ToroSOL v3: 0 bps.
pub const V3_CALM_BASE_BPS: u16 = 0;
/// Token-2022 native metadata flag exposed in program metadata.
pub const T22_NATIVE_METADATA_FLAG: bool = true;

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum V3CarryError {
    InvalidParameter = 7120,
    ArithmeticOverflow = 7121,
    ZeroNav = 7122,
    InvalidHedgeSplit = 7123,
}

impl From<V3CarryError> for ProgramError {
    fn from(e: V3CarryError) -> Self {
        ProgramError::Custom(e as u32)
    }
}

/// ToroSOL v3 calm preset: 0 bps calm floor plus the PR #1508 quadratic bot ratchet.
/// Bystanders and dust swaps pay 0 bps; only repeat actors ratchet upward under `cap_bps`.
pub fn v3_calm_preset() -> SlotRefConfig {
    SlotRefConfig {
        base_bps: V3_CALM_BASE_BPS,
        cap_bps: 500,
        fast_free_references: 1,
        fast_floor_bps: 5,
        slow_free_references: crate::DEFAULT_SLOW_FREE_REFERENCES,
        slow_floor_bps: 2,
        slow_window_slots: crate::DEFAULT_SLOW_WINDOW_SLOTS,
        min_reference_amount: 100_000,
    }
}

/// Floor integer square root for `u128`, checked against overflow during Newton iteration.
pub fn integer_sqrt_u128(n: u128) -> Result<u128, V3CarryError> {
    if n < 2 {
        return Ok(n);
    }
    let mut x = n;
    let mut y = (x / 2)
        .checked_add(x % 2)
        .ok_or(V3CarryError::ArithmeticOverflow)?;
    while y < x {
        x = y;
        let div = n.checked_div(x).ok_or(V3CarryError::InvalidParameter)?;
        y = x.checked_add(div).ok_or(V3CarryError::ArithmeticOverflow)? / 2;
    }
    Ok(x)
}

/// Approximate impermanent-loss fraction for a full-range position is `d^2 / 8` where
/// `d` is the fractional price move. With concentration `C` (in bps, `10_000` = full range),
/// impermanent loss in bps is `C * d_bps^2 / (8 * 100_000_000)`. Setting that equal to
/// harvested fee bps and solving for `d_bps` gives the break-even deadzone:
/// `d_bps = floor(sqrt(8 * 100_000_000 * fee_harvest_bps / C))`.
pub fn deadzone_break_even_bps(
    fee_harvest_bps: u32,
    concentration_bps: u32,
) -> Result<u32, V3CarryError> {
    if concentration_bps == 0 {
        return Err(V3CarryError::InvalidParameter);
    }
    if fee_harvest_bps == 0 {
        return Ok(0);
    }
    let num = (fee_harvest_bps as u128)
        .checked_mul(8)
        .and_then(|v| v.checked_mul(100_000_000))
        .ok_or(V3CarryError::ArithmeticOverflow)?;
    let radicand = num
        .checked_div(concentration_bps as u128)
        .ok_or(V3CarryError::InvalidParameter)?;
    let root = integer_sqrt_u128(radicand)?;
    u32::try_from(root).map_err(|_| V3CarryError::ArithmeticOverflow)
}

/// Tight-vs-wide CLMM break-even deadzone sizing result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClmmAndDeadzone {
    pub fee_harvest_bps: u32,
    pub tight_concentration_bps: u32,
    pub wide_concentration_bps: u32,
    pub tight_break_even_bps: u32,
    pub wide_break_even_bps: u32,
}

impl ClmmAndDeadzone {
    /// Sizes the break-even deadzone of a tight CLMM range and a wide CLMM range from
    /// the same harvested fee budget. Higher concentration narrows the break-even move.
    pub fn size(
        fee_harvest_bps: u32,
        tight_concentration_bps: u32,
        wide_concentration_bps: u32,
    ) -> Result<Self, V3CarryError> {
        if tight_concentration_bps == 0 || wide_concentration_bps == 0 {
            return Err(V3CarryError::InvalidParameter);
        }
        let tight_break_even_bps =
            deadzone_break_even_bps(fee_harvest_bps, tight_concentration_bps)?;
        let wide_break_even_bps =
            deadzone_break_even_bps(fee_harvest_bps, wide_concentration_bps)?;
        Ok(Self {
            fee_harvest_bps,
            tight_concentration_bps,
            wide_concentration_bps,
            tight_break_even_bps,
            wide_break_even_bps,
        })
    }

    /// True when the forecast move fits inside the tighter range deadzone, so the
    /// higher fee density of the tight range is selected without breaching break-even.
    pub fn preferred_is_tight(&self, forecast_move_bps: u32) -> bool {
        forecast_move_bps <= self.tight_break_even_bps
    }
}

/// Convenience wrapper around [`ClmmAndDeadzone::size`].
pub fn clmm_and_deadzone_size(
    fee_harvest_bps: u32,
    tight_concentration_bps: u32,
    wide_concentration_bps: u32,
) -> Result<ClmmAndDeadzone, V3CarryError> {
    ClmmAndDeadzone::size(fee_harvest_bps, tight_concentration_bps, wide_concentration_bps)
}

fn div_floor_i128(a: i128, b: i128) -> Result<i128, V3CarryError> {
    if b <= 0 {
        return Err(V3CarryError::InvalidParameter);
    }
    let q = a.checked_div(b).ok_or(V3CarryError::ArithmeticOverflow)?;
    let r = a.checked_rem(b).ok_or(V3CarryError::ArithmeticOverflow)?;
    if r != 0 && a < 0 {
        q.checked_sub(1).ok_or(V3CarryError::ArithmeticOverflow)
    } else {
        Ok(q)
    }
}

/// Detects a profitable 3-pool arb cycle net of fees.
///
/// Each argument is the signed executable edge in bps for that directed pool leg
/// (`A -> B`, `B -> C`, `C -> A`) already net of that pool's fee. The exact compounded
/// cycle factor is `(1 + ab) * (1 + bc) * (1 + ca)`. Returns the compounded cycle closure
/// in bps, positive when the cycle is profitable net of fees and non-positive otherwise.
pub fn triangle_closure_bps(
    edge_ab_bps: i64,
    edge_bc_bps: i64,
    edge_ca_bps: i64,
) -> Result<i64, V3CarryError> {
    let scale = BPS_DENOMINATOR as i128;
    let a = (edge_ab_bps as i128)
        .checked_add(scale)
        .ok_or(V3CarryError::ArithmeticOverflow)?;
    let b = (edge_bc_bps as i128)
        .checked_add(scale)
        .ok_or(V3CarryError::ArithmeticOverflow)?;
    let c = (edge_ca_bps as i128)
        .checked_add(scale)
        .ok_or(V3CarryError::ArithmeticOverflow)?;
    if a <= 0 || b <= 0 || c <= 0 {
        return Err(V3CarryError::InvalidParameter);
    }
    let unit = scale
        .checked_mul(scale)
        .and_then(|v| v.checked_mul(scale))
        .ok_or(V3CarryError::ArithmeticOverflow)?;
    let product = a
        .checked_mul(b)
        .and_then(|v| v.checked_mul(c))
        .ok_or(V3CarryError::ArithmeticOverflow)?;
    let diff = product
        .checked_sub(unit)
        .ok_or(V3CarryError::ArithmeticOverflow)?;
    let bps_den = scale
        .checked_mul(scale)
        .ok_or(V3CarryError::ArithmeticOverflow)?;
    let closure = div_floor_i128(diff, bps_den)?;
    i64::try_from(closure).map_err(|_| V3CarryError::ArithmeticOverflow)
}

/// Cross-LST dislocation in bps between a DEX price and a Sanctum stake-pool NAV,
/// both encoded as Q64 unsigned fixed point. Positive means the DEX trades at a premium
/// to stake-pool NAV; negative means a discount.
pub fn cross_lst_dislocation_bps(
    dex_price_x64: u128,
    stake_pool_nav_x64: u128,
) -> Result<i64, V3CarryError> {
    if dex_price_x64 == 0 || stake_pool_nav_x64 == 0 {
        return Err(V3CarryError::ZeroNav);
    }
    let (diff, negative) = if dex_price_x64 >= stake_pool_nav_x64 {
        (
            dex_price_x64
                .checked_sub(stake_pool_nav_x64)
                .ok_or(V3CarryError::ArithmeticOverflow)?,
            false,
        )
    } else {
        (
            stake_pool_nav_x64
                .checked_sub(dex_price_x64)
                .ok_or(V3CarryError::ArithmeticOverflow)?,
            true,
        )
    };
    let scaled = diff
        .checked_mul(BPS_DENOMINATOR as u128)
        .ok_or(V3CarryError::ArithmeticOverflow)?;
    let bps = scaled
        .checked_div(stake_pool_nav_x64)
        .ok_or(V3CarryError::ZeroNav)?;
    let magnitude = i64::try_from(bps).map_err(|_| V3CarryError::ArithmeticOverflow)?;
    if negative {
        magnitude
            .checked_neg()
            .ok_or(V3CarryError::ArithmeticOverflow)
    } else {
        Ok(magnitude)
    }
}

/// BlenderVaults interoperable hedge split hook.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlenderInterop {
    pub f_lp_bps: u16,
    pub f_perp_bps: u16,
}

impl BlenderInterop {
    /// Sum of the two hedge legs in bps; conserved splits always return `10_000`.
    pub fn conserved_sum_bps(&self) -> u32 {
        self.f_lp_bps as u32 + self.f_perp_bps as u32
    }

    /// True when `f_lp + f_perp == 10000`.
    pub fn is_balanced(&self) -> bool {
        self.conserved_sum_bps() == BPS_DENOMINATOR as u32
    }
}

/// Computes `f_LP = floor(L * 10000 / (L + w_b))` and `f_perp = 10000 - f_LP`
/// so that `f_lp + f_perp == 10000` identically for every accepted input.
pub fn blender_hedge_ratio_hook(
    leverage_bps: u32,
    base_weight_bps: u16,
) -> Result<BlenderInterop, V3CarryError> {
    if leverage_bps == 0 || base_weight_bps as u32 > BPS_DENOMINATOR as u32 {
        return Err(V3CarryError::InvalidParameter);
    }
    let den = (leverage_bps as u128)
        .checked_add(base_weight_bps as u128)
        .ok_or(V3CarryError::ArithmeticOverflow)?;
    let lp_num = (leverage_bps as u128)
        .checked_mul(BPS_DENOMINATOR as u128)
        .ok_or(V3CarryError::ArithmeticOverflow)?;
    let lp = lp_num
        .checked_div(den)
        .ok_or(V3CarryError::InvalidParameter)?;
    let f_lp_bps = u16::try_from(lp).map_err(|_| V3CarryError::ArithmeticOverflow)?;
    let f_perp_bps = (BPS_DENOMINATOR as u16)
        .checked_sub(f_lp_bps)
        .ok_or(V3CarryError::InvalidParameter)?;
    let split = BlenderInterop {
        f_lp_bps,
        f_perp_bps,
    };
    if f_lp_bps
        .checked_add(f_perp_bps)
        .map(|sum| sum == BPS_DENOMINATOR as u16)
        != Some(true)
    {
        return Err(V3CarryError::InvalidHedgeSplit);
    }
    Ok(split)
}

/// Returns the Token-2022 native metadata flag.
pub fn t22_native_metadata_flag() -> bool {
    T22_NATIVE_METADATA_FLAG
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{evaluate_slot_ref_fee, RatchetState, DEFAULT_SLOW_WINDOW_SLOTS};

    #[test]
    fn calm_preset_is_zero_bps_floor_with_bot_ratchet() {
        let cfg = v3_calm_preset();
        assert_eq!(cfg.base_bps, 0);
        assert_eq!(cfg.validate(), Ok(()));
        assert_eq!(cfg.slow_window_slots, DEFAULT_SLOW_WINDOW_SLOTS);

        let g_busy = RatchetState {
            last_slot: 100,
            fast_slot_hits: 10,
            slow_milli_hits: 0,
        };
        let (bystander_bps, _, _) =
            evaluate_slot_ref_fee(&cfg, g_busy, RatchetState::default(), 500_000, 100)
                .expect("bystander fee");
        assert_eq!(bystander_bps, 0);

        let (dust_bps, g_dust, a_dust) =
            evaluate_slot_ref_fee(&cfg, g_busy, RatchetState::default(), 50, 100)
                .expect("dust fee");
        assert_eq!(dust_bps, 0);
        assert_eq!(g_dust, g_busy);
        assert_eq!(a_dust, RatchetState::default());

        let repeat_actor = RatchetState {
            last_slot: 100,
            fast_slot_hits: 2,
            slow_milli_hits: 0,
        };
        let (bot_bps, _, _) =
            evaluate_slot_ref_fee(&cfg, g_busy, repeat_actor, 500_000, 100)
                .expect("bot fee");
        assert!(bot_bps > 0 && bot_bps <= cfg.cap_bps);
    }

    #[test]
    fn clmm_tight_deadzone_is_narrower_than_wide_deadzone() {
        let sizing = clmm_and_deadzone_size(10, 100_000, 10_000).expect("deadzone sizing");
        assert!(sizing.tight_break_even_bps > 0);
        assert!(sizing.tight_break_even_bps < sizing.wide_break_even_bps);
        assert!(sizing.preferred_is_tight(sizing.tight_break_even_bps));
        assert!(!sizing.preferred_is_tight(sizing.wide_break_even_bps));
        assert_eq!(
            deadzone_break_even_bps(0, 10_000).expect("zero fee deadzone"),
            0
        );
        assert_eq!(
            deadzone_break_even_bps(10, 0),
            Err(V3CarryError::InvalidParameter)
        );
        assert_eq!(integer_sqrt_u128(0).expect("sqrt zero"), 0);
        assert_eq!(integer_sqrt_u128(1).expect("sqrt one"), 1);
        assert_eq!(integer_sqrt_u128(8_000_000_000).expect("sqrt large"), 89_442);
    }

    #[test]
    fn triangle_closure_detects_profitable_and_unprofitable_cycles() {
        let profitable = triangle_closure_bps(30, 20, -10).expect("profitable cycle");
        assert_eq!(profitable, 40);
        let losing = triangle_closure_bps(-10, -20, 10).expect("losing cycle");
        assert!(losing < 0);
        let flat = triangle_closure_bps(0, 0, 0).expect("flat cycle");
        assert_eq!(flat, 0);
        assert_eq!(
            triangle_closure_bps(-10_000, 10, 10),
            Err(V3CarryError::InvalidParameter)
        );
        // Higher fee drag on a leg reduces net closure.
        let with_fee = triangle_closure_bps(25, 20, -10).expect("fee-adjusted cycle");
        assert!(with_fee < profitable);
    }

    #[test]
    fn cross_lst_dislocation_reports_premium_and_discount() {
        let nav = 100u128 << 64;
        let premium = (nav * 102) / 100;
        let discount = (nav * 98) / 100;
        assert_eq!(
            cross_lst_dislocation_bps(premium, nav).expect("premium"),
            200
        );
        assert_eq!(
            cross_lst_dislocation_bps(discount, nav).expect("discount"),
            -200
        );
        assert_eq!(cross_lst_dislocation_bps(nav, nav).expect("par"), 0);
        assert_eq!(
            cross_lst_dislocation_bps(nav, 0),
            Err(V3CarryError::ZeroNav)
        );
        assert_eq!(
            cross_lst_dislocation_bps(0, nav),
            Err(V3CarryError::ZeroNav)
        );
    }

    #[test]
    fn blender_interop_conserves_lp_plus_perp() {
        let spot = blender_hedge_ratio_hook(30_000, 10_000).expect("spot split");
        assert_eq!(spot.f_lp_bps, 7_500);
        assert_eq!(spot.f_perp_bps, 2_500);
        assert_eq!(spot.conserved_sum_bps(), 10_000);
        assert!(spot.is_balanced());

        let cpmm = blender_hedge_ratio_hook(30_000, 5_000).expect("cpmm split");
        assert_eq!(cpmm.f_lp_bps, 8_571);
        assert_eq!(cpmm.f_perp_bps, 1_429);
        assert!(cpmm.is_balanced());

        let extreme = blender_hedge_ratio_hook(u32::MAX, 10_000).expect("extreme split");
        assert!(extreme.is_balanced());
        assert_eq!(extreme.f_lp_bps, 9_999);
        assert_eq!(extreme.f_perp_bps, 1);

        assert_eq!(
            blender_hedge_ratio_hook(0, 10_000),
            Err(V3CarryError::InvalidParameter)
        );
        assert_eq!(
            blender_hedge_ratio_hook(10_000, 10_001),
            Err(V3CarryError::InvalidParameter)
        );
    }

    #[test]
    fn t22_native_metadata_flag_is_enabled() {
        assert!(T22_NATIVE_METADATA_FLAG);
        assert!(t22_native_metadata_flag());
    }
}
