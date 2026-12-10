//! The MetaDAO futarchy v0.6 AMM, computed the way `spot_swap` and `conditional_swap` do.
//!
//! A futarchy DAO holds one spot pool, plus a pass and a fail pool while a proposal is
//! live. Every pool is a constant-product pool with a 0.5% protocol fee taken from the
//! input. While a proposal is live, each swap is followed by an arbitrage between the
//! spot pool and the conditional pools, and part of its profit goes to the trader. The
//! output a trader receives therefore depends on all three pools, and this module
//! reproduces it to the unit so `pipeline_quote` and `pipeline_swap` agree.
//!
//! Reference: `programs/futarchy/src/state/futarchy_amm.rs` in
//! <https://github.com/metaDAOproject/programs>. Arithmetic, rounding, the 100-step
//! arbitrage search and the order of operations follow it exactly. Where futarchy would
//! panic (an empty pool, an overflow), these functions return an error, so a quote fails
//! exactly when the swap would.
//!
//! The TWAP oracles that futarchy updates on every swap don't affect reserves, so they
//! are left out.

/// Futarchy's taker fee, paid to the protocol from the input (`PROTOCOL_TAKER_FEE_BPS`).
pub const PROTOCOL_TAKER_FEE_BPS: u128 = 50;
/// Futarchy's LP fee (`LP_TAKER_FEE_BPS`); zero in v0.6.
pub const LP_TAKER_FEE_BPS: u128 = 0;
pub const MAX_BPS: u128 = 10_000;

/// Why futarchy would refuse a swap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AmmError {
    /// A pool on the swap's path has an empty side.
    EmptyPool,
    /// The market doesn't exist in this pool state (pass or fail with no live proposal).
    MarketClosed,
    /// An amount overflowed, or one of futarchy's invariant checks failed.
    Math,
}

type AmmResult<T> = Result<T, AmmError>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwapType {
    /// Quote in, base out.
    Buy,
    /// Base in, quote out.
    Sell,
}

impl SwapType {
    fn opposite(self) -> Self {
        match self {
            SwapType::Buy => SwapType::Sell,
            SwapType::Sell => SwapType::Buy,
        }
    }
}

/// Which of a DAO's pools a swap trades in. Encoded as futarchy's `Market` enum.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Market {
    Spot,
    Pass,
    Fail,
}

/// A futarchy pool's reserves, as stored in the DAO account (without its oracle).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pool {
    pub quote_reserves: u64,
    pub base_reserves: u64,
    pub quote_protocol_fee_balance: u64,
    pub base_protocol_fee_balance: u64,
}

/// The DAO's pools: futarchy's `PoolState`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PoolState {
    /// No proposal is live.
    Spot { spot: Pool },
    /// A proposal is live: the pass and fail pools trade its conditional tokens.
    Futarchy { spot: Pool, pass: Pool, fail: Pool },
}

fn add(a: u64, b: u64) -> AmmResult<u64> {
    a.checked_add(b).ok_or(AmmError::Math)
}

fn sub(a: u64, b: u64) -> AmmResult<u64> {
    a.checked_sub(b).ok_or(AmmError::Math)
}

fn signed(a: u64) -> i64 {
    // Futarchy casts with `as`; amounts above i64::MAX don't occur in practice.
    a as i64
}

fn signed_sub(a: i64, b: i64) -> AmmResult<i64> {
    a.checked_sub(b).ok_or(AmmError::Math)
}

fn signed_add(a: i64, b: i64) -> AmmResult<i64> {
    a.checked_add(b).ok_or(AmmError::Math)
}

