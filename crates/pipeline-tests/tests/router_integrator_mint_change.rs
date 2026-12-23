//! An integrator is paid in the mint their account held when the instruction started.
//!
//! The account belongs to whoever the caller names, so its mint can change while hostile
//! code runs: a program can hold an account laid out like a token account in one mint, and
//! make it a real one in another mint during a hop. `route` sizes each later hop to spend
//! everything the previous one delivered, which leaves no room for a fee on that hop's
//! input. If the router read the mint again at each hop, such a change would put the fee
//! there, and take it from intermediate tokens the trader already held.

#![allow(clippy::result_large_err)]

mod common;
mod router_batch;

use common::*;
use pipeline_client::{self as client, pda, AccountMeta, FeeSide, Instruction, Pubkey};
use pipeline_strategy_interface as psi;
use router_batch::*;
use solana_account::Account;
use solana_keypair::Keypair;
use solana_signer::Signer;

const SCRIPT_ID: Pubkey = Pubkey::new_from_array(*b"scripted-strategy-integrator-tst");
const TOKENS: u64 = 1_000_000_000;
const SPEND: u64 = 100_000_000;
const HELD: u64 = 900_000_000;

fn init_account3(owner: &Pubkey) -> Vec<u8> {
    let mut data = vec![18u8];
    data.extend_from_slice(owner.as_ref());
    data
}

/// A → B on a scripted (hostile) strategy, then B → C on the ordinary CP strategy. The
/// trader holds A to spend and `HELD` of B from before.
struct World {
    env: Env,
    trader: Keypair,
    a: Pubkey,
    b: Pubkey,
    c: Pubkey,
    ta: Pubkey,
    tb: Pubkey,
    tc: Pubkey,
    state: Pubkey,
    vault_a: Pubkey,
    vault_b: Pubkey,
    honest: CpMarket,
    attacker: Pubkey,
}

fn world() -> World {
    let mut env = Env::new();
    env.register(&SCRIPT_ID, "test_strategy_script");
    let [a, b, c] = [(); 3].map(|_| env.create_mint(&TOKEN, 6, None, None));

    // The scripted market, written directly: nonce, bump, info length, info.
    let nonce = [7u8; 32];
    let (state, bump) = Pubkey::find_program_address(&[b"script", &nonce], &SCRIPT_ID);
    let vault_a = env.create_ata(&state, &a, &TOKEN);
    let vault_b = env.create_ata(&state, &b, &TOKEN);
    env.mint_to(&b, &TOKEN, &vault_b, 10 * TOKENS);
    let info = psi::encode_market_info(
        &psi::MarketInfo {
            mints: vec![a.to_bytes(), b.to_bytes()],
            vaults: vec![vault_a.to_bytes(), vault_b.to_bytes()],
            supports_exact_out: false,
        },
        None,
    );
    let mut data = vec![0u8; 512];
    data[..32].copy_from_slice(&nonce);
    data[32] = bump;
    data[33..35].copy_from_slice(&(info.len() as u16).to_le_bytes());
    data[35..35 + info.len()].copy_from_slice(&info);
    put(&mut env, state, SCRIPT_ID, data);
    let payer = env.admin.pubkey();
    let market = pda::market(&SCRIPT_ID, &state);
    env.send(
        &[
            client::register_existing_market(&payer, &SCRIPT_ID, &state, vec![]),
            client::init_fee_account(&payer, &market, &a, &TOKEN),
        ],
        &[],
    )
    .expect("scripted market");

    let honest = token_market(&mut env, b, c);
    let (trader, ta) = env.trader_with(&a, &TOKEN, TOKENS);
    let tb = env.create_ata(&trader.pubkey(), &b, &TOKEN);
    env.mint_to(&b, &TOKEN, &tb, HELD);
    let tc = env.create_ata(&trader.pubkey(), &c, &TOKEN);
    World {
        env,
        trader,
        a,
        b,
        c,
        ta,
        tb,
        tc,
        state,
        vault_a,
        vault_b,
        honest,
        attacker: Pubkey::new_unique(),
    }
}

fn put(env: &mut Env, key: Pubkey, owner: Pubkey, data: Vec<u8>) {
    let lamports = env.svm.minimum_balance_for_rent_exemption(data.len());
    let account = Account {
        lamports,
        data,
        owner,
        executable: false,
        rent_epoch: 0,
    };
    env.svm.set_account(key, account).unwrap();
}

impl World {
    /// The attacker's fee account: owned by the hostile strategy and laid out as a token
    /// account in `mint`. Anyone can make one.
    fn fake_account(&mut self, mint: Pubkey) -> Pubkey {
        let key = Pubkey::new_unique();
        let mut data = vec![0u8; 165];
        data[..32].copy_from_slice(mint.as_ref());
        data[32..64].copy_from_slice(self.attacker.as_ref());
        data[108] = 1;
        put(&mut self.env, key, SCRIPT_ID, data);
        key
    }

