// SPDX-License-Identifier: Apache-2.0
//! Pipeline strategy for Captain Hook (`captainhook.fun` / `plague`).
//!
//! Wires the live Captain Hook market components into the five
//! `pipeline-strategy-interface` instructions:
//! - Live Pinocchio TransferHook program:
//!   `VwcGiFProGtfYLKsDpJuxZoYMFZpuZ1XT6MGmBd9AwU`
//! - XEEu/THOOOK mint:
//!   `XEEu6i2pqjsZn63spYuyDCd5yizaE1pJ7iPbNPW1oMo`
//! - Whirlpool reference:
//!   `9zST8JLNeJXH518mDmAQRiKfYtoG8AymytyoEK8pkdfa`
//!
//! Features:
//! - Holder-gate policy check against a pre-existing token balance threshold.
//! - Hook-aware buy/sell quoting where the transfer hook tax is rounded up in bps
//!   and reported as a net quote.
//! - English hook auctions with `min_bid_increment_bps`, `extend_window_secs`,
//!   and `extend_secs` anti-snipe clock extension.
//! - Checked `u128` arithmetic and no unwrap panics in production paths.
//!
//! Host-tested prototype. Unaudited.

pub mod settlement;
pub mod stacc_rake;
use borsh::{BorshDeserialize, BorshSerialize};
use pipeline_strategy_interface::{
    self as psi, info_accounts, init_accounts, trade_accounts, AccountRef, MarketInfo, QuoteResult,
    ResolveRequest, ResolveResult, SwapRequest, TradeMode, TradeRequest, BPS_DENOMINATOR,
};
use sha2::{Digest, Sha256};
use solana_account_info::AccountInfo;
use solana_cpi::{invoke_signed, set_return_data};
use solana_msg::msg;
use solana_program_error::{ProgramError, ProgramResult};
use solana_pubkey::Pubkey;
use solana_sysvar::{rent::Rent, Sysvar};

#[cfg(not(feature = "no-entrypoint"))]
use solana_program_entrypoint::entrypoint;

/// Live Pinocchio TransferHook program used by XEEu/THOOOK transfers.
pub const TRANSFER_HOOK_PROGRAM_ID: &str = "VwcGiFProGtfYLKsDpJuxZoYMFZpuZ1XT6MGmBd9AwU";
/// XEEu/THOOOK Token-2022 mint.
pub const THOOOK_MINT_ID: &str = "XEEu6i2pqjsZn63spYuyDCd5yizaE1pJ7iPbNPW1oMo";
/// Whirlpool reference associated with Captain Hook.
pub const WHIRLPOOL_ID: &str = "9zST8JLNeJXH518mDmAQRiKfYtoG8AymytyoEK8pkdfa";
/// Solana Clock sysvar id, read for English auction timing.
pub const CLOCK_SYSVAR_ID: &str = "SysvarC1ock11111111111111111111111111111111";

pub const MARKET_MAGIC: [u8; 8] = *b"CAPTHOOK";
pub const MARKET_SEED: &[u8] = b"captain-hook-market";

/// Verified `@staccoverflow` mainnet fee recipient wallet.
pub const STACC_FEE_RECIPIENT: Pubkey =
    Pubkey::from_str_const(stacc_rake::STACC_FEE_RECIPIENT);
/// Associated Token Account program (`ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL`).
pub const ASSOCIATED_TOKEN_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL");

/// Fixed accounts passed after `pipeline_init_market`'s fixed accounts.
pub mod init_strategy_accounts {
    /// Writable quote vault, owned (token authority) by the `market_state` PDA.
    pub const QUOTE_VAULT: usize = pipeline_strategy_interface::init_accounts::LEN;
    /// Writable token vault, owned (token authority) by the `market_state` PDA.
    pub const TOKEN_VAULT: usize = pipeline_strategy_interface::init_accounts::LEN + 1;
    /// Alias for the token vault slot.
    pub const KEY_VAULT: usize = TOKEN_VAULT;
    pub const LEN: usize = pipeline_strategy_interface::init_accounts::LEN + 2;
}

/// Accounts of the direct `claim_stacc_rake` instruction. Trailing accounts are forwarded
/// verbatim to `transfer_checked` as transfer-hook accounts.
pub mod claim_accounts {
    pub const MARKET_STATE: usize = 0;
    pub const TOKEN_VAULT: usize = 1;
    /// Alias for the token vault slot.
    pub const KEY_VAULT: usize = TOKEN_VAULT;
    pub const RAKE_ATA: usize = 2;
    pub const TOKEN_MINT: usize = 3;
    /// Alias for the token mint slot.
    pub const KEY_MINT: usize = TOKEN_MINT;
    pub const TOKEN_PROGRAM: usize = 4;
    pub const LEN: usize = 5;
}

/// Extra action tags passed in `TradeRequest.extra`.
///
/// Encoding:
/// - empty or `[0]`: token trade.
/// - `[0, balance_le_u64...]`: token trade with a pre-existing balance override for the
///   holder-gate check.
/// - `[1, bid_amount_le_u64...]`: place an English hook auction bid.
/// - `[2]`: settle an ended hook auction.
/// - `[3, borsh(StartAuctionArgs)...]`: start a new English hook auction.
pub const TRADE_OP: u8 = 0;
pub const PLACE_BID_OP: u8 = 1;
pub const SETTLE_AUCTION_OP: u8 = 2;
pub const START_AUCTION_OP: u8 = 3;

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptainHookError {
    BadInitData = 7900,
    BadTradeRequest = 7901,
    InvalidMarketState = 7902,
    InvalidMarketSigner = 7903,
    InvalidParams = 7904,
    ExactOutUnsupported = 7905,
    InvalidDirection = 7906,
    ZeroAmount = 7907,
    ZeroQuoteOutput = 7908,
    ArithmeticOverflow = 7909,
    HolderGateDenied = 7910,
    AuctionInactive = 7911,
    AuctionEnded = 7912,
    BidBelowMinIncrement = 7913,
    AuctionNotEnded = 7914,
    AuctionAlreadySettled = 7915,
    AuctionAlreadyActive = 7916,
    WrongProgramOrMintPin = 7917,
    BadAccountData = 7918,
    MissingClockSysvar = 7919,
    SlippageExceeded = 7920,
}

impl From<CaptainHookError> for ProgramError {
    fn from(error: CaptainHookError) -> Self {
        ProgramError::Custom(error as u32)
    }
}

/// Checked `floor(a * b / den)` using `u128` intermediates.
pub fn mul_div_floor(a: u64, b: u64, den: u64) -> Result<u64, CaptainHookError> {
    if den == 0 {
        return Err(CaptainHookError::InvalidMarketState);
    }
    let num = (a as u128)
        .checked_mul(b as u128)
        .ok_or(CaptainHookError::ArithmeticOverflow)?;
    let value = num / (den as u128);
    u64::try_from(value).map_err(|_| CaptainHookError::ArithmeticOverflow)
}

/// Checked `ceil(amount * bps / 10_000)` using `u128` intermediates.
pub fn ceil_bps(amount: u64, bps: u16) -> Result<u64, CaptainHookError> {
    psi::fees::ceil_bps(amount, bps as u64).ok_or(CaptainHookError::ArithmeticOverflow)
}

/// Hook tax withheld on a token transfer, rounded up against the trader.
pub fn hook_tax(amount: u64, tax_bps: u16) -> Result<u64, CaptainHookError> {
    ceil_bps(amount, tax_bps)
}