/// `floor(n / d)` for `d > 0`. sBPF has no 128-bit division, and the arbitrage search
/// divides a few hundred times per quote, so the common case (a 64-bit divisor and a
/// quotient that fits in 64 bits, which every swap output does) uses two 64-bit
/// divisions instead (Hacker's Delight, `divlu`). The result is the same as `n / d`.
fn div(n: u128, d: u128) -> u128 {
    let (high, low) = ((n >> 64) as u64, n as u64);
    if d >> 64 != 0 || high >= d as u64 {
        return n / d;
    }
    let d = d as u64;
    if high == 0 {
        return (low / d) as u128;
    }
    const B: u64 = 1 << 32;
    let shift = d.leading_zeros();
    let v = d << shift;
    let (v1, v0) = (v >> 32, v & (B - 1));
    let u32_ = if shift == 0 {
        high
    } else {
        (high << shift) | (low >> (64 - shift))
    };
    let u10 = low << shift;
    let (u1, u0) = (u10 >> 32, u10 & (B - 1));

    let mut q1 = u32_ / v1;
    let mut rem = u32_ - q1 * v1;
    while q1 >= B || q1 * v0 > B * rem + u1 {
        q1 -= 1;
        rem += v1;
        if rem >= B {
            break;
        }
    }
    let u21 = u32_
        .wrapping_mul(B)
        .wrapping_add(u1)
        .wrapping_sub(q1.wrapping_mul(v));
    let mut q0 = u21 / v1;
    rem = u21 - q0 * v1;
    while q0 >= B || q0 * v0 > B * rem + u0 {
        q0 -= 1;
        rem += v1;
        if rem >= B {
            break;
        }
    }
    (q1 * B + q0) as u128
}

impl Pool {
    pub fn k(&self) -> u128 {
        self.base_reserves as u128 * self.quote_reserves as u128
    }

    fn reserves(&self, swap_type: SwapType) -> (u64, u64) {
        match swap_type {
            SwapType::Buy => (self.quote_reserves, self.base_reserves),
            SwapType::Sell => (self.base_reserves, self.quote_reserves),
        }
    }

    fn apply(&mut self, swap_type: SwapType, input: u64, output: u64) -> AmmResult<()> {
        match swap_type {
            SwapType::Buy => {
                self.quote_reserves = add(self.quote_reserves, input)?;
                self.base_reserves = sub(self.base_reserves, output)?;
            }
            SwapType::Sell => {
                self.base_reserves = add(self.base_reserves, input)?;
                self.quote_reserves = sub(self.quote_reserves, output)?;
            }
        }
        Ok(())
    }

    /// A swap paying the protocol fee: futarchy's `Pool::swap`.
    pub fn swap(&mut self, input_amount: u64, swap_type: SwapType) -> AmmResult<u64> {
        let after_protocol_fee = div(
            input_amount as u128 * (MAX_BPS - PROTOCOL_TAKER_FEE_BPS),
            MAX_BPS,
        ) as u64;
        let protocol_fee = sub(input_amount, after_protocol_fee)?;
        match swap_type {
            SwapType::Buy => {
                self.quote_protocol_fee_balance =
                    add(self.quote_protocol_fee_balance, protocol_fee)?
            }
            SwapType::Sell => {
                self.base_protocol_fee_balance = add(self.base_protocol_fee_balance, protocol_fee)?
            }
        }
        let k = self.k();
        let (input_reserve, output_reserve) = self.reserves(swap_type);
        if input_reserve == 0 || output_reserve == 0 {
            return Err(AmmError::EmptyPool);
        }
        let after_lp_fee = after_protocol_fee as u128 * (MAX_BPS - LP_TAKER_FEE_BPS);
        let numerator = after_lp_fee
            .checked_mul(output_reserve as u128)
            .ok_or(AmmError::Math)?;
        let denominator = (input_reserve as u128 * MAX_BPS)
            .checked_add(after_lp_fee)
            .ok_or(AmmError::Math)?;
        let output = div(numerator, denominator) as u64;
        self.apply(swap_type, after_protocol_fee, output)?;
        if self.k() < k {
            return Err(AmmError::Math);
        }
        Ok(output)
    }

