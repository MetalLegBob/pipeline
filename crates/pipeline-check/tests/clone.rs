//! Cloning a market into a fresh VM, as the command-line tool does over RPC, with the
//! "cluster" being another LiteSVM.

mod common;

use common::*;
use pipeline_check::{
    check_market, check_market_with_source, clone_market, AccountSize, AccountSource, CheckOptions,
    ClusterInfo, Status, SvmSource,
};
use pipeline_client::{self as client, pda, Pubkey};
use solana_account::Account;

#[test]
fn cloned_market_passes_the_same_checks_as_the_original() {
    let mut env = Env::new();
    let fee_mint = env.create_mint(&TOKEN_2022, 6, Some((50, u64::MAX)), None);
    let hooked = env.hooked_mint();
    let market = cp_market(
        &mut env,
        (fee_mint, TOKEN_2022),
        (hooked, TOKEN_2022),
        1_000_000_000_000,
        true,
    );
    let options = CheckOptions::default();
    let original = check_market(&env.svm, market.market, &options);

    let mut source = SvmSource::new(env.svm.clone());
    let cloned = clone_market(&mut source, market.market, None, &options).unwrap();
    assert!(cloned.notes.is_empty(), "{:?}", cloned.notes);
    let report = check_market_with_source(&cloned.svm, market.market, &options, cloned.source());
    println!("{}", report.to_text());
    assert_eq!(report.summary.result, Status::Pass, "{}", report.to_text());
    assert_eq!(report.source.kind, "rpc");

    // Same programs, same market, same outcome.
    assert_eq!(
        report.strategy.executable_sha256,
        original.strategy.executable_sha256
    );
    assert_eq!(
        report.router.executable_sha256,
        original.router.executable_sha256
    );
    assert_eq!(
        report.strategy.upgrade_authority,
        original.strategy.upgrade_authority
    );
    for (a, b) in report.checks.iter().zip(&original.checks) {
        assert_eq!((&a.id, a.status), (&b.id, b.status));
    }

    // The hook program, its meta list and the fee accounts came across; the liquidity
    // provider's accounts did not.
    for key in [
        HOOK_ID,
        hook_validation(&hooked),
        pda::fee_account(&market.market, &fee_mint, &TOKEN_2022),
        pda::program_data(&CP_ID),
    ] {
        assert!(source.requested.contains(&key), "{key} was not cloned");
    }
    assert!(
        cloned.accounts_cloned < 40,
        "cloned {} accounts",
        cloned.accounts_cloned
    );
}

#[test]
fn a_local_router_build_replaces_the_cluster_router() {
    let mut env = Env::new();
    let market = plain_cp_market(&mut env);
    let mut source = SvmSource::new(env.svm.clone());
    let router = program("pipeline");
    let cloned = clone_market(
        &mut source,
        market.market,
        Some(&router),
        &CheckOptions::default(),
    )
    .unwrap();
    assert!(!source.requested.contains(&client::PROGRAM_ID));
    let report = check_market_with_source(
        &cloned.svm,
        market.market,
        &CheckOptions::default(),
        cloned.source(),
    );
    assert_eq!(report.summary.result, Status::Pass, "{}", report.to_text());
}

#[test]
fn cloning_something_that_is_not_a_market_fails() {
    let mut env = Env::new();
    let market = plain_cp_market(&mut env);
    let mut source = SvmSource::new(env.svm.clone());
    let error = clone_market(&mut source, market.state, None, &CheckOptions::default())
        .err()
        .unwrap();
    assert!(error.contains("not a Pipeline Market"), "{error}");
}

/// Every account a seeded hook list names comes across, resolved as the client resolves
/// it, so the cloned market's hooked swaps pass the same checks.
#[test]
fn seeded_hook_accounts_are_cloned() {
    let mut env = Env::new();
    let mint_a = env.seeded_hooked_mint();
    let mint_b = env.seeded_hooked_mint();
    let market = cp_market(
        &mut env,
        (mint_a, TOKEN_2022),
        (mint_b, TOKEN_2022),
        1_000_000_000_000,
        true,
    );
    // Two hooked transfers on each side cost about 200,000 units, around the default
    // warning line, so warn higher.
    let options = CheckOptions {
        compute_warn_units: 400_000,
        ..CheckOptions::default()
    };
    let mut source = SvmSource::new(env.svm.clone());
    let cloned = clone_market(&mut source, market.market, None, &options).unwrap();
    assert!(cloned.notes.is_empty(), "{:?}", cloned.notes);
    let report = check_market_with_source(&cloned.svm, market.market, &options, cloned.source());
    assert_eq!(report.summary.result, Status::Pass, "{}", report.to_text());
}

