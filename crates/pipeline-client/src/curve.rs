//! Instructions and accounts of Pipeline UBC, the bonding curve that launches tokens and
//! graduates them into any registered AMM (<https://github.com/MetalLegBob/pipeline-ubc>).
//! Types mirror the program's Borsh layouts.

use borsh::{BorshDeserialize, BorshSerialize};

use crate::{
    create_market, instruction_discriminator, pda, pubkey, AccountMeta, CreateMarket, Instruction,
    Pubkey, ASSOCIATED_TOKEN_PROGRAM_ID, SYSTEM_PROGRAM_ID, TOKEN_2022_PROGRAM_ID,
};

pub const PROGRAM_ID: Pubkey = pubkey!("ETrmUegraeyB7B6fXBfANmV7w9aEwM3wUEUzFHqo5zAb");
pub const INCINERATOR: Pubkey = pubkey!("1nc1nerator11111111111111111111111111111111");
/// The curve account's discriminator, `sha256("account:CurveV1_5")[..8]`. Curves from before
/// the account had a version byte (`Curve`, `CurveV1_1`, `CurveV1_2`) don't decode.
pub const CURVE_ACCOUNT_DISCRIMINATOR: [u8; 8] = [109, 184, 105, 146, 226, 212, 84, 187];
/// The account layout [`Curve`] describes: the first byte after the discriminator.
pub const CURVE_LAYOUT_VERSION: u8 = 1;
/// A complete curve may graduate until this long after completion; then it refunds.
pub const GRADUATION_WINDOW_SECONDS: i64 = 3 * 24 * 60 * 60;
/// 0.015 SOL that every launch's creator puts up, and [`claim_bounty`] pays to whoever
/// graduates the curve and sets its market up on Pipeline.
pub const GRADUATION_BOUNTY_LAMPORTS: u64 = 15_000_000;
/// Mint order in a curve market (and in the market it graduates into): the launched
/// token, then the quote token.
pub const TOKEN_INDEX: u8 = 0;
pub const QUOTE_INDEX: u8 = 1;
/// The default price tolerance at graduation: the new pool's mid price must be within
/// 1% of the price the curve offered it.
pub const DEFAULT_PRICE_TOLERANCE_BPS: u16 = 100;
/// A price tolerance of 100% turns graduation's price check off.
pub const PRICE_CHECK_OFF: u16 = 10_000;

