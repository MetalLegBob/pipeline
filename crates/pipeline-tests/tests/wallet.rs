//! Swaps built with `pipeline_client::wallet::swap_with_setup`, as a front-end builds
//! them: a trader with only native SOL buys and sells, and never ends up holding
//! wrapped SOL.

mod common;

use common::*;
use pipeline_client::wallet::{
    swap_with_setup, swap_with_setup_fee_side, swap_with_setup_top_up, NATIVE_MINT,
};
use pipeline_client::{self as client, pda, AccountMeta, FeeSide, Pubkey};
use pipeline_strategy_interface::{fees, TradeMode};
use solana_keypair::Keypair;
use solana_signer::Signer;

const TOKEN: Pubkey = client::TOKEN_PROGRAM_ID;
const FEE_BPS: u16 = 30;

#[test]
fn trader_swaps_native_sol_in_and_out() {
    let mut env = Env::new();
    let token = env.create_mint(&TOKEN, 6, None, None);
    let (sol_reserve, token_reserve) = (10 * SOL, 1_000_000_000_000u64);
    let market = setup_cp_market_with_mints(
        &mut env,
        NATIVE_MINT,
        TOKEN,
        token,
        TOKEN,
        sol_reserve,
        token_reserve,
        FEE_BPS,
        vec![],
    );
    // A trader with native SOL and no token accounts at all.
    let trader = env.funded_keypair();
    let trader_wsol = pda::associated_token(&trader.pubkey(), &NATIVE_MINT, &TOKEN);
    let trader_token = pda::associated_token(&trader.pubkey(), &token, &TOKEN);
    let token_account_rent = env.svm.minimum_balance_for_rent_exemption(165);

    // Buy with 1 SOL. The trader pays the SOL, Pipeline's fee and the rent for the new
    // token account; the temporary wrapped-SOL account is closed again.
    let before = env.lamports(&trader.pubkey());
    let accounts = cp_swap_accounts(
        &market,
        &trader.pubkey(),
        &NATIVE_MINT,
        &trader_wsol,
        &token,
        &trader_token,
    );
    env.send(
        &swap_with_setup(&accounts, &exact_in(SOL, 1), true),
        &[&trader],
    )
    .expect("buy with SOL");
    let bought = cp_out(sol_reserve, token_reserve, SOL, FEE_BPS);
    assert_eq!(env.token_balance(&trader_token), bought);
    assert_eq!(
        before - env.lamports(&trader.pubkey()),
        SOL + fees::pipeline_fee(SOL) + token_account_rent
    );
    assert!(env.svm.get_account(&trader_wsol).is_none());

    // Exact-out buy with a generous maximum: the unused SOL comes back as native SOL.
    let (sol_now, token_now) = (
        env.token_balance(&market.vault(&NATIVE_MINT)),
        env.token_balance(&market.vault(&token)),
    );
    let want = 1_000_000;
    let needed = cp_in(sol_now, token_now, want, FEE_BPS);
    let before = env.lamports(&trader.pubkey());
    let args = client::SwapArgs {
        mode: TradeMode::ExactOut,
        amount_in: needed * 2,
        amount_out: want,
        min_amount_out: want,
        integrator_fee_bps: 0,
        input_hook_accounts: 0,
        extra: vec![],
    };
    env.send(&swap_with_setup(&accounts, &args, true), &[&trader])
        .expect("exact-out buy with SOL");
    assert_eq!(env.token_balance(&trader_token), bought + want);
    assert_eq!(
        before - env.lamports(&trader.pubkey()),
        needed + fees::pipeline_fee(needed)
    );
    assert!(env.svm.get_account(&trader_wsol).is_none());

    // Sell half the tokens. The SOL arrives as native SOL, less Pipeline's fee taken in it.
    let (sol_now, token_now) = (
        env.token_balance(&market.vault(&NATIVE_MINT)),
        env.token_balance(&market.vault(&token)),
    );
    let sell = env.token_balance(&trader_token) / 2;
    let before = env.lamports(&trader.pubkey());
    let accounts = cp_swap_accounts(
        &market,
        &trader.pubkey(),
        &token,
        &trader_token,
        &NATIVE_MINT,
        &trader_wsol,
    );
    env.send(
        &swap_with_setup(&accounts, &exact_in(sell, 1), true),
        &[&trader],
    )
    .expect("sell for SOL");
    let sold_for = cp_out(token_now, sol_now, sell, FEE_BPS);
    assert_eq!(
        env.lamports(&trader.pubkey()) - before,
        sold_for - fees::pipeline_fee(sold_for)
    );
    assert!(env.svm.get_account(&trader_wsol).is_none());
}

