//! The MetaDAO strategy (`programs/strategy-metadao`) trading through the router against
//! MetaDAO's real futarchy and conditional vault programs.
//!
//! The futarchy and conditional vault binaries are in `fixtures/metadao` (see the README
//! there). DAO and proposal accounts are written directly in futarchy's layout, because
//! creating them through futarchy needs Squads; the conditional vaults, their mints and
//! every token balance are made through the real programs.

#![allow(clippy::result_large_err)]

mod common;
mod router_batch;

use std::path::PathBuf;

use common::*;
use pipeline_client::{self as client, pda, AccountMeta, Instruction, Pubkey};
use pipeline_quoter::{MarketView, QuoteRequest, Quoter, TraderQuote};
use pipeline_strategy_interface::TradeMode;
use router_batch::{send_v0, set_lookup_table, FROZEN};
use sha2::{Digest, Sha256};
use solana_keypair::Keypair;
use solana_signer::Signer;

const METADAO_ID: Pubkey = client::pubkey!("H13SHCKaCbrUUwydsgSkXPDpoVDwqN6xKKH6XJB8ugma");
const FUTARCHY_ID: Pubkey = client::pubkey!("FUTARELBfJfQ8RDGhg1wdhddq1odMAJUePHFuBYfUxKq");
const VAULT_ID: Pubkey = client::pubkey!("VLTX1ishMBbcX3rdBWGssxawAo1Q2X2qxYFYqiGodVg");
const TOKEN: Pubkey = client::TOKEN_PROGRAM_ID;

/// Compute limit for a swap through a MetaDAO market. Futarchy's arbitrage after a swap
/// can use about 400,000 units by itself.
const SWAP_COMPUTE_UNITS: u32 = 600_000;

const SPOT: u8 = 0;
const PASS: u8 = 1;
const FAIL: u8 = 2;

/// Borsh tags of futarchy's `ProposalState`.
const PENDING: u8 = 1;
const PASSED: u8 = 2;

// ------------------------------------------------------------------ futarchy layouts

fn anchor_discriminator(prefix: &str, name: &str) -> [u8; 8] {
    Sha256::digest(format!("{prefix}:{name}").as_bytes())[..8]
        .try_into()
        .unwrap()
}

/// A Borsh writer for the futarchy accounts the tests create.
#[derive(Default)]
struct Bytes(Vec<u8>);

impl Bytes {
    fn put(&mut self, bytes: &[u8]) -> &mut Self {
        self.0.extend_from_slice(bytes);
        self
    }
    fn u8(&mut self, v: u8) -> &mut Self {
        self.put(&[v])
    }
    fn u16(&mut self, v: u16) -> &mut Self {
        self.put(&v.to_le_bytes())
    }
    fn u32(&mut self, v: u32) -> &mut Self {
        self.put(&v.to_le_bytes())
    }
    fn u64(&mut self, v: u64) -> &mut Self {
        self.put(&v.to_le_bytes())
    }
    fn i64(&mut self, v: i64) -> &mut Self {
        self.put(&v.to_le_bytes())
    }
    fn u128(&mut self, v: u128) -> &mut Self {
        self.put(&v.to_le_bytes())
    }
    fn key(&mut self, k: &Pubkey) -> &mut Self {
        self.put(k.as_ref())
    }
}

#[derive(Clone, Copy, Debug)]
struct Reserves {
    base: u64,
    quote: u64,
}

#[derive(Clone, Copy, Debug)]
enum Pools {
    Spot(Reserves),
    Futarchy {
        spot: Reserves,
        pass: Reserves,
        fail: Reserves,
    },
}

impl Pools {
    fn spot(&self) -> Reserves {
        match self {
            Pools::Spot(spot) | Pools::Futarchy { spot, .. } => *spot,
        }
    }
}

fn write_pool(b: &mut Bytes, r: Reserves) {
    // TwapOracle: aggregator, last_updated, created_at, last_price, last_observation,
    // max_observation_change_per_update, initial_observation, start_delay_seconds.
    b.u128(0).i64(0).i64(0).u128(0).u128(1_000_000_000_000);
    b.u128(20_000_000_000).u128(1_000_000_000_000).u32(0);
    // quote_reserves, base_reserves, quote and base protocol fee balances.
    b.u64(r.quote).u64(r.base).u64(0).u64(0);
}

