//! The integrator chooses which side of a trade pays its fee, by the mint its fee account
//! holds.
//!
//! - An account in the input mint is paid `ceil(net_sent × bps / 10,000)` on top of the
//!   input, as always. One in the output mint is paid `ceil(received × bps / 10,000)` out
//!   of what arrived, and the trader's minimum applies to what is left after every fee.
//! - It doesn't matter which side Pipeline's own fee is on.
//! - A route charges once, at the first hop that trades the account's mint.

#![allow(clippy::result_large_err)]

mod common;
mod router_batch;

use borsh::BorshDeserialize;
use common::*;
use pipeline_client::{self as client, FeeSide, Pubkey};
use pipeline_strategy_interface::{fees, TradeMode};
use router_batch::*;
use solana_keypair::Keypair;
use solana_signer::Signer;

const TOKEN_2022: Pubkey = client::TOKEN_2022_PROGRAM_ID;
const BPS: u16 = 100;
const TOKENS: u64 = 1_000_000_000;

fn bps_of(amount: u64, bps: u16) -> u64 {
    fees::ceil_bps(amount, bps as u64).unwrap()
}

/// A market and a trader holding exactly [`TOKENS`] of its first mint and none of its
/// second, with an integrator's account in each.
struct World {
    env: Env,
    market: CpMarket,
    out_mint: Pubkey,
    trader: Keypair,
    token: Pubkey,
    out: Pubkey,
    integrator_token: Pubkey,
    integrator_out: Pubkey,
}

fn world(market: impl FnOnce(&mut Env, Pubkey) -> (CpMarket, Pubkey)) -> World {
    let mut env = Env::new();
    let token_mint = env.create_mint(&TOKEN, 6, None, None);
    let (market, out_mint) = market(&mut env, token_mint);
    let (trader, token) = env.trader_with(&token_mint, &TOKEN, TOKENS);
    let out = env.create_ata(&trader.pubkey(), &out_mint, &TOKEN);
    let integrator = Pubkey::new_unique();
    let integrator_token = env.create_ata(&integrator, &token_mint, &TOKEN);
    let integrator_out = env.create_ata(&integrator, &out_mint, &TOKEN);
    World {
        env,
        market,
        out_mint,
        trader,
        token,
        out,
        integrator_token,
        integrator_out,
    }
}

/// Pipeline's fee is taken in the output of a sell (its fee mint is SOL).
fn sol_world() -> World {
    world(|env, token| (sol_market(env, token), NATIVE))
}

/// No fee mint: Pipeline's fee is always taken in the input.
fn token_world() -> World {
    world(|env, token| {
        let other = env.create_mint(&TOKEN, 6, None, None);
        (token_market(env, token, other), other)
    })
}

impl World {
    /// Sells the first mint for the second.
    fn sell_accounts(&self, integrator: Option<Pubkey>) -> client::SwapAccounts {
        client::SwapAccounts {
            integrator_fee_account: integrator,
            ..cp_swap_accounts(
                &self.market,
                &self.trader.pubkey(),
                &self.market.mint_a,
                &self.token,
                &self.out_mint,
                &self.out,
            )
        }
    }

    fn sell(&mut self, integrator: Option<Pubkey>, args: &client::SwapArgs) -> TxResult {
        let ix = client::swap(&self.sell_accounts(integrator), args);
        let trader = self.trader.insecure_clone();
        self.env.send(&[ix], &[&trader])
    }

    fn balance(&self, account: Pubkey) -> u64 {
        self.env.token_balance(&account)
    }
}

fn args(amount_in: u64, min_amount_out: u64, bps: u16) -> client::SwapArgs {
    client::SwapArgs {
        integrator_fee_bps: bps,
        ..exact_in(amount_in, min_amount_out)
    }
}

// --------------------------------------------------------------------- single swaps

