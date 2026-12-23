//! Stronghold of Security audit 4, H059: the compute F-46 added to `record_market`, and
//! whether a strategy can make it worse by choosing its declared mint bytes.
//!
//! F-46 derives, for every declared mint, the market's fee account under SPL Token and
//! under Token-2022 (two `find_program_address` searches over the associated token
//! program, per mint). A search costs one `create_program_address` charge per bump it
//! tries, and the declared mints are bytes the strategy chooses (the router never reads
//! the mint accounts when recording), so a strategy can grind mints whose searches run
//! long.
//!
//! The measurements use `test-strategy-script`, whose market info is stored bytes, so the
//! mints and vaults can be anything. `register_existing_market` is measured on the router
//! that is live on devnet (built before F-46; `SOS4_OLD_ROUTER`, default
//! `/private/tmp/pipeline-verified.so`) and on the working-tree router, and the compute is
//! fitted against the number of bumps every search in the instruction tries, computed
//! here on the host.

#![allow(clippy::result_large_err)]

mod common;
mod router_batch;

use std::path::PathBuf;

use common::*;
use pipeline_client::{self as client, pda, Instruction, Pubkey};
use pipeline_strategy_interface as psi;
use router_batch::{set_lookup_table, FROZEN};
use solana_account::Account;
use solana_signer::Signer;

const SCRIPT_ID: Pubkey = Pubkey::new_from_array(*b"sos4-h059-script-strategy-progr!");
const TOKEN: Pubkey = client::TOKEN_PROGRAM_ID;
const TOKEN_2022: Pubkey = client::TOKEN_2022_PROGRAM_ID;
const ATA: Pubkey = client::ASSOCIATED_TOKEN_PROGRAM_ID;
const HOOK: Pubkey = client::pubkey!("BfAcC8daPZSS4iEYz1figEshePUr96gDFwtytn7DyNZ4");
const SAMPLES: usize = 30;
/// The script strategy's state layout: nonce, bump, info length (u16), info.
const STATE_LEN: usize = 512;
const INFO_LEN_AT: usize = 33;
const INFO_AT: usize = 35;

fn old_router() -> Option<PathBuf> {
    let path = std::env::var("SOS4_OLD_ROUTER")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/private/tmp/pipeline-verified.so"));
    path.exists().then_some(path)
}

fn load_router(env: &mut Env, path: &std::path::Path) {
    env.svm
        .add_program_from_file(client::PROGRAM_ID, path)
        .expect("router binary");
    let admin = env.admin.pubkey();
    set_upgrade_authority(&mut env.svm, &client::PROGRAM_ID, Some(&admin));
}

fn compute(units: u32) -> Instruction {
    let mut data = vec![2u8];
    data.extend_from_slice(&units.to_le_bytes());
    Instruction::new_with_bytes(
        client::pubkey!("ComputeBudget111111111111111111111111111111"),
        &data,
        vec![],
    )
}

/// How many bumps `find_program_address` tries for `seeds` under `program`.
fn attempts(seeds: &[&[u8]], program: &Pubkey) -> u64 {
    for bump in (0..=255u8).rev() {
        let bump_seed = [bump];
        let mut all: Vec<&[u8]> = seeds.to_vec();
        all.push(&bump_seed);
        if Pubkey::create_program_address(&all, program).is_ok() {
            return 256 - bump as u64;
        }
    }
    256
}

/// Bumps tried by F-46's two fee-account searches for one mint.
fn f46_attempts(fee_authority: &Pubkey, mint: &Pubkey) -> u64 {
    [TOKEN, TOKEN_2022]
        .iter()
        .map(|tp| attempts(&[fee_authority.as_ref(), tp.as_ref(), mint.as_ref()], &ATA))
        .sum()
}

/// Bumps tried by the searches `register_existing_market` ran before F-46 too: the
/// market PDA (Anchor's `init`) and the fee authority.
fn base_attempts(state: &Pubkey) -> u64 {
    let market = pda::market(&SCRIPT_ID, state);
    attempts(
        &[psi::seeds::MARKET, SCRIPT_ID.as_ref(), state.as_ref()],
        &client::PROGRAM_ID,
    ) + attempts(
        &[psi::seeds::FEE_AUTHORITY, market.as_ref()],
        &client::PROGRAM_ID,
    )
}

/// A script-strategy market state at a new address whose market info declares `mints`
/// with new vaults.
fn script_state(env: &mut Env, mints: &[Pubkey]) -> Pubkey {
    let info = psi::MarketInfo {
        mints: mints.iter().map(|k| k.to_bytes()).collect(),
        vaults: mints
            .iter()
            .map(|_| Pubkey::new_unique().to_bytes())
            .collect(),
        supports_exact_out: false,
    };
    let bytes = psi::encode_market_info(&info, None);
    let mut data = vec![0u8; STATE_LEN];
    data[INFO_LEN_AT..INFO_AT].copy_from_slice(&(bytes.len() as u16).to_le_bytes());
    data[INFO_AT..INFO_AT + bytes.len()].copy_from_slice(&bytes);
    let state = Pubkey::new_unique();
    let lamports = env.svm.minimum_balance_for_rent_exemption(STATE_LEN);
    env.svm
        .set_account(
            state,
            Account {
                lamports,
                data,
                owner: SCRIPT_ID,
                executable: false,
                rent_epoch: 0,
            },
        )
        .unwrap();
    state
}