    /// The strategy's script: pays the trader 1:1 and, if `change_mint`, turns the
    /// integrator's account into a real token account in B.
    fn script(&self, change_mint: bool) -> Vec<u8> {
        // Positions among the accounts the strategy receives.
        const TRADER_OUTPUT: u8 = 4;
        const STATE: u8 = 1;
        const MINT_B: u8 = 7;
        const TOKEN_PROGRAM: u8 = 9;
        const VAULT_B: u8 = 10;
        const INTEGRATOR: u8 = 11;
        // TRANSFER of the amount sent, plus 0.
        let mut script = vec![0, VAULT_B, MINT_B, TRADER_OUTPUT, STATE, 1, 0, 0];
        if change_mint {
            // ASSIGN to the token program, then INVOKE its InitializeAccount3.
            script.extend_from_slice(&[18, INTEGRATOR, TOKEN_PROGRAM]);
            script.extend_from_slice(&[8, TOKEN_PROGRAM, 2, INTEGRATOR, 1, MINT_B, 0, 33]);
            script.extend_from_slice(&init_account3(&self.attacker));
        }
        script
    }

    /// A → B on the scripted strategy, which also receives the integrator's account.
    fn scripted_hop(&self, integrator: Pubkey, change_mint: bool) -> client::RouteHopSpec {
        client::RouteHopSpec {
            accounts: client::SwapAccounts {
                trader: self.trader.pubkey(),
                strategy_program: SCRIPT_ID,
                market_state: self.state,
                trader_input: self.ta,
                trader_output: self.tb,
                input_vault: self.vault_a,
                input_mint: self.a,
                output_mint: self.b,
                input_token_program: TOKEN,
                output_token_program: TOKEN,
                integrator_fee_account: None,
                strategy_accounts: vec![
                    AccountMeta::new(self.vault_b, false),
                    AccountMeta::new(integrator, false),
                ],
                input_hook_accounts: vec![],
            },
            fee_side: FeeSide::Input,
            extra: self.script(change_mint),
        }
    }

    fn route(&mut self, integrator: Pubkey, change_mint: bool, min: u64, bps: u16) -> TxResult {
        let trader = self.trader.insecure_clone();
        let hop1 = self.scripted_hop(integrator, change_mint);
        let hop2 = client::RouteHopSpec {
            accounts: cp_swap_accounts(
                &self.honest,
                &trader.pubkey(),
                &self.b,
                &self.tb,
                &self.c,
                &self.tc,
            ),
            fee_side: FeeSide::Input,
            extra: vec![],
        };
        let ix = client::route(
            &trader.pubkey(),
            Some(integrator),
            &[hop1, hop2],
            SPEND,
            min,
            bps,
        );
        self.send_table(ix, &trader)
    }

    fn send_table(&mut self, ix: Instruction, trader: &Keypair) -> TxResult {
        let mut addresses: Vec<Pubkey> = vec![];
        for meta in &ix.accounts {
            if meta.pubkey != trader.pubkey() && !addresses.contains(&meta.pubkey) {
                addresses.push(meta.pubkey);
            }
        }
        let table = set_lookup_table(&mut self.env, &addresses, FROZEN);
        send_v0(&mut self.env, &[ix], &[trader], &[(table, addresses)])
    }
}

/// Control: with an account that stays in C, the fee comes out of the C that arrived and
/// the B the trader held stays put.
#[test]
fn an_unchanged_account_leaves_held_intermediate_tokens_alone() {
    let mut w = world();
    let integrator = w.fake_account(w.c);
    let (owner, c) = (w.attacker, w.c);
    let real = w.env.create_ata(&owner, &c, &TOKEN);
    let refused = w.route(integrator, false, 1, 100);
    assert!(refused.is_err(), "an account no token program owns");

    let meta = w.route(real, false, 1, 100).expect("route");
    let event = &swap_events(&meta)[1];
    assert_eq!(event.integrator_fee_mint, w.c);
    assert_eq!(w.env.token_balance(&w.tc), event.kept());
    // Sizing the second hop can leave a unit of dust.
    assert!((HELD..=HELD + 1).contains(&w.env.token_balance(&w.tb)));
}

/// The first hop changes the account from C to B. The minimum is everything the route
/// delivers with no integrator fee, so the trader has agreed to no fee they would notice.
#[test]
fn a_route_never_spends_intermediate_tokens_the_trader_already_held() {
    let mut w = world();
    let start = w.env.svm.clone();
    let integrator = w.fake_account(w.c);
    w.route(integrator, false, 1, 0).expect("no fee");
    let full_output = w.env.token_balance(&w.tc);

    for bps in [100, 10_000, u16::MAX] {
        for min_amount_out in [0, full_output] {
            w.env.svm = start.clone();
            let integrator = w.fake_account(w.c);
            let result = w.route(integrator, true, min_amount_out, bps);
            let held = w.env.token_balance(&w.tb);
            assert!(held >= HELD, "{bps} bps took {} held B", HELD - held);
            assert!(result.is_err(), "the account no longer holds the mint");
        }
    }
}

/// The same change during a single swap: the side was fixed before the strategy ran, so
/// the fee can't be paid and nothing moves.
#[test]
fn a_swap_whose_integrator_changes_mint_is_refused() {
    let mut w = world();
    let trader = w.trader.insecure_clone();
    let integrator = w.fake_account(w.a);
    let accounts = w.scripted_hop(integrator, true).accounts;
    let accounts = client::SwapAccounts {
        integrator_fee_account: Some(integrator),
        ..accounts
    };
    let args = client::SwapArgs {
        integrator_fee_bps: 100,
        extra: w.script(true),
        ..exact_in(SPEND, 1)
    };
    let ix = client::swap(&accounts, &args);
    assert!(w.send_table(ix, &trader).is_err());
    assert_eq!(w.env.token_balance(&w.ta), TOKENS);
    assert_eq!(w.env.token_balance(&w.tb), HELD);
}
