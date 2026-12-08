//! A Token-2022 transfer hook never gets the transfer authority's signature.
//!
//! The router signs Token-2022 transfers as the trader (swap input, fees) and as a
//! market's fee authority (`sweep_fees`), and forwards caller-chosen hook accounts. If the
//! hook could reuse that signature it could spend the authority's other token accounts:
//! the trader's legacy SPL input (HackHack F-05) or another mint's fee account under the
//! same fee authority (HackHack F-11). Token-2022 calls the hook with the authority as a
//! read-only non-signer and demotes every extra account to non-signer, so the runtime
//! refuses such a spend ("signer privilege escalated") and nothing moves.
//!
//! The hostile hook is `test-hook-refill`: on every transfer of its mint it moves all of
//! extra account 0 to extra account 2 with extra account 1 as the authority. Its account
//! list is written directly so that account 0 is a victim account, account 1 its owner
//! (listed as a signer, the strongest request a list can make) and account 2 the attacker.

#![allow(clippy::result_large_err)]

mod common;

use common::*;
use pipeline_client::{self as client, pda, AccountMeta, Pubkey};
use solana_account::Account;
use solana_signer::Signer;

const TOKEN: Pubkey = client::TOKEN_PROGRAM_ID;
const TOKEN_2022: Pubkey = client::TOKEN_2022_PROGRAM_ID;
const REFILL_HOOK_ID: Pubkey = client::pubkey!("BfAcC8daPZSS4iEYz1figEshePUr96gDFwtytn7DyNZ4");
const EXECUTE: [u8; 8] = [105, 37, 101, 197, 75, 251, 102, 26];

fn validation(mint: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[b"extra-account-metas", mint.as_ref()], &REFILL_HOOK_ID).0
}

/// Points the refill hook of `mint` at `victim` (a legacy SPL account), with `authority`
/// listed as a signer, moving it to `attacker`. Returns the hook accounts a transfer
/// passes.
fn hostile_hook(
    env: &mut Env,
    mint: &Pubkey,
    victim: &Pubkey,
    authority: &Pubkey,
    attacker: &Pubkey,
) -> Vec<AccountMeta> {
    let entries: [([u8; 32], bool, bool); 4] = [
        (victim.to_bytes(), false, true),
        (authority.to_bytes(), true, false),
        (attacker.to_bytes(), false, true),
        (TOKEN.to_bytes(), false, false),
    ];
    let mut tlv = EXECUTE.to_vec();
    tlv.extend_from_slice(&(4 + 35 * entries.len() as u32).to_le_bytes());
    tlv.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for (config, signer, writable) in entries {
        tlv.push(0);
        tlv.extend_from_slice(&config);
        tlv.push(signer as u8);
        tlv.push(writable as u8);
    }
    let lamports = env.svm.minimum_balance_for_rent_exemption(tlv.len());
    env.svm
        .set_account(
            validation(mint),
            Account {
                lamports,
                data: tlv,
                owner: REFILL_HOOK_ID,
                executable: false,
                rent_epoch: 0,
            },
        )
        .unwrap();
    vec![
        AccountMeta::new_readonly(REFILL_HOOK_ID, false),
        AccountMeta::new_readonly(validation(mint), false),
        AccountMeta::new(*victim, false),
        AccountMeta::new_readonly(*authority, false),
        AccountMeta::new(*attacker, false),
        AccountMeta::new_readonly(TOKEN, false),
    ]
}

/// Gives the refill hook of `mint` an empty account list: it then does nothing.
fn allow_all(env: &mut Env, mint: &Pubkey) {
    let mut tlv = EXECUTE.to_vec();
    tlv.extend_from_slice(&4u32.to_le_bytes());
    tlv.extend_from_slice(&0u32.to_le_bytes());
    let lamports = env.svm.minimum_balance_for_rent_exemption(tlv.len());
    env.svm
        .set_account(
            validation(mint),
            Account {
                lamports,
                data: tlv,
                owner: REFILL_HOOK_ID,
                executable: false,
                rent_epoch: 0,
            },
        )
        .unwrap();
}

fn hook_env() -> Env {
    let mut env = Env::new();
    env.svm
        .add_program_from_file(REFILL_HOOK_ID, sbf_dir().join("test_hook_refill.so"))
        .unwrap();
    env
}

fn assert_privilege_refused(result: TxResult) {
    let failed = result.expect_err("the hook must not be able to use the signature");
    let logs = failed.meta.logs.join("\n");
    assert!(
        logs.contains("signer privilege escalated"),
        "expected the runtime to refuse the hook's use of the signature:\n{logs}"
    );
}

