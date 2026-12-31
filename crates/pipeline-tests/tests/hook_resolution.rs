//! Transfer-hook account resolution (`pipeline_client::hooks`) against Token-2022 itself.
//!
//! Both mints of a CP market use the test hook's seeded list, which names one extra
//! account of every kind a hook can ask for: a fixed address, PDAs seeded by the
//! transfer's accounts, by their data and by the amount, an external PDA and an address
//! read from account data. Token-2022 resolves that list on chain for every transfer and
//! fails one that is missing any account, so a swap built only from what the resolver
//! returns shows it resolves each kind the way Token-2022 does.
//!
//! With hooks on both mints a swap passes 21 hook accounts, too many for a legacy
//! transaction, so swaps are sent as v0 transactions with the market's lookup table, as
//! the hosted API builds them.
//!
//! The CP strategy refunds unused input in exact-out swaps, from its input vault with
//! the pool as authority: another hooked transfer of the input mint, with its own
//! accounts (a PDA of the vault as source, and one of the trader and the refund amount).

#![allow(clippy::result_large_err)]

mod common;
mod router_batch;

use std::collections::HashSet;

use common::*;
use pipeline_client::hooks::{
    self, AccountCache, HookError, HookTransfer, InputRefund, SwapAmounts,
};
use pipeline_client::{self as client, pda, AccountMeta, FeeSide, Instruction, Pubkey};
use pipeline_strategy_interface::fees;
use router_batch::{send_v0, set_lookup_table, FROZEN};
use solana_keypair::Keypair;
use solana_signer::Signer;
use solana_transaction::{InstructionError, TransactionError};
use spl_token_2022_interface::extension::ExtensionType;

const TOKEN_2022: Pubkey = client::TOKEN_2022_PROGRAM_ID;
const HOOK_PROGRAM_ID: Pubkey = client::pubkey!("BfAcC8daPZSS4iEYz1figEshePUr96gDFwtytn7DyNZ3");
const RESERVE: u64 = 1_000_000_000;
const FEE_BPS: u16 = 30;
const SWAP: u64 = 1_000_000;
const INTEGRATOR_FEE_BPS: u16 = 50;
/// `spl_tlv_account_resolution::error::AccountResolutionError::IncorrectAccount`:
/// Token-2022 wasn't given an account the hook's list names.
const INCORRECT_ACCOUNT: u32 = 0xa261_c2c0;
/// The refill test hook, which approves a transfer it is called for with fewer than its
/// extra accounts, so a mint can use it with no validation account at all.
const ACCEPTING_HOOK_ID: Pubkey = client::pubkey!("BfAcC8daPZSS4iEYz1figEshePUr96gDFwtytn7DyNZ4");

/// A Token-2022 mint whose test hook lists one extra account of every kind.
fn seeded_mint(env: &mut Env) -> Pubkey {
    let mint = env.create_mint(&TOKEN_2022, 6, None, Some(HOOK_PROGRAM_ID));
    let ix = Instruction::new_with_bytes(
        HOOK_PROGRAM_ID,
        b"tsthkin2",
        vec![
            AccountMeta::new(env.admin.pubkey(), true),
            AccountMeta::new(hooks::validation_address(&mint, &HOOK_PROGRAM_ID), false),
            AccountMeta::new_readonly(mint, false),
            AccountMeta::new_readonly(client::SYSTEM_PROGRAM_ID, false),
        ],
    );
    env.send(&[ix], &[]).expect("hook initialize");
    mint
}

/// Resolves `transfers`, fetching accounts from the SVM as the resolver asks for them.
fn resolve(env: &Env, transfers: &[HookTransfer]) -> Vec<AccountMeta> {
    resolve_for(env, &HOOK_PROGRAM_ID, transfers)
}

/// [`resolve`] for the hook program `hook`.
fn resolve_for(env: &Env, hook: &Pubkey, transfers: &[HookTransfer]) -> Vec<AccountMeta> {
    let mut cache = AccountCache::new();
    loop {
        match hooks::resolve_all(hook, transfers, &cache) {
            Ok(metas) => return metas,
            Err(HookError::NeedAccount(key)) => {
                cache.insert(key, env.svm.get_account(&key).map(|a| a.data));
            }
            Err(error) => panic!("{error}"),
        }
    }
}

struct World {
    env: Env,
    market: CpMarket,
    /// The market's lookup table and its addresses.
    table: (Pubkey, Vec<Pubkey>),
    trader: Keypair,
    trader_a: Pubkey,
    trader_b: Pubkey,
    integrator_a: Pubkey,
}

