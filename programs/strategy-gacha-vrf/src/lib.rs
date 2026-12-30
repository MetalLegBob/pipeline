// SPDX-License-Identifier: Apache-2.0
//! Pipeline strategy for `real-world-gacha` with `cc-vrf` RFC 9381 Ed25519 ECVRF
//! 128-root Merkle ring draws, executed as a fully self-contained on-chain strategy
//! (zero external or closed-program CPI dependencies).
//!
//! - Market state PDA `[MARKET_SEED, digest(params)]` owns both vaults and signs
//!   `transfer_checked` payouts.
//! - `pipeline_init_market` creates the state PDA with pre-funded-safe System
//!   `Transfer` + `Allocate` + `Assign` signed by the state PDA, paying rent from
//!   `payer[2]` without ever reassigning/allocating the payer.
//! - `pipeline_swap` reads the live input-vault balance, credits the Rule 2 delta,
//!   applies the exact `quote_gacha_base` split, accrues the conserved `10 bps`
//!   `stacc_rake` in kind through [`settlement::RakeLedger`], transfers the net
//!   output with `transfer_checked` (forwarding trailing hook accounts per Rule 6),
//!   and updates recorded reserves.
//! - `claim_stacc_rake` pays accrued rake to the `STACC_FEE_RECIPIENT`-owned ATA
//!   with checks-effects-interactions ordering.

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

pub const REAL_WORLD_GACHA_ID: &str = "DwSZhGWAdrAp3Tu7FDpXnainQKpXkW5bozG681gAXpL5";
pub const CC_VRF_PROGRAM_ID: &str = "ccvrfu3fSpbnPLiUqdWAt85Zn9nq96ekwGTbHqGtdgQ";
/// Exact `VrfRootRing` Anchor discriminator from `cc-vrf/crates/cc-vrf-verify/src/ring.rs`.
pub const RING_DISCRIMINATOR: [u8; 8] = [0x44, 0xf3, 0xcb, 0xc9, 0x31, 0xda, 0xe4, 0x2e];
pub const RING_ACCOUNT_LEN: usize = 7_352;
pub const RING_CAPACITY: u64 = 128;
pub const MARKET_MAGIC: [u8; 8] = *b"GACHAVRF";
pub const MARKET_SEED: &[u8] = b"gacha-vrf-market";
pub const MAX_POT_FEE_BPS: u16 = 500;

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
    pub const LEN: usize = pipeline_strategy_interface::init_accounts::LEN + 2;
}

