//! SOS audit #4, H071: `pipeline_cpi::check_token_account` checks a token account's
//! program, kind, mint, owner and state, but not its delegate or close authority.
//!
//! Only the owner can approve a delegate or set a close authority, so the question is
//! whether a third party can hand a calling program's PDA an account that already has
//! them. Anyone can create a token account, approve a delegate, set a close authority and
//! then give the account to the PDA with `SetAuthority(AccountOwner)`. These tests show
//! what survives that transfer under both token programs (real programs in LiteSVM) and
//! that `check_token_account` accepts the result.

#![allow(clippy::result_large_err)]

mod common;

use common::*;
use pipeline_client::{self as client, Pubkey};
use solana_keypair::Keypair;
use solana_signer::Signer;

const TOKEN: Pubkey = client::TOKEN_PROGRAM_ID;
const TOKEN_2022: Pubkey = client::TOKEN_2022_PROGRAM_ID;

/// A key of `pipeline-cpi`'s own address type (which this crate can't name).
fn same_type<T: From<[u8; 32]>>(_: &T, bytes: [u8; 32]) -> T {
    T::from(bytes)
}

/// `pipeline_cpi::check_token_account` on the account as stored in LiteSVM.
fn cpi_check(env: &Env, account: &Pubkey, owner: &Pubkey, mint: &Pubkey) -> bool {
    let mut stored = env.svm.get_account(account).expect("account exists");
    let key = *account;
    let mut infos = [(&key, false, &mut stored)];
    let infos = solana_account::create_is_signer_account_infos(&mut infos);
    let owner = same_type(&pipeline_cpi::NATIVE_MINT, owner.to_bytes());
    let mint = same_type(&pipeline_cpi::NATIVE_MINT, mint.to_bytes());
    pipeline_cpi::check_token_account(&infos[0], &owner, &mint).is_ok()
}

/// `(delegate, delegated_amount, close_authority)` from the base account layout.
fn authorities(env: &Env, account: &Pubkey) -> (Option<Pubkey>, u64, Option<Pubkey>) {
    let data = env.account_data(account);
    let option = |tag: usize| {
        (data[tag..tag + 4] == [1, 0, 0, 0])
            .then(|| Pubkey::new_from_array(data[tag + 4..tag + 36].try_into().unwrap()))
    };
    let delegated = u64::from_le_bytes(data[121..129].try_into().unwrap());
    (option(72), delegated, option(129))
}

/// An attacker-made, non-associated token account in `mint` with the attacker as
/// delegate and close authority, then given to `new_owner`.
fn handed_over(
    env: &mut Env,
    program: &Pubkey,
    mint: &Pubkey,
    attacker: &Keypair,
    new_owner: &Pubkey,
) -> Pubkey {
    let account = Keypair::new();
    let a = attacker.pubkey();
    let rent = env.svm.minimum_balance_for_rent_exemption(165);
    let create = solana_system_interface::instruction::create_account(
        &a,
        &account.pubkey(),
        rent,
        165,
        program,
    );
    let ixs = if *program == TOKEN {
        use spl_token_interface::instruction as t;
        vec![
            create,
            t::initialize_account3(program, &account.pubkey(), mint, &a).unwrap(),
            t::approve(program, &account.pubkey(), &a, &a, &[], u64::MAX).unwrap(),
            t::set_authority(
                program,
                &account.pubkey(),
                Some(&a),
                t::AuthorityType::CloseAccount,
                &a,
                &[],
            )
            .unwrap(),
            t::set_authority(
                program,
                &account.pubkey(),
                Some(new_owner),
                t::AuthorityType::AccountOwner,
                &a,
                &[],
            )
            .unwrap(),
        ]
    } else {
        use spl_token_2022_interface::instruction as t;
        vec![
            create,
            t::initialize_account3(program, &account.pubkey(), mint, &a).unwrap(),
            t::approve(program, &account.pubkey(), &a, &a, &[], u64::MAX).unwrap(),
            t::set_authority(
                program,
                &account.pubkey(),
                Some(&a),
                t::AuthorityType::CloseAccount,
                &a,
                &[],
            )
            .unwrap(),
            t::set_authority(
                program,
                &account.pubkey(),
                Some(new_owner),
                t::AuthorityType::AccountOwner,
                &a,
                &[],
            )
            .unwrap(),
        ]
    };
    env.send(&ixs, &[attacker, &account])
        .expect("set-up and hand-over");
    account.pubkey()
}