/// A CP market between two mints that both use the test hook's seeded list.
fn world() -> World {
    let mut env = Env::new();
    env.svm
        .add_program_from_file(HOOK_PROGRAM_ID, sbf_dir().join("test_hook.so"))
        .unwrap();
    let mint_a = seeded_mint(&mut env);
    let mint_b = seeded_mint(&mut env);
    world_with(
        env,
        [
            (mint_a, Some(HOOK_PROGRAM_ID)),
            (mint_b, Some(HOOK_PROGRAM_ID)),
        ],
    )
}

/// A CP market between two Token-2022 mints, each with its hook program if it has one,
/// funded by a deposit whose hook accounts come from the resolver.
fn world_with(
    mut env: Env,
    [(mint_a, hook_a), (mint_b, hook_b)]: [(Pubkey, Option<Pubkey>); 2],
) -> World {
    env.register(&CP_PROGRAM_ID, "test_strategy_cp");

    let creator = env.funded_keypair();
    let ix = cp_create_market_ix(
        &creator.pubkey(),
        &mint_a,
        &TOKEN_2022,
        &mint_b,
        &TOKEN_2022,
        FEE_BPS,
    );
    // Some random addresses take more than the default 200,000 to derive.
    env.send(&[compute_limit(), ix], &[&creator])
        .expect("create_market");
    let pool = cp_pool(&mint_a, &mint_b, FEE_BPS);
    let market = CpMarket {
        pool,
        market: pda::market(&CP_PROGRAM_ID, &pool),
        mint_a,
        mint_b,
        token_program_a: TOKEN_2022,
        token_program_b: TOKEN_2022,
        vault_a: pda::associated_token(&pool, &mint_a, &TOKEN_2022),
        vault_b: pda::associated_token(&pool, &mint_b, &TOKEN_2022),
    };
    let payer = env.admin.pubkey();
    env.send(
        &[
            client::init_fee_account(&payer, &market.market, &mint_a, &TOKEN_2022),
            client::init_fee_account(&payer, &market.market, &mint_b, &TOKEN_2022),
        ],
        &[],
    )
    .expect("init fee accounts");

    // The deposit is two hooked transfers too; resolve them the same way.
    let lp = env.funded_keypair();
    let lp_a = env.create_ata(&lp.pubkey(), &mint_a, &TOKEN_2022);
    let lp_b = env.create_ata(&lp.pubkey(), &mint_b, &TOKEN_2022);
    env.mint_to(&mint_a, &TOKEN_2022, &lp_a, RESERVE);
    env.mint_to(&mint_b, &TOKEN_2022, &lp_b, RESERVE);
    let deposit = |source, mint, destination| HookTransfer {
        source,
        mint,
        destination,
        authority: lp.pubkey(),
        amount: RESERVE,
    };
    let mut deposit_hooks = vec![];
    for (hook, transfer) in [
        (hook_a, deposit(lp_a, mint_a, market.vault_a)),
        (hook_b, deposit(lp_b, mint_b, market.vault_b)),
    ] {
        if let Some(hook) = hook {
            hooks::merge(&mut deposit_hooks, resolve_for(&env, &hook, &[transfer]));
        }
    }
    let ix = cp_deposit_ix(
        &lp.pubkey(),
        &market,
        &lp_a,
        &lp_b,
        RESERVE,
        RESERVE,
        deposit_hooks,
    );
    env.send(&[ix], &[&lp]).expect("deposit");

    let (trader, trader_a) = env.trader_with(&mint_a, &TOKEN_2022, RESERVE);
    let trader_b = env.create_ata(&trader.pubkey(), &mint_b, &TOKEN_2022);
    let integrator_a = env.create_ata(&Pubkey::new_unique(), &mint_a, &TOKEN_2022);
    let fee_authority = pda::fee_authority(&market.market);
    let addresses = vec![
        client::PROGRAM_ID,
        pda::event_authority(),
        market.market,
        pool,
        CP_PROGRAM_ID,
        fee_authority,
        mint_a,
        market.vault_a,
        TOKEN_2022,
        pda::fee_account(&market.market, &mint_a, &TOKEN_2022),
        mint_b,
        market.vault_b,
        pda::fee_account(&market.market, &mint_b, &TOKEN_2022),
    ];
    let table = (set_lookup_table(&mut env, &addresses, FROZEN), addresses);
    World {
        env,
        market,
        table,
        trader,
        trader_a,
        trader_b,
        integrator_a,
    }
}

/// Sends one swap as a v0 transaction with the market's lookup table. Five hooked
/// transfers need more than the default 200,000 compute units.
fn send_swap(w: &mut World, ix: Instruction) -> TxResult {
    let table = w.table.clone();
    send_v0(&mut w.env, &[compute_limit(), ix], &[&w.trader], &[table])
}