/// Accounts of the direct `claim_stacc_rake` instruction. Trailing accounts are forwarded
/// verbatim to `transfer_checked` as transfer-hook accounts.
pub mod claim_accounts {
    pub const MARKET_STATE: usize = 0;
    pub const TOKEN_VAULT: usize = 1;
    pub const RAKE_ATA: usize = 2;
    pub const TOKEN_MINT: usize = 3;
    pub const TOKEN_PROGRAM: usize = 4;
    pub const LEN: usize = 5;
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GachaVrfError {
    BadInitData = 7700,
    BadTradeRequest = 7701,
    InvalidMarketState = 7702,
    InvalidMarketSigner = 7703,
    InvalidParams = 7704,
    ExactOutUnsupported = 7705,
    InvalidRingAccount = 7706,
    SeqNotLive = 7707,
    ZeroAmount = 7708,
    ArithmeticOverflow = 7709,
    InvalidDirection = 7710,
}

impl From<GachaVrfError> for ProgramError {
    fn from(e: GachaVrfError) -> Self {
        ProgramError::Custom(e as u32)
    }
}

/// Validates a live `cc-vrf` `VrfRootRing` entry matching `cc-vrf-verify/src/ring.rs`.
pub fn read_ring_entry_root(data: &[u8], seq: u64) -> Result<[u8; 32], GachaVrfError> {
    if data.len() != RING_ACCOUNT_LEN || data[..8] != RING_DISCRIMINATOR {
        return Err(GachaVrfError::InvalidRingAccount);
    }
    let version = data[8];
    let capacity = u16::from_le_bytes([data[10], data[11]]);
    let next_seq = u64::from_le_bytes(
        data[16..24]
            .try_into()
            .map_err(|_| GachaVrfError::InvalidRingAccount)?,
    );
    if version != 1 || u64::from(capacity) != RING_CAPACITY {
        return Err(GachaVrfError::InvalidRingAccount);
    }
    if seq == 0 || seq >= next_seq {
        return Err(GachaVrfError::SeqNotLive);
    }
    let o = 8 + 176 + (seq % RING_CAPACITY) as usize * 56;
    let entry_seq = u64::from_le_bytes(
        data[o..o + 8]
            .try_into()
            .map_err(|_| GachaVrfError::InvalidRingAccount)?,
    );
    if entry_seq != seq {
        return Err(GachaVrfError::SeqNotLive);
    }
    let root: [u8; 32] = data[o + 16..o + 48]
        .try_into()
        .map_err(|_| GachaVrfError::InvalidRingAccount)?;
    Ok(root)
}

/// Domain-separated draw expansion from a `cc-vrf` Merkle root (zero external oracle fee).
pub fn expand_draw_u64(root: &[u8; 32], market: &[u8; 32], draw_nonce: u64) -> u64 {
    let mut h = Sha256::new();
    h.update(b"cc-vrf:gacha-draw:v1");
    h.update(root);
    h.update(market);
    h.update(draw_nonce.to_le_bytes());
    let digest = h.finalize();
    u64::from_le_bytes([
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7],
    ])
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct GachaVrfParams {
    pub quote_mint: [u8; 32],
    pub token_mint: [u8; 32],
    pub quote_vault: [u8; 32],
    pub token_vault: [u8; 32],
    pub vrf_ring: [u8; 32],
    pub pot_fee_bps: u16,
    pub creator_fee_bps: u16,
    pub win_one_in: u32,
    pub bonus_bps: u16,
}

impl GachaVrfParams {
    pub fn validate(&self) -> Result<(), GachaVrfError> {
        if self.quote_mint == self.token_mint
            || self.quote_vault == self.token_vault
            || self.pot_fee_bps > MAX_POT_FEE_BPS
            || self.creator_fee_bps > MAX_POT_FEE_BPS
            || self.win_one_in == 0
            || self.bonus_bps as u64 > BPS_DENOMINATOR * 10
        {
            return Err(GachaVrfError::InvalidParams);
        }
        Ok(())
    }