#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, PartialEq, Eq)]
pub enum Launch {
    NewMint {
        decimals: u8,
        name: String,
        symbol: String,
        uri: String,
        metadata_authority: Option<Pubkey>,
    },
    ExistingMint {
        leftover_recipient: Pubkey,
    },
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum LpPolicy {
    Locked,
    Burn,
    Creator(Pubkey),
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct InitParams {
    pub launch: Launch,
    pub total_supply: u64,
    /// Share of `total_supply` sold on the curve.
    pub sold_bps: u16,
    /// Share seeded into the graduated pool; below `sold_bps`. The rest of the supply is
    /// the creator allocation, locked until graduation.
    pub pool_bps: u16,
    pub graduation_threshold: u64,
    pub curve_fee_bps: u16,
    pub fee_recipient: Pubkey,
    pub allocation_owner: Pubkey,
    pub vest_seconds: i64,
    pub launch_fee_bps: u16,
    pub launch_fee_slots: u64,
    pub trading_delay_slots: u64,
    /// 0 for none; otherwise the curve refunds if it hasn't completed this many seconds
    /// after opening.
    pub deadline_seconds: i64,
    pub target_program: Pubkey,
    pub target_seed_data: Vec<u8>,
    pub lp_policy: LpPolicy,
    pub graduation_reward: u64,
    /// How far the graduated pool's mid price may be from the price the curve offered
    /// it. [`PRICE_CHECK_OFF`] turns the check off.
    pub price_tolerance_bps: u16,
}

impl InitParams {
    /// A pump.fun-style launch of a new 6-decimal token against SOL: 1 billion supply,
    /// 79.31% sold on the curve and 20.69% seeded into the pool (about 30 SOL of virtual
    /// quote), graduating after raising 85 SOL, with a 0.5% creator fee to `creator`, no
    /// allocation, launch fee or deadline and a 1% price tolerance. Adjust fields as needed.
    pub fn new_token(
        name: &str,
        symbol: &str,
        uri: &str,
        creator: Pubkey,
        target_program: Pubkey,
        target_seed_data: Vec<u8>,
    ) -> Self {
        InitParams {
            launch: Launch::NewMint {
                decimals: 6,
                name: name.into(),
                symbol: symbol.into(),
                uri: uri.into(),
                metadata_authority: None,
            },
            total_supply: 1_000_000_000_000_000,
            sold_bps: 7_931,
            pool_bps: 2_069,
            graduation_threshold: 85_000_000_000,
            curve_fee_bps: 50,
            fee_recipient: creator,
            allocation_owner: creator,
            vest_seconds: 0,
            launch_fee_bps: 0,
            launch_fee_slots: 0,
            trading_delay_slots: 0,
            deadline_seconds: 0,
            target_program,
            target_seed_data,
            lp_policy: LpPolicy::Locked,
            graduation_reward: 0,
            price_tolerance_bps: DEFAULT_PRICE_TOLERANCE_BPS,
        }
    }
}

/// With graduation's price check on, each side of a launch's least pool must be at least
/// this divided by the tolerance in basis points, rounded up (200,000 raw units at the
/// default 1%), and at least [`PRICE_CHECK_LEAST_SIDE`], or the launch fails with
/// `PoolTooSmallForPriceCheck`.
pub const PRICE_CHECK_SIDE_FACTOR: u64 = 20_000_000;
/// The least each side of that pool may be at any tolerance below 100%.
pub const PRICE_CHECK_LEAST_SIDE: u64 = 20_000;

/// The least side `pipeline_init_market` demands of the least pool at `tolerance_bps`, or
/// `None` with the price check off. It measures what is left of each side after two of its
/// mint's transfer fees.
pub fn least_side_for_price_check(tolerance_bps: u16) -> Option<u64> {
    (tolerance_bps < PRICE_CHECK_OFF).then(|| {
        PRICE_CHECK_SIDE_FACTOR
            .div_ceil(tolerance_bps as u64)
            .max(PRICE_CHECK_LEAST_SIDE)
    })
}

/// Whether `pipeline_init_market` refuses a launch whose least pool is `(quote, tokens)`
/// with `PoolTooSmallForPriceCheck`.
pub fn pool_too_small_for_price_check(tolerance_bps: u16, quote: u64, tokens: u64) -> bool {
    least_side_for_price_check(tolerance_bps).is_some_and(|side| quote < side || tokens < side)
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    AwaitingFunds,
    Trading,
    Complete,
    Graduated,
    /// Set by the first `redeem`. Refunds open earlier (see [`Curve::refunds_open`]).
    Refunding,
    /// An existing-mint launch closed by [`cancel_launch`].
    Cancelled,
}

/// The curve's market-state account.
#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct Curve {
    /// [`CURVE_LAYOUT_VERSION`].
    pub version: u8,
    pub status: Status,
    pub new_mint: bool,
    pub params_hash: [u8; 32],
    pub token_mint: Pubkey,
    pub quote_mint: Pubkey,
    pub token_vault: Pubkey,
    pub quote_vault: Pubkey,
    pub token_program: Pubkey,
    pub quote_program: Pubkey,
    pub market_signer: Pubkey,
    pub virtual_quote: u64,
    pub virtual_tokens: u64,
    pub curve_tokens: u64,
    pub graduation_tokens: u64,
    pub threshold: u64,
    pub sold: u64,
    pub raised: u64,
    pub total_supply: u64,
    pub creator_fees: u64,
    pub launch_fees: u64,
    pub token_reserve: u64,
    pub quote_reserve: u64,
    pub curve_fee_bps: u16,
    pub fee_recipient: Pubkey,
    pub allocation_owner: Pubkey,
    pub allocation_total: u64,
    pub allocation_claimed: u64,
    pub vest_seconds: i64,
    pub launch_fee_bps: u16,
    pub launch_fee_slots: u64,
    pub trading_delay_slots: u64,
    pub start_slot: u64,
    pub trading_opens_slot: u64,
    pub opened_at: i64,
    pub deadline_seconds: i64,
    pub target_program: Pubkey,
    pub target_seed_data: Vec<u8>,
    pub lp_recipient: Pubkey,
    pub leftover_recipient: Pubkey,
    pub leftover_owed: u64,
    pub graduation_reward: u64,
    pub price_tolerance_bps: u16,
    pub completed_at: i64,
    pub graduated_at: i64,
    pub graduated_program: Pubkey,
    pub graduated_market_state: Pubkey,
    pub refund_quote: u64,
    pub refund_tokens: u64,
    pub redeemed: u64,
    pub bump: u8,
}

impl Curve {
    /// When trading stops if the curve hasn't completed, as a Unix timestamp, if it has a
    /// deadline and has opened.
    pub fn deadline(&self) -> Option<i64> {
        (self.deadline_seconds > 0 && self.status != Status::AwaitingFunds)
            .then(|| self.opened_at.saturating_add(self.deadline_seconds))
    }

