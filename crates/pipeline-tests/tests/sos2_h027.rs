//! SOS audit 2, H027: the admin could block every `register_strategy` by pointing
//! `listing_fee_recipient` at an account the runtime write-demotes, because the recipient
//! is an unconditional `#[account(mut, address = config.listing_fee_recipient)]`.
//!
//! Status: fixed. The router stores only a recipient that is writable and
//! owned by the system program, so a program, a sysvar, a program's PDA or a multisig's
//! state account is refused, at initialisation and at every update.

#![allow(clippy::result_large_err)]

mod common;

use common::*;
use pipeline_client::{self as client, pda, Instruction, Pubkey};
use solana_keypair::Keypair;
use solana_signer::Signer;

struct Registration {
    program: Pubkey,
    owner: Keypair,
}

fn new_registration(env: &mut Env) -> Registration {
    let program = Pubkey::new_unique();
    let owner = Keypair::new();
    env.svm.airdrop(&owner.pubkey(), SOL).unwrap();
    env.deploy_strategy(&program, "test_strategy_cp", &owner.pubkey());
    Registration { program, owner }
}

fn register_ix(r: &Registration, payer: &Pubkey, recipient: &Pubkey) -> Instruction {
    client::register_strategy(
        payer,
        &r.owner.pubkey(),
        &r.program,
        recipient,
        "https://example.com/strategy.json",
        u64::MAX,
    )
}

fn set_config(env: &mut Env, fee: Option<u64>, recipient: Option<Pubkey>) {
    try_set_config(env, fee, recipient).expect("admin update_config");
}

fn try_set_config(env: &mut Env, fee: Option<u64>, recipient: Option<Pubkey>) -> TxResult {
    let ix = client::update_config(
        &env.admin.pubkey(),
        &client::UpdateConfigArgs {
            listing_fee_lamports: fee,
            listing_fee_recipient: recipient,
            ..Default::default()
        },
    );
    env.send(&[ix], &[])
}

fn freeze(env: &mut Env) {
    set_upgrade_authority(&mut env.svm, &client::PROGRAM_ID, None);
}

fn try_register(env: &mut Env, recipient: &Pubkey) -> Result<(), String> {
    let r = new_registration(env);
    let payer = env.admin.pubkey();
    let ix = register_ix(&r, &payer, recipient);
    match env.send(&[ix], &[&r.owner]) {
        Ok(_) => {
            assert!(env.svm.get_account(&pda::strategy(&r.program)).is_some());
            Ok(())
        }
        Err(failed) => {
            assert!(
                env.svm.get_account(&pda::strategy(&r.program)).is_none(),
                "failed registration left a Strategy account"
            );
            let logs = failed.meta.logs.join(" | ");
            Err(format!("{:?} :: {}", failed.err, logs))
        }
    }
}

/// Recipients to probe: (label, key). Reserved keys are runtime-demoted to read-only; the
/// executables are not necessarily demoted but may not be writable or creditable.
fn candidates(env: &Env) -> Vec<(&'static str, Pubkey)> {
    let rent = client::pubkey!("SysvarRent111111111111111111111111111111111");
    let clock = client::pubkey!("SysvarC1ock11111111111111111111111111111111");
    let compute_budget = client::pubkey!("ComputeBudget111111111111111111111111111111");
    let token = client::pubkey!("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");
    let _ = env;
    vec![
        ("System program / Pubkey::default()", Pubkey::default()),
        ("Rent sysvar", rent),
        ("Clock sysvar", clock),
        ("ComputeBudget builtin", compute_budget),
        ("router program id", client::PROGRAM_ID),
        ("SPL Token program (executable)", token),
        ("router config PDA", pda::config()),
    ]
}

/// Every address that would block registrations or strand the fees is refused, before and
/// after the freeze and at any fee, and the config is left alone.
#[test]
fn h027_unusable_recipients_are_refused() {
    for frozen in [false, true] {
        let mut env = Env::new();
        if frozen {
            freeze(&mut env);
        }
        let mut bad = candidates(&env);
        // A Squads multisig's own account is like this one: owned by a program, with data.
        let state = Pubkey::new_unique();
        env.svm
            .set_account(
                state,
                solana_account::Account {
                    lamports: SOL,
                    data: vec![0; 100],
                    owner: Pubkey::new_unique(),
                    ..Default::default()
                },
            )
            .unwrap();
        bad.push(("another program's state account", state));
        let before = env.account_data(&pda::config());
        for (label, key) in bad {
            for fee in [None, Some(0), Some(LISTING_FEE)] {
                let result = try_set_config(&mut env, fee, Some(key));
                let failed = result.expect_err(label);
                let logs = failed.meta.logs.join("\n");
                assert!(
                    logs.contains("BadFeeRecipient") || logs.contains("ConstraintMut"),
                    "{label}: {logs}"
                );
                assert_eq!(env.account_data(&pda::config()), before, "{label}");
            }
        }
        // Registration still works with the recipient the config had.
        let recipient = env.listing_fee_recipient;
        try_register(&mut env, &recipient).expect("registration");
    }
}

/// Wallets work: one that doesn't exist yet and one that holds SOL.
#[test]
fn h027_wallets_are_accepted() {
    for fee in [0u64, LISTING_FEE] {
        let mut env = Env::new();
        freeze(&mut env);
        let funded = env.funded_keypair().pubkey();
        for recipient in [Pubkey::new_unique(), funded] {
            set_config(&mut env, Some(fee), Some(recipient));
            try_register(&mut env, &recipient).unwrap_or_else(|e| panic!("fee {fee}: {e}"));
        }
    }
}

/// The recipient in the arguments must be the account passed, and passing none is an error,
/// so the check can't be sidestepped.
#[test]
fn h027_the_checked_account_is_the_stored_one() {
    let mut env = Env::new();
    let bad = pda::config();
    let args = client::UpdateConfigArgs {
        listing_fee_recipient: Some(bad),
        ..Default::default()
    };
    let good = client::AccountMeta::new(Pubkey::new_unique(), false);
    let none = client::AccountMeta::new_readonly(client::PROGRAM_ID, false);
    for account in [good, none] {
        let mut ix = client::update_config(&env.admin.pubkey(), &args);
        assert_eq!(ix.accounts[2].pubkey, bad);
        ix.accounts[2] = account;
        assert_fails_with(env.send(&[ix], &[]), "BadFeeRecipient");
    }
}

/// Anyone but the admin cannot do it (access control sanity).
#[test]
fn h027_non_admin_cannot_change_recipient() {
    let mut env = Env::new();
    freeze(&mut env);
    let attacker = env.funded_keypair();
    let ix = client::update_config(
        &attacker.pubkey(),
        &client::UpdateConfigArgs {
            listing_fee_recipient: Some(Pubkey::default()),
            ..Default::default()
        },
    );
    assert!(env.send(&[ix], &[&attacker]).is_err());
}