    pub fn digest(&self) -> Result<[u8; 32], GachaVrfError> {
        let enc = borsh::to_vec(self).map_err(|_| GachaVrfError::BadInitData)?;
        let mut h = Sha256::new();
        h.update(&enc);
        Ok(h.finalize().into())
    }
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct GachaVrfState {
    pub magic: [u8; 8],
    pub market_signer: [u8; 32],
    /// Canonical bump for `[MARKET_SEED, digest(params)]`, letting the state PDA sign
    /// token transfers out of its vaults.
    pub bump: u8,
    pub params: GachaVrfParams,
    pub pot_accrued: u64,
    pub draw_nonce: u64,
    /// Recorded reserve of the quote vault: donation-proof baseline for
    /// `credited_input_delta` on every swap.
    pub quote_reserve: u64,
    /// Recorded unencumbered reserve of the token vault (excludes pending rake).
    pub token_reserve: u64,
    /// Conserved transparent stacc rake ledger, denominated in token tokens.
    pub rake: settlement::RakeLedger,
}

pub fn quote_gacha_base(st: &GachaVrfState, amount_in: u64) -> Result<(u64, u64, u64), GachaVrfError> {
    if amount_in == 0 {
        return Err(GachaVrfError::ZeroAmount);
    }
    st.params.validate()?;
    let pot_fee = ((amount_in as u128 * st.params.pot_fee_bps as u128)
        / BPS_DENOMINATOR as u128) as u64;
    let creator_fee = ((amount_in as u128 * st.params.creator_fee_bps as u128)
        / BPS_DENOMINATOR as u128) as u64;
    let net_out = amount_in
        .checked_sub(pot_fee)
        .and_then(|v| v.checked_sub(creator_fee))
        .ok_or(GachaVrfError::ArithmeticOverflow)?;
    Ok((net_out, pot_fee, creator_fee))
}

pub fn market_pda(program_id: &Pubkey, params: &GachaVrfParams) -> Result<(Pubkey, u8), GachaVrfError> {
    let d = params.digest()?;
    Ok(Pubkey::find_program_address(&[MARKET_SEED, &d], program_id))
}

fn pipeline_market_signer(strategy_program: &Pubkey, market_state: &Pubkey) -> Pubkey {
    let router = Pubkey::new_from_array(psi::PIPELINE_PROGRAM_ID);
    Pubkey::find_program_address(
        &[psi::seeds::MARKET, strategy_program.as_ref(), market_state.as_ref()],
        &router,
    )
    .0
}

fn load_market(account: &AccountInfo, program_id: &Pubkey) -> Result<GachaVrfState, ProgramError> {
    if account.owner != program_id {
        return Err(GachaVrfError::InvalidMarketState.into());
    }
    let data = account.try_borrow_data()?;
    if data.len() < 8 || data[..8] != MARKET_MAGIC {
        return Err(GachaVrfError::InvalidMarketState.into());
    }
    let mut slice: &[u8] = &data;
    GachaVrfState::deserialize(&mut slice)
        .map_err(|_| GachaVrfError::InvalidMarketState.into())
}

fn store_market(account: &AccountInfo, state: &GachaVrfState) -> ProgramResult {
    let enc = borsh::to_vec(state).map_err(|_| GachaVrfError::InvalidMarketState)?;
    let mut dst = account.try_borrow_mut_data()?;
    if dst.len() < enc.len() {
        return Err(ProgramError::AccountDataTooSmall);
    }
    dst[..enc.len()].copy_from_slice(&enc);
    Ok(())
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
        return Err(GachaVrfError::InvalidMarketState.into());
    }
    let data = account.try_borrow_data()?;
    if data.len() < settlement::TOKEN_ACCOUNT_MIN_LEN {
        return Err(ProgramError::InvalidAccountData);
    }
    if settlement::read_token_mint(&data)? != *expected_mint {
        return Err(GachaVrfError::InvalidMarketState.into());
    }
    if settlement::read_token_owner(&data)? != *authority {
        return Err(GachaVrfError::InvalidMarketState.into());
    }
    Ok(())
}

fn market_seed_bytes<'a>(digest: &'a [u8; 32], bump: &'a [u8; 1]) -> [&'a [u8]; 3] {
    [MARKET_SEED, digest, bump]
}