    /// When a complete curve can no longer graduate and refunds open, if it is complete.
    pub fn graduation_closes_at(&self) -> Option<i64> {
        (self.status == Status::Complete)
            .then(|| self.completed_at.saturating_add(GRADUATION_WINDOW_SECONDS))
    }

    /// Whether holders may `redeem` at Unix time `now`, exactly as the program decides it.
    pub fn refunds_open(&self, now: i64) -> bool {
        match self.status {
            Status::Refunding => true,
            Status::Complete => self.graduation_closes_at().is_some_and(|at| now >= at),
            Status::Trading => self.deadline().is_some_and(|at| now >= at),
            Status::AwaitingFunds | Status::Graduated | Status::Cancelled => false,
        }
    }

    /// The refund rate as `(quote, tokens)`: `quote` shared between `tokens`. Fixed once
    /// the curve is [`Status::Refunding`]; before that, what the first `redeem` would fix,
    /// given the quote vault's balance. A curve still trading at its deadline refunds the
    /// quote raised only; one whose graduation window closed refunds the whole vault less
    /// the creator's fees.
    pub fn refund_rate(&self, quote_vault_balance: u64) -> (u64, u64) {
        if self.status == Status::Refunding {
            return (self.refund_quote, self.refund_tokens);
        }
        let held = quote_vault_balance.saturating_sub(self.creator_fees);
        let pool = if self.status == Status::Trading {
            held.min(self.raised)
        } else {
            held
        };
        (pool, self.sold)
    }
}

/// Decodes a curve account, or `None` if it isn't one or its layout version is unknown.
pub fn decode_curve(data: &[u8]) -> Option<Curve> {
    let body = data.strip_prefix(&CURVE_ACCOUNT_DISCRIMINATOR)?;
    if *body.first()? != CURVE_LAYOUT_VERSION {
        return None;
    }
    Curve::deserialize(&mut &body[..]).ok()
}

/// The address of the mint a new-mint launch creates with `mint_key`, a fresh keypair that
/// signs the launch.
pub fn new_mint_address(mint_key: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[b"mint", mint_key.as_ref()], &PROGRAM_ID).0
}

/// The curve for a new-mint launch. `mint` is the mint's own address
/// ([`new_mint_address`]), not its mint key.
pub fn curve_for_new_mint(mint: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[b"curve", mint.as_ref()], &PROGRAM_ID).0
}

/// The curve for an existing-mint launch against `quote_mint` with these exact init data
/// bytes.
pub fn curve_for_existing_mint(mint: &Pubkey, quote_mint: &Pubkey, init_data: &[u8]) -> Pubkey {
    use sha2::{Digest, Sha256};
    let hash = Sha256::digest(init_data);
    Pubkey::find_program_address(
        &[
            b"curve",
            mint.as_ref(),
            quote_mint.as_ref(),
            hash.as_slice(),
        ],
        &PROGRAM_ID,
    )
    .0
}

pub fn seed_authority(curve: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[b"seed", curve.as_ref()], &PROGRAM_ID).0
}

pub fn rent_payer(curve: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[b"rent", curve.as_ref()], &PROGRAM_ID).0
}

pub fn lp_lock(curve: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[b"lp", curve.as_ref()], &PROGRAM_ID).0
}