#[test]
fn without_wrapping_the_trader_uses_existing_wrapped_sol() {
    let mut env = Env::new();
    let token = env.create_mint(&TOKEN, 6, None, None);
    let market = setup_cp_market_with_mints(
        &mut env,
        NATIVE_MINT,
        TOKEN,
        token,
        TOKEN,
        10 * SOL,
        1_000_000_000_000,
        FEE_BPS,
        vec![],
    );
    let (trader, trader_wsol) = env.trader_with(&NATIVE_MINT, &TOKEN, 2 * SOL);
    let trader_token = pda::associated_token(&trader.pubkey(), &token, &TOKEN);
    let accounts = cp_swap_accounts(
        &market,
        &trader.pubkey(),
        &NATIVE_MINT,
        &trader_wsol,
        &token,
        &trader_token,
    );
    env.send(
        &swap_with_setup(&accounts, &exact_in(SOL, 1), false),
        &[&trader],
    )
    .expect("swap from wrapped SOL");
    assert_eq!(
        env.token_balance(&trader_wsol),
        SOL - fees::pipeline_fee(SOL)
    );
}

/// A plain (not associated) token account for `mint` owned by `owner`.
fn plain_token_account(env: &mut Env, mint: &Pubkey, owner: &Pubkey) -> Pubkey {
    let account = Keypair::new();
    let rent = env.svm.minimum_balance_for_rent_exemption(165);
    let admin = env.admin.pubkey();
    let create = solana_system_interface::instruction::create_account(
        &admin,
        &account.pubkey(),
        rent,
        165,
        &TOKEN,
    );
    let init = spl_token_interface::instruction::initialize_account3(
        &TOKEN,
        &account.pubkey(),
        mint,
        owner,
    )
    .unwrap();
    env.send(&[create, init], &[&account])
        .expect("plain token account");
    account.pubkey()
}

/// The swap pays into the output account it names, even when that isn't the trader's
/// associated token account, and the associated one is left alone.
#[test]
fn a_plain_output_account_receives_the_swap() {
    let mut env = Env::new();
    let token = env.create_mint(&TOKEN, 6, None, None);
    let (sol_reserve, token_reserve) = (10 * SOL, 1_000_000_000_000u64);
    let market = setup_cp_market_with_mints(
        &mut env,
        NATIVE_MINT,
        TOKEN,
        token,
        TOKEN,
        sol_reserve,
        token_reserve,
        FEE_BPS,
        vec![],
    );
    let trader = env.funded_keypair();
    let trader_wsol = pda::associated_token(&trader.pubkey(), &NATIVE_MINT, &TOKEN);
    let output = plain_token_account(&mut env, &token, &trader.pubkey());
    let accounts = cp_swap_accounts(
        &market,
        &trader.pubkey(),
        &NATIVE_MINT,
        &trader_wsol,
        &token,
        &output,
    );
    env.send(
        &swap_with_setup(&accounts, &exact_in(SOL, 1), true),
        &[&trader],
    )
    .expect("buy into a plain token account");
    assert_eq!(
        env.token_balance(&output),
        cp_out(sol_reserve, token_reserve, SOL, FEE_BPS)
    );
    let ata = pda::associated_token(&trader.pubkey(), &token, &TOKEN);
    assert!(env.svm.get_account(&ata).is_none());
}