struct Dao {
    address: Pubkey,
    creator: Pubkey,
    nonce: u64,
    bump: u8,
    base_mint: Pubkey,
    quote_mint: Pubkey,
    amm_base_vault: Pubkey,
    amm_quote_vault: Pubkey,
}

/// A futarchy v0.6 `Dao` account (current layout) holding `pools`.
fn dao_data(dao: &Dao, pools: Pools) -> Vec<u8> {
    let mut b = Bytes::default();
    b.put(&anchor_discriminator("account", "Dao"));
    match pools {
        Pools::Spot(spot) => {
            b.u8(0);
            write_pool(&mut b, spot);
        }
        Pools::Futarchy { spot, pass, fail } => {
            b.u8(1);
            write_pool(&mut b, spot);
            write_pool(&mut b, pass);
            write_pool(&mut b, fail);
        }
    }
    b.u128(0) // total_liquidity
        .key(&dao.base_mint)
        .key(&dao.quote_mint)
        .key(&dao.amm_base_vault)
        .key(&dao.amm_quote_vault);
    b.u64(dao.nonce).key(&dao.creator).u8(dao.bump);
    b.key(&Pubkey::new_unique()).key(&Pubkey::new_unique()); // squads multisig, vault
    b.key(&dao.base_mint).key(&dao.quote_mint);
    b.u32(1).u16(300).u32(3 * 86_400); // proposal_count, pass_threshold_bps, seconds_per_proposal
    b.u128(1_000_000_000_000).u128(20_000_000_000).u32(0); // TWAP settings
    b.u64(0).u64(0).u64(0).u64(0); // min liquidity ×2, base_to_stake, seq_num
    b.u8(0); // initial_spending_limit: None
    b.u16(0).key(&Pubkey::new_unique()); // team_sponsored_pass_threshold_bps, team_address
    b.u8(0).u8(0).u8(0); // optimistic_proposal, is_optimistic_governance_enabled, liquidator
    b.i64(0).i64(0).u8(0).i64(0).u8(0);
    b.put(&[0; 256]); // room for Anchor to write the account back
    b.0
}

struct Proposal {
    address: Pubkey,
    question: Pubkey,
    base_vault: Pubkey,
    quote_vault: Pubkey,
    /// Conditional mints: index 0 is fail, 1 is pass.
    base_mints: [Pubkey; 2],
    quote_mints: [Pubkey; 2],
}

impl Proposal {
    fn pass_mints(&self) -> (Pubkey, Pubkey) {
        (self.base_mints[1], self.quote_mints[1])
    }
    fn fail_mints(&self) -> (Pubkey, Pubkey) {
        (self.base_mints[0], self.quote_mints[0])
    }
}

/// A futarchy v0.6 `Proposal` account (current layout) in `state`.
fn proposal_data(proposal: &Proposal, dao: &Pubkey, state: u8) -> Vec<u8> {
    let mut b = Bytes::default();
    b.put(&anchor_discriminator("account", "Proposal"));
    b.u32(1).key(&Pubkey::new_unique()).i64(0); // number, proposer, timestamp_enqueued
    b.u8(state);
    b.key(&proposal.base_vault)
        .key(&proposal.quote_vault)
        .key(dao);
    b.u8(255).key(&proposal.question).u32(3 * 86_400);
    b.key(&Pubkey::new_unique()); // squads_proposal
    let (pass_base, pass_quote) = proposal.pass_mints();
    let (fail_base, fail_quote) = proposal.fail_mints();
    b.key(&pass_base)
        .key(&pass_quote)
        .key(&fail_base)
        .key(&fail_quote);
    b.u8(0).u16(300).u8(0); // sponsored_by, pass_threshold_bps, council_can_block
    b.u8(3); // action: ExecuteArbitrary
    b.u8(0); // params_overridden
    b.put(&[0; 128]);
    b.0
}

fn set_futarchy_account(env: &mut Env, address: Pubkey, data: Vec<u8>) {
    let account = solana_account::Account {
        lamports: env.svm.minimum_balance_for_rent_exemption(data.len()),
        data,
        owner: FUTARCHY_ID,
        executable: false,
        rent_epoch: 0,
    };
    env.svm.set_account(address, account).unwrap();
}

// ------------------------------------------------------------- conditional vault

fn event_authority(program: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[b"__event_authority"], program).0
}