/// A limit of 400,000 compute units.
fn compute_limit() -> Instruction {
    let mut limit = vec![2u8];
    limit.extend_from_slice(&400_000u32.to_le_bytes());
    Instruction::new_with_bytes(
        client::pubkey!("ComputeBudget111111111111111111111111111111"),
        &limit,
        vec![],
    )
}

struct ResolvedSwap {
    accounts: client::SwapAccounts,
    args: client::SwapArgs,
    expected_out: u64,
}

/// An exact-in swap of A for B with an integrator fee, its hook accounts on both sides
/// coming only from the resolver.
fn resolved_swap(w: &World) -> ResolvedSwap {
    let m = &w.market;
    let mut accounts = cp_swap_accounts(
        m,
        &w.trader.pubkey(),
        &m.mint_a,
        &w.trader_a,
        &m.mint_b,
        &w.trader_b,
    );
    accounts.integrator_fee_account = Some(w.integrator_a);
    let expected_out = cp_out(RESERVE, RESERVE, SWAP, FEE_BPS);
    let amounts = SwapAmounts {
        amount_in: SWAP,
        strategy_amount_out: expected_out,
        pipeline_fee: fees::pipeline_fee(SWAP),
        integrator_fee: fees::ceil_bps(SWAP, INTEGRATOR_FEE_BPS as u64).unwrap(),
        integrator_side: client::FeeSide::Input,
    };
    let transfers = hooks::swap_transfers(&accounts, FeeSide::Input, m.vault_b, m.pool, amounts);
    assert_eq!(
        transfers.input.len(),
        3,
        "vault, Pipeline fee and integrator fee"
    );
    assert_eq!(transfers.output.len(), 1);
    accounts.input_hook_accounts = resolve(&w.env, &transfers.input);
    hooks::merge(
        &mut accounts.strategy_accounts,
        resolve(&w.env, &transfers.output),
    );
    let mut args = exact_in(SWAP, expected_out);
    args.integrator_fee_bps = INTEGRATOR_FEE_BPS;
    ResolvedSwap {
        accounts,
        args,
        expected_out,
    }
}

#[test]
fn swaps_with_resolved_hook_accounts_on_both_sides() {
    let mut w = world();
    let swap = resolved_swap(&w);
    // Validation, six entries and the program, for each side's mint. Two entries depend
    // on the destination (its owner, and a PDA of the owner and amount), so the input's
    // three transfers (vault, Pipeline fee, integrator fee) need three of each.
    assert_eq!(swap.accounts.input_hook_accounts.len(), 8 + 2 * 2);
    assert_eq!(swap.accounts.strategy_accounts.len(), 1 + 8);

    let before_a = w.env.token_balance(&w.trader_a);
    let ix = client::swap(&swap.accounts, &swap.args);
    send_swap(&mut w, ix).expect("swap");
    assert_eq!(w.env.token_balance(&w.trader_b), swap.expected_out);
    let spent = before_a - w.env.token_balance(&w.trader_a);
    assert_eq!(
        spent,
        SWAP + fees::pipeline_fee(SWAP) + fees::ceil_bps(SWAP, INTEGRATOR_FEE_BPS as u64).unwrap()
    );
}

/// Every resolved account is one Token-2022 needs: leave any one out and the swap fails.
#[test]
fn every_resolved_account_is_needed() {
    let mut w = world();
    let swap = resolved_swap(&w);
    // The output vault is the strategy's own account, not a hook account.
    let output_vault = w.market.vault_b;
    let mut seen = HashSet::new();
    let input = swap.accounts.input_hook_accounts.clone();
    let output = swap.accounts.strategy_accounts.clone();
    let mut tried = 0;

    for (index, meta) in input.iter().enumerate() {
        let mut accounts = swap.accounts.clone();
        accounts.input_hook_accounts.remove(index);
        let mut args = swap.args.clone();
        args.input_hook_accounts = accounts.input_hook_accounts.len() as u8;
        // A hook account both sides use is still passed through the other side's list.
        if output.iter().any(|m| m.pubkey == meta.pubkey) {
            continue;
        }
        let result = send_swap(&mut w, client::swap(&accounts, &args));
        assert!(
            result.is_err(),
            "swap passed without input account {}",
            meta.pubkey
        );
        seen.insert(meta.pubkey);
        tried += 1;
    }
    for (index, meta) in output.iter().enumerate() {
        if meta.pubkey == output_vault || input.iter().any(|m| m.pubkey == meta.pubkey) {
            continue;
        }
        let mut accounts = swap.accounts.clone();
        accounts.strategy_accounts.remove(index);
        let result = send_swap(&mut w, client::swap(&accounts, &swap.args));
        assert!(
            result.is_err(),
            "swap passed without output account {}",
            meta.pubkey
        );
        seen.insert(meta.pubkey);
        tried += 1;
    }
    // Both mints share the hook program, the fixed address and the external PDA built
    // on it, so those pass through either side's list and aren't left out alone. That
    // leaves 9 of the input's 12 and 5 of the output's 8, every one of which is needed.
    assert_eq!(tried, seen.len());
    assert_eq!(tried, 9 + 5);

    // And with all of them, it works.
    let ix = client::swap(&swap.accounts, &swap.args);
    send_swap(&mut w, ix).expect("swap");
}