fn register_cu(env: &mut Env, state: &Pubkey) -> u64 {
    let payer = env.admin.pubkey();
    let meta = env
        .send(
            &[
                compute(1_400_000),
                client::register_existing_market(&payer, &SCRIPT_ID, state, vec![]),
            ],
            &[],
        )
        .expect("register_existing_market");
    meta.compute_units_consumed
}

/// Least-squares fit `cu = a + k * x`.
fn fit(points: &[(f64, f64)]) -> (f64, f64) {
    let n = points.len() as f64;
    let mx = points.iter().map(|p| p.0).sum::<f64>() / n;
    let my = points.iter().map(|p| p.1).sum::<f64>() / n;
    let sxy: f64 = points.iter().map(|p| (p.0 - mx) * (p.1 - my)).sum();
    let sxx: f64 = points.iter().map(|p| (p.0 - mx) * (p.0 - mx)).sum();
    let k = sxy / sxx;
    (my - k * mx, k)
}

struct Sample {
    mints: usize,
    base: u64,
    f46: u64,
    cu: u64,
}

fn sample(env: &mut Env, mints: usize) -> Sample {
    let declared: Vec<Pubkey> = (0..mints).map(|_| Pubkey::new_unique()).collect();
    let state = script_state(env, &declared);
    let fee_authority = pda::fee_authority(&pda::market(&SCRIPT_ID, &state));
    Sample {
        mints,
        base: base_attempts(&state),
        f46: declared
            .iter()
            .map(|m| f46_attempts(&fee_authority, m))
            .sum(),
        cu: register_cu(env, &state),
    }
}

/// F-46's compute in `register_existing_market` (the same `record_market` runs in
/// `create_market`), with 2 to 4 random mints, on the devnet router and the new one.
#[test]
fn h059_f46_compute_in_record_market() {
    let mut env = Env::new();
    env.register(&SCRIPT_ID, "test_strategy_script");
    // Compares against the pre-F-46 router binary, which isn't in the repo; skip without it.
    let Some(old) = old_router() else {
        eprintln!("skipped: set SOS4_OLD_ROUTER to the pre-F-46 router binary");
        return;
    };

    let mut per_attempt = Vec::new();
    let mut fixed = std::collections::BTreeMap::new();
    for (label, path) in [("old", old), ("new", sbf_dir().join("pipeline.so"))] {
        load_router(&mut env, &path);
        for mints in 2..=4usize {
            let samples: Vec<Sample> = (0..SAMPLES).map(|_| sample(&mut env, mints)).collect();
            let with_f46 = label == "new";
            let points: Vec<(f64, f64)> = samples
                .iter()
                .map(|s| {
                    let x = s.base + if with_f46 { s.f46 } else { 0 };
                    (x as f64, s.cu as f64)
                })
                .collect();
            let (a, k) = fit(&points);
            let mean_cu = samples.iter().map(|s| s.cu).sum::<u64>() as f64 / SAMPLES as f64;
            let max_cu = samples.iter().map(|s| s.cu).max().unwrap();
            let mean_f46 = samples.iter().map(|s| s.f46).sum::<u64>() as f64 / SAMPLES as f64;
            assert!(samples.iter().all(|s| s.mints == mints));
            println!(
                "{label} router, {mints} mints: mean {mean_cu:.0} CU, max {max_cu}, \
                 fit {a:.0} + {k:.1} per bump tried (F-46 searches tried {mean_f46:.1} \
                 bumps on average)"
            );
            per_attempt.push(k);
            fixed.insert((label, mints), (a, mean_cu));
        }
    }
    for mints in 2..=4usize {
        let (a_old, mean_old) = fixed[&("old", mints)];
        let (a_new, mean_new) = fixed[&("new", mints)];
        println!(
            "{mints} mints: F-46 adds {:.0} CU on average; fixed part {:.0} CU, plus \
             ~1,500 CU per bump its {} searches try (expected 2 each)",
            mean_new - mean_old,
            a_new - a_old,
            2 * mints
        );
    }
    // Every search costs one `create_program_address` charge (1,500 CU) per bump tried.
    for k in per_attempt {
        assert!((1_450.0..1_700.0).contains(&k), "per-bump cost {k}");
    }
}