fn vault_instruction(name: &str, args: &[u8], accounts: Vec<AccountMeta>) -> Instruction {
    let mut data = anchor_discriminator("global", name).to_vec();
    data.extend_from_slice(args);
    Instruction::new_with_bytes(VAULT_ID, &data, accounts)
}

/// Creates a two-outcome question and conditional vaults for both of the DAO's tokens.
fn create_proposal_vaults(env: &mut Env, dao: &Dao, proposal: Pubkey) -> Proposal {
    let payer = env.admin.pubkey();
    let question_id = proposal.to_bytes();
    let question = Pubkey::find_program_address(
        &[b"question", &question_id, proposal.as_ref(), &[2]],
        &VAULT_ID,
    )
    .0;
    let mut args = question_id.to_vec();
    args.extend_from_slice(proposal.as_ref());
    args.push(2);
    let ix = vault_instruction(
        "initialize_question",
        &args,
        vec![
            AccountMeta::new(question, false),
            AccountMeta::new(payer, true),
            AccountMeta::new_readonly(client::SYSTEM_PROGRAM_ID, false),
            AccountMeta::new_readonly(event_authority(&VAULT_ID), false),
            AccountMeta::new_readonly(VAULT_ID, false),
        ],
    );
    env.send(&[ix], &[]).expect("initialize_question");

    let mut vault_for = |underlying: &Pubkey| {
        let vault = Pubkey::find_program_address(
            &[b"conditional_vault", question.as_ref(), underlying.as_ref()],
            &VAULT_ID,
        )
        .0;
        let mints: [Pubkey; 2] = std::array::from_fn(|i| {
            Pubkey::find_program_address(
                &[b"conditional_token", vault.as_ref(), &[i as u8]],
                &VAULT_ID,
            )
            .0
        });
        let ix = vault_instruction(
            "initialize_conditional_vault",
            &[],
            vec![
                AccountMeta::new(vault, false),
                AccountMeta::new_readonly(question, false),
                AccountMeta::new_readonly(*underlying, false),
                AccountMeta::new(pda::associated_token(&vault, underlying, &TOKEN), false),
                AccountMeta::new(payer, true),
                AccountMeta::new_readonly(TOKEN, false),
                AccountMeta::new_readonly(client::ASSOCIATED_TOKEN_PROGRAM_ID, false),
                AccountMeta::new_readonly(client::SYSTEM_PROGRAM_ID, false),
                AccountMeta::new_readonly(event_authority(&VAULT_ID), false),
                AccountMeta::new_readonly(VAULT_ID, false),
                AccountMeta::new(mints[0], false),
                AccountMeta::new(mints[1], false),
            ],
        );
        env.send(&[ix], &[]).expect("initialize_conditional_vault");
        (vault, mints)
    };
    let (base_vault, base_mints) = vault_for(&dao.base_mint);
    let (quote_vault, quote_mints) = vault_for(&dao.quote_mint);
    Proposal {
        address: proposal,
        question,
        base_vault,
        quote_vault,
        base_mints,
        quote_mints,
    }
}

/// `split_tokens`: `owner` turns `amount` of `underlying` into `amount` of each
/// conditional token, into its associated token accounts.
fn split(
    env: &mut Env,
    owner: &Keypair,
    proposal: &Proposal,
    underlying: &Pubkey,
    vault: &Pubkey,
    mints: &[Pubkey; 2],
    amount: u64,
) {
    let owner_key = owner.pubkey();
    let accounts: Vec<Pubkey> = mints
        .iter()
        .map(|mint| env.create_ata(&owner_key, mint, &TOKEN))
        .collect();
    let ix = vault_instruction(
        "split_tokens",
        &amount.to_le_bytes(),
        vec![
            AccountMeta::new_readonly(proposal.question, false),
            AccountMeta::new(*vault, false),
            AccountMeta::new(pda::associated_token(vault, underlying, &TOKEN), false),
            AccountMeta::new_readonly(owner_key, true),
            AccountMeta::new(pda::associated_token(&owner_key, underlying, &TOKEN), false),
            AccountMeta::new_readonly(TOKEN, false),
            AccountMeta::new_readonly(event_authority(&VAULT_ID), false),
            AccountMeta::new_readonly(VAULT_ID, false),
            AccountMeta::new(mints[0], false),
            AccountMeta::new(mints[1], false),
            AccountMeta::new(accounts[0], false),
            AccountMeta::new(accounts[1], false),
        ],
    );
    env.send(&[ix], &[owner]).expect("split_tokens");
}