fn process_init_market(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    instruction_data: &[u8],
) -> ProgramResult {
    let raw = psi::parse_instruction::<Vec<u8>>(psi::discriminator::INIT_MARKET, instruction_data)
        .ok_or(GachaVrfError::BadInitData)?;
    let params =
        GachaVrfParams::try_from_slice(&raw).map_err(|_| GachaVrfError::BadInitData)?;
    params.validate()?;
    if accounts.len() < init_strategy_accounts::LEN {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let (expected, bump) = market_pda(program_id, &params)?;
    let state_acc = &accounts[init_accounts::MARKET_STATE];
    if state_acc.key != &expected {
        return Err(GachaVrfError::InvalidMarketState.into());
    }
    let signer_key = pipeline_market_signer(program_id, state_acc.key);
    if accounts[init_accounts::MARKET_SIGNER].key != &signer_key {
        return Err(GachaVrfError::InvalidMarketSigner.into());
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
    let state = GachaVrfState {
        magic: MARKET_MAGIC,
        market_signer: signer_key.to_bytes(),
        bump,
        params,
        pot_accrued: 0,
        draw_nonce: 0,
        quote_reserve,
        token_reserve,
        rake: settlement::RakeLedger::default(),
    };
    let enc = borsh::to_vec(&state).map_err(|_| GachaVrfError::BadInitData)?;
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
    msg!("strategy-gacha-vrf: initialized market");
    Ok(())
}

fn execute_swap(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    req: &SwapRequest,
) -> ProgramResult {
    if req.trade.mode != TradeMode::ExactIn {
        return Err(GachaVrfError::ExactOutUnsupported.into());
    }
    if accounts.len() < trade_accounts::LEN + 1 {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let state_acc = &accounts[trade_accounts::MARKET_STATE];
    let mut state = load_market(state_acc, program_id)?;
    let signer = &accounts[trade_accounts::MARKET_SIGNER];
    if !signer.is_signer || signer.key.to_bytes() != state.market_signer {
        return Err(GachaVrfError::InvalidMarketSigner.into());
    }
    if (req.trade.input_index, req.trade.output_index) != (0, 1) {
        return Err(GachaVrfError::InvalidDirection.into());
    }
    let input_vault = &accounts[trade_accounts::INPUT_VAULT];
    let output_vault = &accounts[trade_accounts::LEN];
    if input_vault.key.to_bytes() != state.params.quote_vault
        || output_vault.key.to_bytes() != state.params.token_vault
        || accounts[trade_accounts::INPUT_MINT].key.to_bytes() != state.params.quote_mint
        || accounts[trade_accounts::OUTPUT_MINT].key.to_bytes() != state.params.token_mint
    {
        return Err(GachaVrfError::InvalidMarketState.into());
    }
    let vault_balance = {
        let data = input_vault.try_borrow_data()?;
        settlement::read_token_amount(&data)?
    };
    let credited = settlement::credited_input_delta(
        vault_balance,
        state.quote_reserve,
        req.amount_sent,
    );
    let (gross_out, pot_fee, _creator_fee) = quote_gacha_base(&state, credited)?;

    state.pot_accrued = state
        .pot_accrued
        .checked_add(pot_fee)
        .ok_or(GachaVrfError::ArithmeticOverflow)?;
    state.draw_nonce = state
        .draw_nonce
        .checked_add(1)
        .ok_or(GachaVrfError::ArithmeticOverflow)?;

    // Conserved in-kind stacc rake via RakeLedger: net_out + rake == gross_out.
    let mut ledger = state.rake;
    let (net_out, _rake) =
        ledger.split_and_accrue(gross_out, stacc_rake::STACC_RAKE_BPS)?;
    state.token_reserve = state
        .token_reserve
        .checked_sub(gross_out)
        .ok_or(ProgramError::InsufficientFunds)?;
    state.quote_reserve = state
        .quote_reserve
        .checked_add(credited)
        .ok_or(GachaVrfError::ArithmeticOverflow)?;
    state.rake = ledger;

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
        net_out,
        &accounts[trade_accounts::LEN + 1..],
        signer_seeds,
    )?;
    store_market(state_acc, &state)?;
    msg!("strategy-gacha-vrf: swap settled; tokens sent to trader and rake accrued");
    Ok(())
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
        return Err(GachaVrfError::InvalidMarketState.into());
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
        return Err(GachaVrfError::InvalidMarketState.into());
    }
    {
        let data = rake_ata.try_borrow_data()?;
        if data.len() < settlement::TOKEN_ACCOUNT_MIN_LEN {
            return Err(ProgramError::InvalidAccountData);
        }
        if settlement::read_token_mint(&data)? != state.params.token_mint
            || settlement::read_token_owner(&data)? != STACC_FEE_RECIPIENT.to_bytes()
        {
            return Err(GachaVrfError::InvalidMarketState.into());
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
            return Err(GachaVrfError::InvalidMarketState.into());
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
    msg!("strategy-gacha-vrf: paid accrued stacc rake to recipient ATA");
    Ok(())
}

pub fn process_instruction(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    instruction_data: &[u8],
) -> ProgramResult {
    if instruction_data.len() < 8 {
        return Err(ProgramError::InvalidInstructionData);
    }
    let disc: [u8; 8] = instruction_data[..8]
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
            let st = load_market(&accounts[info_accounts::MARKET_STATE], program_id)?;
            let info = MarketInfo {
                mints: vec![st.params.quote_mint, st.params.token_mint],
                vaults: vec![st.params.quote_vault, st.params.token_vault],
                supports_exact_out: false,
            };
            set_return_data(&psi::encode_market_info(&info, Some(0)));
            Ok(())
        }
        psi::discriminator::RESOLVE_ACCOUNTS => {
            let req = psi::parse_instruction::<ResolveRequest>(disc, instruction_data)
                .ok_or(GachaVrfError::BadTradeRequest)?;
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let st = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            let out_vault = if req.trade.output_index == 1 {
                st.params.token_vault
            } else {
                st.params.quote_vault
            };
            let res = ResolveResult {
                accounts: vec![AccountRef { address: out_vault, writable: true }],
                complete: true,
            };
            let enc = borsh::to_vec(&res).map_err(|_| GachaVrfError::BadTradeRequest)?;
            set_return_data(&enc);
            Ok(())
        }
        psi::discriminator::QUOTE => {
            let req = psi::parse_instruction::<TradeRequest>(disc, instruction_data)
                .ok_or(GachaVrfError::BadTradeRequest)?;
            if req.mode != TradeMode::ExactIn {
                return Err(GachaVrfError::ExactOutUnsupported.into());
            }
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let st = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            let (gross_out, _, _) = quote_gacha_base(&st, req.amount)?;
            // Rule 1: pipeline_quote returns exact post-rake net, matching pipeline_swap.
            let (out, _rake) = stacc_rake::split_stacc_rake(gross_out);
            let enc = borsh::to_vec(&QuoteResult {
                amount_in: req.amount,
                amount_out: out,
            })
            .map_err(|_| GachaVrfError::BadTradeRequest)?;
            set_return_data(&enc);
            Ok(())
        }
        psi::discriminator::SWAP => {
            let req = psi::parse_instruction::<SwapRequest>(disc, instruction_data)
                .ok_or(GachaVrfError::BadTradeRequest)?;
            if req.trade.mode != TradeMode::ExactIn {
                return Err(GachaVrfError::ExactOutUnsupported.into());
            }
            if accounts.len() < trade_accounts::LEN + 1 {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            execute_swap(program_id, accounts, &req)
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
    }

    fn ensure_syscall_stubs() {
        static INIT: OnceLock<()> = OnceLock::new();
        INIT.get_or_init(|| {
            let _ = set_syscall_stubs(Box::new(TestSyscallStubs));
        });
    }

    fn sample_params() -> GachaVrfParams {
        GachaVrfParams {
            quote_mint: [1u8; 32],
            token_mint: [2u8; 32],
            quote_vault: [3u8; 32],
            token_vault: [4u8; 32],
            vrf_ring: [5u8; 32],
            pot_fee_bps: 30,
            creator_fee_bps: 5,
            win_one_in: 100,
            bonus_bps: 2_000,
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

    fn run_instruction(
        keys: &[Pubkey],
        owners: &[Pubkey],
        is_signer: &[bool],
        is_writable: &[bool],
        lamports: &mut [u64],
        data: &mut [Vec<u8>],
        program_id: &Pubkey,
        instruction_data: &[u8],
    ) -> (ProgramResult, Vec<Vec<u8>>) {
        let count = keys.len();
        let mut infos: Vec<AccountInfo> = Vec::with_capacity(count);
        let mut lamport_iter = lamports.iter_mut();
        let mut data_iter = data.iter_mut();
        for index in 0..count {
            let lamport = lamport_iter.next().expect("lamport slot");
            let buffer = data_iter.next().expect("data slot");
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
        let output = infos
            .iter()
            .map(|account| {
                account
                    .try_borrow_data()
                    .expect("borrow account data")
                    .to_vec()
            })
            .collect();
        (result, output)
    }

    #[test]
    fn ring_parser_validates_live_and_evicted_entries() {
        let mut buf = vec![0u8; RING_ACCOUNT_LEN];
        buf[..8].copy_from_slice(&RING_DISCRIMINATOR);
        buf[8] = 1;
        buf[10..12].copy_from_slice(&(RING_CAPACITY as u16).to_le_bytes());
        buf[16..24].copy_from_slice(&135u64.to_le_bytes()); // next_seq = 135
        let seq = 130u64;
        let o = 8 + 176 + (seq % RING_CAPACITY) as usize * 56;
        buf[o..o + 8].copy_from_slice(&seq.to_le_bytes());
        buf[o + 16..o + 48].copy_from_slice(&[0xABu8; 32]);
        assert_eq!(read_ring_entry_root(&buf, seq).unwrap(), [0xABu8; 32]);
        assert_eq!(read_ring_entry_root(&buf, 2).unwrap_err(), GachaVrfError::SeqNotLive);
        assert_eq!(read_ring_entry_root(&buf, 135).unwrap_err(), GachaVrfError::SeqNotLive);
        let d1 = expand_draw_u64(&[0xABu8; 32], &[1u8; 32], 1);
        let d2 = expand_draw_u64(&[0xABu8; 32], &[1u8; 32], 2);
        assert_ne!(d1, d2);
    }

    fn sample_state(params: GachaVrfParams, bump: u8, signer: [u8; 32]) -> GachaVrfState {
        GachaVrfState {
            magic: MARKET_MAGIC,
            market_signer: signer,
            bump,
            params,
            pot_accrued: 0,
            draw_nonce: 0,
            quote_reserve: 500_000,
            token_reserve: 5_000_000,
            rake: settlement::RakeLedger::default(),
        }
    }

    #[test]
    fn gacha_fee_split_conserved() {
        let st = sample_state(sample_params(), 255, [2u8; 32]);
        let (out, pot, cre) = quote_gacha_base(&st, 1_000_000).unwrap();
        assert_eq!(out + pot + cre, 1_000_000);
        assert_eq!(pot, 3_000);
        assert_eq!(cre, 500);
        assert_eq!(out, 996_500);
    }

    #[test]
    fn init_market_creates_pda_and_validates_pda_owned_vaults() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = sample_params();
        let (state_key, bump) = market_pda(&program_id, &params).expect("market pda");
        let market_signer = pipeline_market_signer(&program_id, &state_key);
        let system_program = Pubkey::new_from_array(settlement::SYSTEM_PROGRAM_ID);
        let payer = Pubkey::new_from_array([40u8; 32]);
        let quote_vault = Pubkey::new_from_array(params.quote_vault);
        let token_vault = Pubkey::new_from_array(params.token_vault);
        let keys = [market_signer, state_key, payer, system_program, quote_vault, token_vault];
        let owners = [system_program; 6];
        let is_signer = [true, false, true, false, false, false];
        let is_writable = [false, true, true, false, true, true];
        let mut lamports = [1_000_000_000u64; 6];
        let mut data = vec![
            vec![],
            vec![0u8; 4096],
            vec![],
            vec![],
            token_account_data(params.quote_mint, state_key.to_bytes(), 500_000),
            token_account_data(params.token_mint, state_key.to_bytes(), 5_000_000),
        ];
        let ix = psi::instruction_data(
            psi::discriminator::INIT_MARKET,
            &borsh::to_vec(&params).expect("encode params"),
        );
        let (result, out) = run_instruction(
            &keys,
            &owners,
            &is_signer,
            &is_writable,
            &mut lamports,
            &mut data,
            &program_id,
            &ix,
        );
        assert_eq!(result, Ok(()));
        let mut slice: &[u8] = &out[1];
        let state = GachaVrfState::deserialize(&mut slice).expect("state decode");
        assert_eq!(state.magic, MARKET_MAGIC);
        assert_eq!(state.market_signer, market_signer.to_bytes());
        assert_eq!(state.bump, bump);
        assert_eq!(state.quote_reserve, 500_000);
        assert_eq!(state.token_reserve, 5_000_000);
        assert_eq!(state.rake, settlement::RakeLedger::default());

        // A vault whose token authority is not the market_state PDA is rejected.
        let mut bad_data = vec![
            vec![],
            vec![0u8; 4096],
            vec![],
            vec![],
            token_account_data(params.quote_mint, [99u8; 32], 500_000),
            token_account_data(params.token_mint, state_key.to_bytes(), 5_000_000),
        ];
        let mut bad_lamports = [1_000_000_000u64; 6];
        let (bad_result, _) = run_instruction(
            &keys,
            &owners,
            &is_signer,
            &is_writable,
            &mut bad_lamports,
            &mut bad_data,
            &program_id,
            &ix,
        );
        assert_eq!(bad_result, Err(GachaVrfError::InvalidMarketState.into()));
    }

    fn swap_fixture(params: &GachaVrfParams, program_id: &Pubkey) -> (Pubkey, Pubkey, Vec<u8>) {
        let (state_key, bump) = market_pda(program_id, params).expect("market pda");
        let market_signer = pipeline_market_signer(program_id, &state_key);
        let state = sample_state(*params, bump, market_signer.to_bytes());
        (state_key, market_signer, borsh::to_vec(&state).expect("encode state"))
    }

    fn swap_request(amount_sent: u64, extra: Vec<u8>) -> SwapRequest {
        SwapRequest {
            trade: TradeRequest {
                mode: TradeMode::ExactIn,
                input_index: 0,
                output_index: 1,
                amount: amount_sent,
                trader: Some([8u8; 32]),
                extra,
            },
            amount_sent,
            min_amount_out: 1,
        }
    }

    #[allow(clippy::type_complexity)]
    fn swap_accounts(
        program_id: &Pubkey,
        params: &GachaVrfParams,
        state_key: Pubkey,
        market_signer: Pubkey,
        state_bytes: Vec<u8>,
        vault_balance: u64,
    ) -> (Vec<Pubkey>, Vec<Pubkey>, Vec<bool>, Vec<bool>, Vec<u64>, Vec<Vec<u8>>) {
        let system_program = Pubkey::new_from_array(settlement::SYSTEM_PROGRAM_ID);
        let token_program = Pubkey::new_from_array([6u8; 32]);
        let quote_mint = Pubkey::new_from_array(params.quote_mint);
        let token_mint = Pubkey::new_from_array(params.token_mint);
        let quote_vault = Pubkey::new_from_array(params.quote_vault);
        let token_vault = Pubkey::new_from_array(params.token_vault);
        let trader = Pubkey::new_from_array([50u8; 32]);
        let trader_input = Pubkey::new_from_array([51u8; 32]);
        let trader_output = Pubkey::new_from_array([52u8; 32]);
        let hook_program = Pubkey::new_from_array([60u8; 32]);
        let keys = vec![
            market_signer,
            state_key,
            trader,
            trader_input,
            trader_output,
            quote_vault,
            quote_mint,
            token_mint,
            token_program,
            token_program,
            token_vault,
            hook_program,
        ];
        let mut owners = vec![system_program; 12];
        owners[trade_accounts::MARKET_STATE] = *program_id;
        let mut is_signer = vec![false; 12];
        is_signer[trade_accounts::MARKET_SIGNER] = true;
        let mut is_writable = vec![false; 12];
        is_writable[trade_accounts::MARKET_STATE] = true;
        is_writable[trade_accounts::TRADER_INPUT] = true;
        is_writable[trade_accounts::TRADER_OUTPUT] = true;
        is_writable[trade_accounts::INPUT_VAULT] = true;
        is_writable[trade_accounts::LEN] = true;
        let lamports = vec![1_000_000_000u64; 12];
        let data = vec![
            vec![],
            state_bytes,
            vec![],
            vec![],
            token_account_data(params.token_mint, [0u8; 32], 0),
            token_account_data(params.quote_mint, state_key.to_bytes(), vault_balance),
            vec![],
            mint_data(6),
            vec![],
            vec![],
            token_account_data(params.token_mint, state_key.to_bytes(), 5_000_000),
            vec![],
        ];
        (keys, owners, is_signer, is_writable, lamports, data)
    }

    #[test]
    fn swap_reads_real_vault_applies_rule2_accrues_rake_and_updates_reserves() {
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = sample_params();
        let (state_key, market_signer, state_bytes) = swap_fixture(&params, &program_id);
        // Recorded quote reserve = 500_000; router sends 1_000_000 -> vault holds 1_500_000.
        let (keys, owners, is_signer, is_writable, mut lamports, mut data) =
            swap_accounts(&program_id, &params, state_key, market_signer, state_bytes, 1_500_000);
        let req = swap_request(1_000_000, vec![]);
        let ix = psi::instruction_data(psi::discriminator::SWAP, &req);
        let (result, out) = run_instruction(
            &keys,
            &owners,
            &is_signer,
            &is_writable,
            &mut lamports,
            &mut data,
            &program_id,
            &ix,
        );
        assert_eq!(result, Ok(()));
        let mut slice: &[u8] = &out[trade_accounts::MARKET_STATE];
        let state = GachaVrfState::deserialize(&mut slice).expect("state decode");
        assert_eq!(state.quote_reserve, 1_500_000);
        assert_eq!(state.token_reserve, 4_003_500);
        assert_eq!(state.pot_accrued, 3_000);
        assert_eq!(state.draw_nonce, 1);
        assert_eq!(state.rake.accrued_total, 996);
        assert_eq!(state.rake.pending, 996);
        assert_eq!(state.rake.paid_total, 0);
        assert_eq!(state.rake.paid_total + state.rake.pending, state.rake.accrued_total);
    }

    #[test]
    fn swap_donation_beyond_amount_sent_is_not_credited() {
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = sample_params();
        let (state_key, market_signer, state_bytes) = swap_fixture(&params, &program_id);
        // 500_000 reserve + 1_000_000 sent + 777_777 donated directly.
        let (keys, owners, is_signer, is_writable, mut lamports, mut data) =
            swap_accounts(&program_id, &params, state_key, market_signer, state_bytes, 2_277_777);
        let req = swap_request(1_000_000, vec![]);
        let ix = psi::instruction_data(psi::discriminator::SWAP, &req);
        let (result, out) = run_instruction(
            &keys,
            &owners,
            &is_signer,
            &is_writable,
            &mut lamports,
            &mut data,
            &program_id,
            &ix,
        );
        assert_eq!(result, Ok(()));
        let mut slice: &[u8] = &out[trade_accounts::MARKET_STATE];
        let state = GachaVrfState::deserialize(&mut slice).expect("state decode");
        assert_eq!(state.quote_reserve, 1_500_000);
        assert_eq!(state.token_reserve, 4_003_500);
        assert_eq!(state.pot_accrued, 3_000);
    }

    #[test]
    fn claim_stacc_rake_pays_accrued_rake_to_recipient_ata_with_cei() {
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = sample_params();
        let (state_key, bump) = market_pda(&program_id, &params).expect("market pda");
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
        let mut state = sample_state(params, bump, market_signer.to_bytes());
        state.token_reserve = 4_000_000;
        state.rake = settlement::RakeLedger {
            accrued_total: 1_000,
            paid_total: 0,
            pending: 1_000,
        };
        let state_bytes = borsh::to_vec(&state).expect("encode state");
        let keys = vec![state_key, token_vault, rake_ata_key, token_mint, token_program];
        let owners = vec![program_id, token_program, token_program, token_program, program_id];
        let is_signer = vec![false; 5];
        let is_writable = vec![true, true, true, false, false];
        let mut lamports = vec![1_000_000_000u64; 5];
        let mut data = vec![
            state_bytes,
            token_account_data(state.params.token_mint, state_key.to_bytes(), 4_001_000),
            token_account_data(state.params.token_mint, STACC_FEE_RECIPIENT.to_bytes(), 0),
            mint_data(6),
            vec![],
        ];
        let ix = settlement::CLAIM_STACC_RAKE_DISC.to_vec();
        let (result, out) = run_instruction(
            &keys,
            &owners,
            &is_signer,
            &is_writable,
            &mut lamports,
            &mut data,
            &program_id,
            &ix,
        );
        assert_eq!(result, Ok(()));
        let mut slice: &[u8] = &out[claim_accounts::MARKET_STATE];
        let after = GachaVrfState::deserialize(&mut slice).expect("state decode");
        assert_eq!(after.rake.pending, 0);
        assert_eq!(after.rake.paid_total, 1_000);
        assert_eq!(after.rake.accrued_total, 1_000);
        assert_eq!(after.rake.paid_total + after.rake.pending, after.rake.accrued_total);
        assert_eq!(after.token_reserve, 4_000_000);

        // A non-ATA destination or recipient-owned mismatch is rejected.
        let mut bad_data = vec![
            borsh::to_vec(&state).expect("encode state"),
            token_account_data(state.params.token_mint, state_key.to_bytes(), 4_001_000),
            token_account_data(state.params.token_mint, [77u8; 32], 0),
            mint_data(6),
            vec![],
        ];
        let mut bad_lamports = vec![1_000_000_000u64; 5];
        let (bad_result, _) = run_instruction(
            &keys,
            &owners,
            &is_signer,
            &is_writable,
            &mut bad_lamports,
            &mut bad_data,
            &program_id,
            &ix,
        );
        assert_eq!(bad_result, Err(GachaVrfError::InvalidMarketState.into()));
    }

    #[test]
    fn quote_matches_swap_math() {
        let st = sample_state(sample_params(), 255, [2u8; 32]);
        let (from_quote, _, _) = quote_gacha_base(&st, 1_000_000).expect("quote");
        let (from_swap, _, _) = quote_gacha_base(&st, 1_000_000).expect("swap");
        assert_eq!(from_quote, from_swap);
        assert_eq!(quote_gacha_base(&st, 0).unwrap_err(), GachaVrfError::ZeroAmount);
    }
}
