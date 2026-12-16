//! The router changes the HackHack audit deferred to the next router change:
//!
//! * F-46: a new market record can't declare its own fee account as a vault, so a sweep
//!   can't move a newly recorded market's liquidity to the treasury (records written before
//!   F-46 are not re-checked; see `sos4_h014.rs`);
//! * F-57: `initialize_config` emits `ConfigChanged` (see also `sos2_h045.rs`) and binds
//!   the router's ProgramData by its address.
//!
//! (F-50, loader-v4 registration, is moot: loader-v4 was abandoned in Agave 4.3.)

#![allow(clippy::result_large_err)]

mod common;

use common::*;
use litesvm::LiteSVM;
use pipeline_client::{self as client, pda, AccountMeta, Instruction, Pubkey};
use solana_keypair::Keypair;
use solana_signer::Signer;

const TOKEN: Pubkey = client::TOKEN_PROGRAM_ID;
const TOKEN_2022: Pubkey = client::TOKEN_2022_PROGRAM_ID;
const EVIL_ID: Pubkey = client::pubkey!("Dyn7Jwr9xtQxs4Nyiun58mTAh278SXyqWFX6331uvT72");
const CP: Pubkey = CP_PROGRAM_ID;

// --------------------------------------------------------------------------------------
// F-46: a vault can't be the market's fee account
// --------------------------------------------------------------------------------------

struct EvilMints {
    mint_a: Pubkey,
    mint_b: Pubkey,
    state: Pubkey,
    market: Pubkey,
}

fn evil_mints(env: &mut Env) -> EvilMints {
    let mint_a = env.create_mint(&TOKEN, 6, None, None);
    let mint_b = env.create_mint(&TOKEN, 6, None, None);
    let state =
        Pubkey::find_program_address(&[b"evil", mint_a.as_ref(), mint_b.as_ref()], &EVIL_ID).0;
    EvilMints {
        mint_a,
        mint_b,
        state,
        market: pda::market(&EVIL_ID, &state),
    }
}

/// The hostile strategy records whatever vaults it is given and reports them as its
/// market info.
fn create_evil_market(
    env: &mut Env,
    mints: &EvilMints,
    vault_a: Pubkey,
    vault_b: Pubkey,
) -> TxResult {
    let creator = env.funded_keypair();
    let ix = client::create_market(&client::CreateMarket {
        creator: creator.pubkey(),
        strategy_program: EVIL_ID,
        market_state: mints.state,
        market_state_signs: false,
        init_data: vec![0],
        max_creator_lamports: MAX_SETUP_LAMPORTS,
        strategy_accounts: vec![
            AccountMeta::new_readonly(mints.mint_a, false),
            AccountMeta::new_readonly(mints.mint_b, false),
            AccountMeta::new(vault_a, false),
            AccountMeta::new(vault_b, false),
        ],
    });
    env.send(&[ix], &[&creator])
}

/// A vault equal to the market's fee account for its own mint is refused, under either
/// token program, whether or not that account exists yet: anyone can create a fee
/// account's associated token account before its market exists, so the router compares
/// addresses.
#[test]
fn f46_a_vault_cannot_be_the_markets_fee_account() {
    for (name, side_b, token_program, created_early) in [
        ("vault A is A's SPL fee account", false, TOKEN, false),
        ("vault B is B's SPL fee account", true, TOKEN, false),
        (
            "vault A is A's Token-2022 fee account",
            false,
            TOKEN_2022,
            false,
        ),
        (
            "vault A is A's SPL fee account, created early",
            false,
            TOKEN,
            true,
        ),
    ] {
        let mut env = Env::new();
        env.register(&EVIL_ID, "test_strategy_evil");
        let mints = evil_mints(&mut env);
        let mint = if side_b { mints.mint_b } else { mints.mint_a };
        let fee_account = pda::fee_account(&mints.market, &mint, &token_program);
        if created_early {
            let fee_authority = pda::fee_authority(&mints.market);
            assert_eq!(
                env.create_ata(&fee_authority, &mint, &token_program),
                fee_account
            );
        }
        let honest_a = env.create_ata(&mints.state, &mints.mint_a, &TOKEN);
        let honest_b = env.create_ata(&mints.state, &mints.mint_b, &TOKEN);
        let (vault_a, vault_b) = if side_b {
            (honest_a, fee_account)
        } else {
            (fee_account, honest_b)
        };
        assert_fails_with(
            create_evil_market(&mut env, &mints, vault_a, vault_b),
            "VaultIsFeeAccount",
        );
        assert!(
            env.svm.get_account(&mints.market).is_none(),
            "{name}: no market recorded"
        );
        eprintln!("ok (VaultIsFeeAccount): {name}");
    }
}