fn transfer(env: &mut Env, owner: &Keypair, from: &Pubkey, to: &Pubkey, amount: u64) {
    let ix =
        spl_token_interface::instruction::transfer(&TOKEN, from, to, &owner.pubkey(), &[], amount)
            .unwrap();
    env.send(&[ix], &[owner]).expect("transfer");
}

// ------------------------------------------------------------------ DAO setup

struct Futarchy {
    dao: Dao,
    proposal: Option<Proposal>,
}

fn load_metadao_programs(env: &mut Env) {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/metadao");
    env.svm
        .add_program_from_file(FUTARCHY_ID, dir.join("futarchy.so"))
        .unwrap();
    env.svm
        .add_program_from_file(VAULT_ID, dir.join("conditional_vault.so"))
        .unwrap();
    env.register(&METADAO_ID, "strategy_metadao");
}

/// A DAO with `pools`, every pool backed by the tokens it prices, and a live proposal
/// when the pools include pass and fail.
fn setup_dao(env: &mut Env, pools: Pools) -> Futarchy {
    let base_mint = env.create_mint(&TOKEN, 9, None, None);
    let quote_mint = env.create_mint(&TOKEN, 6, None, None);
    let creator = Pubkey::new_unique();
    let nonce = 7u64;
    let (address, bump) = Pubkey::find_program_address(
        &[b"dao", creator.as_ref(), &nonce.to_le_bytes()],
        &FUTARCHY_ID,
    );
    let dao = Dao {
        address,
        creator,
        nonce,
        bump,
        base_mint,
        quote_mint,
        amm_base_vault: env.create_ata(&address, &base_mint, &TOKEN),
        amm_quote_vault: env.create_ata(&address, &quote_mint, &TOKEN),
    };
    let spot = pools.spot();
    env.mint_to(&base_mint, &TOKEN, &dao.amm_base_vault, spot.base);
    env.mint_to(&quote_mint, &TOKEN, &dao.amm_quote_vault, spot.quote);

    let proposal = if let Pools::Futarchy { pass, fail, .. } = pools {
        let proposal = create_proposal_vaults(env, &dao, Pubkey::new_unique());
        // The DAO holds exactly the conditional tokens its pass and fail pools price.
        let funder = env.funded_keypair();
        for (underlying, vault, mints, pass_amount, fail_amount) in [
            (
                base_mint,
                proposal.base_vault,
                proposal.base_mints,
                pass.base,
                fail.base,
            ),
            (
                quote_mint,
                proposal.quote_vault,
                proposal.quote_mints,
                pass.quote,
                fail.quote,
            ),
        ] {
            let amount = pass_amount.max(fail_amount);
            let funder_underlying = env.create_ata(&funder.pubkey(), &underlying, &TOKEN);
            env.mint_to(&underlying, &TOKEN, &funder_underlying, amount);
            split(env, &funder, &proposal, &underlying, &vault, &mints, amount);
            for (mint, needed) in [(mints[0], fail_amount), (mints[1], pass_amount)] {
                let to = env.create_ata(&address, &mint, &TOKEN);
                let from = pda::associated_token(&funder.pubkey(), &mint, &TOKEN);
                transfer(env, &funder, &from, &to, needed);
            }
        }
        set_futarchy_account(
            env,
            proposal.address,
            proposal_data(&proposal, &address, PENDING),
        );
        Some(proposal)
    } else {
        None
    };
    set_futarchy_account(env, address, dao_data(&dao, pools));
    Futarchy { dao, proposal }
}

// ---------------------------------------------------------------- Pipeline markets

struct Market {
    kind: u8,
    state: Pubkey,
    market: Pubkey,
    base_mint: Pubkey,
    quote_mint: Pubkey,
}

impl Market {
    fn vault(&self, mint: &Pubkey) -> Pubkey {
        pda::associated_token(&self.state, mint, &TOKEN)
    }
}

fn market_state(source: &Pubkey, kind: u8) -> Pubkey {
    Pubkey::find_program_address(&[b"market", source.as_ref(), &[kind]], &METADAO_ID).0
}