/// Writable entries must be passed writable: Token-2022 refuses to pass a read-only
/// account to the hook as writable.
#[test]
fn writable_entries_must_be_writable() {
    let mut w = world();
    let swap = resolved_swap(&w);
    let mut accounts = swap.accounts.clone();
    let writable = accounts
        .input_hook_accounts
        .iter_mut()
        .find(|m| m.is_writable)
        .expect("the seeded list has writable entries");
    writable.is_writable = false;
    let result = send_swap(&mut w, client::swap(&accounts, &swap.args));
    assert!(result.is_err());
}

/// The output side's transfers when Pipeline's fee is taken in the output: the strategy's
/// payout and the fee from the trader's output account.
#[test]
fn output_side_fee_adds_its_transfer() {
    let w = world();
    let m = &w.market;
    let accounts = cp_swap_accounts(
        m,
        &w.trader.pubkey(),
        &m.mint_a,
        &w.trader_a,
        &m.mint_b,
        &w.trader_b,
    );
    let amounts = SwapAmounts {
        amount_in: SWAP,
        strategy_amount_out: 900,
        pipeline_fee: 3,
        integrator_fee: 0,
        integrator_side: client::FeeSide::Input,
    };
    let transfers = hooks::swap_transfers(&accounts, FeeSide::Output, m.vault_b, m.pool, amounts);
    assert_eq!(transfers.input.len(), 1);
    assert_eq!(
        transfers.output[1],
        HookTransfer {
            source: w.trader_b,
            mint: m.mint_b,
            destination: pda::fee_account(&m.market, &m.mint_b, &TOKEN_2022),
            authority: w.trader.pubkey(),
            amount: 3,
        }
    );
}

/// An integrator paid in a hooked output mint: the hook also runs for their transfer, so
/// the swap needs its accounts, and with them everyone is paid.
#[test]
fn an_integrator_is_paid_in_a_hooked_output() {
    let mut w = world();
    let m = &w.market;
    let mut accounts = cp_swap_accounts(
        m,
        &w.trader.pubkey(),
        &m.mint_a,
        &w.trader_a,
        &m.mint_b,
        &w.trader_b,
    );
    let (mint_b, vault_b, pool) = (m.mint_b, m.vault_b, m.pool);
    let integrator = w
        .env
        .create_ata(&Pubkey::new_unique(), &mint_b, &TOKEN_2022);
    accounts.integrator_fee_account = Some(integrator);
    let out = cp_out(RESERVE, RESERVE, SWAP, FEE_BPS);
    let amounts = SwapAmounts {
        amount_in: SWAP,
        strategy_amount_out: out,
        pipeline_fee: fees::pipeline_fee(SWAP),
        integrator_fee: fees::ceil_bps(out, 100).unwrap(),
        integrator_side: FeeSide::Output,
    };
    let transfers = hooks::swap_transfers(&accounts, FeeSide::Input, vault_b, pool, amounts);
    assert_eq!(transfers.output.len(), 2);
    accounts.input_hook_accounts = resolve(&w.env, &transfers.input);
    let base = accounts.strategy_accounts.clone();
    for listed in [1, 2] {
        accounts.strategy_accounts = base.clone();
        hooks::merge(
            &mut accounts.strategy_accounts,
            resolve(&w.env, &transfers.output[..listed]),
        );
        let args = client::SwapArgs {
            integrator_fee_bps: 100,
            input_hook_accounts: accounts.input_hook_accounts.len() as u8,
            ..exact_in(SWAP, 1)
        };
        let result = send_swap(&mut w, client::swap(&accounts, &args));
        if listed == 1 {
            assert!(result.is_err(), "the integrator's transfer is missing");
            continue;
        }
        let event = swap_events(&result.expect("swap")).pop().unwrap();
        assert_eq!(event.integrator_fee, amounts.integrator_fee);
        assert_eq!(event.integrator_fee_mint, mint_b);
        assert_eq!(w.env.token_balance(&integrator), event.integrator_fee);
        assert_eq!(w.env.token_balance(&w.trader_b), event.kept());
    }
}

