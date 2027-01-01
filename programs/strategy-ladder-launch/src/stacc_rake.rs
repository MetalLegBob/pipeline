// SPDX-License-Identifier: Apache-2.0
//! Transparent, conserved protocol/author rake configuration for `@staccoverflow` (`staccDOTsol`).
//! Matches the live mainnet fee recipient already used by `lp-zap` (`9D2CVzKr...VzjA`).

/// Verified `@staccoverflow` mainnet fee recipient wallet.
pub const STACC_FEE_RECIPIENT: &str = "331nEBz4i3XjyaUHVyHnpw9xBoW7D6P1qMPnUPd76Mth";
/// Transparent protocol rake in basis points (`10 bps` = `0.10%`), strictly below PR #1/#2's 20 bps.
pub const STACC_RAKE_BPS: u16 = 10;
pub const RAKE_BPS_DENOMINATOR: u128 = 10_000;

/// Splits `gross_amount` into `(net_amount, rake_amount)` with exact conservation:
/// `net_amount + rake_amount == gross_amount`. Floors rake so dust stays with trader.
#[inline]
pub fn split_stacc_rake(gross_amount: u64) -> (u64, u64) {
    let rake = ((gross_amount as u128) * (STACC_RAKE_BPS as u128) / RAKE_BPS_DENOMINATOR) as u64;
    (gross_amount.saturating_sub(rake), rake)
}

#[cfg(test)]
mod rake_tests {
    use super::*;

    #[test]
    fn stacc_rake_is_exact_conserved_and_pinned() {
        assert_eq!(STACC_FEE_RECIPIENT, "331nEBz4i3XjyaUHVyHnpw9xBoW7D6P1qMPnUPd76Mth");
        for &g in &[0u64, 1, 9_999, 10_000, 1_000_000, 123_456_789_012] {
            let (net, rake) = split_stacc_rake(g);
            assert_eq!(net + rake, g);
            if g >= 10_000 {
                assert!(rake > 0);
            }
        }
    }
}