fn create_market_ix(
    creator: &Pubkey,
    kind: u8,
    source: &Pubkey,
    dao: &Pubkey,
    base_mint: &Pubkey,
    quote_mint: &Pubkey,
) -> Instruction {
    let state = market_state(source, kind);
    client::create_market(&client::CreateMarket {
        creator: *creator,
        strategy_program: METADAO_ID,
        market_state: state,
        market_state_signs: false,
        init_data: vec![kind],
        max_creator_lamports: MAX_SETUP_LAMPORTS,
        strategy_accounts: vec![
            AccountMeta::new_readonly(*source, false),
            AccountMeta::new_readonly(*dao, false),
            AccountMeta::new_readonly(*base_mint, false),
            AccountMeta::new_readonly(*quote_mint, false),
            AccountMeta::new(pda::associated_token(&state, base_mint, &TOKEN), false),
            AccountMeta::new(pda::associated_token(&state, quote_mint, &TOKEN), false),
            AccountMeta::new_readonly(TOKEN, false),
            AccountMeta::new_readonly(client::ASSOCIATED_TOKEN_PROGRAM_ID, false),
        ],
    })
}

/// Creates the market of `kind` on `futarchy` through the router, with fee accounts.
fn create_market(env: &mut Env, futarchy: &Futarchy, kind: u8) -> Market {
    let dao = &futarchy.dao;
    let (source, base_mint, quote_mint) = match kind {
        SPOT => (dao.address, dao.base_mint, dao.quote_mint),
        _ => {
            let proposal = futarchy.proposal.as_ref().expect("live proposal");
            let (base, quote) = if kind == PASS {
                proposal.pass_mints()
            } else {
                proposal.fail_mints()
            };
            (proposal.address, base, quote)
        }
    };
    let creator = env.funded_keypair();
    let ix = create_market_ix(
        &creator.pubkey(),
        kind,
        &source,
        &dao.address,
        &base_mint,
        &quote_mint,
    );
    env.send(&[ix], &[&creator]).expect("create_market");
    let state = market_state(&source, kind);
    let market = pda::market(&METADAO_ID, &state);
    let payer = env.admin.pubkey();
    env.send(
        &[
            client::init_fee_account(&payer, &market, &base_mint, &TOKEN),
            client::init_fee_account(&payer, &market, &quote_mint, &TOKEN),
        ],
        &[],
    )
    .expect("init fee accounts");
    Market {
        kind,
        state,
        market,
        base_mint,
        quote_mint,
    }
}

// ------------------------------------------------------------ quoting and trading

fn quoter_with(env: &Env, keys: &[Pubkey]) -> Quoter {
    let mut quoter = Quoter::new();
    for (id, name) in [
        (client::PROGRAM_ID, "pipeline"),
        (METADAO_ID, "strategy_metadao"),
    ] {
        let elf = std::fs::read(sbf_dir().join(format!("{name}.so"))).unwrap();
        quoter.load_program(id, &elf).unwrap();
    }
    for key in keys {
        if let Some(account) = env.svm.get_account(key) {
            if !account.executable {
                quoter.set_account(*key, account).unwrap();
            }
        }
    }
    quoter
}

fn request(input: Pubkey, output: Pubkey, amount: u64) -> QuoteRequest {
    QuoteRequest {
        input_mint: input,
        output_mint: output,
        mode: TradeMode::ExactIn,
        amount,
        trader: None,
        integrator_fee_bps: 0,
        extra: vec![],
    }
}

fn view(env: &Env, market: &Market) -> MarketView {
    MarketView::from_market(
        market.market,
        &env.market(&market.market),
        vec![TOKEN, TOKEN],
    )
    .unwrap()
}

/// The router accounts a quote of `market` reads, as a stream would mirror them.
fn market_keys(market: &Market) -> Vec<Pubkey> {
    vec![
        pda::config(),
        market.market,
        market.state,
        market.base_mint,
        market.quote_mint,
        market.vault(&market.base_mint),
        market.vault(&market.quote_mint),
        pda::fee_account(&market.market, &market.base_mint, &TOKEN),
        pda::fee_account(&market.market, &market.quote_mint, &TOKEN),
    ]
}

/// Resolves and quotes a trade with the embedded-VM quoter, from the chain's current state.
fn quote(
    env: &Env,
    market: &Market,
    input: Pubkey,
    output: Pubkey,
    amount: u64,
) -> (TraderQuote, Vec<AccountMeta>) {
    let view = view(env, market);
    let mut keys = market_keys(market);
    let resolved = quoter_with(env, &keys)
        .resolve_accounts(&view, &request(input, output, amount), |_, _| {})
        .unwrap();
    keys.extend(resolved.iter().map(|meta| meta.pubkey));
    let quote = quoter_with(env, &keys)
        .quote(&view, &request(input, output, amount), &resolved)
        .unwrap();
    (quote, resolved)
}