/// A strategy grinds its declared mints so F-46's searches run long. The cost of a search
/// grows by 1,500 CU per extra bump, and each extra bump halves the chance a random mint
/// gives it, so a mint whose two searches together try `b` bumps takes about `2^(b-2)`
/// candidates to find. Here: the best of 2^12 candidates per mint, 4 mints.
#[test]
fn h059_ground_mints_lengthen_the_searches() {
    let mut env = Env::new();
    env.register(&SCRIPT_ID, "test_strategy_script");
    let random = sample(&mut env, 4);

    // The market (and so its fee authority) depends only on the state address, which is
    // known before the mints are chosen.
    let declared_state = Pubkey::new_unique();
    let fee_authority = pda::fee_authority(&pda::market(&SCRIPT_ID, &declared_state));
    let mut ground = Vec::new();
    let mut tried = 0u64;
    for _ in 0..4 {
        let mut best = (0u64, Pubkey::default());
        for _ in 0..(1 << 12) {
            let mint = Pubkey::new_unique();
            let a = f46_attempts(&fee_authority, &mint);
            if a > best.0 {
                best = (a, mint);
            }
        }
        tried += best.0;
        ground.push(best.1);
    }
    // Write the state at the address the mints were ground for.
    let info = psi::MarketInfo {
        mints: ground.iter().map(|k| k.to_bytes()).collect(),
        vaults: ground
            .iter()
            .map(|_| Pubkey::new_unique().to_bytes())
            .collect(),
        supports_exact_out: false,
    };
    let bytes = psi::encode_market_info(&info, None);
    let mut data = vec![0u8; STATE_LEN];
    data[INFO_LEN_AT..INFO_AT].copy_from_slice(&(bytes.len() as u16).to_le_bytes());
    data[INFO_AT..INFO_AT + bytes.len()].copy_from_slice(&bytes);
    let lamports = env.svm.minimum_balance_for_rent_exemption(STATE_LEN);
    env.svm
        .set_account(
            declared_state,
            Account {
                lamports,
                data,
                owner: SCRIPT_ID,
                executable: false,
                rent_epoch: 0,
            },
        )
        .unwrap();
    let base = base_attempts(&declared_state);
    let cu = register_cu(&mut env, &declared_state);
    let extra_bumps = (tried + base) as i64 - (random.f46 + random.base) as i64;
    println!(
        "4 random mints: F-46 searches tried {} bumps, {} CU",
        random.f46, random.cu
    );
    println!(
        "4 ground mints (best of 4,096 each): F-46 searches tried {tried} bumps, {cu} CU \
         ({} CU more for {extra_bumps} more bumps tried in all searches)",
        cu as i64 - random.cu as i64
    );
    let per_bump = (cu as f64 - random.cu as f64) / extra_bumps as f64;
    assert!(
        (1_400.0..1_800.0).contains(&per_bump),
        "per extra bump {per_bump}"
    );
}

/// The router's side of a one-transaction graduation (`planGraduation`) with a hooked
/// Token-2022 token and a hooked Token-2022 quote, into a 2-mint and a 4-mint market:
/// `register_existing_market`, an `init_fee_account` per mint and `record_lookup_table`,
/// measured on the new router over fresh markets (the searches' bump depths vary).
#[test]
fn h059_router_side_of_a_hooked_graduation() {
    let mut env = Env::new();
    env.register(&SCRIPT_ID, "test_strategy_script");
    let payer = env.admin.pubkey();
    for count in [2usize, 4] {
        let mut totals = Vec::new();
        let mut last = (0, 0, 0);
        for _ in 0..10 {
            let token = env.create_mint(&TOKEN_2022, 6, None, Some(HOOK));
            let quote = env.create_mint(&TOKEN_2022, 9, None, Some(HOOK));
            let third = env.create_mint(&TOKEN, 6, None, None);
            let fourth = env.create_mint(&TOKEN_2022, 6, None, None);
            let mints = [token, quote, third, fourth][..count].to_vec();
            let programs = [TOKEN_2022, TOKEN_2022, TOKEN, TOKEN_2022][..count].to_vec();
            let state = script_state(&mut env, &mints);
            let market = pda::market(&SCRIPT_ID, &state);

            let register = register_cu(&mut env, &state);
            let mut ixs = vec![compute(1_400_000)];
            for (mint, tp) in mints.iter().zip(&programs) {
                ixs.push(client::init_fee_account(&payer, &market, mint, tp));
            }
            let fees = env
                .send(&ixs, &[])
                .expect("fee accounts")
                .compute_units_consumed;

            let record = env.market(&market);
            let required = client::lookup_table_addresses(&market, &record, &programs);
            let table = set_lookup_table(&mut env, &required, FROZEN);
            let lookup = env
                .send(
                    &[
                        compute(1_400_000),
                        client::record_lookup_table(&payer, &market, &table, &mints),
                    ],
                    &[],
                )
                .expect("record_lookup_table")
                .compute_units_consumed;
            totals.push(register + fees + lookup);
            last = (register, fees, lookup);
        }
        let mean = totals.iter().sum::<u64>() / totals.len() as u64;
        let max = *totals.iter().max().unwrap();
        println!(
            "{count}-mint hooked market, router side: e.g. register {} + fee accounts {} + \
             record_lookup_table {} CU; total mean {mean}, max {max} over 10 markets",
            last.0, last.1, last.2
        );
        // Addresses are random and each extra bump a search tries costs 1,500 CU, so one
        // market in many runs far above the average. The average is what stays put.
        assert!(mean < 250_000, "mean {mean}");
        assert!(max < 400_000, "max {max}");
    }
}