/// A hook list naming more accounts than a transaction can hold is cloned only up to the
/// limit, with a note, rather than copying whatever the list names.
#[test]
fn hook_accounts_cloned_are_capped() {
    let mut env = Env::new();
    let hooked = env.hooked_mint();
    let other = env.create_mint(&TOKEN_2022, 6, None, None);
    let market = cp_market(
        &mut env,
        (hooked, TOKEN_2022),
        (other, TOKEN_2022),
        1_000_000_000_000,
        true,
    );
    // Replace the hook's list with 200 fixed addresses of accounts that exist.
    let named: Vec<Pubkey> = (0..200).map(|_| Pubkey::new_unique()).collect();
    for address in &named {
        env.svm
            .set_account(
                *address,
                solana_account::Account {
                    lamports: SOL,
                    data: vec![1; 8],
                    owner: Pubkey::new_unique(),
                    executable: false,
                    rent_epoch: 0,
                },
            )
            .unwrap();
    }
    let mut list = pipeline_client::hooks::EXECUTE_DISCRIMINATOR.to_vec();
    list.extend_from_slice(&(4 + 35 * named.len() as u32).to_le_bytes());
    list.extend_from_slice(&(named.len() as u32).to_le_bytes());
    for address in &named {
        list.push(0);
        list.extend_from_slice(address.as_ref());
        list.extend_from_slice(&[0, 0]);
    }
    let validation = hook_validation(&hooked);
    let mut account = env.svm.get_account(&validation).unwrap();
    account.lamports = SOL;
    account.data = list;
    env.svm.set_account(validation, account).unwrap();

    // They are sized in one batch; only 64 are downloaded and cloned.
    let mut source = Watched {
        inner: SvmSource::new(env.svm.clone()),
        fetched: vec![],
        fail_for: None,
    };
    let cloned = clone_market(&mut source, market.market, None, &CheckOptions::default()).unwrap();
    let fetched = named
        .iter()
        .filter(|address| source.fetched.contains(address))
        .count();
    assert_eq!(fetched, 64);
    let cloned_count = named
        .iter()
        .filter(|address| cloned.svm.get_account(address).is_some())
        .count();
    assert_eq!(cloned_count, 64);
    assert!(
        cloned
            .notes
            .iter()
            .any(|note| note.contains("names more than 64 accounts")),
        "{:?}",
        cloned.notes
    );
}

/// An [`AccountSource`] over a LiteSVM that records which accounts were fetched whole (as
/// opposed to only sized) and can fail for one address.
struct Watched {
    inner: SvmSource,
    fetched: Vec<Pubkey>,
    fail_for: Option<Pubkey>,
}

impl AccountSource for Watched {
    fn get_accounts(&mut self, keys: &[Pubkey]) -> Result<Vec<Option<Account>>, String> {
        if self.fail_for.is_some_and(|bad| keys.contains(&bad)) {
            return Err("the RPC is down".into());
        }
        self.fetched.extend_from_slice(keys);
        self.inner.get_accounts(keys)
    }

    fn cluster_info(&mut self) -> Result<ClusterInfo, String> {
        self.inner.cluster_info()
    }

    fn account_sizes(
        &mut self,
        keys: &[Pubkey],
        max_download: usize,
    ) -> Result<Vec<Option<AccountSize>>, String> {
        self.inner.account_sizes(keys, max_download)
    }
}

/// A market whose first mint's hook list is `entries` (fixed addresses), with `accounts`
/// written to the VM and `programs` (address, build name) deployed.
fn market_with_hook_list(
    entries: &[Pubkey],
    accounts: &[(Pubkey, Account)],
    programs: &[(Pubkey, &str)],
) -> (Env, Pubkey) {
    let mut env = Env::new();
    for (address, name) in programs {
        env.svm.add_program(*address, &program(name)).unwrap();
    }
    let hooked = env.hooked_mint();
    let other = env.create_mint(&TOKEN_2022, 6, None, None);
    let market = cp_market(
        &mut env,
        (hooked, TOKEN_2022),
        (other, TOKEN_2022),
        1_000_000_000_000,
        true,
    );
    for (address, account) in accounts {
        env.svm.set_account(*address, account.clone()).unwrap();
    }
    let mut list = pipeline_client::hooks::EXECUTE_DISCRIMINATOR.to_vec();
    list.extend_from_slice(&(4 + 35 * entries.len() as u32).to_le_bytes());
    list.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for address in entries {
        list.push(0);
        list.extend_from_slice(address.as_ref());
        list.extend_from_slice(&[0, 0]);
    }
    let validation = hook_validation(&hooked);
    let mut account = env.svm.get_account(&validation).unwrap();
    account.lamports = SOL;
    account.data = list;
    env.svm.set_account(validation, account).unwrap();
    (env, market.market)
}