fn swap_accounts(
    market: &Market,
    trader: &Pubkey,
    input: &Pubkey,
    output: &Pubkey,
    strategy_accounts: Vec<AccountMeta>,
) -> client::SwapAccounts {
    client::SwapAccounts {
        trader: *trader,
        strategy_program: METADAO_ID,
        market_state: market.state,
        trader_input: pda::associated_token(trader, input, &TOKEN),
        trader_output: pda::associated_token(trader, output, &TOKEN),
        input_vault: market.vault(input),
        input_mint: *input,
        output_mint: *output,
        input_token_program: TOKEN,
        output_token_program: TOKEN,
        integrator_fee_account: None,
        strategy_accounts,
        input_hook_accounts: vec![],
    }
}

/// Quotes a trade, executes it through the router for `trader`, and checks the trader
/// spent and received exactly what the quote said. Returns what the trader received.
fn trade_matches_quote(
    env: &mut Env,
    market: &Market,
    trader: &Keypair,
    input: Pubkey,
    output: Pubkey,
    amount: u64,
) -> u64 {
    let (quote, resolved) = quote(env, market, input, output, amount);
    assert!(quote.amount_out > 0, "{amount} quotes to nothing");
    let trader_key = trader.pubkey();
    let trader_input = pda::associated_token(&trader_key, &input, &TOKEN);
    let trader_output = env.create_ata(&trader_key, &output, &TOKEN);
    let (input_before, output_before) = (
        env.token_balance(&trader_input),
        env.token_balance(&trader_output),
    );
    let accounts = swap_accounts(market, &trader_key, &input, &output, resolved.clone());
    let fee_side = client::FeeSide::of(&env.market(&market.market), &output);
    let swap = |min_out: u64| {
        client::swap_with_fee_side(&accounts, &exact_in(quote.amount_in, min_out), fee_side)
    };

    // A spot swap fits in a legacy transaction. A pass or fail swap names about 40
    // accounts, so it needs the market's lookup table: the router's addresses for the
    // market followed by the strategy's static accounts.
    let table = (market.kind != SPOT).then(|| {
        let mut addresses = client::lookup_table_addresses(
            &market.market,
            &env.market(&market.market),
            &[TOKEN, TOKEN],
        );
        addresses.extend(
            resolved
                .iter()
                .map(|meta| meta.pubkey)
                .filter(|k| !addresses.contains(k))
                .collect::<Vec<_>>(),
        );
        (set_lookup_table(env, &addresses, FROZEN), addresses)
    });
    let send = |env: &mut Env, ix: Instruction| {
        let ixs = [
            client::wallet::set_compute_unit_limit(SWAP_COMPUTE_UNITS),
            ix,
        ];
        match &table {
            None => env.send(&ixs, &[trader]),
            Some(table) => send_v0(env, &ixs, &[trader], std::slice::from_ref(table)),
        }
    };

    // One unit more than the quote is refused, by futarchy or the router.
    assert!(send(env, swap(quote.amount_out + 1)).is_err());
    let meta = send(env, swap(quote.amount_out))
        .unwrap_or_else(|e| panic!("swap of {amount}: {:?}", e.meta.logs));
    let spent = input_before - env.token_balance(&trader_input);
    let received = env.token_balance(&trader_output) - output_before;
    assert_eq!(
        (spent, received),
        (quote.total_spend, quote.amount_out),
        "kind {} {amount}",
        market.kind
    );
    assert_eq!(swap_events(&meta).len(), 1);
    // Quotes stay under the quoter's default compute cap.
    // Quotes stay under the quoter's default compute cap.
    assert!(
        quote.compute_units < 200_000,
        "quote used {} units",
        quote.compute_units
    );
    // The market's vaults hold a trade's tokens only during the swap.
    assert_eq!(env.token_balance(&market.vault(&input)), 0);
    assert_eq!(env.token_balance(&market.vault(&output)), 0);
    received
}

fn spot_reserves() -> Reserves {
    // 100,000 tokens (9 decimals) against 250,000 USDC (6 decimals): 2.5 USDC each.
    Reserves {
        base: 100_000_000_000_000,
        quote: 250_000_000_000,
    }
}