/// `create_market` for a curve that creates its own mint, at `mint_key`'s
/// [`new_mint_address`]. `mint_key` is a fresh keypair that signs the transaction and is
/// never needed again.
///
/// The launch passes the target (`params.target_program`) and its router registration, and
/// fails unless the target's `pipeline_check_seed` accepts the seed. `check_accounts` are
/// for a target whose check reads more: they are passed after the curve's own accounts, and
/// the curve hands them to the check, read-only and not signing, after the two mints and
/// their token programs.
///
/// Panics if `params.launch` isn't [`Launch::NewMint`].
pub fn create_new_mint_launch(
    creator: &Pubkey,
    mint_key: &Pubkey,
    quote_mint: &Pubkey,
    quote_program: &Pubkey,
    params: &InitParams,
    max_creator_lamports: u64,
    check_accounts: Vec<AccountMeta>,
) -> Instruction {
    assert!(
        matches!(params.launch, Launch::NewMint { .. }),
        "use create_launch for an existing mint"
    );
    let token_mint = new_mint_address(mint_key);
    let mut extra_accounts = vec![AccountMeta::new_readonly(*mint_key, true)];
    extra_accounts.extend(check_accounts);
    launch_instruction(
        creator,
        &curve_for_new_mint(&token_mint),
        &token_mint,
        &NEW_MINT_TOKEN_PROGRAM,
        quote_mint,
        quote_program,
        params,
        max_creator_lamports,
        extra_accounts,
    )
}

/// `create_market` for a curve that launches an existing mint. The launch passes the target
/// (`params.target_program`) and its router registration, and fails unless the target's
/// `pipeline_check_seed` accepts the seed; see [`create_launch_with_check_accounts`] for a
/// target whose check reads more.
///
/// Panics if `params.launch` is [`Launch::NewMint`]: a new mint needs a mint key, so use
/// [`create_new_mint_launch`].
pub fn create_launch(
    creator: &Pubkey,
    token_mint: &Pubkey,
    token_program: &Pubkey,
    quote_mint: &Pubkey,
    quote_program: &Pubkey,
    params: &InitParams,
    max_creator_lamports: u64,
) -> Instruction {
    create_launch_with_check_accounts(
        creator,
        token_mint,
        token_program,
        quote_mint,
        quote_program,
        params,
        max_creator_lamports,
        vec![],
    )
}

/// [`create_launch`], with `check_accounts` passed after the curve's own accounts. The
/// curve hands them to the target's `pipeline_check_seed`, read-only and not signing,
/// after the two mints and their token programs.
#[allow(clippy::too_many_arguments)]
pub fn create_launch_with_check_accounts(
    creator: &Pubkey,
    token_mint: &Pubkey,
    token_program: &Pubkey,
    quote_mint: &Pubkey,
    quote_program: &Pubkey,
    params: &InitParams,
    max_creator_lamports: u64,
    check_accounts: Vec<AccountMeta>,
) -> Instruction {
    assert!(
        matches!(params.launch, Launch::ExistingMint { .. }),
        "use create_new_mint_launch for a new mint"
    );
    let init_data = borsh::to_vec(params).expect("serialise init params");
    launch_instruction(
        creator,
        &curve_for_existing_mint(token_mint, quote_mint, &init_data),
        token_mint,
        token_program,
        quote_mint,
        quote_program,
        params,
        max_creator_lamports,
        check_accounts,
    )
}

#[allow(clippy::too_many_arguments)]
fn launch_instruction(
    creator: &Pubkey,
    curve: &Pubkey,
    token_mint: &Pubkey,
    token_program: &Pubkey,
    quote_mint: &Pubkey,
    quote_program: &Pubkey,
    params: &InitParams,
    max_creator_lamports: u64,
    extra_accounts: Vec<AccountMeta>,
) -> Instruction {
    let mut strategy_accounts = vec![
        AccountMeta::new(*token_mint, false),
        AccountMeta::new_readonly(*quote_mint, false),
        AccountMeta::new(
            pda::associated_token(curve, token_mint, token_program),
            false,
        ),
        AccountMeta::new(
            pda::associated_token(curve, quote_mint, quote_program),
            false,
        ),
        AccountMeta::new_readonly(*token_program, false),
        AccountMeta::new_readonly(*quote_program, false),
        AccountMeta::new_readonly(ASSOCIATED_TOKEN_PROGRAM_ID, false),
        AccountMeta::new_readonly(params.target_program, false),
        AccountMeta::new_readonly(pda::strategy(&params.target_program), false),
    ];
    strategy_accounts.extend(extra_accounts);
    create_market(&CreateMarket {
        creator: *creator,
        strategy_program: PROGRAM_ID,
        market_state: *curve,
        market_state_signs: false,
        init_data: borsh::to_vec(params).expect("serialise init params"),
        max_creator_lamports,
        strategy_accounts,
    })
}

/// The token program a new-mint launch uses.
pub const NEW_MINT_TOKEN_PROGRAM: Pubkey = TOKEN_2022_PROGRAM_ID;