/// The hostile test strategy, used honestly (1:1), declaring its second mint as the
/// fee mint.
const EVIL_ID: Pubkey = client::pubkey!("Dyn7Jwr9xtQxs4Nyiun58mTAh278SXyqWFX6331uvT72");
const INFO_DECLARES_MINT_B: u8 = 8;

/// Buying a token with SOL on a market whose fee mint is the token: Pipeline's fee comes
/// out of the token, so the trader only needs the SOL they send, not 0.25% more.
#[test]
fn an_output_fee_buy_wraps_only_the_sol_sent() {
    let mut env = Env::new();
    env.register(&EVIL_ID, "test_strategy_evil");
    let token = env.create_mint(&TOKEN, 6, None, None);
    let creator = env.funded_keypair();
    let state =
        Pubkey::find_program_address(&[b"evil", NATIVE_MINT.as_ref(), token.as_ref()], &EVIL_ID).0;
    let vault_sol = env.create_ata(&state, &NATIVE_MINT, &TOKEN);
    let vault_token = env.create_ata(&state, &token, &TOKEN);
    let create = client::create_market(&client::CreateMarket {
        creator: creator.pubkey(),
        strategy_program: EVIL_ID,
        market_state: state,
        market_state_signs: false,
        init_data: vec![INFO_DECLARES_MINT_B],
        max_creator_lamports: MAX_SETUP_LAMPORTS,
        strategy_accounts: vec![
            AccountMeta::new_readonly(NATIVE_MINT, false),
            AccountMeta::new_readonly(token, false),
            AccountMeta::new(vault_sol, false),
            AccountMeta::new(vault_token, false),
        ],
    });
    env.send(&[create], &[&creator]).expect("create market");
    let market = pda::market(&EVIL_ID, &state);
    let admin = env.admin.pubkey();
    env.send(
        &[client::init_fee_account(&admin, &market, &token, &TOKEN)],
        &[],
    )
    .expect("fee account");
    env.mint_to(&token, &TOKEN, &vault_token, 10 * SOL);
    let side = FeeSide::of(&env.market(&market), &token);
    assert_eq!(side, FeeSide::Output);

    // Enough for the SOL sent and the two token accounts' rent, but not for 0.25% more.
    let rent = env.svm.minimum_balance_for_rent_exemption(165);
    let trader = Keypair::new();
    let amount = SOL;
    let budget = amount + 2 * rent + fees::pipeline_fee(amount) / 2;
    env.svm.airdrop(&trader.pubkey(), budget).unwrap();
    let trader_wsol = pda::associated_token(&trader.pubkey(), &NATIVE_MINT, &TOKEN);
    let trader_token = pda::associated_token(&trader.pubkey(), &token, &TOKEN);
    let accounts = client::SwapAccounts {
        trader: trader.pubkey(),
        strategy_program: EVIL_ID,
        market_state: state,
        trader_input: trader_wsol,
        trader_output: trader_token,
        input_vault: vault_sol,
        input_mint: NATIVE_MINT,
        output_mint: token,
        input_token_program: TOKEN,
        output_token_program: TOKEN,
        integrator_fee_account: None,
        strategy_accounts: vec![AccountMeta::new(vault_token, false)],
        input_hook_accounts: vec![],
    };
    env.send(
        &swap_with_setup_fee_side(&accounts, &exact_in(amount, 0), true, side),
        &[&trader],
    )
    .expect("buy with only the SOL sent");
    assert_eq!(
        env.token_balance(&trader_token),
        amount - fees::pipeline_fee(amount)
    );
    // The wrapped-SOL account was closed: the trader paid the SOL and one account's rent.
    assert!(env.svm.get_account(&trader_wsol).is_none());
    assert_eq!(env.lamports(&trader.pubkey()), budget - amount - rent);
}