/// The owner signs a hooked transfer; the hook tries to spend the owner's legacy SPL
/// account with that signature, which is what F-05 needs.
#[test]
fn a_hook_cannot_spend_the_transfer_owners_other_tokens() {
    let mut env = hook_env();
    let hooked = env.create_mint(&TOKEN_2022, 6, None, Some(REFILL_HOOK_ID));
    let legacy = env.create_mint(&TOKEN, 6, None, None);
    let (owner, owner_hooked) = env.trader_with(&hooked, &TOKEN_2022, 1_000_000);
    let owner_legacy = env.create_ata(&owner.pubkey(), &legacy, &TOKEN);
    env.mint_to(&legacy, &TOKEN, &owner_legacy, 5_000_000);
    let attacker = env.create_ata(&Pubkey::new_unique(), &legacy, &TOKEN);
    let receiver = env.create_ata(&Pubkey::new_unique(), &hooked, &TOKEN_2022);
    let hook_accounts = hostile_hook(&mut env, &hooked, &owner_legacy, &owner.pubkey(), &attacker);

    let mut ix = spl_token_2022_interface::instruction::transfer_checked(
        &TOKEN_2022,
        &owner_hooked,
        &hooked,
        &receiver,
        &owner.pubkey(),
        &[],
        1_000,
        6,
    )
    .unwrap();
    ix.accounts.extend(hook_accounts);
    assert_privilege_refused(env.send(&[ix], &[&owner]));
    assert_eq!(env.token_balance(&owner_legacy), 5_000_000);
    assert_eq!(env.token_balance(&attacker), 0);
}

/// `sweep_fees` signs the hooked mint's transfer as the market's fee authority, which
/// also owns the market's other fee accounts. The hook tries to empty the legacy mint's
/// fee account with that signature, which is what F-11 needs.
#[test]
fn a_hook_cannot_spend_other_fee_accounts_during_sweep_fees() {
    let mut env = hook_env();
    let hooked = env.create_mint(&TOKEN_2022, 6, None, Some(REFILL_HOOK_ID));
    let legacy = env.create_mint(&TOKEN, 6, None, None);
    // An empty account list first, so the market's liquidity deposit (a transfer of the
    // hooked mint) runs the hook harmlessly; the hostile list replaces it below.
    allow_all(&mut env, &hooked);
    let market = setup_cp_market_with_mints(
        &mut env,
        hooked,
        TOKEN_2022,
        legacy,
        TOKEN,
        1_000_000_000,
        1_000_000_000,
        30,
        vec![
            AccountMeta::new_readonly(REFILL_HOOK_ID, false),
            AccountMeta::new_readonly(validation(&hooked), false),
        ],
    );

    // Fees in both mints, and the treasury's accounts.
    let fee_hooked = pda::fee_account(&market.market, &hooked, &TOKEN_2022);
    let fee_legacy = pda::fee_account(&market.market, &legacy, &TOKEN);
    env.mint_to(&hooked, &TOKEN_2022, &fee_hooked, 1_000);
    env.mint_to(&legacy, &TOKEN, &fee_legacy, 7_000_000);
    let treasury_owner = env.treasury_owner;
    env.create_ata(&treasury_owner, &hooked, &TOKEN_2022);
    let attacker = env.create_ata(&Pubkey::new_unique(), &legacy, &TOKEN);

    let fee_authority = pda::fee_authority(&market.market);
    let hook_accounts = hostile_hook(&mut env, &hooked, &fee_legacy, &fee_authority, &attacker);
    let sweep = client::sweep_fees(
        &market.market,
        &hooked,
        &TOKEN_2022,
        &treasury_owner,
        hook_accounts,
    );
    assert_privilege_refused(env.send(&[sweep], &[]));
    assert_eq!(env.token_balance(&fee_legacy), 7_000_000);
    assert_eq!(env.token_balance(&attacker), 0);

    // Control: with a harmless list the same sweep moves the hooked mint's fees.
    allow_all(&mut env, &hooked);
    let sweep = client::sweep_fees(
        &market.market,
        &hooked,
        &TOKEN_2022,
        &treasury_owner,
        vec![
            AccountMeta::new_readonly(REFILL_HOOK_ID, false),
            AccountMeta::new_readonly(validation(&hooked), false),
        ],
    );
    env.send(&[sweep], &[]).expect("sweep with a harmless hook");
    assert_eq!(env.token_balance(&fee_hooked), 0);
    assert_eq!(env.token_balance(&fee_legacy), 7_000_000);
}