fn action(name: &str, args: &impl BorshSerialize, accounts: Vec<AccountMeta>) -> Instruction {
    let mut data = instruction_discriminator(name).to_vec();
    args.serialize(&mut data).expect("serialise args");
    Instruction::new_with_bytes(PROGRAM_ID, &data, accounts)
}

pub fn fund_curve(
    funder: &Pubkey,
    curve: &Curve,
    curve_address: &Pubkey,
    funder_token: &Pubkey,
    amount: u64,
    hook_accounts: Vec<AccountMeta>,
) -> Instruction {
    let mut accounts = vec![
        AccountMeta::new_readonly(*funder, true),
        AccountMeta::new(*curve_address, false),
        AccountMeta::new_readonly(curve.token_mint, false),
        AccountMeta::new(*funder_token, false),
        AccountMeta::new(curve.token_vault, false),
        AccountMeta::new_readonly(curve.token_program, false),
    ];
    accounts.extend(hook_accounts);
    action("fund_curve", &amount, accounts)
}

/// The leftover recipient cancels an existing-mint launch that hasn't opened, or that
/// reached its deadline with nothing sold, and takes back every token in the curve, into
/// `destination` (a token account of the token mint). Launch fees stay in the curve.
pub fn cancel_launch(curve: &Curve, curve_address: &Pubkey, destination: &Pubkey) -> Instruction {
    cancel_launch_with_hooks(curve, curve_address, destination, vec![])
}

/// [`cancel_launch`] for a token with a transfer hook: `hook_accounts` are its
/// transfer-hook accounts.
pub fn cancel_launch_with_hooks(
    curve: &Curve,
    curve_address: &Pubkey,
    destination: &Pubkey,
    hook_accounts: Vec<AccountMeta>,
) -> Instruction {
    let mut accounts = vec![
        AccountMeta::new_readonly(curve.leftover_recipient, true),
        AccountMeta::new(*curve_address, false),
        AccountMeta::new_readonly(curve.token_mint, false),
        AccountMeta::new(curve.token_vault, false),
        AccountMeta::new(*destination, false),
        AccountMeta::new_readonly(curve.token_program, false),
    ];
    accounts.extend(hook_accounts);
    action("cancel_launch", &(), accounts)
}

pub fn claim_creator_fees(
    curve: &Curve,
    curve_address: &Pubkey,
    destination: &Pubkey,
) -> Instruction {
    claim_creator_fees_with_hooks(curve, curve_address, destination, vec![])
}

/// [`claim_creator_fees`] for a quote mint with a transfer hook: `hook_accounts` are its
/// transfer-hook accounts.
pub fn claim_creator_fees_with_hooks(
    curve: &Curve,
    curve_address: &Pubkey,
    destination: &Pubkey,
    hook_accounts: Vec<AccountMeta>,
) -> Instruction {
    let mut accounts = vec![
        AccountMeta::new_readonly(curve.fee_recipient, true),
        AccountMeta::new(*curve_address, false),
        AccountMeta::new_readonly(curve.quote_mint, false),
        AccountMeta::new(curve.quote_vault, false),
        AccountMeta::new(*destination, false),
        AccountMeta::new_readonly(curve.quote_program, false),
    ];
    accounts.extend(hook_accounts);
    action("claim_creator_fees", &(), accounts)
}

pub fn set_fee_recipient(
    fee_recipient: &Pubkey,
    curve_address: &Pubkey,
    new_recipient: &Pubkey,
) -> Instruction {
    action(
        "set_fee_recipient",
        new_recipient,
        vec![
            AccountMeta::new_readonly(*fee_recipient, true),
            AccountMeta::new(*curve_address, false),
        ],
    )
}

pub fn claim_allocation(
    curve: &Curve,
    curve_address: &Pubkey,
    destination: &Pubkey,
) -> Instruction {
    claim_allocation_with_hooks(curve, curve_address, destination, vec![])
}

/// [`claim_allocation`] for a token with a transfer hook: `hook_accounts` are its
/// transfer-hook accounts.
pub fn claim_allocation_with_hooks(
    curve: &Curve,
    curve_address: &Pubkey,
    destination: &Pubkey,
    hook_accounts: Vec<AccountMeta>,
) -> Instruction {
    let mut accounts = vec![
        AccountMeta::new_readonly(curve.allocation_owner, true),
        AccountMeta::new(*curve_address, false),
        AccountMeta::new_readonly(curve.token_mint, false),
        AccountMeta::new(curve.token_vault, false),
        AccountMeta::new(*destination, false),
        AccountMeta::new_readonly(curve.token_program, false),
    ];
    accounts.extend(hook_accounts);
    action("claim_allocation", &(), accounts)
}