/// A live proposal whose pass market prices the token above spot and fail below, so
/// every swap triggers futarchy's arbitrage.
fn live_proposal_pools() -> Pools {
    Pools::Futarchy {
        spot: spot_reserves(),
        pass: Reserves {
            base: 40_000_000_000_000,
            quote: 120_000_000_000,
        },
        fail: Reserves {
            base: 40_000_000_000_000,
            quote: 80_000_000_000,
        },
    }
}

// ----------------------------------------------------------------------- tests

#[test]
fn spot_market_quotes_match_futarchy_with_and_without_a_live_proposal() {
    for pools in [Pools::Spot(spot_reserves()), live_proposal_pools()] {
        let mut env = Env::new();
        load_metadao_programs(&mut env);
        let futarchy = setup_dao(&mut env, pools);
        let market = create_market(&mut env, &futarchy, SPOT);
        let (base, quote) = (market.base_mint, market.quote_mint);

        let (trader, _) = env.trader_with(&quote, &TOKEN, 100_000_000_000);
        for usdc in [1_000u64, 2_500_000, 1_000_000_000, 40_000_000_000] {
            trade_matches_quote(&mut env, &market, &trader, quote, base, usdc);
        }
        for tokens in [1_000_000u64, 3_000_000_000_000] {
            trade_matches_quote(&mut env, &market, &trader, base, quote, tokens);
        }
    }
}

#[test]
fn pass_and_fail_markets_trade_a_live_proposals_conditional_tokens() {
    // Pass above spot and fail below; then both above spot, where buying a conditional
    // token sets off futarchy's arbitrage against spot; then both below, where selling
    // does.
    for (pass_quote, fail_quote) in [
        (120_000_000_000, 80_000_000_000),
        (120_000_000_000, 116_000_000_000),
        (88_000_000_000, 80_000_000_000),
    ] {
        let pools = Pools::Futarchy {
            spot: spot_reserves(),
            pass: Reserves {
                base: 40_000_000_000_000,
                quote: pass_quote,
            },
            fail: Reserves {
                base: 40_000_000_000_000,
                quote: fail_quote,
            },
        };
        let mut env = Env::new();
        load_metadao_programs(&mut env);
        let futarchy = setup_dao(&mut env, pools);
        let proposal = futarchy.proposal.as_ref().unwrap();
        let pass = create_market(&mut env, &futarchy, PASS);
        let fail = create_market(&mut env, &futarchy, FAIL);

        // A trader turns USDC into pass-USDC and fail-USDC through the conditional
        // vault, then trades each in its own decision market.
        let (trader, _) = env.trader_with(&futarchy.dao.quote_mint, &TOKEN, 20_000_000_000);
        split(
            &mut env,
            &trader,
            proposal,
            &futarchy.dao.quote_mint,
            &proposal.quote_vault,
            &proposal.quote_mints,
            20_000_000_000,
        );
        for market in [&pass, &fail] {
            let (base, quote) = (market.base_mint, market.quote_mint);
            let bought = trade_matches_quote(&mut env, market, &trader, quote, base, 5_000_000_000);
            trade_matches_quote(&mut env, market, &trader, quote, base, 777);
            trade_matches_quote(&mut env, market, &trader, base, quote, bought / 2);
        }

        // The quoted prices order as the pools were set up.
        let pass_price = quote(&env, &pass, pass.quote_mint, pass.base_mint, 1_000_000)
            .0
            .amount_out;
        let fail_price = quote(&env, &fail, fail.quote_mint, fail.base_mint, 1_000_000)
            .0
            .amount_out;
        assert!(
            pass_price < fail_price,
            "1 pass-USDC buys fewer pass tokens than fail tokens"
        );
    }
}