/// With the wrapped-SOL balance passed in, only the shortfall is wrapped from native SOL.
#[test]
fn top_up_uses_the_wrapped_sol_already_held() {
    let mut env = Env::new();
    let token = env.create_mint(&TOKEN, 6, None, None);
    let (sol_reserve, token_reserve) = (10 * SOL, 1_000_000_000_000u64);
    let market = setup_cp_market_with_mints(
        &mut env,
        NATIVE_MINT,
        TOKEN,
        token,
        TOKEN,
        sol_reserve,
        token_reserve,
        FEE_BPS,
        vec![],
    );
    let held = SOL / 2;
    let (trader, trader_wsol) = env.trader_with(&NATIVE_MINT, &TOKEN, held);
    let trader_token = pda::associated_token(&trader.pubkey(), &token, &TOKEN);
    let accounts = cp_swap_accounts(
        &market,
        &trader.pubkey(),
        &NATIVE_MINT,
        &trader_wsol,
        &token,
        &trader_token,
    );
    let before = env.lamports(&trader.pubkey());
    let ixs = swap_with_setup_top_up(&accounts, &exact_in(SOL, 1), FeeSide::Input, held);
    let wrapped: Vec<u64> = ixs
        .iter()
        .filter(|ix| ix.program_id == client::SYSTEM_PROGRAM_ID)
        .map(|ix| u64::from_le_bytes(ix.data[4..12].try_into().unwrap()))
        .collect();
    assert_eq!(wrapped, [SOL + fees::pipeline_fee(SOL) - held]);
    env.send(&ixs, &[&trader]).expect("buy topping up");
    assert_eq!(
        env.token_balance(&trader_token),
        cp_out(sol_reserve, token_reserve, SOL, FEE_BPS)
    );
    // Native SOL paid only what the wrapped SOL didn't cover. The wrapped-SOL account's
    // rent came back when it closed and paid for the new token account.
    assert!(env.svm.get_account(&trader_wsol).is_none());
    assert_eq!(
        before - env.lamports(&trader.pubkey()),
        SOL + fees::pipeline_fee(SOL) - held
    );
}

/// Lamports that reached the wrapped-SOL account without a sync (a plain SOL transfer to
/// it) count once synced, so a balance that covers the spend needs no wrapping but still
/// gets the sync.
#[test]
fn top_up_syncs_lamports_sent_without_a_sync() {
    let mut env = Env::new();
    let token = env.create_mint(&TOKEN, 6, None, None);
    let (sol_reserve, token_reserve) = (10 * SOL, 1_000_000_000_000u64);
    let market = setup_cp_market_with_mints(
        &mut env,
        NATIVE_MINT,
        TOKEN,
        token,
        TOKEN,
        sol_reserve,
        token_reserve,
        FEE_BPS,
        vec![],
    );
    let (trader, trader_wsol) = env.trader_with(&NATIVE_MINT, &TOKEN, 0);
    let most = SOL + fees::pipeline_fee(SOL);
    let admin = env.admin.pubkey();
    env.send(
        &[client::wallet::system_transfer(&admin, &trader_wsol, most)],
        &[],
    )
    .expect("send SOL without a sync");
    assert_eq!(env.token_balance(&trader_wsol), 0);
    let trader_token = pda::associated_token(&trader.pubkey(), &token, &TOKEN);
    let accounts = cp_swap_accounts(
        &market,
        &trader.pubkey(),
        &NATIVE_MINT,
        &trader_wsol,
        &token,
        &trader_token,
    );
    let ixs = swap_with_setup_top_up(&accounts, &exact_in(SOL, 1), FeeSide::Input, most);
    assert!(!ixs
        .iter()
        .any(|ix| ix.program_id == client::SYSTEM_PROGRAM_ID));
    env.send(&ixs, &[&trader])
        .expect("buy with the synced lamports");
    assert_eq!(
        env.token_balance(&trader_token),
        cp_out(sol_reserve, token_reserve, SOL, FEE_BPS)
    );
}