/// The leftover recipient of an existing-mint launch claims tokens left over at
/// graduation.
pub fn claim_leftover(curve: &Curve, curve_address: &Pubkey, destination: &Pubkey) -> Instruction {
    claim_leftover_with_hooks(curve, curve_address, destination, vec![])
}

/// [`claim_leftover`] for a token with a transfer hook: `hook_accounts` are its
/// transfer-hook accounts.
pub fn claim_leftover_with_hooks(
    curve: &Curve,
    curve_address: &Pubkey,
    destination: &Pubkey,
    hook_accounts: Vec<AccountMeta>,
) -> Instruction {
    let mut accounts = vec![
        AccountMeta::new_readonly(curve.leftover_recipient, true),
        AccountMeta::new(*curve_address, false),
        AccountMeta::new_readonly(curve.token_mint, false),
        AccountMeta::new(curve.token_vault, false),
        AccountMeta::new(*destination, false),
        AccountMeta::new_readonly(curve.token_program, false),
    ];
    accounts.extend(hook_accounts);
    action("claim_leftover", &(), accounts)
}

/// What [`claim_bounty`] or [`return_bounty`] would pay: the SOL the curve's account holds
/// above its rent, up to [`GRADUATION_BOUNTY_LAMPORTS`]. Curves from before version 1.7, and
/// ones whose bounty was paid, hold none.
pub fn bounty_left(curve_lamports: u64, rent_exempt_minimum: u64) -> u64 {
    curve_lamports
        .saturating_sub(rent_exempt_minimum)
        .min(GRADUATION_BOUNTY_LAMPORTS)
}

/// Pays a graduated curve's bounty to `recipient`. Anyone can send it once the new market
/// is registered with Pipeline and has fee accounts for the token and the quote, so put it
/// after those in the same transaction. `graduated_program` and `graduated_market_state`
/// name the new market: the curve's own fields once it has graduated, or what it is about
/// to graduate into.
pub fn claim_bounty(
    curve: &Curve,
    curve_address: &Pubkey,
    recipient: &Pubkey,
    graduated_program: &Pubkey,
    graduated_market_state: &Pubkey,
) -> Instruction {
    let market = pda::market(graduated_program, graduated_market_state);
    action(
        "claim_bounty",
        &(),
        vec![
            AccountMeta::new(*curve_address, false),
            AccountMeta::new(*recipient, false),
            AccountMeta::new_readonly(market, false),
            AccountMeta::new_readonly(
                pda::fee_account(&market, &curve.token_mint, &curve.token_program),
                false,
            ),
            AccountMeta::new_readonly(
                pda::fee_account(&market, &curve.quote_mint, &curve.quote_program),
                false,
            ),
        ],
    )
}

/// Sends the bounty of a curve that can never graduate (it refunds or was cancelled) to its
/// fee recipient. Anyone can send it.
pub fn return_bounty(curve: &Curve, curve_address: &Pubkey) -> Instruction {
    action(
        "return_bounty",
        &(),
        vec![
            AccountMeta::new(*curve_address, false),
            AccountMeta::new(curve.fee_recipient, false),
        ],
    )
}

/// Once refunds are open, `holder` returns `amount` tokens from `holder_token` and receives
/// the same share of the refund pool per token as every other holder, in `destination`
/// (a token account of the quote mint). `hook_accounts` are transfer-hook accounts for
/// either mint.
pub fn redeem(
    holder: &Pubkey,
    curve: &Curve,
    curve_address: &Pubkey,
    holder_token: &Pubkey,
    destination: &Pubkey,
    amount: u64,
    hook_accounts: Vec<AccountMeta>,
) -> Instruction {
    let mut accounts = vec![
        AccountMeta::new_readonly(*holder, true),
        AccountMeta::new(*curve_address, false),
        AccountMeta::new_readonly(curve.token_mint, false),
        AccountMeta::new_readonly(curve.quote_mint, false),
        AccountMeta::new(curve.token_vault, false),
        AccountMeta::new(curve.quote_vault, false),
        AccountMeta::new(*holder_token, false),
        AccountMeta::new(*destination, false),
        AccountMeta::new_readonly(curve.token_program, false),
        AccountMeta::new_readonly(curve.quote_program, false),
    ];
    accounts.extend(hook_accounts);
    action("redeem", &amount, accounts)
}

