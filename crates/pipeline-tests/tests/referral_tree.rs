//! Property-based and integration-style verification tests for Pipeline's infinite
//! recursive geometric referral fee engine and tiered, route-capped fee schedule.
//!
//! Direct unit tests against `programs/pipeline/src/referral.rs::engine` also run in
//! `cargo test --manifest-path programs/pipeline/Cargo.toml --lib`. Because
//! `programs/pipeline` lives outside the root Cargo workspace (per `programs/Cargo.toml`),
//! this crate-level suite mirrors the pure `engine` math, verifies source-constant parity
//! directly against `programs/pipeline/src/referral.rs`, and stress-tests deep trees,
//! route-cap enforcement, and exact fee conservation with `proptest`.

use proptest::prelude::*;

const REFERRAL_RS: &str = include_str!("../../../programs/pipeline/src/referral.rs");

const BPS_DENOMINATOR: u128 = 10_000;
const LEGACY_MAX_FEE_BPS: u16 = 25;
const MIN_RATIO_BPS: u16 = 1_000;
const MAX_RATIO_BPS: u16 = 7_500;
const DEFAULT_RATIO_BPS: u16 = 5_000;
const MAX_INLINE_DEPTH: usize = 8;
const MAX_ANCESTOR_WALK: usize = 64;
const NO_PARENT: [u8; 32] = [0u8; 32];

fn ceil_bps(amount: u64, bps: u16) -> u64 {
    if amount == 0 || bps == 0 {
        return 0;
    }
    let q = (amount as u128 * bps as u128).div_ceil(BPS_DENOMINATOR);
    u64::try_from(q).expect("bounded bps fits in u64")
}

