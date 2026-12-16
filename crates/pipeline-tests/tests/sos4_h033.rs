//! SOS audit #4, H033, H058, H087: what a `pipeline-cpi` caller can trust in the router's
//! `RouteResult` and `SwapResult`.
//!
//! - H033: `RouteResult::spent()` added with unchecked `+` while `SwapResult::spent`
//!   saturated (both saturate now); and `spent()` is "what the swap was charged for",
//!   which is more than the trader's input account fell by when something refills that
//!   account during the call.
//! - H058: `padded` zero-extends short return data, so a `RouteResult` decodes as a
//!   `SwapResult` without an error (the reverse is refused by length).
//! - H087: `RouteResult` carries one hop's fees; later hops' fees are not in it.
//!
//! The route test reuses the refill set-up of `sos2_h010`: an SPL input mint and a
//! Token-2022 output mint whose `test-hook-refill` hook empties a stash into the trader's
//! input account during the strategy's payout. Here a third party funds the stash, as a
//! gift arriving in a calling program's account during its route.

#![allow(clippy::result_large_err)]

mod bok_swap_util;
mod common;

use bok_swap_util::*;
use common::*;
use pipeline_client::{self as client, pda, AccountMeta, Instruction, Pubkey};
use pipeline_strategy_interface::fees;
use solana_signer::Signer;

const RESERVE: u64 = 1_000_000_000;
const AMOUNT: u64 = 1_000_000;
const REFILL: u64 = 900_000;
const POOL_FEE_BPS: u16 = 30;
const INTEGRATOR_BPS: u16 = 100;

fn stash_authority() -> Pubkey {
    Pubkey::find_program_address(&[b"stash"], &REFILL_HOOK_ID).0
}

/// A refill-hooked Token-2022 mint whose hook empties `stash` into `target` on every
/// transfer (same as `sos2_h010::refill_mint`).
fn refill_mint(env: &mut Env, stash: Pubkey, target: Pubkey) -> RefillHook {
    if env.svm.get_account(&REFILL_HOOK_ID).is_none() {
        env.svm
            .add_program_from_file(REFILL_HOOK_ID, sbf_dir().join("test_hook_refill.so"))
            .unwrap();
    }
    let mint = env.create_mint(&TOKEN_2022, 6, None, Some(REFILL_HOOK_ID));
    let validation =
        Pubkey::find_program_address(&[b"extra-account-metas", mint.as_ref()], &REFILL_HOOK_ID).0;
    let mut init_data = b"refilini".to_vec();
    for (key, writable) in [
        (stash, 1u8),
        (stash_authority(), 0),
        (target, 1),
        (TOKEN, 0),
    ] {
        init_data.extend_from_slice(key.as_ref());
        init_data.push(writable);
    }
    let init = Instruction::new_with_bytes(
        REFILL_HOOK_ID,
        &init_data,
        vec![
            AccountMeta::new(env.admin.pubkey(), true),
            AccountMeta::new(validation, false),
            AccountMeta::new_readonly(mint, false),
            AccountMeta::new_readonly(client::SYSTEM_PROGRAM_ID, false),
        ],
    );
    env.send(&[init], &[]).expect("refill hook init");
    RefillHook {
        mint,
        stash,
        accounts: vec![
            AccountMeta::new_readonly(REFILL_HOOK_ID, false),
            AccountMeta::new_readonly(validation, false),
            AccountMeta::new(stash, false),
            AccountMeta::new_readonly(stash_authority(), false),
            AccountMeta::new(target, false),
            AccountMeta::new_readonly(TOKEN, false),
        ],
    }
}

/// A key of `pipeline-cpi`'s own address type (which this crate can't name).
fn same_type<T: From<[u8; 32]>>(_: &T, bytes: [u8; 32]) -> T {
    T::from(bytes)
}

/// The router's `RouteResult` encoding (Borsh, four little-endian u64s).
fn route_result_bytes(net_sent: u64, amount_out: u64, integrator: u64, input_fee: u64) -> Vec<u8> {
    borsh::to_vec(&client::RouteResult {
        net_sent,
        amount_out,
        integrator_fee: integrator,
        input_pipeline_fee: input_fee,
    })
    .unwrap()
}