#[test]
fn decision_markets_stop_when_the_proposal_is_decided() {
    let mut env = Env::new();
    load_metadao_programs(&mut env);
    let futarchy = setup_dao(&mut env, live_proposal_pools());
    let proposal = futarchy.proposal.as_ref().unwrap();
    let pass = create_market(&mut env, &futarchy, PASS);

    set_futarchy_account(
        &mut env,
        proposal.address,
        proposal_data(proposal, &futarchy.dao.address, PASSED),
    );
    let view = view(&env, &pass);
    let mut keys = market_keys(&pass);
    keys.extend([futarchy.dao.address, proposal.address]);
    let mut quoter = quoter_with(&env, &keys);
    let resolved = quoter
        .resolve_accounts(
            &view,
            &request(pass.quote_mint, pass.base_mint, 1_000),
            |_, _| {},
        )
        .unwrap();
    let error = quoter
        .quote(
            &view,
            &request(pass.quote_mint, pass.base_mint, 1_000),
            &resolved,
        )
        .unwrap_err();
    // `MetadaoError::ProposalNotLive`, Anchor's custom error 6000 + 5.
    assert!(format!("{error:?}").contains("Custom(6005)"), "{error:?}");

    // No new decision market can be created for it either.
    let creator = env.funded_keypair();
    let (base, quote) = proposal.fail_mints();
    let ix = create_market_ix(
        &creator.pubkey(),
        FAIL,
        &proposal.address,
        &futarchy.dao.address,
        &base,
        &quote,
    );
    assert_fails_with(env.send(&[ix], &[&creator]), "ProposalNotLive");
}

#[test]
fn tokens_sent_to_a_market_are_neither_credited_nor_paid_out() {
    let mut env = Env::new();
    load_metadao_programs(&mut env);
    let futarchy = setup_dao(&mut env, live_proposal_pools());
    let market = create_market(&mut env, &futarchy, SPOT);
    let (base, quote) = (market.base_mint, market.quote_mint);

    // Someone sends both tokens straight to the market's vaults.
    env.mint_to(&quote, &TOKEN, &market.vault(&quote), 9_000_000);
    env.mint_to(&base, &TOKEN, &market.vault(&base), 4_000_000_000);

    let (trader, trader_quote) = env.trader_with(&quote, &TOKEN, 10_000_000);
    let (expected, resolved) = self::quote(&env, &market, quote, base, 1_000_000);
    let trader_base = env.create_ata(&trader.pubkey(), &base, &TOKEN);
    let accounts = swap_accounts(&market, &trader.pubkey(), &quote, &base, resolved);
    env.send(
        &[client::swap(
            &accounts,
            &exact_in(1_000_000, expected.amount_out),
        )],
        &[&trader],
    )
    .expect("swap");

    assert_eq!(env.token_balance(&trader_base), expected.amount_out);
    assert_eq!(
        10_000_000 - env.token_balance(&trader_quote),
        expected.total_spend
    );
    assert_eq!(env.token_balance(&market.vault(&quote)), 9_000_000);
    assert_eq!(env.token_balance(&market.vault(&base)), 4_000_000_000);
}

#[test]
fn markets_only_open_on_their_own_dao_proposal_and_mints() {
    let mut env = Env::new();
    load_metadao_programs(&mut env);
    let futarchy = setup_dao(&mut env, live_proposal_pools());
    let other = setup_dao(&mut env, live_proposal_pools());
    let dao = &futarchy.dao;
    let proposal = futarchy.proposal.as_ref().unwrap();
    let creator = env.funded_keypair();
    let attempt =
        |env: &mut Env, kind: u8, source: &Pubkey, dao: &Pubkey, base: &Pubkey, quote: &Pubkey| {
            let ix = create_market_ix(&creator.pubkey(), kind, source, dao, base, quote);
            env.send(&[ix], &[&creator])
        };

    // Mints swapped, or another DAO's.
    let result = attempt(
        &mut env,
        SPOT,
        &dao.address,
        &dao.address,
        &dao.quote_mint,
        &dao.base_mint,
    );
    assert_fails_with(result, "WrongMint");
    let result = attempt(
        &mut env,
        SPOT,
        &dao.address,
        &dao.address,
        &dao.base_mint,
        &other.dao.quote_mint,
    );
    assert_fails_with(result, "WrongMint");
    // A pass market with the fail mints.
    let (fail_base, fail_quote) = proposal.fail_mints();
    let result = attempt(
        &mut env,
        PASS,
        &proposal.address,
        &dao.address,
        &fail_base,
        &fail_quote,
    );
    assert_fails_with(result, "WrongMint");
    // A proposal paired with a DAO it doesn't belong to.
    let (pass_base, pass_quote) = proposal.pass_mints();
    let result = attempt(
        &mut env,
        PASS,
        &proposal.address,
        &other.dao.address,
        &pass_base,
        &pass_quote,
    );
    assert_fails_with(result, "WrongAccount");
    // An unknown kind.
    let result = attempt(
        &mut env,
        3,
        &dao.address,
        &dao.address,
        &dao.base_mint,
        &dao.quote_mint,
    );
    assert_fails_with(result, "BadInitData");
}