/// An exact-out swap of A for `out` of B, allowing `slippage` more input than the strategy
/// needs, which it refunds. Its hook accounts come only from the resolver; with
/// `with_refund` false the refund's are left out.
fn resolved_exact_out(w: &World, out: u64, slippage: u64, with_refund: bool) -> ResolvedSwap {
    let m = &w.market;
    let mut accounts = cp_swap_accounts(
        m,
        &w.trader.pubkey(),
        &m.mint_a,
        &w.trader_a,
        &m.mint_b,
        &w.trader_b,
    );
    let kept = cp_in(RESERVE, RESERVE, out, FEE_BPS);
    let amount_in = kept + slippage;
    let amounts = SwapAmounts {
        amount_in,
        strategy_amount_out: out,
        pipeline_fee: fees::pipeline_fee(kept),
        integrator_fee: 0,
        integrator_side: client::FeeSide::Input,
    };
    // The CP pool owns its vaults and transfers from them as itself.
    let refund = InputRefund {
        authority: m.pool,
        amount: amount_in - kept,
    };
    let transfers = hooks::swap_transfers_with_refund(
        &accounts,
        FeeSide::Input,
        m.vault_b,
        m.pool,
        amounts,
        with_refund.then_some(refund),
    );
    accounts.input_hook_accounts = resolve(&w.env, &transfers.input);
    hooks::merge(
        &mut accounts.strategy_accounts,
        resolve(&w.env, &transfers.output),
    );
    let args = client::SwapArgs {
        mode: client::TradeMode::ExactOut,
        amount_in,
        amount_out: out,
        min_amount_out: out,
        integrator_fee_bps: 0,
        input_hook_accounts: accounts.input_hook_accounts.len() as u8,
        extra: vec![],
    };
    ResolvedSwap {
        accounts,
        args,
        expected_out: out,
    }
}

/// The refund is a hooked transfer of the input mint too, and the resolver lists it, so an
/// exact-out swap built only from its accounts runs and the trader gets the excess back.
#[test]
fn exact_out_swaps_resolve_the_refund() {
    let mut w = world();
    let out = 400_000;
    let slippage = 5_000;
    let swap = resolved_exact_out(&w, out, slippage, true);
    // The vault transfer, the refund and Pipeline's fee. The refund adds four accounts:
    // the PDA of its source (the vault) and the PDA of that, its destination's owner (the
    // trader) and the PDA of the trader and the refund amount.
    let without_refund = resolved_exact_out(&w, out, slippage, false);
    assert_eq!(
        swap.accounts.input_hook_accounts.len(),
        without_refund.accounts.input_hook_accounts.len() + 4
    );

    let before_a = w.env.token_balance(&w.trader_a);
    send_swap(&mut w, client::swap(&swap.accounts, &swap.args)).expect("exact-out swap");
    assert_eq!(w.env.token_balance(&w.trader_b), swap.expected_out);
    let kept = cp_in(RESERVE, RESERVE, out, FEE_BPS);
    assert_eq!(
        before_a - w.env.token_balance(&w.trader_a),
        kept + fees::pipeline_fee(kept)
    );
}

/// Without the refund's accounts Token-2022 can't run the refund's hook, and the swap
/// fails: what `swap_transfers` alone resolved before it listed refunds.
#[test]
fn exact_out_swaps_fail_without_the_refund_accounts() {
    let mut w = world();
    let swap = resolved_exact_out(&w, 400_000, 5_000, false);
    let result = send_swap(&mut w, client::swap(&swap.accounts, &swap.args));
    let failed = result.expect_err("the refund ran without its hook accounts");
    // Token-2022 can't find an account the refund's hook needs
    // (`AccountResolutionError::IncorrectAccount`), in the strategy's transfer.
    assert_eq!(
        failed.err,
        TransactionError::InstructionError(1, InstructionError::Custom(INCORRECT_ACCOUNT))
    );
    let strategy_failed =
        format!("Program {CP_PROGRAM_ID} failed: custom program error: {INCORRECT_ACCOUNT:#x}");
    assert!(
        failed.meta.logs.contains(&strategy_failed),
        "{}",
        failed.meta.logs.join("\n")
    );
}

/// An exact-out swap that needs all the input it sends refunds nothing, so no refund is
/// listed and the swap still runs.
#[test]
fn exact_out_swaps_without_slippage_list_no_refund() {
    let mut w = world();
    let swap = resolved_exact_out(&w, 400_000, 0, true);
    let without_refund = resolved_exact_out(&w, 400_000, 0, false);
    assert_eq!(
        swap.accounts.input_hook_accounts,
        without_refund.accounts.input_hook_accounts
    );
    send_swap(&mut w, client::swap(&swap.accounts, &swap.args)).expect("exact-out swap");
    assert_eq!(w.env.token_balance(&w.trader_b), swap.expected_out);
}

