//! Kani proofs for `output_integrator::settle`, the settlement of a trade whose integrator
//! is paid in the output: `ceil(received × bps / 10,000)` out of what arrived, with the
//! trader's minimum on what is left after every fee taken there.

use crate::fees::{ceil_bps, pipeline_fee};
use crate::output_integrator::{kept, settle};
use crate::settlement::{self, Measured, SettleError};

fn any_measured() -> Measured {
    Measured {
        input_before: kani::any(),
        input_after: kani::any(),
        output_before: kani::any(),
        output_after: kani::any(),
        vault_before: kani::any(),
        vault_after: kani::any(),
    }
}

/// Never panics on any input, and on success the fees taken in the output fit in what
/// arrived. Full domain, real `ceil_bps`.
#[kani::proof]
#[kani::solver(cadical)]
fn verify_output_integrator_settle_total() {
    let m = any_measured();
    let on_output: bool = kani::any();
    if let Ok(s) = settle(&m, kani::any(), kani::any(), kani::any(), on_output) {
        assert!(kept(&s, on_output).is_some());
    }
}

/// Against `settle` with no integrator and no minimum, for small balances and one rate:
/// the measured amounts and Pipeline's fee are the same, the integrator's fee is
/// `ceil_bps` of what arrived, and the swap is refused for its output exactly when what is
/// left is below the minimum (or below zero).
fn check(m: &Measured, amount_in: u64, min_out: u64, bps: u16) {
    let on_output: bool = kani::any();
    let base = if on_output {
        settlement::settle_fee_on_output(m, amount_in, 0, 0)
    } else {
        settlement::settle(m, amount_in, 0, 0)
    };
    let result = settle(m, amount_in, min_out, bps, on_output);
    let Ok(base) = base else {
        assert!(result == base);
        return;
    };
    let integrator_fee = ceil_bps(base.received, bps as u64).expect("small");
    let mut left = base.received as i128 - integrator_fee as i128;
    if on_output {
        assert!(base.pipeline_fee == pipeline_fee(base.received));
        left -= base.pipeline_fee as i128;
    }
    match result {
        Ok(s) => {
            assert!(left >= min_out as i128);
            assert!(kept(&s, on_output) == Some(left as u64));
            assert!(s.integrator_fee == integrator_fee);
            assert!(s.pipeline_fee == base.pipeline_fee);
            assert!(s.net_sent == base.net_sent);
            assert!(s.received == base.received);
            assert!(s.trader_spent == base.trader_spent);
            assert!(s.vault_kept == base.vault_kept);
        }
        Err(error) => {
            assert!(error == SettleError::InsufficientOutput);
            assert!(left < min_out as i128);
        }
    }
}

/// Bounded tier: balances and amounts below `2^12`, edge rates.
#[kani::proof]
#[kani::solver(cadical)]
fn verify_output_integrator_settle_charges_what_arrived_bounded() {
    const LIMIT: u64 = 1 << 12;
    let m = any_measured();
    for value in [
        m.input_before,
        m.input_after,
        m.output_before,
        m.output_after,
        m.vault_before,
        m.vault_after,
    ] {
        kani::assume(value < LIMIT);
    }
    let (amount_in, min_out): (u64, u64) = (kani::any(), kani::any());
    kani::assume(amount_in < LIMIT && min_out < LIMIT);
    with_edge_rate!(b => check(&m, amount_in, min_out, b as u16));
}