/// Everything `graduate` needs beyond the curve itself.
///
/// Accounts after the curve's own, in order: `target_accounts` (ending with
/// `hook_accounts` transfer-hook accounts), then `buy_quote_accounts`, then
/// `sell_quote_accounts`. The quote accounts are only needed when the curve's price
/// check runs (not with a tolerance of [`PRICE_CHECK_OFF`]). Build them with
/// [`price_check_accounts`].
///
/// `target_accounts` must include the new market's vaults: after seeding, the curve asks
/// the target's `pipeline_market_info` for them and checks they received the seed.
#[derive(Clone, Debug)]
pub struct Graduation {
    pub caller: Pubkey,
    pub target_program: Pubkey,
    /// The market state the target will create (derived from [`seed_authority`]).
    pub new_market_state: Pubkey,
    /// The caller's quote token account for the graduation reward.
    pub reward_account: Pubkey,
    pub max_rent_lamports: u64,
    /// The target's own accounts after the per-mint ones, then transfer-hook accounts.
    pub target_accounts: Vec<AccountMeta>,
    /// How many of the last `target_accounts` are transfer-hook accounts.
    pub hook_accounts: u8,
    /// Accounts for the target's quote of a small buy (quote in, token out) on the new
    /// market: the fixed trade accounts, then what its `pipeline_resolve_accounts` lists.
    pub buy_quote_accounts: Vec<AccountMeta>,
    /// The same for a small sell (token in, quote out).
    pub sell_quote_accounts: Vec<AccountMeta>,
}

impl Graduation {
    /// Adds the price-check quote accounts for a target whose own seed accounts start
    /// with the new market's token and quote vaults, and whose
    /// `pipeline_resolve_accounts` lists only the output vault, as the example
    /// constant-product pool's does. The caller fills the quotes' trader accounts.
    pub fn with_vault_price_check(self, curve: &Curve) -> Self {
        let vaults = [
            self.target_accounts[0].pubkey,
            self.target_accounts[1].pubkey,
        ];
        let (buy_quote_accounts, sell_quote_accounts) = vault_price_check_accounts(
            curve,
            &self.target_program,
            &self.new_market_state,
            &self.caller,
            vaults,
        );
        Graduation {
            buy_quote_accounts,
            sell_quote_accounts,
            ..self
        }
    }
}

/// The accounts for the target's `pipeline_quote` of a buy (`buying`) or a sell on the
/// new market, which graduation's price check passes: the fixed trade accounts
/// (`pipeline_strategy_interface::trade_accounts`) for the new market, then `resolved`,
/// the accounts the target's `pipeline_resolve_accounts` lists for that trade.
///
/// `input_vault` is the new market's vault for the input mint, as its
/// `pipeline_market_info` declares it; the curve checks it. Quotes don't read the
/// trader accounts, so `placeholder` (any account already in the transaction, such as
/// the caller) fills them.
pub fn price_check_accounts(
    curve: &Curve,
    target_program: &Pubkey,
    new_market_state: &Pubkey,
    buying: bool,
    input_vault: &Pubkey,
    placeholder: &Pubkey,
    resolved: Vec<AccountMeta>,
) -> Vec<AccountMeta> {
    let token = (curve.token_mint, curve.token_program);
    let quote = (curve.quote_mint, curve.quote_program);
    let (input, output) = if buying {
        (quote, token)
    } else {
        (token, quote)
    };
    let mut accounts = vec![
        AccountMeta::new_readonly(pda::market(target_program, new_market_state), false),
        AccountMeta::new_readonly(*new_market_state, false),
        AccountMeta::new_readonly(*placeholder, false),
        AccountMeta::new_readonly(*placeholder, false),
        AccountMeta::new_readonly(*placeholder, false),
        AccountMeta::new_readonly(*input_vault, false),
        AccountMeta::new_readonly(input.0, false),
        AccountMeta::new_readonly(output.0, false),
        AccountMeta::new_readonly(input.1, false),
        AccountMeta::new_readonly(output.1, false),
    ];
    accounts.extend(resolved);
    accounts
}