/// Fees of 0 aren't transferred, so they aren't resolved. An integrator account named with
/// no fee needn't even exist: resolving a transfer to it would fail (the hook reads the
/// destination's owner), and the router never makes it. A dust swap whose output rounds
/// to 0 still lists the payout, of 0 (a strategy may make it, and Token-2022 calls the hook
/// for any amount); its accounts go along unused when, as here, the strategy skips it.
#[test]
fn fees_of_zero_are_not_resolved() {
    let mut w = world();
    let m = &w.market;
    let mut accounts = cp_swap_accounts(
        m,
        &w.trader.pubkey(),
        &m.mint_a,
        &w.trader_a,
        &m.mint_b,
        &w.trader_b,
    );
    let missing_integrator = Pubkey::new_unique();
    accounts.integrator_fee_account = Some(missing_integrator);
    let dust = 1;
    assert_eq!(cp_out(RESERVE, RESERVE, dust, FEE_BPS), 0);
    let amounts = SwapAmounts {
        amount_in: dust,
        strategy_amount_out: 0,
        pipeline_fee: fees::pipeline_fee(dust),
        integrator_fee: 0,
        integrator_side: client::FeeSide::Input,
    };
    let transfers = hooks::swap_transfers(&accounts, FeeSide::Input, m.vault_b, m.pool, amounts);
    assert_eq!(transfers.input.len(), 2, "the vault and Pipeline's fee");
    assert_eq!(transfers.output.len(), 1, "the payout");
    assert_eq!(transfers.output[0].amount, 0);

    // Resolving the integrator's transfer is what fails.
    let integrator_transfer = HookTransfer {
        destination: missing_integrator,
        amount: 1,
        ..transfers.input[0]
    };
    let mut cache = AccountCache::new();
    let error = loop {
        match hooks::resolve(&HOOK_PROGRAM_ID, &integrator_transfer, &cache) {
            Err(HookError::NeedAccount(key)) => {
                cache.insert(key, w.env.svm.get_account(&key).map(|a| a.data));
            }
            result => break result.unwrap_err(),
        }
    };
    assert!(matches!(error, HookError::Unresolvable { .. }), "{error}");

    accounts.input_hook_accounts = resolve(&w.env, &transfers.input);
    hooks::merge(
        &mut accounts.strategy_accounts,
        resolve(&w.env, &transfers.output),
    );
    let mut args = exact_in(dust, 0);
    args.input_hook_accounts = accounts.input_hook_accounts.len() as u8;
    let before_a = w.env.token_balance(&w.trader_a);
    send_swap(&mut w, client::swap(&accounts, &args)).expect("dust swap");
    assert_eq!(w.env.token_balance(&w.trader_b), 0);
    assert_eq!(
        before_a - w.env.token_balance(&w.trader_a),
        dust + fees::pipeline_fee(dust)
    );
}

/// An exact-in swap of `SWAP` of A for B whose input hook accounts come from the resolver
/// for `hook`; B has no hook.
fn swap_with_input_hook(w: &World, hook: &Pubkey) -> (client::SwapAccounts, client::SwapArgs) {
    let m = &w.market;
    let mut accounts = cp_swap_accounts(
        m,
        &w.trader.pubkey(),
        &m.mint_a,
        &w.trader_a,
        &m.mint_b,
        &w.trader_b,
    );
    let expected_out = cp_out(RESERVE, RESERVE, SWAP, FEE_BPS);
    let amounts = SwapAmounts {
        amount_in: SWAP,
        strategy_amount_out: expected_out,
        pipeline_fee: fees::pipeline_fee(SWAP),
        integrator_fee: 0,
        integrator_side: client::FeeSide::Input,
    };
    let transfers = hooks::swap_transfers(&accounts, FeeSide::Input, m.vault_b, m.pool, amounts);
    accounts.input_hook_accounts = resolve_for(&w.env, hook, &transfers.input);
    let mut args = exact_in(SWAP, expected_out);
    args.input_hook_accounts = accounts.input_hook_accounts.len() as u8;
    (accounts, args)
}

