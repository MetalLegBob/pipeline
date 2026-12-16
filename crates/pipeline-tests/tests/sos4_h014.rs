//! Stronghold of Security audit 4, H014: a `Market` recorded before F-46 whose vault is
//! its own fee account.
//!
//! F-46 refuses such a vault in `record_market` only. Records already written keep it:
//! `Market` accounts are written once (`init`) and never rewritten or closed, and neither
//! `swap`/`route` (`execute_swap`) nor `sweep_fees` compares the fee account with the
//! market's vaults. This test writes a legacy record with the router binary that is live
//! on devnet (solana-verify hash 153c9f4f, built before F-46), then upgrades to the
//! working-tree router and shows what still acts on the record.
//!
//! The devnet binary is read from `SOS4_OLD_ROUTER` (default
//! `/private/tmp/pipeline-verified.so`). If it is missing, the legacy record is made by
//! rewriting the vault of an honest record, which yields the same account bytes.

#![allow(clippy::result_large_err)]

mod bok_swap_util;
mod common;

use std::path::PathBuf;

use bok_swap_util::*;
use common::*;
use pipeline_client::{self as client, pda, AccountMeta};
use pipeline_events::PipelineEvent;
use pipeline_strategy_interface::fees;
use solana_signer::Signer;

const RESERVE: u64 = 1_000_000_000;
const AMOUNT: u64 = 1_000_000;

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

/// An evil market between two new SPL mints whose A vault is the market's own A fee
/// account, recorded as a pre-F-46 router would have recorded it.
fn legacy_market(env: &mut Env) -> (EvilMarket, &'static str) {
    ensure_evil(env);
    let mint_a = env.create_mint(&TOKEN, 6, None, None);
    let mint_b = env.create_mint(&TOKEN, 6, None, None);
    let market = pda::market(&EVIL_ID, &evil_state(&mint_a, &mint_b));
    let fee_a = pda::fee_account(&market, &mint_a, &TOKEN);
    match old_router() {
        Some(path) => {
            load_router(env, &path);
            let m = evil_market(env, mint_a, TOKEN, mint_b, Some(fee_a), RESERVE);
            load_router(env, &sbf_dir().join("pipeline.so"));
            (m, "recorded by the devnet router binary")
        }
        None => {
            let mut m = evil_market(env, mint_a, TOKEN, mint_b, None, RESERVE);
            let mut account = env.svm.get_account(&m.market).unwrap();
            let at = account
                .data
                .windows(32)
                .position(|w| w == m.vault_a.as_ref())
                .expect("vault in the record");
            account.data[at..at + 32].copy_from_slice(fee_a.as_ref());
            env.svm.set_account(m.market, account).unwrap();
            m.vault_a = fee_a;
            (m, "record rewritten (devnet binary not found)")
        }
    }
}