/// The request that started this: the trader sells every token they hold, and Pipeline and
/// the integrator are both paid in SOL, out of the SOL that arrived.
#[test]
fn a_full_balance_sell_pays_both_fees_in_sol() {
    let mut w = sol_world();
    let meta = w
        .sell(Some(w.integrator_out), &args(TOKENS, 1, BPS))
        .expect("sell the whole balance");
    let event = swap_events(&meta).pop().unwrap();
    assert_eq!(event.net_sent, TOKENS);
    assert_eq!(event.fee_mint, NATIVE);
    assert_eq!(event.integrator_fee_mint, NATIVE);
    assert_eq!(event.integrator, Some(w.integrator_out));
    assert_eq!(event.pipeline_fee, fee(event.received));
    assert_eq!(event.integrator_fee, bps_of(event.received, BPS));

    assert_eq!(w.balance(w.token), 0, "nothing is left unsold");
    assert_eq!(w.balance(w.integrator_token), 0);
    assert_eq!(w.balance(w.integrator_out), event.integrator_fee);
    assert_eq!(w.balance(w.out), event.kept());
    assert_eq!(
        w.balance(w.out),
        event.received - event.pipeline_fee - event.integrator_fee
    );

    let result = client::SwapResult::try_from_slice(&meta.return_data.data)
        .expect("the return data keeps its layout");
    assert_eq!(result.integrator_fee, event.integrator_fee);
    assert_eq!(result.received, event.received);
}

/// With the integrator's account in the input mint nothing changes: the fee comes on top,
/// so selling the whole balance can't work.
#[test]
fn an_input_account_is_still_paid_on_top_of_the_input() {
    let mut w = sol_world();
    assert!(w
        .sell(Some(w.integrator_token), &args(TOKENS, 1, BPS))
        .is_err());
    let amount = TOKENS / 2;
    let meta = w
        .sell(Some(w.integrator_token), &args(amount, 1, BPS))
        .expect("sell half");
    let event = swap_events(&meta).pop().unwrap();
    assert_eq!(event.integrator_fee, bps_of(amount, BPS));
    assert_eq!(event.integrator_fee_mint, w.market.mint_a);
    assert_eq!(w.balance(w.integrator_token), event.integrator_fee);
    assert_eq!(w.balance(w.token), TOKENS - amount - event.integrator_fee);
    assert_eq!(w.balance(w.out), event.kept());
}

/// The two fees are independent: in a market without a fee mint Pipeline's stays on the
/// input while the integrator's comes out of the output.
#[test]
fn the_integrators_side_does_not_follow_pipelines() {
    let mut w = token_world();
    let amount = TOKENS / 2;
    let meta = w
        .sell(Some(w.integrator_out), &args(amount, 1, BPS))
        .expect("swap");
    let event = swap_events(&meta).pop().unwrap();
    assert_eq!(event.fee_mint, w.market.mint_a);
    assert_eq!(event.pipeline_fee, fee(amount));
    assert_eq!(event.integrator_fee_mint, w.out_mint);
    assert_eq!(event.integrator_fee, bps_of(event.received, BPS));
    assert_eq!(w.balance(w.token), TOKENS - amount - fee(amount));
    assert_eq!(w.balance(w.out), event.received - event.integrator_fee);
    assert_eq!(w.balance(w.integrator_out), event.integrator_fee);
}

/// The minimum is on what the trader keeps after both fees, to the unit.
#[test]
fn the_minimum_applies_after_every_output_fee() {
    for mut w in [sol_world(), token_world()] {
        let amount = TOKENS / 2;
        let start = w.env.svm.clone();
        let meta = w
            .sell(Some(w.integrator_out), &args(amount, 0, BPS))
            .expect("dry run");
        let kept = swap_events(&meta).pop().unwrap().kept();
        w.env.svm = start;
        let refused = w.sell(Some(w.integrator_out), &args(amount, kept + 1, BPS));
        assert_fails_with(refused, "InsufficientOutput");
        w.sell(Some(w.integrator_out), &args(amount, kept, BPS))
            .expect("exactly what is kept");
        assert_eq!(w.balance(w.out), kept);
    }
}

/// Rates have no cap, but the fees can't take more than what arrived: the
/// trader's earlier balance is never touched, even with a minimum of zero.
#[test]
fn output_fees_never_reach_what_the_trader_already_held() {
    for bps in [9_976, 10_000, 10_001, u16::MAX] {
        let mut w = sol_world();
        w.env.mint_to(&NATIVE, &TOKEN, &w.out, 50 * SOL);
        let refused = w.sell(Some(w.integrator_out), &args(TOKENS, 0, bps));
        assert_fails_with(refused, "InsufficientOutput");
        assert_eq!(w.balance(w.out), 50 * SOL);
    }
    // Without Pipeline's fee in the output, 100% is the most there is.
    let mut w = token_world();
    let meta = w
        .sell(Some(w.integrator_out), &args(TOKENS / 2, 0, 10_000))
        .expect("the trader signed for all of it");
    assert_eq!(swap_events(&meta).pop().unwrap().kept(), 0);
    let refused = w.sell(Some(w.integrator_out), &args(TOKENS / 4, 0, 10_001));
    assert_fails_with(refused, "InsufficientOutput");
}