/// A mint whose hook has no validation account: Token-2022 calls the hook with only the
/// transfer's own accounts, so the resolver lists just the program, and the swap runs.
/// Passing the validation account anyway makes Token-2022 try to read the list it doesn't
/// have.
#[test]
fn hooks_without_a_validation_account_need_only_the_program() {
    let mut env = Env::new();
    env.svm
        .add_program_from_file(ACCEPTING_HOOK_ID, sbf_dir().join("test_hook_refill.so"))
        .unwrap();
    let mint_a = env.create_mint(&TOKEN_2022, 6, None, Some(ACCEPTING_HOOK_ID));
    let mint_b = env.create_mint(&TOKEN_2022, 6, None, None);
    let validation = hooks::validation_address(&mint_a, &ACCEPTING_HOOK_ID);
    assert!(env.svm.get_account(&validation).is_none());
    let mut w = world_with(env, [(mint_a, Some(ACCEPTING_HOOK_ID)), (mint_b, None)]);

    let (accounts, args) = swap_with_input_hook(&w, &ACCEPTING_HOOK_ID);
    assert_eq!(
        accounts.input_hook_accounts,
        vec![AccountMeta::new_readonly(ACCEPTING_HOOK_ID, false)]
    );
    let mut with_validation = accounts.clone();
    with_validation
        .input_hook_accounts
        .insert(0, AccountMeta::new_readonly(validation, false));
    let mut args_with_validation = args.clone();
    args_with_validation.input_hook_accounts = 2;
    let failed = send_swap(
        &mut w,
        client::swap(&with_validation, &args_with_validation),
    )
    .expect_err("Token-2022 read a list that doesn't exist");
    assert_eq!(
        failed.err,
        TransactionError::InstructionError(1, InstructionError::InvalidAccountData)
    );

    send_swap(&mut w, client::swap(&accounts, &args)).expect("swap");
    let first_out = cp_out(RESERVE, RESERVE, SWAP, FEE_BPS);
    assert_eq!(w.env.token_balance(&w.trader_b), first_out);

    // Anyone can send lamports to the validation address. That makes a system-owned
    // account with no data, which is still no list: the resolver still lists just the
    // program, and Token-2022, given only that, still calls the hook without one.
    w.env.svm.airdrop(&validation, 1_000_000).unwrap();
    let account = w.env.svm.get_account(&validation).unwrap();
    assert_eq!(account.owner, client::SYSTEM_PROGRAM_ID);
    assert!(account.data.is_empty());
    let (accounts, mut args) = swap_with_input_hook(&w, &ACCEPTING_HOOK_ID);
    assert_eq!(
        accounts.input_hook_accounts,
        vec![AccountMeta::new_readonly(ACCEPTING_HOOK_ID, false)]
    );
    // The first swap moved the price.
    args.min_amount_out = 1;
    send_swap(&mut w, client::swap(&accounts, &args)).expect("swap");
    assert!(w.env.token_balance(&w.trader_b) > first_out);
}

/// What `new_associated_token_account_data` predicts is what the associated token program
/// creates: for Token-2022 mints with and without extensions that accounts must carry
/// (including one with all of them and frozen new accounts), and for SPL Token.
#[test]
fn new_associated_accounts_match_the_token_programs() {
    let mut env = Env::new();
    let mints = [
        (env.create_mint(&TOKEN_2022, 6, None, None), TOKEN_2022),
        (
            env.create_mint(&TOKEN_2022, 6, Some((100, 1_000)), Some(HOOK_PROGRAM_ID)),
            TOKEN_2022,
        ),
        (
            env.create_mint(&TOKEN_2022, 6, None, Some(HOOK_PROGRAM_ID)),
            TOKEN_2022,
        ),
        (
            env.create_mint(&client::TOKEN_PROGRAM_ID, 6, None, None),
            client::TOKEN_PROGRAM_ID,
        ),
    ];
    let mut mints = mints.to_vec();
    // Every extension a new account must carry, with frozen accounts by default, and the
    // transfer fee before the hook.
    let mint = Keypair::new();
    let authority = env.admin.pubkey();
    let extensions = [
        ExtensionType::DefaultAccountState,
        ExtensionType::TransferFeeConfig,
        ExtensionType::TransferHook,
        ExtensionType::NonTransferable,
        ExtensionType::Pausable,
    ];
    let space = ExtensionType::try_calculate_account_len::<spl_token_2022_interface::state::Mint>(
        &extensions,
    )
    .unwrap();
    let ext = spl_token_2022_interface::extension::default_account_state::instruction::initialize_default_account_state;
    let ixs = vec![
        solana_system_interface::instruction::create_account(
            &authority,
            &mint.pubkey(),
            env.svm.minimum_balance_for_rent_exemption(space),
            space as u64,
            &TOKEN_2022,
        ),
        ext(
            &TOKEN_2022,
            &mint.pubkey(),
            &spl_token_2022_interface::state::AccountState::Frozen,
        )
        .unwrap(),
        spl_token_2022_interface::extension::transfer_fee::instruction::initialize_transfer_fee_config(
            &TOKEN_2022,
            &mint.pubkey(),
            Some(&authority),
            Some(&authority),
            100,
            1_000,
        )
        .unwrap(),
        spl_token_2022_interface::extension::transfer_hook::instruction::initialize(
            &TOKEN_2022,
            &mint.pubkey(),
            Some(authority),
            Some(HOOK_PROGRAM_ID),
        )
        .unwrap(),
        spl_token_2022_interface::instruction::initialize_non_transferable_mint(
            &TOKEN_2022,
            &mint.pubkey(),
        )
        .unwrap(),
        spl_token_2022_interface::extension::pausable::instruction::initialize(
            &TOKEN_2022,
            &mint.pubkey(),
            &authority,
        )
        .unwrap(),
        spl_token_2022_interface::instruction::initialize_mint2(
            &TOKEN_2022,
            &mint.pubkey(),
            &authority,
            Some(&authority),
            6,
        )
        .unwrap(),
    ];
    env.send(&ixs, &[&mint]).expect("create mint");
    mints.push((mint.pubkey(), TOKEN_2022));
    for (mint, token_program) in mints {
        let owner = Pubkey::new_unique();
        let account = env.create_ata(&owner, &mint, &token_program);
        let mint_data = env.svm.get_account(&mint).unwrap().data;
        assert_eq!(
            hooks::new_associated_token_account_data(&mint, &owner, &token_program, &mint_data),
            env.svm.get_account(&account).unwrap().data,
            "{mint}"
        );
    }
}