#[test]
fn h014_a_legacy_record_with_its_fee_account_as_vault_is_still_swapped_and_swept() {
    let mut env = Env::new();
    let (m, how) = legacy_market(&mut env);
    println!("legacy record: {how}");
    let fee_a = pda::fee_account(&m.market, &m.mint_a, &TOKEN);
    assert_eq!(m.vault_a, fee_a);
    assert_eq!(env.market(&m.market).vaults[0], fee_a, "legacy record");

    // Control: the same configuration on a new market is refused by the new router.
    let mint_c = env.create_mint(&TOKEN, 6, None, None);
    let mint_d = env.create_mint(&TOKEN, 6, None, None);
    let state_cd = evil_state(&mint_c, &mint_d);
    let market_cd = pda::market(&EVIL_ID, &state_cd);
    let fee_c = pda::fee_account(&market_cd, &mint_c, &TOKEN);
    let vault_d = env.create_ata(&state_cd, &mint_d, &TOKEN);
    let creator = env.funded_keypair();
    let ix = client::create_market(&client::CreateMarket {
        creator: creator.pubkey(),
        strategy_program: EVIL_ID,
        market_state: state_cd,
        market_state_signs: false,
        init_data: vec![0],
        max_creator_lamports: MAX_SETUP_LAMPORTS,
        strategy_accounts: vec![
            AccountMeta::new_readonly(mint_c, false),
            AccountMeta::new_readonly(mint_d, false),
            AccountMeta::new(fee_c, false),
            AccountMeta::new(vault_d, false),
        ],
    });
    assert_fails_with(env.send(&[ix], &[&creator]), "VaultIsFeeAccount");

    // Re-registration can't replace the legacy record: the Market PDA is `init`.
    let stranger = env.funded_keypair();
    let ix = client::register_existing_market(&stranger.pubkey(), &EVIL_ID, &m.state, vec![]);
    assert_fails_with(env.send(&[ix], &[&stranger]), "already in use");
    assert_eq!(env.market(&m.market).vaults[0], fee_a, "record unchanged");

    // Swaps through the new router still pay the trader's input into the fee account.
    let (trader, trader_a) = env.trader_with(&m.mint_a, &TOKEN, 100 * AMOUNT);
    let trader_b = env.create_ata(&trader.pubkey(), &m.mint_b, &TOKEN);
    let mut fees_charged = 0;
    for _ in 0..3 {
        let before = balances(&env, &[trader_a, trader_b, fee_a]);
        let accounts = evil_swap_accounts(&m, &trader.pubkey(), &trader_a, &trader_b);
        let meta = send_swap(
            &mut env,
            client::swap(&accounts, &evil_args(HONEST, AMOUNT, 0)),
            &trader,
        )
        .expect("legacy market still swaps");
        let after = balances(&env, &[trader_a, trader_b, fee_a]);
        let (r, _) = reported(&meta);
        assert_eq!(r.net_sent, AMOUNT);
        assert_eq!(r.pipeline_fee, fees::pipeline_fee(AMOUNT));
        assert_eq!(before[0] - after[0], AMOUNT + r.pipeline_fee);
        assert_eq!(after[1] - before[1], AMOUNT, "trader paid by the strategy");
        assert_eq!(after[2] - before[2], AMOUNT + r.pipeline_fee);
        fees_charged += r.pipeline_fee;
    }
    let in_vault = env.token_balance(&fee_a);
    assert_eq!(in_vault, 3 * AMOUNT + fees_charged);

    // The strategy itself can't move anything out of that vault: the fee authority owns
    // it, and only `sweep_fees` signs for the fee authority. (Refund-more and steal-fees
    // both try to pay out of the input vault with the market state's signature.)
    for behaviour in [3u8, 6] {
        let mut accounts = evil_swap_accounts(&m, &trader.pubkey(), &trader_a, &trader_b);
        accounts
            .strategy_accounts
            .push(AccountMeta::new(fee_a, false));
        let r = send_swap(
            &mut env,
            client::swap(&accounts, &evil_args(behaviour, AMOUNT, 0)),
            &trader,
        );
        assert_fails_with(r, "owner does not match");
        assert_eq!(env.token_balance(&fee_a), in_vault);
    }

    // Anyone sweeps the whole vault to the treasury and the event calls it fees.
    let treasury_owner = env.treasury_owner;
    let treasury = env.create_ata(&treasury_owner, &m.mint_a, &TOKEN);
    let meta = env
        .send_paid_by(
            &stranger,
            &[client::sweep_fees(
                &m.market,
                &m.mint_a,
                &TOKEN,
                &treasury_owner,
                vec![],
            )],
            &[],
        )
        .expect("sweep_fees on the legacy market");
    let swept = events(&meta)
        .into_iter()
        .find_map(|e| match e {
            PipelineEvent::FeesSwept(s) => Some(s.amount),
            _ => None,
        })
        .expect("FeesSwept");
    assert_eq!(swept, in_vault);
    assert_eq!(env.token_balance(&treasury), in_vault);
    assert_eq!(env.token_balance(&fee_a), 0);
    println!(
        "swept {swept}: {fees_charged} Pipeline fees + {} of trade input the strategy \
         held in that vault",
        swept - fees_charged
    );
}