/// A fee "paid" into the trader's own account would be reported but never collected.
#[test]
fn the_integrator_cannot_be_the_account_that_pays() {
    let mut w = sol_world();
    for account in [w.token, w.out] {
        let refused = w.sell(Some(account), &args(TOKENS / 2, 0, BPS));
        assert_fails_with(refused, "FeeToTraderInput");
    }
}

/// An account in neither mint, or one that isn't a token account, is refused.
#[test]
fn an_account_in_neither_mint_is_refused() {
    let mut w = sol_world();
    let other = w.env.create_mint(&TOKEN, 6, None, None);
    let stranger = w.env.create_ata(&Pubkey::new_unique(), &other, &TOKEN);
    for account in [stranger, other, Pubkey::new_unique()] {
        let refused = w.sell(Some(account), &args(TOKENS / 2, 0, BPS));
        assert_fails_with(refused, "BadTokenAccount");
        // With no fee there is nothing to pay, and the account isn't read.
        let start = w.env.svm.clone();
        w.sell(Some(account), &args(TOKENS / 2, 0, 0))
            .expect("no fee");
        w.env.svm = start;
    }
}

/// An account no token program owns can carry the output mint's bytes, but can't be paid.
#[test]
fn a_forged_token_account_is_refused() {
    let mut w = sol_world();
    let forged = Pubkey::new_unique();
    let mut account = w.env.svm.get_account(&w.integrator_out).unwrap();
    account.owner = Pubkey::new_unique();
    w.env.svm.set_account(forged, account).unwrap();
    assert!(w.sell(Some(forged), &args(TOKENS / 2, 0, BPS)).is_err());
    assert_eq!(w.balance(w.token), TOKENS);
}

/// Fees in the output need the trader's authority over the output account. Swapping into
/// someone else's account is refused, and as their delegate the trader can spend only
/// what this swap delivered.
#[test]
fn an_output_account_the_trader_does_not_own_is_never_overcharged() {
    let mut w = token_world();
    let owner = Keypair::new();
    w.env.svm.airdrop(&owner.pubkey(), SOL).unwrap();
    let theirs = w.env.create_ata(&owner.pubkey(), &w.out_mint, &TOKEN);
    w.env.mint_to(&w.out_mint.clone(), &TOKEN, &theirs, TOKENS);
    w.out = theirs;
    let swap = args(TOKENS / 2, 0, BPS);
    assert!(w.sell(Some(w.integrator_out), &swap).is_err());
    assert_eq!(w.balance(theirs), TOKENS);

    // SPL Token `Approve` for more than the fee.
    let mut data = vec![4u8];
    data.extend_from_slice(&u64::MAX.to_le_bytes());
    let approve = client::Instruction::new_with_bytes(
        TOKEN,
        &data,
        vec![
            client::AccountMeta::new(theirs, false),
            client::AccountMeta::new_readonly(w.trader.pubkey(), false),
            client::AccountMeta::new_readonly(owner.pubkey(), true),
        ],
    );
    w.env.send(&[approve], &[&owner]).expect("approve");
    let meta = w
        .sell(Some(w.integrator_out), &swap)
        .expect("the delegate can pay the fee");
    let event = swap_events(&meta).pop().unwrap();
    assert_eq!(w.balance(theirs), TOKENS + event.kept());
    let refused = w.sell(Some(w.integrator_out), &args(TOKENS / 4, 0, 10_001));
    assert_fails_with(refused, "InsufficientOutput");
}

/// Exact-out: the strategy is asked for enough to cover both fees, and the trader keeps at
/// least what they wanted.
#[test]
fn exact_out_covers_both_output_fees() {
    let mut w = sol_world();
    let wanted = SOL / 100;
    let gross = client::wallet::received_for_kept(wanted, BPS, FeeSide::Output, FeeSide::Output)
        .expect("fits");
    let args = client::SwapArgs {
        mode: TradeMode::ExactOut,
        amount_in: TOKENS,
        amount_out: gross,
        min_amount_out: wanted,
        integrator_fee_bps: BPS,
        input_hook_accounts: 0,
        extra: vec![],
    };
    let meta = w.sell(Some(w.integrator_out), &args).expect("exact-out");
    let event = swap_events(&meta).pop().unwrap();
    assert_eq!(event.received, gross);
    assert_eq!(w.balance(w.out), event.kept());
    assert_eq!(event.kept(), wanted);
    assert_eq!(w.balance(w.token), TOKENS - event.net_sent);
}