fn floor_bps(amount: u64, bps: u16) -> u64 {
    if amount == 0 || bps == 0 {
        return 0;
    }
    ((amount as u128 * bps as u128) / BPS_DENOMINATOR) as u64
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Node {
    authority: [u8; 32],
    parent: [u8; 32],
    bind_seq: u64,
    depth: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Ledger {
    claimable: u64,
    pending: u64,
    claimed: u64,
}

fn key(n: u32) -> [u8; 32] {
    let mut out = [0u8; 32];
    out[..4].copy_from_slice(&n.to_le_bytes());
    out
}

fn run_deferred_tree(fee: u64, depth: usize, ratio_bps: u16) -> (u64, u64, usize) {
    let mut nodes = Vec::with_capacity(depth);
    let mut ledgers = Vec::with_capacity(depth);
    for i in 0..depth {
        let parent = if i == 0 { NO_PARENT } else { key(i as u32) };
        nodes.push(Node {
            authority: key((i + 1) as u32),
            parent,
            bind_seq: (i + 1) as u64,
            depth: i as u32,
        });
        ledgers.push(Ledger {
            claimable: 0,
            pending: 0,
            claimed: 0,
        });
    }
    let mut dust = 0u64;
    let mut steps = 0usize;
    if depth == 0 {
        return (0, fee, 0);
    }
    ledgers[depth - 1].pending = fee;
    for i in (0..depth).rev() {
        let p = ledgers[i].pending;
        if p == 0 {
            continue;
        }
        steps += 1;
        let earn = floor_bps(p, ratio_bps);
        ledgers[i].pending = 0;
        if earn == 0 {
            dust += p;
            break;
        }
        ledgers[i].claimable += earn;
        let rem = p - earn;
        if nodes[i].parent == NO_PARENT {
            dust += rem;
        } else {
            assert!(nodes[i - 1].bind_seq < nodes[i].bind_seq);
            ledgers[i - 1].pending += rem;
        }
    }
    let sum_claimable: u64 = ledgers.iter().map(|l| l.claimable).sum();
    let sum_pending: u64 = ledgers.iter().map(|l| l.pending).sum();
    assert_eq!(sum_pending, 0, "no balance may stay stuck in pending");
    (sum_claimable, dust, steps)
}

#[test]
fn referral_rs_keeps_expected_constants_and_bsl_license_notice() {
    assert!(REFERRAL_RS.contains("Business Source License 1.1"));
    assert!(REFERRAL_RS.contains("pub const LEGACY_MAX_FEE_BPS: u16 = 25;"));
    assert!(REFERRAL_RS.contains("pub const FEE_TIER_PASSTHROUGH_BPS: u16 = 0;"));
    assert!(REFERRAL_RS.contains("pub const FEE_TIER_LST_STABLE_BPS: u16 = 1;"));
    assert!(REFERRAL_RS.contains("pub const FEE_TIER_TIGHT_STABLE_BPS: u16 = 2;"));
    assert!(REFERRAL_RS.contains("pub const FEE_TIER_STANDARD_AMM_BPS: u16 = 5;"));
    assert!(REFERRAL_RS.contains("pub const DEFAULT_RATIO_BPS: u16 = 5_000;"));
    assert!(REFERRAL_RS.contains("pub const MIN_RATIO_BPS: u16 = 1_000;"));
    assert!(REFERRAL_RS.contains("pub const MAX_RATIO_BPS: u16 = 7_500;"));
    assert!(REFERRAL_RS.contains("pub const MAX_INLINE_DEPTH: usize = 8;"));
    assert!(REFERRAL_RS.contains("pub const MAX_ANCESTOR_WALK: usize = 64;"));
    assert!(REFERRAL_RS.contains("pub const REFERRAL: &[u8] = b\"referral\";"));
    // Hygiene: zero em/en dashes overall and zero unwrap() in production code.
    assert!(!REFERRAL_RS.contains('\u{2014}'));
    assert!(!REFERRAL_RS.contains('\u{2013}'));
    let prod = REFERRAL_RS
        .split("#[cfg(test)]")
        .next()
        .expect("referral.rs has test module");
    assert!(
        !prod.contains(".unwrap()"),
        "unwrap() found in production referral.rs"
    );
    assert!(prod.contains("pub struct SlotReferenceFeeConfig"));
    assert!(prod.contains("pub const ACTOR_RATCHET: &[u8] = b\"actor-ratchet\";"));
}

#[test]
fn deep_tree_beyond_ancestor_guard_cap_terminates_cleanly() {
    // Depth 256 >> MAX_ANCESTOR_WALK (64): deferred accrual handles arbitrary depth.
    const {
        assert!(256 > MAX_ANCESTOR_WALK);
    }
    let (paid, dust, steps) = run_deferred_tree(u64::MAX, 256, DEFAULT_RATIO_BPS);
    assert_eq!(paid + dust, u64::MAX);
    assert!(dust <= 1, "at r=1/2 dust must be <= 1, got {dust}");
    assert!(
        steps <= 65,
        "u64 halving must terminate within 65 steps, got {steps}"
    );
}

#[test]
fn route_fee_cap_beats_legacy_multihop_stacking() {
    let amount_in = 10_000_000u64;
    let legacy_3hop = ceil_bps(amount_in, 25) * 3; // 75 bps
    let once_lst = ceil_bps(amount_in, 1); // 1 bps once per route
    let once_amm = ceil_bps(amount_in, 5); // 5 bps once per route
    let passthrough = ceil_bps(amount_in, 0); // 0 bps passthrough
    assert_eq!(legacy_3hop, 75_000);
    assert_eq!(once_lst, 1_000);
    assert_eq!(once_amm, 5_000);
    assert_eq!(passthrough, 0);
    assert!(once_lst * 75 == legacy_3hop);
}

#[test]
fn inline_prefix_plus_deferred_tail_equals_full_deferred_tree() {
    let fee = 987_654_321u64;
    let ratio = DEFAULT_RATIO_BPS;
    let (full_paid, full_dust, _) = run_deferred_tree(fee, 30, ratio);

    let mut rem = fee;
    let mut inline_paid = 0u64;
    for _ in 0..MAX_INLINE_DEPTH {
        let e = floor_bps(rem, ratio);
        if e == 0 {
            break;
        }
        inline_paid += e;
        rem -= e;
    }
    let (tail_paid, tail_dust, _) = run_deferred_tree(rem, 30 - MAX_INLINE_DEPTH, ratio);
    assert_eq!(inline_paid + tail_paid, full_paid);
    assert_eq!(tail_dust, full_dust);
    assert_eq!(inline_paid + tail_paid + tail_dust, fee);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(500))]

    #[test]
    fn geometric_conservation_holds_for_any_fee_depth_and_ratio(
        fee in any::<u64>(),
        depth in 0usize..=80,
        ratio_bps in MIN_RATIO_BPS..=MAX_RATIO_BPS,
    ) {
        let (paid, dust, _steps) = run_deferred_tree(fee, depth, ratio_bps);
        prop_assert_eq!(paid.checked_add(dust), Some(fee));
        if ratio_bps == DEFAULT_RATIO_BPS && depth >= 64 {
            prop_assert!(dust <= 1);
        }
    }

    #[test]
    fn cumulative_route_cap_never_exceeds_configured_ceiling(
        route_cap in 0u16..=LEGACY_MAX_FEE_BPS,
        tiers in prop::collection::vec(0u16..=LEGACY_MAX_FEE_BPS, 1..=8),
        amount in any::<u64>(),
    ) {
        let mut used = 0u16;
        for t in tiers {
            let eff = t.min(route_cap);
            let hop_bps = eff.min(route_cap.saturating_sub(used));
            used += hop_bps;
        }
        prop_assert!(used <= route_cap);
        prop_assert!(used <= LEGACY_MAX_FEE_BPS);
        prop_assert!(ceil_bps(amount, used) <= ceil_bps(amount, route_cap));
    }

    #[test]
    fn slot_reference_slow_decay_is_monotone_in_elapsed_slots(
        hits in 0u32..=10_000,
        window in 1u64..=10_000,
        dt1 in 0u64..=12_000,
        extra_dt in 0u64..=5_000,
    ) {
        let decay = |h: u32, dt: u64, w: u64| -> u32 {
            if dt == 0 {
                h
            } else if dt >= w {
                0
            } else {
                ((h as u128 * (w - dt) as u128) / w as u128) as u32
            }
        };
        let dt2 = dt1.saturating_add(extra_dt);
        let d1 = decay(hits, dt1, window);
        let d2 = decay(hits, dt2, window);
        prop_assert!(d1 <= hits);
        prop_assert!(d2 <= d1);
        prop_assert_eq!(decay(hits, window, window), 0);
    }

    #[test]
    fn slot_reference_quadratic_ratchet_stays_bounded(
        base_bps in 0u16..=LEGACY_MAX_FEE_BPS,
        extra_cap in 0u16..=LEGACY_MAX_FEE_BPS,
        floor_bps in 0u16..=LEGACY_MAX_FEE_BPS,
        hits in 0u32..=500,
        free_refs in 0u32..=32,
        actor_slot_hits in 0u32..=20,
    ) {
        let cap_bps = base_bps.saturating_add(extra_cap).min(LEGACY_MAX_FEE_BPS);
        let n = hits.saturating_sub(free_refs) as u128;
        let raw = (base_bps as u128).saturating_add((floor_bps as u128).saturating_mul(n.saturating_mul(n)));
        let fast = if actor_slot_hits >= 3 {
            raw.min(cap_bps as u128) as u16
        } else {
            base_bps
        };
        prop_assert!(fast >= base_bps && fast <= cap_bps);
        if actor_slot_hits < 3 {
            prop_assert_eq!(fast, base_bps);
        }
    }
}