    /// A swap without fees, used by the arbitrage: futarchy's `Pool::feeless_swap`.
    /// Futarchy also checks that `k` didn't fall; it can't, because the output is rounded
    /// down, so the check is left out of this hot path.
    pub fn feeless_swap(&mut self, input_amount: u64, swap_type: SwapType) -> AmmResult<u64> {
        let (input_reserve, output_reserve) = self.reserves(swap_type);
        if input_reserve == 0 || output_reserve == 0 {
            return Err(AmmError::EmptyPool);
        }
        let numerator = input_amount as u128 * output_reserve as u128;
        let denominator = input_reserve as u128 + input_amount as u128;
        let output = div(numerator, denominator) as u64;
        self.apply(swap_type, input_amount, output)?;
        Ok(output)
    }

    fn simulate_swap(&self, input_amount: u64, swap_type: SwapType) -> AmmResult<u64> {
        self.clone().feeless_swap(input_amount, swap_type)
    }

    fn base_and_quote_with(&self, other: &Pool) -> AmmResult<(u64, u64)> {
        let quote = add(
            add(self.quote_reserves, other.quote_reserves)?,
            add(
                self.quote_protocol_fee_balance,
                other.quote_protocol_fee_balance,
            )?,
        )?;
        let base = add(
            add(self.base_reserves, other.base_reserves)?,
            add(
                self.base_protocol_fee_balance,
                other.base_protocol_fee_balance,
            )?,
        )?;
        Ok((quote, base))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ArbitrageResult {
    spot_profit: u64,
    pass_profit: u64,
    fail_profit: u64,
}

fn arbitrage_after_spot_swap(
    spot: &mut Pool,
    pass: &mut Pool,
    fail: &mut Pool,
    max_input: u64,
    swap_type: SwapType,
) -> AmmResult<ArbitrageResult> {
    let mut best_profit: i64 = 0;
    let mut best_input_amount = 0u64;
    let step_size = max_input / 100;
    let (spot_direction, conditional_direction) = (swap_type.opposite(), swap_type);

    for i in 1..=100u64 {
        let input_amount = i * step_size;
        let spot_output = spot.simulate_swap(input_amount, spot_direction)?;
        let pass_output = pass.simulate_swap(spot_output, conditional_direction)?;
        let fail_output = fail.simulate_swap(spot_output, conditional_direction)?;
        let conditional_output = pass_output.min(fail_output);
        let profit = signed_sub(signed(conditional_output), signed(input_amount))?;
        if profit > best_profit {
            best_profit = profit;
            best_input_amount = input_amount;
        } else {
            break;
        }
    }

    if best_input_amount == 0 {
        return Ok(ArbitrageResult::default());
    }

    let final_spot_output = spot.feeless_swap(best_input_amount, spot_direction)?;
    let final_pass_output = pass.feeless_swap(final_spot_output, conditional_direction)?;
    let final_fail_output = fail.feeless_swap(final_spot_output, conditional_direction)?;
    let final_conditional_output = final_pass_output.min(final_fail_output);
    let (pass_profit, fail_profit) = if final_pass_output > final_fail_output {
        (final_pass_output - final_conditional_output, 0)
    } else {
        (0, final_fail_output - final_conditional_output)
    };
    if final_conditional_output < best_input_amount
        || final_conditional_output - best_input_amount != best_profit as u64
    {
        return Err(AmmError::Math);
    }
    Ok(ArbitrageResult {
        spot_profit: best_profit as u64,
        pass_profit,
        fail_profit,
    })
}

fn arbitrage_after_conditional_swap(
    spot: &mut Pool,
    pass: &mut Pool,
    fail: &mut Pool,
    max_input: u64,
    swap_type: SwapType,
    market: Market,
) -> AmmResult<ArbitrageResult> {
    let mut best_profit: i64 = 0;
    let mut best_input_amount = 0u64;
    let step_size = max_input / 100;
    let (conditional_direction, spot_direction) = (swap_type.opposite(), swap_type);

    for i in 1..=100u64 {
        let input_amount = i * step_size;
        let mut temp_pass = *pass;
        let mut temp_fail = *fail;
        let pass_output = temp_pass.feeless_swap(input_amount, conditional_direction)?;
        let fail_output = temp_fail.feeless_swap(input_amount, conditional_direction)?;
        let conditional_output = pass_output.min(fail_output);
        let spot_output = spot.simulate_swap(conditional_output, spot_direction)?;
        let spot_profit = signed_sub(signed(spot_output), signed(input_amount))?;
        let (temp_pool, output) = match market {
            Market::Fail => (&mut temp_fail, fail_output),
            Market::Pass => (&mut temp_pass, pass_output),
            Market::Spot => return Err(AmmError::MarketClosed),
        };
        let remaining = output.saturating_sub(conditional_output);
        let profit_from_remaining = temp_pool.feeless_swap(remaining, spot_direction)?;
        let profit = signed_add(signed(profit_from_remaining), spot_profit)?;
        if profit > best_profit && spot_profit >= 0 {
            best_profit = profit;
            best_input_amount = input_amount;
        } else {
            break;
        }
    }

    if best_input_amount == 0 {
        return Ok(ArbitrageResult::default());
    }

    let final_pass_output = pass.feeless_swap(best_input_amount, conditional_direction)?;
    let final_fail_output = fail.feeless_swap(best_input_amount, conditional_direction)?;
    let final_conditional_output = final_pass_output.min(final_fail_output);
    let final_spot_output = spot.feeless_swap(final_conditional_output, spot_direction)?;
    let fail_profit = if final_fail_output > final_pass_output {
        fail.feeless_swap(final_fail_output - final_conditional_output, spot_direction)?
    } else {
        0
    };
    let pass_profit = if final_pass_output > final_fail_output {
        pass.feeless_swap(final_pass_output - final_conditional_output, spot_direction)?
    } else {
        0
    };
    let spot_profit = sub(final_spot_output, best_input_amount)?;
    Ok(ArbitrageResult {
        spot_profit,
        pass_profit,
        fail_profit,
    })
}

impl PoolState {
    /// The output of a swap of `input_amount` in `market`, applying it to the pools:
    /// futarchy's `PoolState::swap`.
    pub fn swap(
        &mut self,
        input_amount: u64,
        swap_type: SwapType,
        market: Market,
    ) -> AmmResult<u64> {
        match self {
            PoolState::Spot { spot } => {
                if market != Market::Spot {
                    return Err(AmmError::MarketClosed);
                }
                spot.swap(input_amount, swap_type)
            }
            PoolState::Futarchy { spot, pass, fail } => {
                let (pre_spot, pre_pass, pre_fail) = (*spot, *pass, *fail);
                let (spot_k, pass_k, fail_k) = (spot.k(), pass.k(), fail.k());
                let check_k = |spot: &Pool, pass: &Pool, fail: &Pool| {
                    if spot.k() < spot_k || pass.k() < pass_k || fail.k() < fail_k {
                        Err(AmmError::Math)
                    } else {
                        Ok(())
                    }
                };
                match market {
                    Market::Spot => {
                        let spot_output = spot.swap(input_amount, swap_type)?;
                        let arbitrage =
                            arbitrage_after_spot_swap(spot, pass, fail, spot_output, swap_type)?;
                        match swap_type {
                            SwapType::Buy => {
                                pass.base_protocol_fee_balance =
                                    add(pass.base_protocol_fee_balance, arbitrage.pass_profit)?;
                                fail.base_protocol_fee_balance =
                                    add(fail.base_protocol_fee_balance, arbitrage.fail_profit)?;
                            }
                            SwapType::Sell => {
                                pass.quote_protocol_fee_balance =
                                    add(pass.quote_protocol_fee_balance, arbitrage.pass_profit)?;
                                fail.quote_protocol_fee_balance =
                                    add(fail.quote_protocol_fee_balance, arbitrage.fail_profit)?;
                            }
                        }
                        check_k(spot, pass, fail)?;
                        add(spot_output, arbitrage.spot_profit)
                    }
                    Market::Pass | Market::Fail => {
                        let conditional_output = match market {
                            Market::Pass => pass.swap(input_amount, swap_type)?,
                            _ => fail.swap(input_amount, swap_type)?,
                        };
                        let arbitrage = arbitrage_after_conditional_swap(
                            spot,
                            pass,
                            fail,
                            conditional_output,
                            swap_type,
                            market,
                        )?;
                        // The other side's profit, and the spot profit split into it, go to
                        // the protocol; the traded side's go to the trader.
                        let (other, other_profit, own_profit) = match market {
                            Market::Pass => {
                                (&mut *fail, arbitrage.fail_profit, arbitrage.pass_profit)
                            }
                            _ => (&mut *pass, arbitrage.pass_profit, arbitrage.fail_profit),
                        };
                        let to_protocol = add(other_profit, arbitrage.spot_profit)?;
                        match swap_type {
                            SwapType::Buy => {
                                other.base_protocol_fee_balance =
                                    add(other.base_protocol_fee_balance, to_protocol)?
                            }
                            SwapType::Sell => {
                                other.quote_protocol_fee_balance =
                                    add(other.quote_protocol_fee_balance, to_protocol)?
                            }
                        }
                        let conditional_profit = add(own_profit, arbitrage.spot_profit)?;
                        check_k(spot, pass, fail)?;

                        // Futarchy's conservation checks: the traded side gains exactly the
                        // input and loses exactly the output; the other side is unchanged.
                        let output = add(conditional_output, conditional_profit)?;
                        let (traded_pre, traded_post, other_pre, other_post) = match market {
                            Market::Pass => (
                                pre_spot.base_and_quote_with(&pre_pass)?,
                                spot.base_and_quote_with(pass)?,
                                pre_spot.base_and_quote_with(&pre_fail)?,
                                spot.base_and_quote_with(fail)?,
                            ),
                            _ => (
                                pre_spot.base_and_quote_with(&pre_fail)?,
                                spot.base_and_quote_with(fail)?,
                                pre_spot.base_and_quote_with(&pre_pass)?,
                                spot.base_and_quote_with(pass)?,
                            ),
                        };
                        let ((quote_pre, base_pre), (quote_post, base_post)) =
                            (traded_pre, traded_post);
                        let conserved = match swap_type {
                            SwapType::Buy => {
                                quote_post == add(quote_pre, input_amount)?
                                    && base_post == sub(base_pre, output)?
                            }
                            SwapType::Sell => {
                                quote_post == sub(quote_pre, output)?
                                    && base_post == add(base_pre, input_amount)?
                            }
                        };
                        if !conserved || other_pre != other_post {
                            return Err(AmmError::Math);
                        }
                        Ok(output)
                    }
                }
            }
        }
    }

    /// What a swap would pay, without changing the pools.
    pub fn quote(&self, input_amount: u64, swap_type: SwapType, market: Market) -> AmmResult<u64> {
        let mut state = *self;
        state.swap(input_amount, swap_type, market)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Run with `cargo test -p strategy-metadao` in `programs/`. Swaps and quotes are
    // checked against futarchy itself in `crates/pipeline-tests/tests/metadao.rs`.
    #[test]
    fn fast_division_matches_u128_division() {
        let mut x: u128 = 0x9E37_79B9_7F4A_7C15_F39C_C060_5CED_C834;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for _ in 0..2_000_000 {
            let (a, b) = (next(), next());
            // Mix magnitudes so every branch and correction loop runs.
            let n = a >> (b % 128) as u32;
            let d = (b >> (64 + (a % 64) as u32)).max(1);
            assert_eq!(div(n, d), n / d, "{n} / {d}");
            let d = (b >> (a % 128) as u32).max(1);
            assert_eq!(div(n, d), n / d, "{n} / {d}");
        }
        for (n, d) in [
            (u128::MAX, 1),
            (u128::MAX, u64::MAX as u128),
            ((u64::MAX as u128) << 64, u64::MAX as u128),
            (
                ((u64::MAX - 1) as u128) << 64 | u64::MAX as u128,
                u64::MAX as u128,
            ),
            (1u128 << 64, 1 << 63),
            ((1u128 << 64) - 1, 3),
        ] {
            assert_eq!(div(n, d), n / d, "{n} / {d}");
        }
    }
}