fn data_account(len: usize) -> Account {
    Account {
        lamports: SOL,
        data: vec![1; len],
        owner: Pubkey::new_unique(),
        executable: false,
        rent_epoch: 0,
    }
}

/// Accounts a hook list names are sized before they are fetched, a program with its
/// ProgramData: a program the list names is cloned (a hook may call it), its ProgramData
/// counted against the 32 MiB budget, and an account that no longer fits is never
/// downloaded, and noted.
#[test]
fn hook_accounts_are_sized_before_cloning() {
    let program = Pubkey::new_unique();
    let small = Pubkey::new_unique();
    let large: Vec<Pubkey> = (0..3).map(|_| Pubkey::new_unique()).collect();
    let last = Pubkey::new_unique();
    let mut named = vec![program, small];
    named.extend(&large);
    named.push(last);
    // Find the program's size as cloned: its account and its ProgramData.
    let (env, _) = market_with_hook_list(&[], &[], &[(program, "test_strategy_evil")]);
    let program_len = env.svm.get_account(&program).unwrap().data.len();
    let program_data_len = env
        .svm
        .get_account(&pda::program_data(&program))
        .unwrap()
        .data
        .len();
    // The last account would fit if the ProgramData weren't counted, and doesn't as it is.
    let left = (32 << 20) - program_len - 64 - 3 * (9 << 20);
    let last_len = left - program_data_len / 2;
    let mut accounts: Vec<(Pubkey, Account)> = large
        .iter()
        .map(|address| (*address, data_account(9 << 20)))
        .collect();
    accounts.push((small, data_account(64)));
    accounts.push((last, data_account(last_len)));
    let (env, market) =
        market_with_hook_list(&named, &accounts, &[(program, "test_strategy_evil")]);
    let mut source = Watched {
        inner: SvmSource::new(env.svm.clone()),
        fetched: vec![],
        fail_for: None,
    };
    let cloned = clone_market(&mut source, market, None, &CheckOptions::default()).unwrap();
    assert!(source.fetched.contains(&program));
    assert!(cloned.svm.get_account(&program).is_some());
    assert!(cloned
        .svm
        .get_account(&pda::program_data(&program))
        .is_some());
    for address in large.iter().chain([&small]) {
        assert!(source.fetched.contains(address));
    }
    assert!(!source.fetched.contains(&last));
    let notes = cloned.notes.join("\n");
    assert!(
        notes.contains(&format!("{last} holds {last_len} bytes")),
        "{notes}"
    );
}

/// A source error while cloning a hook's accounts ends the clone with that error, and a
/// list that can't be resolved is noted, rather than either passing silently.
#[test]
fn hook_errors_while_cloning_are_reported() {
    let named = Pubkey::new_unique();
    let (env, market) = market_with_hook_list(&[named], &[(named, data_account(8))], &[]);
    let mut source = Watched {
        inner: SvmSource::new(env.svm.clone()),
        fetched: vec![],
        fail_for: Some(named),
    };
    let error = clone_market(&mut source, market, None, &CheckOptions::default())
        .err()
        .unwrap();
    assert!(error.contains("the RPC is down"), "{error}");

    // Sixteen seeds: more than a PDA can have.
    let (mut env, market) = market_with_hook_list(&[], &[], &[]);
    let hooked = client::decode_market(&env.svm.get_account(&market).unwrap().data)
        .unwrap()
        .mints()[0];
    let validation = hook_validation(&hooked);
    let mut list = pipeline_client::hooks::EXECUTE_DISCRIMINATOR.to_vec();
    list.extend_from_slice(&(4u32 + 35).to_le_bytes());
    list.extend_from_slice(&1u32.to_le_bytes());
    list.push(1);
    list.extend_from_slice(&[3u8, 0].repeat(16));
    list.extend_from_slice(&[0, 0]);
    let mut account = env.svm.get_account(&validation).unwrap();
    account.data = list;
    env.svm.set_account(validation, account).unwrap();
    let mut source = SvmSource::new(env.svm.clone());
    let cloned = clone_market(&mut source, market, None, &CheckOptions::default()).unwrap();
    assert!(
        cloned.notes.iter().any(|note| note
            .contains("can't be resolved: transfer-hook extra account 0")
            && note.contains("more than 15 PDA seeds")),
        "{:?}",
        cloned.notes
    );
}
