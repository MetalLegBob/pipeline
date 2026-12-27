//! Changing the router's admin: the admin proposes, the new admin accepts.

mod common;

use common::*;
use pipeline_client::{self as client, pda, AccountMeta, Pubkey};
use pipeline_events::PipelineEvent;
use solana_keypair::Keypair;
use solana_signer::Signer;

fn admin_of(env: &Env) -> Pubkey {
    client::decode_config(&env.account_data(&pda::config()))
        .expect("config")
        .admin
}

fn propose(env: &mut Env, new_admin: &Pubkey) {
    let admin = env.admin.pubkey();
    env.send(&[client::propose_admin(&admin, &admin, new_admin)], &[])
        .expect("propose_admin");
}

#[test]
fn the_new_admin_takes_over_only_by_accepting() {
    let mut env = Env::new();
    let old = env.admin.pubkey();
    let new = env.funded_keypair();
    propose(&mut env, &new.pubkey());
    assert_eq!(admin_of(&env), old, "a proposal changes nothing");

    let before = env.lamports(&new.pubkey());
    let rent = env.lamports(&pda::pending_admin());
    let meta = env
        .send(&[client::accept_admin(&new.pubkey())], &[&new])
        .expect("accept_admin");
    assert_eq!(admin_of(&env), new.pubkey());
    let events = events(&meta);
    let [PipelineEvent::ConfigChanged(event)] = &events[..] else {
        panic!("expected one ConfigChanged, got {events:?}");
    };
    assert_eq!(event.admin, new.pubkey());
    assert_eq!(event.listing_fee_lamports, LISTING_FEE);
    assert_eq!(event.listing_fee_recipient, env.listing_fee_recipient);
    assert_eq!(event.treasury_owner, env.treasury_owner);

    // The proposal is used up, and its rent went to the new admin.
    assert_eq!(env.lamports(&pda::pending_admin()), 0);
    assert_eq!(env.lamports(&new.pubkey()), before + rent);
    assert_fails_with(
        env.send(&[client::accept_admin(&new.pubkey())], &[&new]),
        "AccountNotInitialized",
    );
    // The old admin has no power left, including to propose.
    let ix = client::propose_admin(&old, &old, &old);
    assert_fails_with(env.send(&[ix], &[]), "NotAdmin");
}

#[test]
fn only_the_admin_proposes_and_only_the_proposed_key_accepts() {
    let mut env = Env::new();
    let (new, stranger) = (env.funded_keypair(), env.funded_keypair());
    let key = stranger.pubkey();
    let ix = client::propose_admin(&key, &key, &key);
    assert_fails_with(env.send(&[ix], &[&stranger]), "NotAdmin");

    propose(&mut env, &new.pubkey());
    assert_fails_with(
        env.send(&[client::accept_admin(&key)], &[&stranger]),
        "NotPendingAdmin",
    );
    // Naming the proposed admin without their signature doesn't work either.
    let mut unsigned = client::accept_admin(&new.pubkey());
    unsigned.accounts[0] = AccountMeta::new(new.pubkey(), false);
    assert_fails_with(env.send(&[unsigned], &[]), "AccountNotSigner");
    assert_eq!(admin_of(&env), env.admin.pubkey());
}

#[test]
fn a_new_proposal_replaces_the_last_and_proposing_yourself_withdraws_it() {
    let mut env = Env::new();
    let (first, second) = (env.funded_keypair(), env.funded_keypair());
    propose(&mut env, &first.pubkey());
    propose(&mut env, &second.pubkey());
    assert_fails_with(
        env.send(&[client::accept_admin(&first.pubkey())], &[&first]),
        "NotPendingAdmin",
    );
    let admin = env.admin.pubkey();
    propose(&mut env, &admin);
    assert_fails_with(
        env.send(&[client::accept_admin(&second.pubkey())], &[&second]),
        "NotPendingAdmin",
    );
    assert_eq!(admin_of(&env), admin);
}

/// SOL sent to the proposal's address in advance can't stop a proposal, and another payer
/// can fund it (a multisig vault may hold no SOL).
#[test]
fn a_prefunded_address_and_a_separate_payer_work() {
    let mut env = Env::new();
    let dust = env.svm.minimum_balance_for_rent_exemption(0);
    env.svm.airdrop(&pda::pending_admin(), dust).unwrap();
    let (payer, new) = (env.funded_keypair(), Keypair::new());
    let ix = client::propose_admin(&env.admin.pubkey(), &payer.pubkey(), &new.pubkey());
    env.send(&[ix], &[&payer]).expect("propose_admin");
    env.send(&[client::accept_admin(&new.pubkey())], &[&new])
        .expect("accept_admin");
    assert_eq!(admin_of(&env), new.pubkey());
}