/// A Token-2022 output with a transfer fee: the integrator's transfer pays the tax like any
/// other, and the trader loses exactly the reported fees.
#[test]
fn a_taxed_output_is_charged_on_what_arrived() {
    let mut env = Env::new();
    let input = env.create_mint(&TOKEN, 6, None, None);
    let taxed = env.create_mint(&TOKEN_2022, 6, Some((300, u64::MAX)), None);
    let market = setup_cp_market_with_mints(
        &mut env,
        input,
        TOKEN,
        taxed,
        TOKEN_2022,
        1_000_000_000_000,
        1_000_000_000_000,
        30,
        vec![],
    );
    let (trader, trader_in) = env.trader_with(&input, &TOKEN, TOKENS);
    let trader_out = env.create_ata(&trader.pubkey(), &taxed, &TOKEN_2022);
    let integrator = env.create_ata(&Pubkey::new_unique(), &taxed, &TOKEN_2022);
    let accounts = client::SwapAccounts {
        integrator_fee_account: Some(integrator),
        ..cp_swap_accounts(
            &market,
            &trader.pubkey(),
            &input,
            &trader_in,
            &taxed,
            &trader_out,
        )
    };
    let meta = env
        .send(
            &[client::swap(&accounts, &args(TOKENS / 2, 1, BPS))],
            &[&trader],
        )
        .expect("swap");
    let event = swap_events(&meta).pop().unwrap();
    assert_eq!(event.integrator_fee, bps_of(event.received, BPS));
    assert_eq!(env.token_balance(&trader_out), event.kept());
    assert_eq!(
        env.token_balance(&integrator),
        event.integrator_fee - bps_of(event.integrator_fee, 300)
    );
}

// --------------------------------------------------------------------------- routes

/// Mints A, B, C and SOL with markets A/B, B/SOL and C/SOL, and a trader holding A.
struct Routes {
    env: Env,
    trader: Keypair,
    mints: [Pubkey; 4],
    accounts: [Pubkey; 4],
    markets: [CpMarket; 3],
}

const A: usize = 0;
const B: usize = 1;
const C: usize = 2;
const S: usize = 3;

fn routes() -> Routes {
    let mut env = Env::new();
    let [a, b, c] = [(); 3].map(|_| env.create_mint(&TOKEN, 6, None, None));
    let mints = [a, b, c, NATIVE];
    let markets = [
        token_market(&mut env, a, b),
        sol_market(&mut env, b),
        sol_market(&mut env, c),
    ];
    let (trader, ta) = env.trader_with(&a, &TOKEN, TOKENS);
    let [tb, tc, ts] = [b, c, NATIVE].map(|m| env.create_ata(&trader.pubkey(), &m, &TOKEN));
    Routes {
        env,
        trader,
        mints,
        accounts: [ta, tb, tc, ts],
        markets,
    }
}

impl Routes {
    fn hop(&self, market: usize, from: usize, to: usize) -> client::RouteHopSpec {
        let market = &self.markets[market];
        client::RouteHopSpec {
            accounts: cp_swap_accounts(
                market,
                &self.trader.pubkey(),
                &self.mints[from],
                &self.accounts[from],
                &self.mints[to],
                &self.accounts[to],
            ),
            fee_side: FeeSide::of(&self.env.market(&market.market), &self.mints[to]),
            extra: vec![],
        }
    }

    fn send(
        &mut self,
        integrator: Pubkey,
        hops: &[client::RouteHopSpec],
        amount: u64,
        min: u64,
    ) -> TxResult {
        let trader = self.trader.insecure_clone();
        let ix = client::route(&trader.pubkey(), Some(integrator), hops, amount, min, BPS);
        let mut addresses: Vec<Pubkey> = vec![];
        for meta in &ix.accounts {
            if meta.pubkey != trader.pubkey() && !addresses.contains(&meta.pubkey) {
                addresses.push(meta.pubkey);
            }
        }
        let table = set_lookup_table(&mut self.env, &addresses, FROZEN);
        send_v0(&mut self.env, &[ix], &[&trader], &[(table, addresses)])
    }

    fn integrator(&mut self, mint: usize) -> Pubkey {
        self.env
            .create_ata(&Pubkey::new_unique(), &self.mints[mint], &TOKEN)
    }
}