/// Both price-check account lists for a target whose `pipeline_resolve_accounts` lists
/// only the output vault, as the example constant-product pool does. `vaults` are the new
/// market's token and quote vaults.
pub fn vault_price_check_accounts(
    curve: &Curve,
    target_program: &Pubkey,
    new_market_state: &Pubkey,
    placeholder: &Pubkey,
    vaults: [Pubkey; 2],
) -> (Vec<AccountMeta>, Vec<AccountMeta>) {
    let [token_vault, quote_vault] = vaults;
    let list = |buying: bool| {
        let (input_vault, output_vault) = if buying {
            (quote_vault, token_vault)
        } else {
            (token_vault, quote_vault)
        };
        price_check_accounts(
            curve,
            target_program,
            new_market_state,
            buying,
            &input_vault,
            placeholder,
            vec![AccountMeta::new_readonly(output_vault, false)],
        )
    };
    (list(true), list(false))
}

pub fn graduate(curve: &Curve, curve_address: &Pubkey, graduation: &Graduation) -> Instruction {
    graduate_with_market_info(curve, curve_address, graduation, vec![])
}

/// [`graduate`] for a target whose `pipeline_market_info` reads accounts besides the new
/// market state: `market_info_accounts` follow it, in the order the target expects.
pub fn graduate_with_market_info(
    curve: &Curve,
    curve_address: &Pubkey,
    graduation: &Graduation,
    market_info_accounts: Vec<AccountMeta>,
) -> Instruction {
    let seeder = seed_authority(curve_address);
    let new_market = pda::market(&graduation.target_program, &graduation.new_market_state);
    let mut accounts = vec![
        AccountMeta::new(graduation.caller, true),
        AccountMeta::new(*curve_address, false),
        AccountMeta::new(curve.token_mint, false),
        AccountMeta::new_readonly(curve.quote_mint, false),
        AccountMeta::new(curve.token_vault, false),
        AccountMeta::new(curve.quote_vault, false),
        AccountMeta::new_readonly(curve.token_program, false),
        AccountMeta::new_readonly(curve.quote_program, false),
        AccountMeta::new_readonly(seeder, false),
        AccountMeta::new(
            pda::associated_token(&seeder, &curve.token_mint, &curve.token_program),
            false,
        ),
        AccountMeta::new(
            pda::associated_token(&seeder, &curve.quote_mint, &curve.quote_program),
            false,
        ),
        AccountMeta::new(rent_payer(curve_address), false),
        AccountMeta::new_readonly(curve.lp_recipient, false),
        AccountMeta::new(graduation.reward_account, false),
        AccountMeta::new_readonly(graduation.target_program, false),
        AccountMeta::new_readonly(pda::strategy(&graduation.target_program), false),
        AccountMeta::new(graduation.new_market_state, false),
        AccountMeta::new_readonly(ASSOCIATED_TOKEN_PROGRAM_ID, false),
        AccountMeta::new_readonly(SYSTEM_PROGRAM_ID, false),
        AccountMeta::new_readonly(new_market, false),
        AccountMeta::new_readonly(
            pda::fee_account(&new_market, &curve.token_mint, &curve.token_program),
            false,
        ),
        AccountMeta::new_readonly(
            pda::fee_account(&new_market, &curve.quote_mint, &curve.quote_program),
            false,
        ),
    ];
    accounts.extend(graduation.target_accounts.iter().cloned());
    accounts.extend(graduation.buy_quote_accounts.iter().cloned());
    accounts.extend(graduation.sell_quote_accounts.iter().cloned());
    let count = |list: &Vec<AccountMeta>| u8::try_from(list.len()).expect("at most 255");
    let info_count = count(&market_info_accounts);
    accounts.extend(
        market_info_accounts
            .into_iter()
            .map(|account| AccountMeta::new_readonly(account.pubkey, false)),
    );
    action(
        "graduate",
        &(
            graduation.max_rent_lamports,
            graduation.hook_accounts,
            count(&graduation.buy_quote_accounts),
            count(&graduation.sell_quote_accounts),
            info_count,
        ),
        accounts,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_curve_account_discriminator_is_version_1_5s() {
        let version_1_5 = crate::account_discriminator("CurveV1_5");
        assert_eq!(CURVE_ACCOUNT_DISCRIMINATOR, version_1_5);
        for earlier in ["Curve", "CurveV1_1", "CurveV1_2"] {
            assert_ne!(
                CURVE_ACCOUNT_DISCRIMINATOR,
                crate::account_discriminator(earlier)
            );
        }
    }
}