/// Holder-gate policy: a trader must already hold at least `threshold` units of the
/// gated token before the trade begins. A zero threshold allows everyone.
pub fn check_holder_gate(
    pre_existing_balance: u64,
    threshold: u64,
) -> Result<(), CaptainHookError> {
    if pre_existing_balance >= threshold {
        Ok(())
    } else {
        Err(CaptainHookError::HolderGateDenied)
    }
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct CaptainHookInitParams {
    /// Mint index 0, usually wrapped SOL. Pipeline's fee mint.
    pub quote_mint: [u8; 32],
    /// Mint index 1, pinned to XEEu/THOOOK.
    pub token_mint: [u8; 32],
    pub quote_vault: [u8; 32],
    pub token_vault: [u8; 32],
    /// Pinned to `WHIRLPOOL_ID`.
    pub whirlpool: [u8; 32],
    /// Pinned to `TRANSFER_HOOK_PROGRAM_ID`.
    pub transfer_hook_program: [u8; 32],
    pub reserve_quote: u64,
    pub reserve_token: u64,
    /// Hook tax on THOOOK leaving the token vault during a buy.
    pub hook_buy_tax_bps: u16,
    /// Hook tax on THOOOK entering the token vault during a sell.
    pub hook_sell_tax_bps: u16,
    /// Pre-existing THOOOK balance required by the holder gate.
    pub holder_gate_min_balance: u64,
    /// Minimum raise over the current highest bid, in basis points.
    pub min_bid_increment_bps: u16,
    /// Bids inside this final window extend the auction clock.
    pub extend_window_secs: u32,
    /// Extension added to the auction end timestamp when a late bid lands.
    pub extend_secs: u32,
    /// Opening reserve price for an English hook auction.
    pub auction_reserve_price: u64,
}

impl CaptainHookInitParams {
    pub fn validate(&self) -> Result<(), CaptainHookError> {
        let thooook = Pubkey::from_str_const(THOOOK_MINT_ID).to_bytes();
        let hook = Pubkey::from_str_const(TRANSFER_HOOK_PROGRAM_ID).to_bytes();
        let whirlpool = Pubkey::from_str_const(WHIRLPOOL_ID).to_bytes();
        if self.quote_mint == self.token_mint
            || self.token_mint != thooook
            || self.transfer_hook_program != hook
            || self.whirlpool != whirlpool
            || self.quote_vault == self.token_vault
            || self.reserve_quote == 0
            || self.reserve_token == 0
            || self.hook_buy_tax_bps as u64 >= BPS_DENOMINATOR
            || self.hook_sell_tax_bps as u64 >= BPS_DENOMINATOR
            || self.extend_window_secs == 0
            || self.extend_secs == 0
            || self.auction_reserve_price == 0
        {
            return Err(CaptainHookError::WrongProgramOrMintPin);
        }
        Ok(())
    }

    pub fn digest(&self) -> Result<[u8; 32], CaptainHookError> {
        let enc = borsh::to_vec(self).map_err(|_| CaptainHookError::BadInitData)?;
        let mut hasher = Sha256::new();
        hasher.update(&enc);
        Ok(hasher.finalize().into())
    }
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct HookAuction {
    pub hook_id: u64,
    pub seller: [u8; 32],
    pub reserve_price: u64,
    pub highest_bidder: [u8; 32],
    pub highest_bid: u64,
    pub start_ts: i64,
    pub end_ts: i64,
    pub bid_count: u64,
    pub active: bool,
    pub settled: bool,
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct CaptainHookMarketState {
    pub magic: [u8; 8],
    pub market_signer: [u8; 32],
    /// Canonical bump for `[MARKET_SEED, digest(params)]`, letting the state PDA sign
    /// token transfers out of its vaults.
    pub bump: u8,
    pub params: CaptainHookInitParams,
    pub reserve_quote: u64,
    pub reserve_token: u64,
    pub total_volume_quote: u64,
    pub total_hook_tax_token: u64,
    pub swap_count: u64,
    pub auction: HookAuction,
    /// Conserved transparent stacc rake ledger, denominated in token tokens.
    pub rake: settlement::RakeLedger,
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct StartAuctionArgs {
    pub hook_id: u64,
    pub seller: [u8; 32],
    pub reserve_price: u64,
    pub duration_secs: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SwapQuoteOutcome {
    /// Net input kept by the strategy vault.
    pub amount_in: u64,
    /// Gross input requested before any input-side hook tax.
    pub gross_in: u64,
    /// Hook tax withheld on an input-side THOOOK transfer (sells).
    pub input_hook_tax: u64,
    /// Net output delivered to the trader after any output-side hook tax.
    pub amount_out: u64,
    /// Output before any output-side hook tax.
    pub gross_out: u64,
    /// Hook tax withheld on an output-side THOOOK transfer (buys).
    pub output_hook_tax: u64,
    pub next_reserve_quote: u64,
    pub next_reserve_token: u64,
}

impl SwapQuoteOutcome {
    /// Total hook tax withheld on this trade in THOOOK units.
    pub fn hook_tax_total(&self) -> u64 {
        self.input_hook_tax.saturating_add(self.output_hook_tax)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BidOutcome {
    pub bid: u64,
    pub previous_bid: u64,
    pub min_next_bid: u64,
    pub new_end_ts: i64,
    pub extended: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BidResult {
    pub auction: HookAuction,
    pub outcome: BidOutcome,
}

/// Quotes a trade from a vault-level net input amount.
///
/// Direction `(0, 1)` is a buy: quote in, THOOOK out with `hook_buy_tax_bps` taken
/// from the gross output. Direction `(1, 0)` is a sell: THOOOK net already in the
/// vault, quote out with no output hook tax. The same function drives both
/// `pipeline_quote` and `pipeline_swap` so they never diverge.
pub fn quote_swap_net(
    state: &CaptainHookMarketState,
    input_index: u8,
    output_index: u8,
    net_input: u64,
) -> Result<SwapQuoteOutcome, CaptainHookError> {
    state.params.validate()?;
    if state.reserve_quote == 0 || state.reserve_token == 0 {
        return Err(CaptainHookError::InvalidMarketState);
    }
    if net_input == 0 {
        return Err(CaptainHookError::ZeroAmount);
    }
    match (input_index, output_index) {
        (0, 1) => {
            let denominator = state
                .reserve_quote
                .checked_add(net_input)
                .ok_or(CaptainHookError::ArithmeticOverflow)?;
            let gross_out = mul_div_floor(state.reserve_token, net_input, denominator)?;
            if gross_out == 0 {
                return Err(CaptainHookError::ZeroQuoteOutput);
            }
            let output_hook_tax = hook_tax(gross_out, state.params.hook_buy_tax_bps)?;
            let amount_out = gross_out
                .checked_sub(output_hook_tax)
                .ok_or(CaptainHookError::ZeroQuoteOutput)?;
            if amount_out == 0 {
                return Err(CaptainHookError::ZeroQuoteOutput);
            }
            let next_reserve_quote = state
                .reserve_quote
                .checked_add(net_input)
                .ok_or(CaptainHookError::ArithmeticOverflow)?;
            let next_reserve_token = state
                .reserve_token
                .checked_sub(gross_out)
                .ok_or(CaptainHookError::InvalidMarketState)?;
            Ok(SwapQuoteOutcome {
                amount_in: net_input,
                gross_in: net_input,
                input_hook_tax: 0,
                amount_out,
                gross_out,
                output_hook_tax,
                next_reserve_quote,
                next_reserve_token,
            })
        }
        (1, 0) => {
            let denominator = state
                .reserve_token
                .checked_add(net_input)
                .ok_or(CaptainHookError::ArithmeticOverflow)?;
            let amount_out = mul_div_floor(state.reserve_quote, net_input, denominator)?;
            if amount_out == 0 {
                return Err(CaptainHookError::ZeroQuoteOutput);
            }
            let next_reserve_token = state
                .reserve_token
                .checked_add(net_input)
                .ok_or(CaptainHookError::ArithmeticOverflow)?;
            let next_reserve_quote = state
                .reserve_quote
                .checked_sub(amount_out)
                .ok_or(CaptainHookError::InvalidMarketState)?;
            Ok(SwapQuoteOutcome {
                amount_in: net_input,
                gross_in: net_input,
                input_hook_tax: 0,
                amount_out,
                gross_out: amount_out,
                output_hook_tax: 0,
                next_reserve_quote,
                next_reserve_token,
            })
        }
        _ => Err(CaptainHookError::InvalidDirection),
    }
}

/// Hook-aware quote from a gross request amount. For sells, the input hook tax is
/// deducted first and reflected in `amount_in`; for buys, the output hook tax is
/// deducted from the gross token output and reflected in `amount_out`.
pub fn quote_trade(
    state: &CaptainHookMarketState,
    input_index: u8,
    output_index: u8,
    gross_in: u64,
) -> Result<SwapQuoteOutcome, CaptainHookError> {
    if gross_in == 0 {
        return Err(CaptainHookError::ZeroAmount);
    }
    match (input_index, output_index) {
        (0, 1) => quote_swap_net(state, 0, 1, gross_in),
        (1, 0) => {
            state.params.validate()?;
            let input_hook_tax = hook_tax(gross_in, state.params.hook_sell_tax_bps)?;
            let net_in = gross_in
                .checked_sub(input_hook_tax)
                .ok_or(CaptainHookError::ZeroQuoteOutput)?;
            if net_in == 0 {
                return Err(CaptainHookError::ZeroQuoteOutput);
            }
            let mut outcome = quote_swap_net(state, 1, 0, net_in)?;
            outcome.gross_in = gross_in;
            outcome.input_hook_tax = input_hook_tax;
            Ok(outcome)
        }
        _ => Err(CaptainHookError::InvalidDirection),
    }
}

/// Hook-aware buy quote: quote in, net THOOOK out after buy hook tax.
pub fn quote_buy(
    state: &CaptainHookMarketState,
    quote_in: u64,
) -> Result<SwapQuoteOutcome, CaptainHookError> {
    quote_trade(state, 0, 1, quote_in)
}

/// Hook-aware sell quote: gross THOOOK in, input hook tax deducted, quote out.
pub fn quote_sell(
    state: &CaptainHookMarketState,
    token_gross_in: u64,
) -> Result<SwapQuoteOutcome, CaptainHookError> {
    quote_trade(state, 1, 0, token_gross_in)
}

/// Minimum acceptable next bid for an English hook auction.
pub fn minimum_next_bid(
    params: &CaptainHookInitParams,
    auction: &HookAuction,
) -> Result<u64, CaptainHookError> {
    if auction.highest_bid == 0 {
        return Ok(auction.reserve_price.max(1));
    }
    let increment = ceil_bps(auction.highest_bid, params.min_bid_increment_bps)?.max(1);
    auction
        .highest_bid
        .checked_add(increment)
        .ok_or(CaptainHookError::ArithmeticOverflow)
}

/// Places a bid in an English hook auction. The minimum increment is enforced in
/// basis points and a bid inside the final `extend_window_secs` extends `end_ts` by
/// `extend_secs`.
pub fn place_hook_bid(
    params: &CaptainHookInitParams,
    auction: &HookAuction,
    bidder: [u8; 32],
    bid_amount: u64,
    now_ts: i64,
) -> Result<BidResult, CaptainHookError> {
    params.validate()?;
    if auction.settled {
        return Err(CaptainHookError::AuctionAlreadySettled);
    }
    if !auction.active {
        return Err(CaptainHookError::AuctionInactive);
    }
    if now_ts >= auction.end_ts {
        return Err(CaptainHookError::AuctionEnded);
    }
    if bidder == [0u8; 32] {
        return Err(CaptainHookError::BadTradeRequest);
    }
    if bid_amount == 0 {
        return Err(CaptainHookError::ZeroAmount);
    }
    let required = minimum_next_bid(params, auction)?;
    if bid_amount < required {
        return Err(CaptainHookError::BidBelowMinIncrement);
    }
    let remaining = auction.end_ts.saturating_sub(now_ts);
    let extended = remaining <= params.extend_window_secs as i64;
    let new_end_ts = if extended {
        auction
            .end_ts
            .checked_add(params.extend_secs as i64)
            .ok_or(CaptainHookError::ArithmeticOverflow)?
    } else {
        auction.end_ts
    };
    let mut next = auction.clone();
    next.highest_bid = bid_amount;
    next.highest_bidder = bidder;
    next.end_ts = new_end_ts;
    next.bid_count = auction
        .bid_count
        .checked_add(1)
        .ok_or(CaptainHookError::ArithmeticOverflow)?;
    let min_next_bid = minimum_next_bid(params, &next)?;
    Ok(BidResult {
        auction: next,
        outcome: BidOutcome {
            bid: bid_amount,
            previous_bid: auction.highest_bid,
            min_next_bid,
            new_end_ts,
            extended,
        },
    })
}

/// Starts a new English hook auction. An active, unsettled, unexpired auction cannot
/// be replaced.
pub fn start_hook_auction(
    current: &HookAuction,
    args: &StartAuctionArgs,
    now_ts: i64,
) -> Result<HookAuction, CaptainHookError> {
    if args.reserve_price == 0 || args.duration_secs == 0 {
        return Err(CaptainHookError::InvalidParams);
    }
    if current.active && !current.settled && now_ts < current.end_ts {
        return Err(CaptainHookError::AuctionAlreadyActive);
    }
    let end_ts = now_ts
        .checked_add(args.duration_secs as i64)
        .ok_or(CaptainHookError::ArithmeticOverflow)?;
    Ok(HookAuction {
        hook_id: args.hook_id,
        seller: args.seller,
        reserve_price: args.reserve_price,
        highest_bidder: [0u8; 32],
        highest_bid: 0,
        start_ts: now_ts,
        end_ts,
        bid_count: 0,
        active: true,
        settled: false,
    })
}

/// Settles an English hook auction after its end timestamp.
pub fn settle_hook_auction(
    auction: &HookAuction,
    now_ts: i64,
) -> Result<HookAuction, CaptainHookError> {
    if auction.settled {
        return Err(CaptainHookError::AuctionAlreadySettled);
    }
    if !auction.active {
        return Err(CaptainHookError::AuctionInactive);
    }
    if now_ts < auction.end_ts {
        return Err(CaptainHookError::AuctionNotEnded);
    }
    let mut next = auction.clone();
    next.active = false;
    next.settled = true;
    Ok(next)
}

/// Parses the unix timestamp from a Solana Clock sysvar account payload.
pub fn parse_clock_unix_timestamp(data: &[u8]) -> Option<i64> {
    if data.len() < 40 {
        return None;
    }
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&data[32..40]);
    Some(i64::from_le_bytes(bytes))
}

/// Reads the SPL Token / Token-2022 base amount field at byte offset 64.
pub fn token_account_amount(account: &AccountInfo) -> Option<u64> {
    let data = account.try_borrow_data().ok()?;
    if data.len() < 72 {
        return None;
    }
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&data[64..72]);
    Some(u64::from_le_bytes(bytes))
}

pub fn market_pda(
    program_id: &Pubkey,
    params: &CaptainHookInitParams,
) -> Result<(Pubkey, u8), CaptainHookError> {
    let digest = params.digest()?;
    Ok(Pubkey::find_program_address(&[MARKET_SEED, &digest], program_id))
}

fn pipeline_market_signer(strategy_program: &Pubkey, market_state: &Pubkey) -> Pubkey {
    let router = Pubkey::new_from_array(psi::PIPELINE_PROGRAM_ID);
    Pubkey::find_program_address(
        &[
            psi::seeds::MARKET,
            strategy_program.as_ref(),
            market_state.as_ref(),
        ],
        &router,
    )
    .0
}

fn market_seed_bytes<'a>(digest: &'a [u8; 32], bump: &'a [u8; 1]) -> [&'a [u8]; 3] {
    [MARKET_SEED, digest, bump]
}

/// Validates that `account` is the expected token account, holds `expected_mint`, and is
/// owned by `authority` (the `market_state` PDA owns both strategy vaults).
fn validate_vault(
    account: &AccountInfo,
    expected_key: &[u8; 32],
    expected_mint: &[u8; 32],
    authority: &[u8; 32],
) -> ProgramResult {
    if account.key.to_bytes() != *expected_key {
        return Err(CaptainHookError::InvalidMarketState.into());
    }
    let data = account.try_borrow_data()?;
    if data.len() < settlement::TOKEN_ACCOUNT_MIN_LEN {
        return Err(ProgramError::InvalidAccountData);
    }
    if settlement::read_token_mint(&data)? != *expected_mint {
        return Err(CaptainHookError::InvalidMarketState.into());
    }
    if settlement::read_token_owner(&data)? != *authority {
        return Err(CaptainHookError::InvalidMarketState.into());
    }
    Ok(())
}

fn load_market(
    account: &AccountInfo,
    program_id: &Pubkey,
) -> Result<CaptainHookMarketState, ProgramError> {
    if account.owner != program_id {
        return Err(CaptainHookError::InvalidMarketState.into());
    }
    let data = account.try_borrow_data()?;
    if data.len() < 8 || data[..8] != MARKET_MAGIC {
        return Err(CaptainHookError::InvalidMarketState.into());
    }
    let mut slice: &[u8] = &data;
    let state = CaptainHookMarketState::deserialize(&mut slice)
        .map_err(|_| ProgramError::from(CaptainHookError::InvalidMarketState))?;
    state
        .params
        .validate()
        .map_err(|_| ProgramError::from(CaptainHookError::InvalidMarketState))?;
    Ok(state)
}

fn store_market(
    account: &AccountInfo,
    state: &CaptainHookMarketState,
) -> Result<(), ProgramError> {
    let enc = borsh::to_vec(state).map_err(|_| CaptainHookError::InvalidMarketState)?;
    let mut dst = account.try_borrow_mut_data()?;
    if dst.len() < enc.len() {
        return Err(ProgramError::AccountDataTooSmall);
    }
    dst[..enc.len()].copy_from_slice(&enc);
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ParsedExtra {
    action: u8,
    pre_existing_balance: Option<u64>,
    bid_amount: u64,
}

fn parse_extra(extra: &[u8]) -> Result<ParsedExtra, CaptainHookError> {
    let Some(&tag) = extra.first() else {
        return Ok(ParsedExtra {
            action: TRADE_OP,
            pre_existing_balance: None,
            bid_amount: 0,
        });
    };
    match tag {
        TRADE_OP => {
            if extra.len() == 1 {
                Ok(ParsedExtra {
                    action: TRADE_OP,
                    pre_existing_balance: None,
                    bid_amount: 0,
                })
            } else if extra.len() == 9 {
                let mut bytes = [0u8; 8];
                bytes.copy_from_slice(&extra[1..9]);
                Ok(ParsedExtra {
                    action: TRADE_OP,
                    pre_existing_balance: Some(u64::from_le_bytes(bytes)),
                    bid_amount: 0,
                })
            } else {
                Err(CaptainHookError::BadTradeRequest)
            }
        }
        PLACE_BID_OP => {
            if extra.len() != 9 {
                return Err(CaptainHookError::BadTradeRequest);
            }
            let mut bytes = [0u8; 8];
            bytes.copy_from_slice(&extra[1..9]);
            Ok(ParsedExtra {
                action: PLACE_BID_OP,
                pre_existing_balance: None,
                bid_amount: u64::from_le_bytes(bytes),
            })
        }
        SETTLE_AUCTION_OP => {
            if extra.len() != 1 {
                return Err(CaptainHookError::BadTradeRequest);
            }
            Ok(ParsedExtra {
                action: SETTLE_AUCTION_OP,
                pre_existing_balance: None,
                bid_amount: 0,
            })
        }
        START_AUCTION_OP => Ok(ParsedExtra {
            action: START_AUCTION_OP,
            pre_existing_balance: None,
            bid_amount: 0,
        }),
        _ => Err(CaptainHookError::BadTradeRequest),
    }
}

fn parse_start_auction_args(extra: &[u8]) -> Result<StartAuctionArgs, CaptainHookError> {
    let body = extra.get(1..).ok_or(CaptainHookError::BadTradeRequest)?;
    StartAuctionArgs::try_from_slice(body).map_err(|_| CaptainHookError::BadTradeRequest)
}

fn clock_timestamp(accounts: &[AccountInfo]) -> Result<i64, CaptainHookError> {
    let clock_key = Pubkey::from_str_const(CLOCK_SYSVAR_ID).to_bytes();
    for account in accounts.iter().skip(trade_accounts::LEN) {
        if account.key.to_bytes() == clock_key {
            let data = account
                .try_borrow_data()
                .map_err(|_| CaptainHookError::BadAccountData)?;
            return parse_clock_unix_timestamp(&data)
                .ok_or(CaptainHookError::MissingClockSysvar);
        }
    }
    Err(CaptainHookError::MissingClockSysvar)
}

fn resolve_pre_existing_balance(
    accounts: &[AccountInfo],
    override_balance: Option<u64>,
    input_index: u8,
    output_index: u8,
    amount_sent: u64,
    is_swap: bool,
) -> u64 {
    if let Some(balance) = override_balance {
        return balance;
    }
    match (input_index, output_index) {
        (0, 1) => token_account_amount(&accounts[trade_accounts::TRADER_OUTPUT]).unwrap_or(0),
        (1, 0) => {
            let balance =
                token_account_amount(&accounts[trade_accounts::TRADER_INPUT]).unwrap_or(0);
            if is_swap {
                balance.saturating_add(amount_sent)
            } else {
                balance
            }
        }
        _ => 0,
    }
}

fn validate_direction(input_index: u8, output_index: u8) -> Result<(), CaptainHookError> {
    match (input_index, output_index) {
        (0, 1) | (1, 0) => Ok(()),
        _ => Err(CaptainHookError::InvalidDirection),
    }
}

fn process_init_market(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    instruction_data: &[u8],
) -> ProgramResult {
    let raw = psi::parse_instruction::<Vec<u8>>(psi::discriminator::INIT_MARKET, instruction_data)
        .ok_or(CaptainHookError::BadInitData)?;
    let params =
        CaptainHookInitParams::try_from_slice(&raw).map_err(|_| CaptainHookError::BadInitData)?;
    params.validate()?;
    if accounts.len() < init_strategy_accounts::LEN {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let (expected, bump) = market_pda(program_id, &params)?;
    let state_acc = &accounts[init_accounts::MARKET_STATE];
    if state_acc.key != &expected {
        return Err(CaptainHookError::InvalidMarketState.into());
    }
    let signer_acc = &accounts[init_accounts::MARKET_SIGNER];
    let signer = pipeline_market_signer(program_id, state_acc.key);
    if !signer_acc.is_signer || signer_acc.key != &signer {
        return Err(CaptainHookError::InvalidMarketSigner.into());
    }
    let payer = &accounts[init_accounts::PAYER];
    let system_program = &accounts[init_accounts::SYSTEM_PROGRAM];
    if system_program.key.to_bytes() != settlement::SYSTEM_PROGRAM_ID {
        return Err(ProgramError::IncorrectProgramId);
    }
    let quote_vault_acc = &accounts[init_strategy_accounts::QUOTE_VAULT];
    let token_vault_acc = &accounts[init_strategy_accounts::TOKEN_VAULT];
    let state_key_bytes = state_acc.key.to_bytes();
    validate_vault(
        quote_vault_acc,
        &params.quote_vault,
        &params.quote_mint,
        &state_key_bytes,
    )?;
    validate_vault(
        token_vault_acc,
        &params.token_vault,
        &params.token_mint,
        &state_key_bytes,
    )?;
    let quote_reserve = {
        let data = quote_vault_acc.try_borrow_data()?;
        settlement::read_token_amount(&data)?
    };
    let token_reserve = {
        let data = token_vault_acc.try_borrow_data()?;
        settlement::read_token_amount(&data)?
    };
    let digest = params.digest()?;
    let auction_reserve_price = params.auction_reserve_price;
    let state = CaptainHookMarketState {
        magic: MARKET_MAGIC,
        market_signer: signer.to_bytes(),
        bump,
        params,
        reserve_quote: quote_reserve,
        reserve_token: token_reserve,
        total_volume_quote: 0,
        total_hook_tax_token: 0,
        swap_count: 0,
        auction: HookAuction {
            hook_id: 0,
            seller: [0u8; 32],
            reserve_price: auction_reserve_price,
            highest_bidder: [0u8; 32],
            highest_bid: 0,
            start_ts: 0,
            end_ts: 0,
            bid_count: 0,
            active: false,
            settled: false,
        },
        rake: settlement::RakeLedger::default(),
    };
    let enc = borsh::to_vec(&state).map_err(|_| CaptainHookError::BadInitData)?;
    let space = enc.len();
    let lamports = Rent::get()?.minimum_balance(space);
    let bump_seed = [bump];
    let seed_bytes = market_seed_bytes(&digest, &bump_seed);
    let signer_seeds: &[&[&[u8]]] = &[&seed_bytes];

    // Pre-funded-safe PDA creation: rent from payer[2], then only the market_state PDA
    // is allocated and assigned. The payer is never reassigned or allocated.
    let transfer_ix =
        settlement::build_system_transfer_ix(payer.key, state_acc.key, lamports);
    invoke_signed(
        &transfer_ix,
        &[payer.clone(), state_acc.clone(), system_program.clone()],
        signer_seeds,
    )?;
    let allocate_ix = settlement::build_system_allocate_ix(state_acc.key, space as u64);
    invoke_signed(
        &allocate_ix,
        &[state_acc.clone(), system_program.clone()],
        signer_seeds,
    )?;
    let assign_ix = settlement::build_system_assign_ix(state_acc.key, program_id);
    invoke_signed(
        &assign_ix,
        &[state_acc.clone(), system_program.clone()],
        signer_seeds,
    )?;

    store_market(state_acc, &state)?;
    msg!("strategy-captain-hook: initialized market");
    Ok(())
}

fn execute_token_swap<'a>(
    _program_id: &Pubkey,
    accounts: &[AccountInfo<'a>],
    req: &SwapRequest,
    state_acc: &AccountInfo<'a>,
    state: &mut CaptainHookMarketState,
    extra: ParsedExtra,
) -> ProgramResult {
    if accounts.len() < trade_accounts::LEN + 1 {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let input_index = req.trade.input_index;
    let output_index = req.trade.output_index;
    validate_direction(input_index, output_index)?;
    let (expected_input_vault, expected_output_vault, expected_input_mint, expected_output_mint) =
        match (input_index, output_index) {
            (0, 1) => (
                state.params.quote_vault,
                state.params.token_vault,
                state.params.quote_mint,
                state.params.token_mint,
            ),
            (1, 0) => (
                state.params.token_vault,
                state.params.quote_vault,
                state.params.token_mint,
                state.params.quote_mint,
            ),
            _ => return Err(CaptainHookError::InvalidDirection.into()),
        };
    let input_vault = &accounts[trade_accounts::INPUT_VAULT];
    let output_vault = &accounts[trade_accounts::LEN];
    if input_vault.key.to_bytes() != expected_input_vault
        || output_vault.key.to_bytes() != expected_output_vault
        || accounts[trade_accounts::INPUT_MINT].key.to_bytes() != expected_input_mint
        || accounts[trade_accounts::OUTPUT_MINT].key.to_bytes() != expected_output_mint
    {
        return Err(CaptainHookError::InvalidMarketState.into());
    }
    let pre_existing = resolve_pre_existing_balance(
        accounts,
        extra.pre_existing_balance,
        input_index,
        output_index,
        req.amount_sent,
        true,
    );
    check_holder_gate(pre_existing, state.params.holder_gate_min_balance)?;
    let vault_balance = {
        let data = input_vault.try_borrow_data()?;
        settlement::read_token_amount(&data)?
    };
    // Rule 2 baseline includes any pending rake sitting in the token vault so only the
    // present call's arrival can ever be credited.
    let recorded_reserve = if input_index == 0 {
        state.reserve_quote
    } else {
        state
            .reserve_token
            .checked_add(state.rake.pending)
            .ok_or(CaptainHookError::ArithmeticOverflow)?
    };
    let credited =
        settlement::credited_input_delta(vault_balance, recorded_reserve, req.amount_sent);
    let outcome = quote_swap_net(state, input_index, output_index, credited)?;
    if outcome.amount_out < req.min_amount_out {
        return Err(CaptainHookError::SlippageExceeded.into());
    }

    // Conserved in-kind stacc rake via RakeLedger, denominated in token tokens.
    let mut ledger = state.rake;
    let transfer_amount = match (input_index, output_index) {
        (0, 1) => {
            let (net_out, _rake) =
                ledger.split_and_accrue(outcome.amount_out, stacc_rake::STACC_RAKE_BPS)?;
            state.reserve_quote = outcome.next_reserve_quote;
            state.reserve_token = outcome.next_reserve_token;
            net_out
        }
        (1, 0) => {
            let (_net_in, rake) =
                ledger.split_and_accrue(credited, stacc_rake::STACC_RAKE_BPS)?;
            state.reserve_quote = outcome.next_reserve_quote;
            state.reserve_token = outcome
                .next_reserve_token
                .checked_sub(rake)
                .ok_or(CaptainHookError::ArithmeticOverflow)?;
            outcome.amount_out
        }
        _ => return Err(CaptainHookError::InvalidDirection.into()),
    };
    state.rake = ledger;
    let observed_input_tax = if input_index == 1 {
        req.trade.amount.saturating_sub(credited)
    } else {
        0
    };
    state.total_hook_tax_token = state
        .total_hook_tax_token
        .checked_add(outcome.output_hook_tax)
        .and_then(|value| value.checked_add(observed_input_tax))
        .ok_or(CaptainHookError::ArithmeticOverflow)?;
    state.total_volume_quote = state
        .total_volume_quote
        .checked_add(if input_index == 0 {
            credited
        } else {
            outcome.amount_out
        })
        .ok_or(CaptainHookError::ArithmeticOverflow)?;
    state.swap_count = state
        .swap_count
        .checked_add(1)
        .ok_or(CaptainHookError::ArithmeticOverflow)?;

    let digest = state.params.digest()?;
    let bump_seed = [state.bump];
    let seed_bytes = market_seed_bytes(&digest, &bump_seed);
    let signer_seeds: &[&[&[u8]]] = &[&seed_bytes];
    settlement::invoke_transfer_checked_signed(
        &accounts[trade_accounts::OUTPUT_TOKEN_PROGRAM],
        output_vault,
        &accounts[trade_accounts::OUTPUT_MINT],
        &accounts[trade_accounts::TRADER_OUTPUT],
        state_acc,
        transfer_amount,
        &accounts[trade_accounts::LEN + 1..],
        signer_seeds,
    )?;
    store_market(state_acc, state)?;
    msg!("strategy-captain-hook: swap settled; output sent and rake accrued");
    Ok(())
}

fn process_swap(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    req: &SwapRequest,
) -> ProgramResult {
    if req.trade.mode != TradeMode::ExactIn {
        return Err(CaptainHookError::ExactOutUnsupported.into());
    }
    if accounts.len() < trade_accounts::LEN {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let state_acc = &accounts[trade_accounts::MARKET_STATE];
    let mut state = load_market(state_acc, program_id)?;
    let signer = &accounts[trade_accounts::MARKET_SIGNER];
    if !signer.is_signer || signer.key.to_bytes() != state.market_signer {
        return Err(CaptainHookError::InvalidMarketSigner.into());
    }
    let extra = parse_extra(&req.trade.extra)?;
    match extra.action {
        TRADE_OP => execute_token_swap(program_id, accounts, req, state_acc, &mut state, extra),
        PLACE_BID_OP => {
            let now_ts = clock_timestamp(accounts)?;
            let bidder = req
                .trade
                .trader
                .ok_or(CaptainHookError::BadTradeRequest)?;
            let result = place_hook_bid(
                &state.params,
                &state.auction,
                bidder,
                extra.bid_amount,
                now_ts,
            )?;
            state.auction = result.auction;
            store_market(state_acc, &state)?;
            Ok(())
        }
        SETTLE_AUCTION_OP => {
            let now_ts = clock_timestamp(accounts)?;
            state.auction = settle_hook_auction(&state.auction, now_ts)?;
            store_market(state_acc, &state)?;
            Ok(())
        }
        START_AUCTION_OP => {
            let now_ts = clock_timestamp(accounts)?;
            let args = parse_start_auction_args(&req.trade.extra)?;
            state.auction = start_hook_auction(&state.auction, &args, now_ts)?;
            store_market(state_acc, &state)?;
            Ok(())
        }
        _ => Err(CaptainHookError::BadTradeRequest.into()),
    }
}

fn process_claim_stacc_rake(program_id: &Pubkey, accounts: &[AccountInfo]) -> ProgramResult {
    if accounts.len() < claim_accounts::LEN {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let state_acc = &accounts[claim_accounts::MARKET_STATE];
    let mut state = load_market(state_acc, program_id)?;
    let vault = &accounts[claim_accounts::TOKEN_VAULT];
    let rake_ata = &accounts[claim_accounts::RAKE_ATA];
    let mint = &accounts[claim_accounts::TOKEN_MINT];
    let token_program = &accounts[claim_accounts::TOKEN_PROGRAM];
    if vault.key.to_bytes() != state.params.token_vault
        || mint.key.to_bytes() != state.params.token_mint
    {
        return Err(CaptainHookError::InvalidMarketState.into());
    }
    let (expected_ata, _) = Pubkey::find_program_address(
        &[
            STACC_FEE_RECIPIENT.as_ref(),
            token_program.key.as_ref(),
            mint.key.as_ref(),
        ],
        &ASSOCIATED_TOKEN_PROGRAM_ID,
    );
    if rake_ata.key != &expected_ata {
        return Err(CaptainHookError::InvalidMarketState.into());
    }
    {
        let data = rake_ata.try_borrow_data()?;
        if data.len() < settlement::TOKEN_ACCOUNT_MIN_LEN {
            return Err(ProgramError::InvalidAccountData);
        }
        if settlement::read_token_mint(&data)? != state.params.token_mint
            || settlement::read_token_owner(&data)? != STACC_FEE_RECIPIENT.to_bytes()
        {
            return Err(CaptainHookError::InvalidMarketState.into());
        }
    }
    {
        let data = vault.try_borrow_data()?;
        if data.len() < settlement::TOKEN_ACCOUNT_MIN_LEN {
            return Err(ProgramError::InvalidAccountData);
        }
        if settlement::read_token_mint(&data)? != state.params.token_mint
            || settlement::read_token_owner(&data)? != state_acc.key.to_bytes()
        {
            return Err(CaptainHookError::InvalidMarketState.into());
        }
    }
    let mut ledger = state.rake;
    let payout = ledger.take_claimable()?;
    if payout == 0 {
        return Ok(());
    }
    let vault_balance = {
        let data = vault.try_borrow_data()?;
        settlement::read_token_amount(&data)?
    };
    if vault_balance < payout {
        return Err(ProgramError::InsufficientFunds);
    }
    // Checks-effects-interactions: persist the claimed ledger before paying out rake.
    state.rake = ledger;
    store_market(state_acc, &state)?;
    let digest = state.params.digest()?;
    let bump_seed = [state.bump];
    let seed_bytes = market_seed_bytes(&digest, &bump_seed);
    let signer_seeds: &[&[&[u8]]] = &[&seed_bytes];
    settlement::invoke_transfer_checked_signed(
        token_program,
        vault,
        mint,
        rake_ata,
        state_acc,
        payout,
        &accounts[claim_accounts::LEN..],
        signer_seeds,
    )?;
    msg!("strategy-captain-hook: paid accrued stacc rake to recipient ATA");
    Ok(())
}

pub fn process_instruction(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    instruction_data: &[u8],
) -> ProgramResult {
    let disc_slice = instruction_data
        .get(..8)
        .ok_or(ProgramError::InvalidInstructionData)?;
    let disc: [u8; 8] = disc_slice
        .try_into()
        .map_err(|_| ProgramError::InvalidInstructionData)?;
    match disc {
        psi::discriminator::INIT_MARKET => {
            process_init_market(program_id, accounts, instruction_data)
        }
        psi::discriminator::MARKET_INFO => {
            if accounts.len() < info_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let state = load_market(&accounts[info_accounts::MARKET_STATE], program_id)?;
            let info = MarketInfo {
                mints: vec![state.params.quote_mint, state.params.token_mint],
                vaults: vec![state.params.quote_vault, state.params.token_vault],
                supports_exact_out: false,
            };
            set_return_data(&psi::encode_market_info(&info, Some(0)));
            Ok(())
        }
        psi::discriminator::RESOLVE_ACCOUNTS => {
            let req = psi::parse_instruction::<ResolveRequest>(disc, instruction_data)
                .ok_or(CaptainHookError::BadTradeRequest)?;
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let state = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            validate_direction(req.trade.input_index, req.trade.output_index)?;
            let out_vault = if req.trade.output_index == 0 {
                state.params.quote_vault
            } else {
                state.params.token_vault
            };
            let clock = Pubkey::from_str_const(CLOCK_SYSVAR_ID).to_bytes();
            let res = ResolveResult {
                accounts: vec![
                    AccountRef {
                        address: out_vault,
                        writable: true,
                    },
                    AccountRef {
                        address: state.params.transfer_hook_program,
                        writable: false,
                    },
                    AccountRef {
                        address: state.params.whirlpool,
                        writable: false,
                    },
                    AccountRef {
                        address: clock,
                        writable: false,
                    },
                ],
                complete: true,
            };
            let enc = borsh::to_vec(&res).map_err(|_| CaptainHookError::BadTradeRequest)?;
            set_return_data(&enc);
            Ok(())
        }
        psi::discriminator::QUOTE => {
            let req = psi::parse_instruction::<TradeRequest>(disc, instruction_data)
                .ok_or(CaptainHookError::BadTradeRequest)?;
            if req.mode != TradeMode::ExactIn {
                return Err(CaptainHookError::ExactOutUnsupported.into());
            }
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let state = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            let extra = parse_extra(&req.extra)?;
            if extra.action != TRADE_OP {
                return Err(CaptainHookError::BadTradeRequest.into());
            }
            validate_direction(req.input_index, req.output_index)?;
            let pre_existing = resolve_pre_existing_balance(
                accounts,
                extra.pre_existing_balance,
                req.input_index,
                req.output_index,
                req.amount,
                false,
            );
            check_holder_gate(pre_existing, state.params.holder_gate_min_balance)?;
            let outcome = quote_trade(&state, req.input_index, req.output_index, req.amount)?;
            // Rule 1: on buys pipeline_swap rakes the token output, so pipeline_quote
            // returns the exact post-rake net. On sells the conserved rake is withheld
            // from the credited token input inside the vault, so the trader receives
            // the full quoted output.
            let amount_out = if req.output_index == 1 {
                let (net_out, _rake) =
                    stacc_rake::split_stacc_rake(outcome.amount_out);
                net_out
            } else {
                outcome.amount_out
            };
            let enc = borsh::to_vec(&QuoteResult {
                amount_in: outcome.amount_in,
                amount_out,
            })
            .map_err(|_| CaptainHookError::BadTradeRequest)?;
            set_return_data(&enc);
            Ok(())
        }
        psi::discriminator::SWAP => {
            let req = psi::parse_instruction::<SwapRequest>(disc, instruction_data)
                .ok_or(CaptainHookError::BadTradeRequest)?;
            process_swap(program_id, accounts, &req)
        }
        settlement::CLAIM_STACC_RAKE_DISC => process_claim_stacc_rake(program_id, accounts),
        _ => Err(ProgramError::InvalidInstructionData),
    }
}

#[cfg(not(feature = "no-entrypoint"))]
entrypoint!(process_instruction);

#[cfg(test)]
mod tests {
    use super::*;
    use solana_sysvar::clock::Clock;
    use solana_sysvar::program_stubs::{set_syscall_stubs, SyscallStubs};
    use std::sync::OnceLock;

    struct TestSyscallStubs;

    impl SyscallStubs for TestSyscallStubs {
        fn sol_get_rent_sysvar(&self, var_addr: *mut u8) -> u64 {
            let rent = Rent::default();
            // SAFETY: the runtime passes a pointer to a writable, aligned Rent buffer.
            unsafe {
                (var_addr as *mut Rent).write(rent);
            }
            0
        }

        fn sol_get_clock_sysvar(&self, var_addr: *mut u8) -> u64 {
            let clock = Clock::default();
            // SAFETY: the runtime passes a pointer to a writable, aligned Clock buffer.
            unsafe {
                (var_addr as *mut Clock).write(clock);
            }
            0
        }
    }

    fn ensure_syscall_stubs() {
        static INIT: OnceLock<()> = OnceLock::new();
        INIT.get_or_init(|| {
            let _ = set_syscall_stubs(Box::new(TestSyscallStubs));
        });
    }

    fn sample_params() -> CaptainHookInitParams {
        CaptainHookInitParams {
            quote_mint: psi::NATIVE_MINT,
            token_mint: Pubkey::from_str_const(THOOOK_MINT_ID).to_bytes(),
            quote_vault: [3u8; 32],
            token_vault: [4u8; 32],
            whirlpool: Pubkey::from_str_const(WHIRLPOOL_ID).to_bytes(),
            transfer_hook_program: Pubkey::from_str_const(TRANSFER_HOOK_PROGRAM_ID).to_bytes(),
            reserve_quote: 1_000_000_000,
            reserve_token: 1_000_000_000,
            hook_buy_tax_bps: 500,
            hook_sell_tax_bps: 300,
            holder_gate_min_balance: 1_000,
            min_bid_increment_bps: 500,
            extend_window_secs: 30,
            extend_secs: 60,
            auction_reserve_price: 10_000,
        }
    }

    fn sample_state() -> CaptainHookMarketState {
        let params = sample_params();
        CaptainHookMarketState {
            magic: MARKET_MAGIC,
            market_signer: [7u8; 32],
            bump: 255,
            reserve_quote: params.reserve_quote,
            reserve_token: params.reserve_token,
            total_volume_quote: 0,
            total_hook_tax_token: 0,
            swap_count: 0,
            auction: HookAuction {
                hook_id: 0,
                seller: [0u8; 32],
                reserve_price: params.auction_reserve_price,
                highest_bidder: [0u8; 32],
                highest_bid: 0,
                start_ts: 0,
                end_ts: 0,
                bid_count: 0,
                active: false,
                settled: false,
            },
            params,
            rake: settlement::RakeLedger::default(),
        }
    }

    fn active_auction() -> HookAuction {
        HookAuction {
            hook_id: 77,
            seller: [2u8; 32],
            reserve_price: 10_000,
            highest_bidder: [0u8; 32],
            highest_bid: 0,
            start_ts: 500,
            end_ts: 1_000,
            bid_count: 0,
            active: true,
            settled: false,
        }
    }

    fn token_account_data(mint: [u8; 32], owner: [u8; 32], amount: u64) -> Vec<u8> {
        let mut data = vec![0u8; settlement::TOKEN_ACCOUNT_MIN_LEN];
        data[0..32].copy_from_slice(&mint);
        data[32..64].copy_from_slice(&owner);
        data[64..72].copy_from_slice(&amount.to_le_bytes());
        data
    }

    fn mint_data(decimals: u8) -> Vec<u8> {
        let mut data = vec![0u8; settlement::MINT_MIN_LEN];
        data[settlement::MINT_DECIMALS_OFFSET] = decimals;
        data
    }

    fn clock_data(unix_timestamp: i64) -> Vec<u8> {
        let mut data = vec![0u8; 40];
        data[32..40].copy_from_slice(&unix_timestamp.to_le_bytes());
        data
    }

    fn run_instruction(
        keys: &[Pubkey],
        owners: &[Pubkey],
        is_signer: &[bool],
        is_writable: &[bool],
        initial_data: &[Vec<u8>],
        program_id: &Pubkey,
        instruction_data: &[u8],
    ) -> (ProgramResult, Vec<Vec<u8>>) {
        let count = keys.len();
        assert_eq!(owners.len(), count);
        assert_eq!(is_signer.len(), count);
        assert_eq!(is_writable.len(), count);
        assert_eq!(initial_data.len(), count);
        let mut buffers = initial_data.to_vec();
        let mut lamports = vec![1_000_000_000u64; count];
        let mut lamport_iter = lamports.iter_mut();
        let mut buffer_iter = buffers.iter_mut();
        let mut infos: Vec<AccountInfo> = Vec::with_capacity(count);
        for index in 0..count {
            let lamport = lamport_iter.next().expect("lamport slot");
            let buffer = buffer_iter.next().expect("buffer slot");
            infos.push(AccountInfo::new(
                &keys[index],
                is_signer[index],
                is_writable[index],
                lamport,
                buffer.as_mut_slice(),
                &owners[index],
                false,
            ));
        }
        let result = process_instruction(program_id, &infos, instruction_data);
        let out = infos
            .iter()
            .map(|account| account.data.borrow().to_vec())
            .collect();
        (result, out)
    }

    fn error_code(result: ProgramResult) -> Option<u32> {
        match result {
            Err(ProgramError::Custom(code)) => Some(code),
            _ => None,
        }
    }

    #[test]
    fn holder_gate_allows_at_or_above_threshold_and_denies_below() {
        assert_eq!(check_holder_gate(0, 0), Ok(()));
        assert_eq!(check_holder_gate(999, 1_000), Err(CaptainHookError::HolderGateDenied));
        assert_eq!(check_holder_gate(1_000, 1_000), Ok(()));
        assert_eq!(check_holder_gate(10_001, 1_000), Ok(()));
        assert_eq!(check_holder_gate(u64::MAX, 1_000), Ok(()));
    }

    #[test]
    fn hook_tax_net_quote_for_buy_and_sell() {
        let state = sample_state();
        let buy = quote_buy(&state, 100_000_000).expect("buy quote");
        assert_eq!(buy.gross_in, 100_000_000);
        assert_eq!(buy.amount_in, 100_000_000);
        assert_eq!(buy.gross_out, 90_909_090);
        assert_eq!(buy.output_hook_tax, 4_545_455);
        assert_eq!(buy.amount_out, 86_363_635);
        assert_eq!(buy.input_hook_tax, 0);
        assert_eq!(buy.amount_out + buy.output_hook_tax, buy.gross_out);
        assert_eq!(buy.next_reserve_quote, 1_100_000_000);
        assert_eq!(buy.next_reserve_token, 909_090_910);
        assert_eq!(buy.hook_tax_total(), 4_545_455);

        let sell = quote_sell(&state, 100_000_000).expect("sell quote");
        assert_eq!(sell.gross_in, 100_000_000);
        assert_eq!(sell.input_hook_tax, 3_000_000);
        assert_eq!(sell.amount_in, 97_000_000);
        assert_eq!(sell.amount_out, 88_422_971);
        assert_eq!(sell.gross_out, 88_422_971);
        assert_eq!(sell.output_hook_tax, 0);
        assert_eq!(sell.next_reserve_token, 1_097_000_000);
        assert_eq!(sell.next_reserve_quote, 911_577_029);
        assert_eq!(sell.hook_tax_total(), 3_000_000);

        // Direction dispatch and shared quote source agree exactly.
        assert_eq!(quote_trade(&state, 0, 1, 100_000_000), Ok(buy));
        assert_eq!(quote_trade(&state, 1, 0, 100_000_000), Ok(sell));
        assert_eq!(quote_swap_net(&state, 1, 0, 97_000_000), Ok(SwapQuoteOutcome {
            gross_in: 97_000_000,
            input_hook_tax: 0,
            ..sell
        }));
        assert_eq!(quote_trade(&state, 1, 1, 1), Err(CaptainHookError::InvalidDirection));
        assert_eq!(quote_buy(&state, 0), Err(CaptainHookError::ZeroAmount));

        // A buy followed immediately by a sell never returns more quote than started.
        let mut after_buy = state.clone();
        after_buy.reserve_quote = buy.next_reserve_quote;
        after_buy.reserve_token = buy.next_reserve_token;
        let round_trip = quote_sell(&after_buy, buy.amount_out).expect("round trip");
        assert!(round_trip.amount_out < 100_000_000);
    }

    #[test]
    fn anti_snipe_auction_extension_and_min_bid_increment() {
        let params = sample_params();
        let auction = active_auction();
        assert_eq!(minimum_next_bid(&params, &auction), Ok(10_000));

        let late = place_hook_bid(&params, &auction, [8u8; 32], 10_000, 980)
            .expect("late bid accepted");
        assert_eq!(late.outcome.bid, 10_000);
        assert_eq!(late.outcome.previous_bid, 0);
        assert_eq!(late.outcome.min_next_bid, 10_500);
        assert!(late.outcome.extended);
        assert_eq!(late.outcome.new_end_ts, 1_060);
        assert_eq!(late.auction.end_ts, 1_060);
        assert_eq!(late.auction.highest_bidder, [8u8; 32]);
        assert_eq!(late.auction.bid_count, 1);

        let early = place_hook_bid(&params, &late.auction, [9u8; 32], 10_500, 900)
            .expect("exact increment accepted");
        assert_eq!(early.outcome.previous_bid, 10_000);
        assert_eq!(early.outcome.min_next_bid, 11_025);
        assert!(!early.outcome.extended);
        assert_eq!(early.outcome.new_end_ts, 1_060);

        let mut with_bid = auction.clone();
        with_bid.highest_bid = 10_000;
        with_bid.highest_bidder = [8u8; 32];
        assert_eq!(
            place_hook_bid(&params, &with_bid, [9u8; 32], 10_499, 900),
            Err(CaptainHookError::BidBelowMinIncrement)
        );
        assert_eq!(
            place_hook_bid(&params, &with_bid, [9u8; 32], 10_000, 1_000),
            Err(CaptainHookError::AuctionEnded)
        );
        assert_eq!(
            place_hook_bid(&params, &with_bid, [9u8; 32], 10_000, 900),
            Err(CaptainHookError::BidBelowMinIncrement)
        );
        let mut inactive = auction.clone();
        inactive.active = false;
        assert_eq!(
            place_hook_bid(&params, &inactive, [8u8; 32], 10_000, 900),
            Err(CaptainHookError::AuctionInactive)
        );
        let mut settled = auction.clone();
        settled.settled = true;
        assert_eq!(
            place_hook_bid(&params, &settled, [8u8; 32], 10_000, 900),
            Err(CaptainHookError::AuctionAlreadySettled)
        );

        assert_eq!(
            settle_hook_auction(&auction, 999),
            Err(CaptainHookError::AuctionNotEnded)
        );
        let settled_ok = settle_hook_auction(&auction, 1_000).expect("settle");
        assert!(!settled_ok.active);
        assert!(settled_ok.settled);

        let args = StartAuctionArgs {
            hook_id: 5,
            seller: [3u8; 32],
            reserve_price: 20_000,
            duration_secs: 120,
        };
        let started = start_hook_auction(&settled_ok, &args, 2_000).expect("start");
        assert!(started.active);
        assert_eq!(started.end_ts, 2_120);
        assert_eq!(started.hook_id, 5);
        assert_eq!(
            start_hook_auction(&auction, &args, 900),
            Err(CaptainHookError::AuctionAlreadyActive)
        );
    }

    #[test]
    fn invalid_params_pin_checks_reject_wrong_mint_or_program() {
        let mut params = sample_params();
        assert_eq!(params.validate(), Ok(()));
        params.token_mint = [1u8; 32];
        assert_eq!(params.validate(), Err(CaptainHookError::WrongProgramOrMintPin));
        let mut params = sample_params();
        params.transfer_hook_program = [2u8; 32];
        assert_eq!(params.validate(), Err(CaptainHookError::WrongProgramOrMintPin));
        let mut params = sample_params();
        params.whirlpool = [3u8; 32];
        assert_eq!(params.validate(), Err(CaptainHookError::WrongProgramOrMintPin));
        let mut params = sample_params();
        params.hook_buy_tax_bps = 10_000;
        assert_eq!(params.validate(), Err(CaptainHookError::WrongProgramOrMintPin));
        let mut params = sample_params();
        params.extend_secs = 0;
        assert_eq!(params.validate(), Err(CaptainHookError::WrongProgramOrMintPin));
    }

    #[test]
    fn init_market_creates_pda_and_validates_pda_owned_vaults() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([42u8; 32]);
        let params = sample_params();
        let (state_key, bump) = market_pda(&program_id, &params).expect("pda");
        let signer_key = pipeline_market_signer(&program_id, &state_key);
        let system_key = Pubkey::new_from_array(settlement::SYSTEM_PROGRAM_ID);
        let payer_key = Pubkey::new_from_array([5u8; 32]);
        let quote_vault_key = Pubkey::new_from_array(params.quote_vault);
        let token_vault_key = Pubkey::new_from_array(params.token_vault);
        let raw_params = borsh::to_vec(&params).expect("params bytes");
        let ix = psi::instruction_data(psi::discriminator::INIT_MARKET, &raw_params);
        let keys = vec![
            signer_key,
            state_key,
            payer_key,
            system_key,
            quote_vault_key,
            token_vault_key,
        ];
        let owners = vec![system_key; 6];
        let signers = vec![true, false, true, false, false, false];
        let writable = vec![false, true, true, false, true, true];
        let data = vec![
            vec![],
            vec![0u8; 4096],
            vec![],
            vec![],
            token_account_data(params.quote_mint, state_key.to_bytes(), 500_000),
            token_account_data(params.token_mint, state_key.to_bytes(), 5_000_000),
        ];
        let (result, out) = run_instruction(
            &keys, &owners, &signers, &writable, &data, &program_id, &ix,
        );
        assert_eq!(result, Ok(()));
        let mut slice = out[1].as_slice();
        let state = CaptainHookMarketState::deserialize(&mut slice).expect("state");
        assert_eq!(state.magic, MARKET_MAGIC);
        assert_eq!(state.market_signer, signer_key.to_bytes());
        assert_eq!(state.bump, bump);
        assert_eq!(state.params, params);
        assert_eq!(state.reserve_quote, 500_000);
        assert_eq!(state.reserve_token, 5_000_000);
        assert_eq!(state.rake, settlement::RakeLedger::default());
        assert_eq!(state.auction.reserve_price, params.auction_reserve_price);
        assert!(!state.auction.active);

        // A vault whose token authority is not the market_state PDA is rejected.
        let mut bad_data = data.clone();
        bad_data[4] = token_account_data(params.quote_mint, [99u8; 32], 500_000);
        let (bad_result, _) = run_instruction(
            &keys, &owners, &signers, &writable, &bad_data, &program_id, &ix,
        );
        assert_eq!(bad_result, Err(CaptainHookError::InvalidMarketState.into()));

        // A vault whose mint is not the configured mint is rejected.
        let mut bad_mint = data.clone();
        bad_mint[5] = token_account_data(params.quote_mint, state_key.to_bytes(), 5_000_000);
        let (bad_mint_result, _) = run_instruction(
            &keys, &owners, &signers, &writable, &bad_mint, &program_id, &ix,
        );
        assert_eq!(bad_mint_result, Err(CaptainHookError::InvalidMarketState.into()));

        // Wrong signer key is rejected even when marked as a signer.
        let mut bad_keys = keys.clone();
        bad_keys[0] = Pubkey::new_from_array([98u8; 32]);
        let (bad_signer_result, _) = run_instruction(
            &bad_keys, &owners, &signers, &writable, &data, &program_id, &ix,
        );
        assert_eq!(
            error_code(bad_signer_result),
            Some(CaptainHookError::InvalidMarketSigner as u32)
        );
    }

    fn swap_fixture(
        program_id: &Pubkey,
        params: &CaptainHookInitParams,
        state: &CaptainHookMarketState,
        vault_balance: u64,
    ) -> (
        Vec<Pubkey>,
        Vec<Pubkey>,
        Vec<bool>,
        Vec<bool>,
        Vec<Vec<u8>>,
    ) {
        let (state_key, _) = market_pda(program_id, params).expect("pda");
        let signer_key = pipeline_market_signer(program_id, &state_key);
        let system_key = Pubkey::new_from_array(settlement::SYSTEM_PROGRAM_ID);
        let token_program = Pubkey::new_from_array([13u8; 32]);
        let trader = Pubkey::new_from_array([9u8; 32]);
        let trader_input = Pubkey::new_from_array([10u8; 32]);
        let trader_output = Pubkey::new_from_array([11u8; 32]);
        let input_vault = Pubkey::new_from_array(params.quote_vault);
        let output_vault = Pubkey::new_from_array(params.token_vault);
        let quote_mint_key = Pubkey::new_from_array(params.quote_mint);
        let token_mint_key = Pubkey::new_from_array(params.token_mint);
        let hook_program = Pubkey::new_from_array(params.transfer_hook_program);
        let keys = vec![
            signer_key,
            state_key,
            trader,
            trader_input,
            trader_output,
            input_vault,
            quote_mint_key,
            token_mint_key,
            token_program,
            token_program,
            output_vault,
            hook_program,
        ];
        let owners = vec![
            system_key,
            *program_id,
            system_key,
            token_program,
            token_program,
            token_program,
            token_program,
            token_program,
            system_key,
            system_key,
            token_program,
            system_key,
        ];
        let signers = vec![
            true, false, false, false, false, false, false, false, false, false, false, false,
        ];
        let writable = vec![
            false, true, false, true, true, true, false, false, false, false, true, false,
        ];
        let state_data = borsh::to_vec(state).expect("state bytes");
        let data = vec![
            vec![],
            state_data,
            vec![],
            token_account_data(params.token_mint, trader.to_bytes(), 1_000_000),
            token_account_data(params.token_mint, trader.to_bytes(), 5_000),
            token_account_data(params.quote_mint, state_key.to_bytes(), vault_balance),
            mint_data(6),
            mint_data(6),
            vec![],
            vec![],
            token_account_data(params.token_mint, state_key.to_bytes(), 1_000_000_000),
            vec![],
        ];
        (keys, owners, signers, writable, data)
    }

    #[test]
    fn swap_buy_reads_real_vault_accrues_rake_and_updates_reserves() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([42u8; 32]);
        let params = sample_params();
        let mut state = sample_state();
        let (state_key, bump) = market_pda(&program_id, &params).expect("pda");
        let signer_key = pipeline_market_signer(&program_id, &state_key);
        state.market_signer = signer_key.to_bytes();
        state.bump = bump;
        // Recorded quote reserve = 1_000_000_000; vault holds reserve + 100_000_000 sent.
        let (keys, owners, signers, writable, data) =
            swap_fixture(&program_id, &params, &state, 1_100_000_000);
        let request = SwapRequest {
            trade: TradeRequest {
                mode: TradeMode::ExactIn,
                input_index: 0,
                output_index: 1,
                amount: 100_000_000,
                trader: Some([7u8; 32]),
                extra: vec![],
            },
            amount_sent: 100_000_000,
            min_amount_out: 1,
        };
        let ix = psi::instruction_data(psi::discriminator::SWAP, &request);
        let (result, out) = run_instruction(
            &keys, &owners, &signers, &writable, &data, &program_id, &ix,
        );
        assert_eq!(result, Ok(()));
        let mut slice = out[trade_accounts::MARKET_STATE].as_slice();
        let after = CaptainHookMarketState::deserialize(&mut slice).expect("state");
        assert_eq!(after.reserve_quote, 1_100_000_000);
        assert_eq!(after.reserve_token, 909_090_910);
        assert_eq!(after.total_hook_tax_token, 4_545_455);
        assert_eq!(after.total_volume_quote, 100_000_000);
        assert_eq!(after.swap_count, 1);
        // Rake is 10 bps of the quoted output amount (86_363_635) = 86_363.
        assert_eq!(after.rake.accrued_total, 86_363);
        assert_eq!(after.rake.pending, 86_363);
        assert_eq!(after.rake.paid_total, 0);
        assert_eq!(
            after.rake.paid_total + after.rake.pending,
            after.rake.accrued_total
        );
        // Rule 1: swap quote math matches pipeline_quote for the same input.
        let quoted = quote_buy(&state, 100_000_000).expect("quote");
        assert_eq!(quoted.amount_out, 86_363_635);
        assert_eq!(
            quoted.next_reserve_quote,
            after.reserve_quote
        );
        assert_eq!(
            quoted.next_reserve_token,
            after.reserve_token
        );

        // Non-signer at index 0 is rejected even with the right key.
        let mut bad_signers = signers.clone();
        bad_signers[0] = false;
        let (bad_signer_result, _) = run_instruction(
            &keys, &owners, &bad_signers, &writable, &data, &program_id, &ix,
        );
        assert_eq!(
            error_code(bad_signer_result),
            Some(CaptainHookError::InvalidMarketSigner as u32)
        );

        // Wrong market signer key is rejected even when marked as a signer.
        let mut bad_keys = keys.clone();
        bad_keys[0] = Pubkey::new_from_array([99u8; 32]);
        let (bad_key_result, _) = run_instruction(
            &bad_keys, &owners, &signers, &writable, &data, &program_id, &ix,
        );
        assert_eq!(
            error_code(bad_key_result),
            Some(CaptainHookError::InvalidMarketSigner as u32)
        );

        // Slippage below quoted net output is refused.
        let mut high_min = request.clone();
        high_min.min_amount_out = 86_363_636;
        let ix_high = psi::instruction_data(psi::discriminator::SWAP, &high_min);
        let (slippage_result, _) = run_instruction(
            &keys, &owners, &signers, &writable, &data, &program_id, &ix_high,
        );
        assert_eq!(
            error_code(slippage_result),
            Some(CaptainHookError::SlippageExceeded as u32)
        );

        // Holder gate denies a pre-existing balance below the threshold.
        let mut low_holder_data = data.clone();
        low_holder_data[4] = token_account_data(params.token_mint, keys[2].to_bytes(), 999);
        let (denied_result, _) = run_instruction(
            &keys, &owners, &signers, &writable, &low_holder_data, &program_id, &ix,
        );
        assert_eq!(
            error_code(denied_result),
            Some(CaptainHookError::HolderGateDenied as u32)
        );
    }

    #[test]
    fn swap_donation_beyond_amount_sent_is_not_credited() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([42u8; 32]);
        let params = sample_params();
        let mut state = sample_state();
        let (state_key, bump) = market_pda(&program_id, &params).expect("pda");
        let signer_key = pipeline_market_signer(&program_id, &state_key);
        state.market_signer = signer_key.to_bytes();
        state.bump = bump;
        // 1_000_000_000 reserve + 100_000_000 sent + 777_777 donated directly.
        let (keys, owners, signers, writable, data) =
            swap_fixture(&program_id, &params, &state, 1_100_777_777);
        let request = SwapRequest {
            trade: TradeRequest {
                mode: TradeMode::ExactIn,
                input_index: 0,
                output_index: 1,
                amount: 100_000_000,
                trader: Some([7u8; 32]),
                extra: vec![],
            },
            amount_sent: 100_000_000,
            min_amount_out: 1,
        };
        let ix = psi::instruction_data(psi::discriminator::SWAP, &request);
        let (result, out) = run_instruction(
            &keys, &owners, &signers, &writable, &data, &program_id, &ix,
        );
        assert_eq!(result, Ok(()));
        let mut slice = out[trade_accounts::MARKET_STATE].as_slice();
        let after = CaptainHookMarketState::deserialize(&mut slice).expect("state");
        assert_eq!(after.total_volume_quote, 100_000_000);
        assert_eq!(after.reserve_quote, 1_100_000_000);
        assert_eq!(after.rake.pending, 86_363);
    }

    #[test]
    fn swap_sell_reduces_quote_reserve_and_accrues_token_rake() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([42u8; 32]);
        let params = sample_params();
        let mut state = sample_state();
        let (state_key, bump) = market_pda(&program_id, &params).expect("pda");
        let signer_key = pipeline_market_signer(&program_id, &state_key);
        state.market_signer = signer_key.to_bytes();
        state.bump = bump;
        let token_program = Pubkey::new_from_array([13u8; 32]);
        let system_key = Pubkey::new_from_array(settlement::SYSTEM_PROGRAM_ID);
        let trader = Pubkey::new_from_array([9u8; 32]);
        // Vault-level credited = 97_000_000 (after 300 bps input hook tax on 100_000_000).
        let input_vault_key = Pubkey::new_from_array(params.token_vault);
        let output_vault_key = Pubkey::new_from_array(params.quote_vault);
        let token_mint_key = Pubkey::new_from_array(params.token_mint);
        let quote_mint_key = Pubkey::new_from_array(params.quote_mint);
        let hook_program = Pubkey::new_from_array(params.transfer_hook_program);
        let keys = vec![
            signer_key,
            state_key,
            trader,
            Pubkey::new_from_array([10u8; 32]),
            Pubkey::new_from_array([11u8; 32]),
            input_vault_key,
            token_mint_key,
            quote_mint_key,
            token_program,
            token_program,
            output_vault_key,
            hook_program,
        ];
        let owners = vec![
            system_key,
            program_id,
            system_key,
            token_program,
            token_program,
            token_program,
            token_program,
            token_program,
            system_key,
            system_key,
            token_program,
            system_key,
        ];
        let signers = vec![
            true, false, false, false, false, false, false, false, false, false, false, false,
        ];
        let writable = vec![
            false, true, false, true, true, true, false, false, false, false, true, false,
        ];
        // Token vault holds reserve 1_000_000_000 plus credited 97_000_000.
        let data = vec![
            vec![],
            borsh::to_vec(&state).expect("state bytes"),
            vec![],
            token_account_data(params.token_mint, trader.to_bytes(), 2_000_000),
            token_account_data(params.quote_mint, trader.to_bytes(), 0),
            token_account_data(params.token_mint, state_key.to_bytes(), 1_097_000_000),
            mint_data(6),
            mint_data(6),
            vec![],
            vec![],
            token_account_data(params.quote_mint, state_key.to_bytes(), 1_000_000_000),
            vec![],
        ];
        let request = SwapRequest {
            trade: TradeRequest {
                mode: TradeMode::ExactIn,
                input_index: 1,
                output_index: 0,
                amount: 100_000_000,
                trader: Some([7u8; 32]),
                extra: vec![],
            },
            amount_sent: 100_000_000,
            min_amount_out: 1,
        };
        let ix = psi::instruction_data(psi::discriminator::SWAP, &request);
        let (result, out) = run_instruction(
            &keys, &owners, &signers, &writable, &data, &program_id, &ix,
        );
        assert_eq!(result, Ok(()));
        let mut slice = out[trade_accounts::MARKET_STATE].as_slice();
        let after = CaptainHookMarketState::deserialize(&mut slice).expect("state");
        // Quote math applied to vault-level credited 97_000_000.
        let quoted = quote_swap_net(&state, 1, 0, 97_000_000).expect("sell quote");
        assert_eq!(after.reserve_quote, quoted.next_reserve_quote);
        let rake = 97_000_000u64 * 10 / 10_000;
        assert_eq!(after.rake.pending, rake);
        assert_eq!(
            after.reserve_token,
            quoted.next_reserve_token.checked_sub(rake).expect("underflow")
        );
        assert_eq!(after.total_hook_tax_token, 3_000_000);
        assert_eq!(after.swap_count, 1);
    }

    #[test]
    fn claim_stacc_rake_pays_accrued_rake_to_recipient_ata_with_cei() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([42u8; 32]);
        let params = sample_params();
        let (state_key, bump) = market_pda(&program_id, &params).expect("pda");
        let market_signer = pipeline_market_signer(&program_id, &state_key);
        let token_program = Pubkey::new_from_array([6u8; 32]);
        let token_mint = Pubkey::new_from_array(params.token_mint);
        let token_vault = Pubkey::new_from_array(params.token_vault);
        let (rake_ata_key, _) = Pubkey::find_program_address(
            &[
                STACC_FEE_RECIPIENT.as_ref(),
                token_program.as_ref(),
                token_mint.as_ref(),
            ],
            &ASSOCIATED_TOKEN_PROGRAM_ID,
        );
        let state = CaptainHookMarketState {
            magic: MARKET_MAGIC,
            market_signer: market_signer.to_bytes(),
            bump,
            params: params.clone(),
            reserve_quote: 1_000_000_000,
            reserve_token: 4_000_000,
            total_volume_quote: 0,
            total_hook_tax_token: 0,
            swap_count: 0,
            auction: HookAuction {
                hook_id: 0,
                seller: [0u8; 32],
                reserve_price: params.auction_reserve_price,
                highest_bidder: [0u8; 32],
                highest_bid: 0,
                start_ts: 0,
                end_ts: 0,
                bid_count: 0,
                active: false,
                settled: false,
            },
            rake: settlement::RakeLedger {
                accrued_total: 1_000,
                paid_total: 0,
                pending: 1_000,
            },
        };
        let state_bytes = borsh::to_vec(&state).expect("encode state");
        let keys = vec![state_key, token_vault, rake_ata_key, token_mint, token_program];
        let owners = vec![
            program_id,
            token_program,
            token_program,
            token_program,
            program_id,
        ];
        let is_signer = vec![false; 5];
        let is_writable = vec![true, true, true, false, false];
        let data = vec![
            state_bytes.clone(),
            token_account_data(params.token_mint, state_key.to_bytes(), 4_001_000),
            token_account_data(params.token_mint, STACC_FEE_RECIPIENT.to_bytes(), 0),
            mint_data(6),
            vec![],
        ];
        let ix = settlement::CLAIM_STACC_RAKE_DISC.to_vec();
        let (result, out) = run_instruction(
            &keys, &owners, &is_signer, &is_writable, &data, &program_id, &ix,
        );
        assert_eq!(result, Ok(()));
        let mut slice = out[claim_accounts::MARKET_STATE].as_slice();
        let after = CaptainHookMarketState::deserialize(&mut slice).expect("state");
        assert_eq!(after.rake.pending, 0);
        assert_eq!(after.rake.paid_total, 1_000);
        assert_eq!(after.rake.accrued_total, 1_000);
        assert_eq!(
            after.rake.paid_total + after.rake.pending,
            after.rake.accrued_total
        );
        assert_eq!(after.reserve_token, 4_000_000);

        // A recipient-owned mismatch is rejected.
        let mut bad_data = data.clone();
        bad_data[2] = token_account_data(params.token_mint, [77u8; 32], 0);
        let (bad_result, _) = run_instruction(
            &keys, &owners, &is_signer, &is_writable, &bad_data, &program_id, &ix,
        );
        assert_eq!(bad_result, Err(CaptainHookError::InvalidMarketState.into()));

        // A vault with the wrong authority is rejected.
        let mut bad_vault = data;
        bad_vault[1] = token_account_data(params.token_mint, [88u8; 32], 4_001_000);
        let (bad_vault_result, _) = run_instruction(
            &keys, &owners, &is_signer, &is_writable, &bad_vault, &program_id, &ix,
        );
        assert_eq!(bad_vault_result, Err(CaptainHookError::InvalidMarketState.into()));
    }

    #[test]
    fn quote_instruction_enforces_holder_gate_and_honors_extra_override() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([42u8; 32]);
        let params = sample_params();
        let mut state = sample_state();
        let (state_key, bump) = market_pda(&program_id, &params).expect("pda");
        let signer_key = pipeline_market_signer(&program_id, &state_key);
        state.market_signer = signer_key.to_bytes();
        state.bump = bump;
        let system_key = Pubkey::new_from_array(settlement::SYSTEM_PROGRAM_ID);
        let token_program = Pubkey::new_from_array([13u8; 32]);
        let trader = Pubkey::new_from_array([9u8; 32]);
        let keys = vec![
            signer_key,
            state_key,
            trader,
            Pubkey::new_from_array([10u8; 32]),
            Pubkey::new_from_array([11u8; 32]),
            Pubkey::new_from_array(params.quote_vault),
            Pubkey::new_from_array(params.quote_mint),
            Pubkey::new_from_array(params.token_mint),
            token_program,
            token_program,
        ];
        let owners = vec![
            system_key,
            program_id,
            system_key,
            token_program,
            token_program,
            token_program,
            token_program,
            token_program,
            system_key,
            system_key,
        ];
        let signers = vec![false; 10];
        let writable = vec![false; 10];
        let data = vec![
            vec![],
            borsh::to_vec(&state).expect("state bytes"),
            vec![],
            token_account_data(params.token_mint, trader.to_bytes(), 1_000_000),
            token_account_data(params.token_mint, trader.to_bytes(), 999),
            token_account_data(params.quote_mint, state_key.to_bytes(), 1_000_000_000),
            mint_data(6),
            mint_data(6),
            vec![],
            vec![],
        ];
        let request = TradeRequest {
            mode: TradeMode::ExactIn,
            input_index: 0,
            output_index: 1,
            amount: 100_000,
            trader: Some([7u8; 32]),
            extra: vec![],
        };
        let ix = psi::instruction_data(psi::discriminator::QUOTE, &request);
        let (denied, _) = run_instruction(
            &keys, &owners, &signers, &writable, &data, &program_id, &ix,
        );
        assert_eq!(
            error_code(denied),
            Some(CaptainHookError::HolderGateDenied as u32)
        );

        let mut allowed_request = request.clone();
        let mut extra = vec![TRADE_OP];
        extra.extend_from_slice(&1_000u64.to_le_bytes());
        allowed_request.extra = extra;
        let ix_allowed = psi::instruction_data(psi::discriminator::QUOTE, &allowed_request);
        let (allowed, _) = run_instruction(
            &keys, &owners, &signers, &writable, &data, &program_id, &ix_allowed,
        );
        assert_eq!(allowed, Ok(()));

        // Exact out is refused before any state mutation.
        let mut exact_out = request.clone();
        exact_out.mode = TradeMode::ExactOut;
        let ix_exact = psi::instruction_data(psi::discriminator::QUOTE, &exact_out);
        let (exact_result, _) = run_instruction(
            &keys, &owners, &signers, &writable, &data, &program_id, &ix_exact,
        );
        assert_eq!(
            error_code(exact_result),
            Some(CaptainHookError::ExactOutUnsupported as u32)
        );
    }

    #[test]
    fn invalid_state_owner_magic_and_short_data_are_rejected() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([42u8; 32]);
        let params = sample_params();
        let (state_key, _) = market_pda(&program_id, &params).expect("pda");
        let wrong_owner = Pubkey::new_from_array([88u8; 32]);
        let valid_state = borsh::to_vec(&sample_state()).expect("state bytes");
        let keys = vec![state_key];
        let signers = vec![false];
        let writable = vec![true];
        let ix = psi::instruction_data(psi::discriminator::MARKET_INFO, &());

        let owners_wrong = vec![wrong_owner];
        let data_valid = vec![valid_state.clone()];
        let (wrong_owner_result, _) = run_instruction(
            &keys, &owners_wrong, &signers, &writable, &data_valid, &program_id, &ix,
        );
        assert_eq!(
            error_code(wrong_owner_result),
            Some(CaptainHookError::InvalidMarketState as u32)
        );

        let owners_ok = vec![program_id];
        let mut bad_magic = valid_state.clone();
        bad_magic[..8].copy_from_slice(b"BADMAGIC");
        let data_bad_magic = vec![bad_magic];
        let (bad_magic_result, _) = run_instruction(
            &keys, &owners_ok, &signers, &writable, &data_bad_magic, &program_id, &ix,
        );
        assert_eq!(
            error_code(bad_magic_result),
            Some(CaptainHookError::InvalidMarketState as u32)
        );

        let data_short = vec![vec![0u8; 4]];
        let (short_result, _) = run_instruction(
            &keys, &owners_ok, &signers, &writable, &data_short, &program_id, &ix,
        );
        assert_eq!(
            error_code(short_result),
            Some(CaptainHookError::InvalidMarketState as u32)
        );
    }

    #[test]
    fn auction_swap_reads_clock_sysvar_extends_clock_and_persists_bid() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([42u8; 32]);
        let params = sample_params();
        let mut state = sample_state();
        let (state_key, bump) = market_pda(&program_id, &params).expect("pda");
        let signer_key = pipeline_market_signer(&program_id, &state_key);
        state.market_signer = signer_key.to_bytes();
        state.bump = bump;
        state.auction = active_auction();
        state.auction.highest_bid = 10_000;
        let system_key = Pubkey::new_from_array(settlement::SYSTEM_PROGRAM_ID);
        let trader = Pubkey::new_from_array([8u8; 32]);
        let clock_key = Pubkey::from_str_const(CLOCK_SYSVAR_ID);
        let dummy = Pubkey::new_from_array([55u8; 32]);
        let keys = vec![
            signer_key,
            state_key,
            trader,
            dummy,
            dummy,
            dummy,
            dummy,
            dummy,
            dummy,
            dummy,
            clock_key,
        ];
        let owners = vec![
            system_key,
            program_id,
            system_key,
            system_key,
            system_key,
            system_key,
            system_key,
            system_key,
            system_key,
            system_key,
            system_key,
        ];
        let mut signers = vec![false; 11];
        signers[0] = true;
        let mut writable = vec![false; 11];
        writable[1] = true;
        let mut data = vec![vec![0u8; settlement::TOKEN_ACCOUNT_MIN_LEN]; 11];
        data[1] = borsh::to_vec(&state).expect("state bytes");
        data[10] = clock_data(980);
        let mut extra = vec![PLACE_BID_OP];
        extra.extend_from_slice(&10_500u64.to_le_bytes());
        let request = SwapRequest {
            trade: TradeRequest {
                mode: TradeMode::ExactIn,
                input_index: 0,
                output_index: 1,
                amount: 0,
                trader: Some([8u8; 32]),
                extra,
            },
            amount_sent: 0,
            min_amount_out: 0,
        };
        let ix = psi::instruction_data(psi::discriminator::SWAP, &request);
        let (result, out) = run_instruction(
            &keys, &owners, &signers, &writable, &data, &program_id, &ix,
        );
        assert_eq!(result, Ok(()));
        let mut slice = out[1].as_slice();
        let after = CaptainHookMarketState::deserialize(&mut slice).expect("state");
        assert_eq!(after.auction.highest_bid, 10_500);
        assert_eq!(after.auction.highest_bidder, [8u8; 32]);
        assert_eq!(after.auction.end_ts, 1_060);
        assert_eq!(after.auction.bid_count, 1);

        // Without the clock sysvar, an auction bid fails closed.
        let without_clock_keys = keys[..10].to_vec();
        let without_clock_owners = owners[..10].to_vec();
        let without_clock_signers = signers[..10].to_vec();
        let without_clock_writable = writable[..10].to_vec();
        let without_clock_data = data[..10].to_vec();
        let (missing_clock, _) = run_instruction(
            &without_clock_keys,
            &without_clock_owners,
            &without_clock_signers,
            &without_clock_writable,
            &without_clock_data,
            &program_id,
            &ix,
        );
        assert_eq!(
            error_code(missing_clock),
            Some(CaptainHookError::MissingClockSysvar as u32)
        );
    }
}
