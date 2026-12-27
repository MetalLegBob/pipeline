//! Audit #4, H075: the Token-2022 binary the tests run versus the one the clusters run.
//!
//! LiteSVM 0.18.2 installs `spl_token_2022-11.0.0.so` (security.txt `program@v11.0.0`).
//! The clusters may run a later 11.x (11.1.0, with "transfer-hook execution
//! optimizations", was on devnet and testnet from 2026-09-23; see
//! `docs/SOLANA-RUNTIME-2026-10.md`). The one verdict that rests entirely on Token-2022's
//! own code is HackHack F-05/F-11 (`hook_signer_privilege.rs`): Token-2022 calls the
//! transfer hook with the authority read-only and every extra account demoted to
//! non-signer, so a hook can't reuse the trader's (or the fee authority's) signature.
//!
//! This file re-runs that check against the bundled binary and against every binary named
//! in `SOS4_TOKEN_2022_SO` (colon-separated paths), so a binary dumped from a cluster
//! (`solana program dump TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb t22.so`) can be
//! checked without changing any other test:
//!
//! ```text
//! SOS4_TOKEN_2022_SO=/path/t22-mainnet.so:/path/t22-devnet.so \
//!     cargo test -p pipeline-tests --test sos4_h075
//! ```

#![allow(clippy::result_large_err)]

mod common;

use common::*;
use pipeline_client::{self as client, AccountMeta, Pubkey};
use solana_account::Account;
use solana_signer::Signer;

const TOKEN: Pubkey = client::TOKEN_PROGRAM_ID;
const TOKEN_2022: Pubkey = client::TOKEN_2022_PROGRAM_ID;
const REFILL_HOOK_ID: Pubkey = client::pubkey!("BfAcC8daPZSS4iEYz1figEshePUr96gDFwtytn7DyNZ4");
const EXECUTE: [u8; 8] = [105, 37, 101, 197, 75, 251, 102, 26];

fn validation(mint: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[b"extra-account-metas", mint.as_ref()], &REFILL_HOOK_ID).0
}

/// The `source_release` line of a program's security.txt, if it has one.
fn source_release(elf: &[u8]) -> Option<String> {
    let marker = b"source_release\0";
    let at = elf.windows(marker.len()).position(|w| w == marker)? + marker.len();
    let end = elf[at..].iter().position(|&b| b == 0)?;
    Some(String::from_utf8_lossy(&elf[at..at + end]).into_owned())
}

/// The refill hook's account list for `mint`: move all of `victim` to `attacker` with
/// `authority` listed as a signer (the strongest request a list can make).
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

/// F-05 against whichever Token-2022 binary `env` has: the owner signs a hooked transfer
/// and the hook tries to spend the owner's legacy SPL tokens with that signature.
fn hook_cannot_use_the_owners_signature(env: &mut Env, label: &str) {
    env.svm
        .add_program_from_file(REFILL_HOOK_ID, sbf_dir().join("test_hook_refill.so"))
        .unwrap();
    let hooked = env.create_mint(&TOKEN_2022, 6, None, Some(REFILL_HOOK_ID));
    let legacy = env.create_mint(&TOKEN, 6, None, None);
    let (owner, owner_hooked) = env.trader_with(&hooked, &TOKEN_2022, 1_000_000);
    let owner_legacy = env.create_ata(&owner.pubkey(), &legacy, &TOKEN);
    env.mint_to(&legacy, &TOKEN, &owner_legacy, 5_000_000);
    let attacker = env.create_ata(&Pubkey::new_unique(), &legacy, &TOKEN);
    let receiver = env.create_ata(&Pubkey::new_unique(), &hooked, &TOKEN_2022);
    let hook_accounts = hostile_hook(env, &hooked, &owner_legacy, &owner.pubkey(), &attacker);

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
    let failed = env
        .send(&[ix], &[&owner])
        .expect_err("the hook must not be able to use the signature");
    let logs = failed.meta.logs.join("\n");
    assert!(
        logs.contains("signer privilege escalated"),
        "{label}: expected the runtime to refuse the hook's use of the signature:\n{logs}"
    );
    // The hook did run (the refusal is the runtime's, inside the hook's CPI).
    assert!(
        logs.contains(&REFILL_HOOK_ID.to_string()),
        "{label}: hook not invoked"
    );
    assert_eq!(env.token_balance(&owner_legacy), 5_000_000);
    assert_eq!(env.token_balance(&attacker), 0);
}

#[test]
fn bundled_token_2022_is_v11_0_0_and_demotes_the_hooks_signers() {
    let mut env = Env::new();
    let program = env.svm.get_account(&TOKEN_2022).expect("token-2022");
    // The upgradeable loader keeps the ELF in the ProgramData account.
    let data_address = Pubkey::new_from_array(program.data[4..36].try_into().unwrap());
    let elf = env
        .svm
        .get_account(&data_address)
        .expect("programdata")
        .data;
    let release = source_release(&elf).unwrap_or_default();
    if common::cluster_token_programs().is_none() {
        assert_eq!(release, "program@v11.0.0");
    }
    hook_cannot_use_the_owners_signature(&mut env, &release);
}

#[test]
fn other_token_2022_binaries_demote_the_hooks_signers() {
    let Ok(paths) = std::env::var("SOS4_TOKEN_2022_SO") else {
        eprintln!("SOS4_TOKEN_2022_SO not set: only the bundled binary was checked");
        return;
    };
    for path in paths.split(':').filter(|p| !p.is_empty()) {
        let elf = std::fs::read(path).unwrap_or_else(|e| panic!("{path}: {e}"));
        let label = format!(
            "{path} ({})",
            source_release(&elf).unwrap_or_else(|| "no security.txt".into())
        );
        let mut env = Env::new();
        env.svm
            .add_program(TOKEN_2022, &elf)
            .unwrap_or_else(|e| panic!("{label}: {e:?}"));
        hook_cannot_use_the_owners_signature(&mut env, &label);
        eprintln!("{label}: the hook could not use the owner's signature");
    }
}