/// The same market with its own token accounts as vaults is recorded, and a later sweep
/// moves only fees: the vaults are untouched.
#[test]
fn f46_honest_vaults_are_recorded_and_sweeps_leave_them_alone() {
    let mut env = Env::new();
    env.register(&EVIL_ID, "test_strategy_evil");
    let mints = evil_mints(&mut env);
    let vault_a = env.create_ata(&mints.state, &mints.mint_a, &TOKEN);
    let vault_b = env.create_ata(&mints.state, &mints.mint_b, &TOKEN);
    create_evil_market(&mut env, &mints, vault_a, vault_b).expect("honest market");
    let market = env.market(&mints.market);
    assert_eq!(market.vaults[0], vault_a);
    assert_eq!(market.vaults[1], vault_b);

    let payer = env.admin.pubkey();
    env.send(
        &[client::init_fee_account(
            &payer,
            &mints.market,
            &mints.mint_a,
            &TOKEN,
        )],
        &[],
    )
    .expect("fee account");
    let fee_account = pda::fee_account(&mints.market, &mints.mint_a, &TOKEN);
    env.mint_to(&mints.mint_a, &TOKEN, &vault_a, 1_000);
    env.mint_to(&mints.mint_a, &TOKEN, &fee_account, 7);
    let treasury_owner = env.treasury_owner;
    let treasury = env.create_ata(&treasury_owner, &mints.mint_a, &TOKEN);
    env.send(
        &[client::sweep_fees(
            &mints.market,
            &mints.mint_a,
            &TOKEN,
            &treasury_owner,
            vec![],
        )],
        &[],
    )
    .expect("sweep");
    assert_eq!(env.token_balance(&treasury), 7);
    assert_eq!(env.token_balance(&vault_a), 1_000);
}

// --------------------------------------------------------------------------------------
// F-57: initialize_config
// --------------------------------------------------------------------------------------

fn bare_env() -> Env {
    let mut svm = LiteSVM::new();
    let admin = Keypair::new();
    svm.airdrop(&admin.pubkey(), 1_000 * SOL).unwrap();
    svm.add_program_from_file(client::PROGRAM_ID, sbf_dir().join("pipeline.so"))
        .expect("build programs first: scripts/build-programs.sh");
    set_upgrade_authority(&mut svm, &client::PROGRAM_ID, Some(&admin.pubkey()));
    Env {
        svm,
        admin,
        listing_fee_recipient: Pubkey::new_unique(),
        treasury_owner: Pubkey::new_unique(),
    }
}

/// `initialize_config` reads the router's own ProgramData by address. Another program's
/// ProgramData, even one whose upgrade authority is the signer, is refused.
#[test]
fn f57_initialize_config_binds_the_routers_program_data() {
    let mut env = bare_env();
    let admin = env.admin.pubkey();
    env.deploy_strategy(&CP, "test_strategy_cp", &admin);
    let args = client::ConfigArgs {
        listing_fee_lamports: LISTING_FEE,
        listing_fee_recipient: env.listing_fee_recipient,
        treasury_owner: env.treasury_owner,
    };
    let mut ix = client::initialize_config(&admin, &args);
    assert_eq!(
        ix.accounts[2].pubkey,
        pda::program_data(&client::PROGRAM_ID)
    );
    ix.accounts[2] = AccountMeta::new_readonly(pda::program_data(&CP), false);
    assert_fails_with(env.send(&[ix], &[]), "ConstraintSeeds");
    assert!(env.svm.get_account(&pda::config()).is_none());

    let meta = env
        .send(&[client::initialize_config(&admin, &args)], &[])
        .expect("initialize_config");
    assert!(matches!(
        events(&meta).as_slice(),
        [pipeline_events::PipelineEvent::ConfigChanged(_)]
    ));
}

/// The event's accounts can't be swapped either: Anchor's `event_cpi` checks them.
#[test]
fn f57_initialize_config_event_accounts_are_checked() {
    let mut env = bare_env();
    let admin = env.admin.pubkey();
    let args = client::ConfigArgs {
        listing_fee_lamports: LISTING_FEE,
        listing_fee_recipient: env.listing_fee_recipient,
        treasury_owner: env.treasury_owner,
    };
    let mut ix: Instruction = client::initialize_config(&admin, &args);
    let last = ix.accounts.len() - 2;
    ix.accounts[last] = AccountMeta::new_readonly(Pubkey::new_unique(), false);
    assert!(env.send(&[ix], &[]).is_err());
    assert!(env.svm.get_account(&pda::config()).is_none());
}