/// H033 (overflow half), fixed: `RouteResult::spent` saturates like `SwapResult::spent`,
/// so a sum above `u64::MAX` can't panic or wrap in the caller.
#[test]
fn h033_route_spent_saturates_like_swap_spent() {
    let route = pipeline_cpi::RouteResult::decode(&route_result_bytes(u64::MAX - 1, 0, 1, 1))
        .expect("decodes");
    assert_eq!(route.spent(), u64::MAX, "RouteResult::spent saturates");

    let mint = pipeline_cpi::NATIVE_MINT;
    let mut bytes = Vec::new();
    for value in [u64::MAX - 1, 0, 1, 1] {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    bytes.extend_from_slice(mint.as_ref());
    let swap = pipeline_cpi::SwapResult::decode(&bytes).expect("decodes");
    assert_eq!(swap.spent(&mint), u64::MAX, "SwapResult::spent saturates");
}

/// H058. A `RouteResult` (32 bytes) decodes as a `SwapResult` (64 bytes) without an
/// error: `padded` zero-extends it, so `fee_mint` is the default key and the two fee
/// fields come out swapped. The reverse is refused because a `SwapResult` is longer.
#[test]
fn h058_a_route_result_decodes_as_a_swap_result() {
    let bytes = route_result_bytes(1_000, 2_000, 7, 3);
    let wrong = pipeline_cpi::SwapResult::decode(&bytes).expect("H058: accepted, no error");
    assert_eq!(wrong.net_sent, 1_000);
    assert_eq!(wrong.received, 2_000);
    assert_eq!(wrong.pipeline_fee, 7, "the route's integrator fee");
    assert_eq!(
        wrong.integrator_fee, 3,
        "the route's input-side Pipeline fee"
    );
    assert_eq!(wrong.fee_mint, Default::default(), "zero-extended");
    let input = pipeline_cpi::NATIVE_MINT;
    // `kept` is right by accident (fee_mint never equals a real mint), `spent` drops the
    // route's integrator fee: 1,000 + 3 instead of 1,000 + 3 + 7.
    assert_eq!(wrong.kept(&input), 2_000);
    assert_eq!(wrong.spent(&input), 1_003);
    let right = pipeline_cpi::RouteResult::decode(&bytes).unwrap();
    assert_eq!(right.spent(), 1_010);

    // A real `SwapResult` names a real mint in its last 32 bytes, so even with trailing
    // zeros trimmed it is longer than 32 bytes and `RouteResult::decode` refuses it.
    let mut swap = Vec::new();
    for value in [1_000u64, 2_000, 3, 7] {
        swap.extend_from_slice(&value.to_le_bytes());
    }
    swap.extend_from_slice(input.as_ref());
    assert!(pipeline_cpi::RouteResult::decode(&swap).is_err());
    // The empty result (all fields zero) decodes as either type. On chain,
    // `get_return_data` reports empty return data as `None`, which `pipeline-cpi` turns
    // into `NoRouterResult`, so only a caller decoding bytes itself can see this.
    assert!(pipeline_cpi::SwapResult::decode(&[]).is_ok());
    assert!(pipeline_cpi::RouteResult::decode(&[]).is_ok());
}

/// H033 (over-report half) and H058 against the real router. A one-hop route with an
/// integrator fee, through the honest CP strategy; a third party's stash refills the
/// trader's input account by `REFILL` during the call. The router charges on
/// `vault_kept = AMOUNT` (accepted design, SOS1-H018 / TR-012), and
/// `RouteResult::spent()` is `AMOUNT` plus both fees, while the trader's input account
/// fell by `REFILL` less. The difference is exactly the outside refill: tokens that
/// arrived in the caller's account during the call and that `spent()` does not separate.
#[test]
fn h033_route_spent_counts_an_outside_refill_as_spent() {
    let mut env = Env::new();
    let mint_in = env.create_mint(&TOKEN, 6, None, None);
    let (trader, trader_in) = env.trader_with(&mint_in, &TOKEN, 100 * AMOUNT);
    let stash = pda::associated_token(&stash_authority(), &mint_in, &TOKEN);
    let hook = refill_mint(&mut env, stash, trader_in);
    env.create_ata(&stash_authority(), &mint_in, &TOKEN);
    let m = setup_cp_market_with_mints(
        &mut env,
        mint_in,
        TOKEN,
        hook.mint,
        TOKEN_2022,
        RESERVE,
        RESERVE,
        POOL_FEE_BPS,
        hook.accounts.clone(),
    );
    let trader_out = env.create_ata(&trader.pubkey(), &hook.mint, &TOKEN_2022);
    let integrator = env.create_ata(&Pubkey::new_unique(), &mint_in, &TOKEN);
    // A third party (the mint authority here) funds the stash after the market's deposit,
    // which also runs the hook.
    env.mint_to(&mint_in, &TOKEN, &stash, REFILL);

    let mut accounts = cp_swap_accounts(
        &m,
        &trader.pubkey(),
        &mint_in,
        &trader_in,
        &hook.mint,
        &trader_out,
    );
    accounts.strategy_accounts.extend(hook.accounts.clone());
    let hops = [client::RouteHopSpec {
        accounts,
        fee_side: client::FeeSide::Input,
        extra: vec![],
    }];
    let ix = client::route(
        &trader.pubkey(),
        Some(integrator),
        &hops,
        AMOUNT,
        1,
        INTEGRATOR_BPS,
    );
    let before = env.token_balance(&trader_in);
    let meta = env
        .send(&[compute(1_000_000), ix], &[&trader])
        .unwrap_or_else(|e| panic!("route must succeed: {:?}", e.err));
    let debit = before - env.token_balance(&trader_in);
    assert_eq!(env.token_balance(&stash), 0, "setup: the hook refilled");

    assert_eq!(meta.return_data.program_id, client::PROGRAM_ID);
    let result = pipeline_cpi::RouteResult::decode(&meta.return_data.data).expect("decodes");
    let pipeline_fee = fees::pipeline_fee(AMOUNT);
    let integrator_fee = fees::ceil_bps(AMOUNT, INTEGRATOR_BPS as u64).unwrap();
    assert_eq!(result.net_sent, AMOUNT, "charged on what the vault kept");
    assert_eq!(result.input_pipeline_fee, pipeline_fee);
    assert_eq!(result.integrator_fee, integrator_fee);
    assert_eq!(result.spent(), AMOUNT + pipeline_fee + integrator_fee);
    assert_eq!(
        debit,
        AMOUNT - REFILL + pipeline_fee + integrator_fee,
        "the input account fell by the refill less"
    );
    assert_eq!(
        result.spent() - debit,
        REFILL,
        "H033: over-report == refill"
    );
    println!(
        "[H033] spent() {} vs measured debit {} (refill {REFILL})",
        result.spent(),
        debit
    );

    // H058 on real return data: the route's result read as a swap's.
    let wrong = pipeline_cpi::SwapResult::decode(&meta.return_data.data)
        .expect("H058: a route's return data decodes as a SwapResult");
    let input = same_type(&pipeline_cpi::NATIVE_MINT, mint_in.to_bytes());
    assert_eq!(wrong.fee_mint, Default::default());
    assert_eq!(wrong.pipeline_fee, integrator_fee, "fields shifted");
    assert_eq!(
        wrong.spent(&input),
        AMOUNT + pipeline_fee,
        "integrator fee lost"
    );
    println!(
        "[H058] route bytes ({} long) as SwapResult: {:?}",
        meta.return_data.data.len(),
        wrong
    );
}

/// H087. `RouteResult` has four fields and no per-hop breakdown: a route's later hops'
/// Pipeline fees (and a first hop's fee taken in its output) appear only in the per-hop
/// `SwapEvent`s, which an on-chain caller cannot read.
#[test]
fn h087_route_result_has_no_per_hop_fees() {
    assert_eq!(pipeline_cpi::RouteResult::LEN, 32, "four u64s");
    let r = pipeline_cpi::RouteResult::decode(&route_result_bytes(1, 2, 3, 4)).unwrap();
    // The struct's fields, exhaustively: a new field would break this pattern.
    let pipeline_cpi::RouteResult {
        net_sent,
        amount_out,
        integrator_fee,
        input_pipeline_fee,
    } = r;
    assert_eq!(
        (net_sent, amount_out, integrator_fee, input_pipeline_fee),
        (1, 2, 3, 4)
    );
}