fn close_by(env: &mut Env, program: &Pubkey, account: &Pubkey, attacker: &Keypair) -> TxResult {
    let a = attacker.pubkey();
    let ix = if *program == TOKEN {
        spl_token_interface::instruction::close_account(program, account, &a, &a, &[]).unwrap()
    } else {
        spl_token_2022_interface::instruction::close_account(program, account, &a, &a, &[]).unwrap()
    };
    env.send(&[ix], &[attacker])
}

fn run(program: Pubkey) {
    let mut env = Env::new();
    let mint = env.create_mint(&program, 6, None, None);
    let attacker = env.funded_keypair();
    // Stands in for a calling program's PDA: nobody holds its key.
    let vault = Pubkey::new_unique();

    let account = handed_over(&mut env, &program, &mint, &attacker, &vault);
    let (delegate, delegated, close) = authorities(&env, &account);
    assert_eq!(delegate, None, "the owner change clears the delegate");
    assert_eq!(delegated, 0);
    assert_eq!(
        close,
        Some(attacker.pubkey()),
        "H071: the close authority survives"
    );
    assert!(
        cpi_check(&env, &account, &vault, &mint),
        "H071: check_token_account accepts it"
    );

    // Holding tokens, it can't be closed by anyone.
    env.mint_to(&mint, &program, &account, 1_000);
    assert!(
        close_by(&mut env, &program, &account, &attacker).is_err(),
        "non-empty"
    );
    assert_eq!(env.token_balance(&account), 1_000);

    // Empty, the attacker closes it and takes its rent (which the attacker paid).
    let empty = handed_over(&mut env, &program, &mint, &attacker, &vault);
    let before = env.lamports(&attacker.pubkey());
    close_by(&mut env, &program, &empty, &attacker).expect("H071: the attacker closes it");
    assert!(env.svm.get_account(&empty).is_none_or(|a| a.lamports == 0));
    assert!(env.lamports(&attacker.pubkey()) > before);
    println!(
        "[H071] {program}: delegate cleared, close authority kept, accepted, closable when empty"
    );
}

#[test]
fn h071_spl_token_close_authority_survives_hand_over() {
    run(TOKEN);
}

#[test]
fn h071_token_2022_close_authority_survives_hand_over() {
    run(TOKEN_2022);
}

/// Wrapped SOL is the one case where a close authority could take a balance (closing a
/// native account pays out its wrapped lamports). Both token programs clear a native
/// account's close authority on an owner change, so the hand-over leaves nothing.
#[test]
fn h071_native_close_authority_is_cleared_by_hand_over() {
    for program in [TOKEN, TOKEN_2022] {
        let mut env = Env::new();
        let native = if program == TOKEN {
            client::wallet::NATIVE_MINT
        } else {
            spl_token_2022_interface::native_mint::ID
        };
        if env.svm.get_account(&native).is_none() {
            // Token-2022's native mint is not preloaded; create it as the program does.
            let ix = spl_token_2022_interface::instruction::create_native_mint(
                &program,
                &env.admin.pubkey(),
            )
            .unwrap();
            env.send(&[ix], &[]).expect("create Token-2022 native mint");
        }
        let attacker = env.funded_keypair();
        let vault = Pubkey::new_unique();
        let account = handed_over(&mut env, &program, &native, &attacker, &vault);
        let (delegate, _, close) = authorities(&env, &account);
        assert_eq!(delegate, None);
        assert_eq!(
            close, None,
            "{program}: a native account's close authority is cleared"
        );
        assert!(cpi_check(&env, &account, &vault, &native));
    }
}