/// A → B → SOL → C, with the integrator paid in each mint in turn. Whichever hop first
/// trades the mint charges the fee, once; every later hop spends exactly what is left.
#[test]
fn a_route_charges_once_at_the_first_hop_with_the_mint() {
    for (mint, charging_hop) in [(A, 0), (B, 0), (S, 1), (C, 2)] {
        let mut w = routes();
        let integrator = w.integrator(mint);
        let hops = [w.hop(0, A, B), w.hop(1, B, S), w.hop(2, S, C)];
        let amount = TOKENS / 2;
        let meta = w.send(integrator, &hops, amount, 1).expect("route");
        let events = swap_events(&meta);
        assert_eq!(events.len(), 3);
        for (i, event) in events.iter().enumerate() {
            if i == charging_hop {
                let base = if mint == A {
                    event.net_sent
                } else {
                    event.received
                };
                assert_eq!(event.integrator, Some(integrator));
                assert_eq!(event.integrator_fee, bps_of(base, BPS));
                assert_eq!(event.integrator_fee_mint, w.mints[mint]);
            } else {
                assert_eq!((event.integrator, event.integrator_fee), (None, 0));
            }
        }
        let charged = &events[charging_hop];
        assert_eq!(w.env.token_balance(&integrator), charged.integrator_fee);
        let result = client::RouteResult::try_from_slice(&meta.return_data.data)
            .expect("the return data keeps its layout");
        assert_eq!(result.integrator_fee, charged.integrator_fee);
        assert_eq!(result.amount_out, events[2].kept());
        assert_eq!(w.env.token_balance(&w.accounts[C]), result.amount_out);
        assert_eq!(
            w.env.token_balance(&w.accounts[A]),
            TOKENS - amount - events[0].fees_in(&w.mints[A])
        );
        // B is spent whole by a hop that pays Pipeline in its output; SOL, whose hop pays
        // on its input, may leave one unit of rounding.
        assert_eq!(w.env.token_balance(&w.accounts[B]), 0);
        assert!(w.env.token_balance(&w.accounts[S]) <= 1);
    }
}

/// The route's minimum is on what the trader keeps after the integrator's fee.
#[test]
fn a_routes_minimum_applies_after_the_integrators_fee() {
    let mut w = routes();
    let integrator = w.integrator(S);
    let hops = [w.hop(0, A, B), w.hop(1, B, S)];
    let start = w.env.svm.clone();
    let meta = w.send(integrator, &hops, TOKENS / 2, 0).expect("dry run");
    let kept = swap_events(&meta)[1].kept();
    w.env.svm = start;
    let refused = w.send(integrator, &hops, TOKENS / 2, kept + 1);
    assert_fails_with(refused, "InsufficientOutput");
    w.send(integrator, &hops, TOKENS / 2, kept)
        .expect("exactly what is kept");
}

/// A route that never trades the integrator's mint is refused rather than run for free.
#[test]
fn a_route_without_the_integrators_mint_is_refused() {
    let mut w = routes();
    let integrator = w.integrator(C);
    let hops = [w.hop(0, A, B), w.hop(1, B, S)];
    let refused = w.send(integrator, &hops, TOKENS / 2, 0);
    assert_fails_with(refused, "BadTokenAccount");
}

/// The integrator can't be the trader's own account at a later hop either.
#[test]
fn a_routes_integrator_cannot_be_the_traders_account() {
    let mut w = routes();
    let hops = [w.hop(0, A, B), w.hop(1, B, S)];
    for mint in [A, B, S] {
        let refused = w.send(w.accounts[mint], &hops, TOKENS / 2, 0);
        assert_fails_with(refused, "FeeToTraderInput");
    }
}

/// The strategy's own vault as the integrator's account changes nothing for the trader:
/// the fee lands after the swap was measured.
#[test]
fn a_vault_as_the_integrator_costs_the_trader_the_same() {
    let mut kept = vec![];
    for use_vault in [false, true] {
        let mut w = sol_world();
        let account = if use_vault {
            w.market.vault(&NATIVE)
        } else {
            w.integrator_out
        };
        let meta = w.sell(Some(account), &args(TOKENS, 1, BPS)).expect("swap");
        kept.push(swap_events(&meta).pop().unwrap().kept());
        assert_eq!(w.balance(w.out), *kept.last().unwrap());
    }
    assert_eq!(kept[0], kept[1]);
}