/// A list entry marked as a signer whose address is already one of the hook's accounts
/// (here the transfer's authority, the trader) is passed unsigned: Token-2022 drops the
/// flag, and the swap runs with what the resolver returns.
#[test]
fn signer_entries_for_the_authority_are_passed_unsigned() {
    let mut env = Env::new();
    env.svm
        .add_program_from_file(HOOK_PROGRAM_ID, sbf_dir().join("test_hook.so"))
        .unwrap();
    // An empty list for the deposit; the swap's list is written below.
    let mint_a = env.create_mint(&TOKEN_2022, 6, None, Some(HOOK_PROGRAM_ID));
    let whitelist =
        Pubkey::find_program_address(&[b"whitelist", mint_a.as_ref()], &HOOK_PROGRAM_ID).0;
    let validation = hooks::validation_address(&mint_a, &HOOK_PROGRAM_ID);
    let ix = Instruction::new_with_bytes(
        HOOK_PROGRAM_ID,
        b"tsthkini",
        vec![
            AccountMeta::new(env.admin.pubkey(), true),
            AccountMeta::new(validation, false),
            AccountMeta::new(whitelist, false),
            AccountMeta::new_readonly(mint_a, false),
            AccountMeta::new_readonly(client::SYSTEM_PROGRAM_ID, false),
        ],
    );
    env.send(&[ix], &[]).expect("hook initialize");
    let mint_b = env.create_mint(&TOKEN_2022, 6, None, None);
    let mut w = world_with(env, [(mint_a, Some(HOOK_PROGRAM_ID)), (mint_b, None)]);

    // One entry: the trader's address, as a signer.
    let mut list = hooks::EXECUTE_DISCRIMINATOR.to_vec();
    list.extend_from_slice(&(4u32 + 35).to_le_bytes());
    list.extend_from_slice(&1u32.to_le_bytes());
    list.push(0);
    list.extend_from_slice(w.trader.pubkey().as_ref());
    list.extend_from_slice(&[1, 0]);
    let mut account = w.env.svm.get_account(&validation).unwrap();
    account.lamports = w.env.svm.minimum_balance_for_rent_exemption(list.len());
    account.data = list;
    w.env.svm.set_account(validation, account).unwrap();

    let (accounts, args) = swap_with_input_hook(&w, &HOOK_PROGRAM_ID);
    let trader = accounts
        .input_hook_accounts
        .iter()
        .find(|m| m.pubkey == w.trader.pubkey())
        .expect("the trader is listed");
    assert!(!trader.is_signer);
    send_swap(&mut w, client::swap(&accounts, &args)).expect("swap");
}

/// The resolver reads the hook program from real Token-2022 mints, including one with
/// another extension before the hook, and finds none on a mint without one.
#[test]
fn reads_the_hook_program_from_real_mints() {
    let mut env = Env::new();
    let plain = env.create_mint(&TOKEN_2022, 6, None, None);
    let hooked = env.create_mint(&TOKEN_2022, 6, None, Some(HOOK_PROGRAM_ID));
    let fee_and_hook = env.create_mint(&TOKEN_2022, 6, Some((100, 1_000)), Some(HOOK_PROGRAM_ID));
    let classic = env.create_mint(&client::TOKEN_PROGRAM_ID, 6, None, None);
    let program = |mint: &Pubkey| {
        let account = env.svm.get_account(mint).unwrap();
        hooks::transfer_hook_program(&account.owner, &account.data)
    };
    assert_eq!(program(&plain), None);
    assert_eq!(program(&hooked), Some(HOOK_PROGRAM_ID));
    assert_eq!(program(&fee_and_hook), Some(HOOK_PROGRAM_ID));
    assert_eq!(program(&classic), None);
}
