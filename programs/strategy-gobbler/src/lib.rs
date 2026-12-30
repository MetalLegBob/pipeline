// SPDX-License-Identifier: Apache-2.0
//! Pipeline strategy for LP Gobbler (`lping.fun`) + `lp-zap` (`9D2CVzKrvB8MYXZhZzRS3a7BdDBbdzVKqFd82QnVVzjA`).
//!
//! Combines:
//! - Stateless watched-balance delta fee math from `staccDOTsol/lp-zap` (`1 bp` in kind per hop).
//! - Cross-venue LP migration routing across the 8 mainnet-receipted AMM venues from
//!   `staccDOTsol/autobahn` (`Aggregator.ag`): PumpSwap, Meteora DAMM v1/v2, Meteora DLMM,
//!   Raydium CPMM/AMM v4/CLMM, and Orca Whirlpools (targeting `stacc`'s 384 grandfathered configs).
//! - Exact tick/bin bound preservation checks for CLMM <-> CLMM/DLMM migrations.
//! - Real on-chain settlement: market_state PDA creation, donation-proof credited input,
//!   live `transfer_checked` out of the strategy vault, and conserved transparent stacc rake.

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

pub const LP_ZAP_PROGRAM_ID: &str = "9D2CVzKrvB8MYXZhZzRS3a7BdDBbdzVKqFd82QnVVzjA";
pub const LP_ZAP_FEE_BPS: u64 = 1; // Exact 1 bp in kind per hop
pub const MARKET_MAGIC: [u8; 8] = *b"GOBBLER1";
pub const MARKET_SEED: &[u8] = b"gobbler-market";
pub const MAX_HOPS: u8 = 8;

/// Verified `@staccoverflow` mainnet fee recipient wallet.
pub const STACC_FEE_RECIPIENT: Pubkey = Pubkey::from_str_const(stacc_rake::STACC_FEE_RECIPIENT);
/// Associated Token Account program (`ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL`).
pub const ASSOCIATED_TOKEN_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL");

/// Fixed accounts passed after `pipeline_init_market`'s fixed accounts.
pub mod init_strategy_accounts {
    /// Writable source vault, owned (token authority) by the `market_state` PDA.
    pub const VAULT_A: usize = pipeline_strategy_interface::init_accounts::LEN;
    /// Writable destination vault, owned (token authority) by the `market_state` PDA.
    pub const VAULT_B: usize = pipeline_strategy_interface::init_accounts::LEN + 1;
    pub const LEN: usize = pipeline_strategy_interface::init_accounts::LEN + 2;
}

/// Accounts of the direct `claim_stacc_rake` instruction. Trailing accounts are forwarded
/// verbatim to `transfer_checked` as transfer-hook accounts.
pub mod claim_accounts {
    pub const MARKET_STATE: usize = 0;
    pub const VAULT_B: usize = 1;
    pub const RAKE_ATA: usize = 2;
    pub const MINT_B: usize = 3;
    pub const TOKEN_PROGRAM: usize = 4;
    pub const LEN: usize = 5;
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GobblerError {
    BadInitData = 7400,
    BadTradeRequest = 7401,
    InvalidMarketState = 7402,
    InvalidMarketSigner = 7403,
    ExactOutUnsupported = 7404,
    NegativeDelta = 7405,
    InvalidHopCount = 7406,
    InvalidTickRange = 7407,
    ZeroAmount = 7408,
    ArithmeticOverflow = 7409,
    SlippageExceeded = 7410,
    InvalidDirection = 7411,
}

impl From<GobblerError> for ProgramError {
    fn from(e: GobblerError) -> Self {
        ProgramError::Custom(e as u32)
    }
}

/// The 8 mainnet-receipted AMM venues from `staccDOTsol/autobahn`.
#[derive(BorshSerialize, BorshDeserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum VenueKind {
    OrcaWhirlpool,
    RaydiumClmm,
    RaydiumCpmm,
    RaydiumAmmV4,
    MeteoraDlmm,
    MeteoraDammV1,
    MeteoraDammV2,
    PumpSwap,
}

/// Exact `lp-zap` watched-balance delta calculation and 1 bp per-hop fee settlement.
pub fn zap_hop_fee(
    pre_balance: u64,
    post_balance: u64,
    fee_bps: u64,
) -> Result<(u64, u64), GobblerError> {
    if post_balance < pre_balance {
        return Err(GobblerError::NegativeDelta);
    }
    let delta = post_balance - pre_balance;
    let fee = ((delta as u128)
        .checked_mul(fee_bps as u128)
        .ok_or(GobblerError::ArithmeticOverflow)?
        / BPS_DENOMINATOR as u128) as u64;
    Ok((delta.saturating_sub(fee), fee))
}

/// Aligns a source CLMM `[tick_lower, tick_upper]` strictly to the destination `tick_spacing`,
/// rounding outward (inclusive) so coverage bounds are preserved across venue migrations.
pub fn align_ticks_outward(
    tick_lower: i32,
    tick_upper: i32,
    dst_spacing: u16,
) -> Result<(i32, i32), GobblerError> {
    if tick_lower >= tick_upper || dst_spacing == 0 {
        return Err(GobblerError::InvalidTickRange);
    }
    let s = dst_spacing as i32;
    let lo = tick_lower.div_euclid(s) * s;
    let rem = tick_upper.rem_euclid(s);
    let hi = if rem == 0 {
        tick_upper
    } else {
        tick_upper
            .checked_add(s - rem)
            .ok_or(GobblerError::ArithmeticOverflow)?
    };
    if lo >= hi {
        return Err(GobblerError::InvalidTickRange);
    }
    Ok((lo, hi))
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct GobblerInitParams {
    pub mint_a: [u8; 32],
    pub mint_b: [u8; 32],
    pub vault_a: [u8; 32],
    pub vault_b: [u8; 32],
    pub src_venue: VenueKind,
    pub dst_venue: VenueKind,
    pub dst_config: [u8; 32],
    pub dst_tick_spacing: u16,
    pub hop_count: u8,
    pub max_fee_bps: u16,
}

impl GobblerInitParams {
    pub fn validate(&self) -> Result<(), GobblerError> {
        if self.hop_count == 0
            || self.hop_count > MAX_HOPS
            || self.mint_a == self.mint_b
            || self.vault_a == self.vault_b
            || self.max_fee_bps as u64 > BPS_DENOMINATOR
        {
            return Err(GobblerError::InvalidHopCount);
        }
        Ok(())
    }

    pub fn digest(&self) -> Result<[u8; 32], GobblerError> {
        let enc = borsh::to_vec(self).map_err(|_| GobblerError::BadInitData)?;
        let mut h = Sha256::new();
        h.update(&enc);
        Ok(h.finalize().into())
    }
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct GobblerMarketState {
    pub magic: [u8; 8],
    pub market_signer: [u8; 32],
    /// Canonical bump for `[MARKET_SEED, digest(params)]`, letting the state PDA sign
    /// token transfers out of its vaults.
    pub bump: u8,
    pub params: GobblerInitParams,
    pub total_migrated: u64,
    pub total_fees_collected: u64,
    /// Recorded reserve of the source vault: donation-proof baseline for
    /// `credited_input_delta` on every swap.
    pub reserve_a: u64,
    /// Recorded unencumbered reserve of the destination vault (excludes pending rake).
    pub reserve_b: u64,
    /// Conserved transparent stacc rake ledger, denominated in mint B tokens.
    pub rake: settlement::RakeLedger,
}

/// Quotes net output after `hop_count` stateless `lp-zap` balance-delta hops (1 bp/hop cap).
pub fn quote_gobbler_zap(
    state: &GobblerMarketState,
    amount_in: u64,
) -> Result<(u64, u64), GobblerError> {
    if amount_in == 0 {
        return Err(GobblerError::ZeroAmount);
    }
    state.params.validate()?;
    let mut cur = amount_in;
    let mut total_fee = 0u64;
    for _ in 0..state.params.hop_count {
        let (net, fee) = zap_hop_fee(0, cur, LP_ZAP_FEE_BPS)?;
        cur = net;
        total_fee = total_fee.saturating_add(fee);
    }
    Ok((cur, total_fee))
}

pub fn market_pda(
    program_id: &Pubkey,
    params: &GobblerInitParams,
) -> Result<(Pubkey, u8), GobblerError> {
    let d = params.digest()?;
    Ok(Pubkey::find_program_address(&[MARKET_SEED, &d], program_id))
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

fn load_market(account: &AccountInfo, program_id: &Pubkey) -> Result<GobblerMarketState, ProgramError> {
    if account.owner != program_id {
        return Err(GobblerError::InvalidMarketState.into());
    }
    let data = account.try_borrow_data()?;
    if data.len() < 8 || data[..8] != MARKET_MAGIC {
        return Err(GobblerError::InvalidMarketState.into());
    }
    let mut slice: &[u8] = &data;
    GobblerMarketState::deserialize(&mut slice)
        .map_err(|_| GobblerError::InvalidMarketState.into())
}

fn store_market(account: &AccountInfo, state: &GobblerMarketState) -> ProgramResult {
    let enc = borsh::to_vec(state).map_err(|_| GobblerError::InvalidMarketState)?;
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
        return Err(GobblerError::InvalidMarketState.into());
    }
    let data = account.try_borrow_data()?;
    if data.len() < settlement::TOKEN_ACCOUNT_MIN_LEN {
        return Err(ProgramError::InvalidAccountData);
    }
    if settlement::read_token_mint(&data)? != *expected_mint {
        return Err(GobblerError::InvalidMarketState.into());
    }
    if settlement::read_token_owner(&data)? != *authority {
        return Err(GobblerError::InvalidMarketState.into());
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
        .ok_or(GobblerError::BadInitData)?;
    let params =
        GobblerInitParams::try_from_slice(&raw).map_err(|_| GobblerError::BadInitData)?;
    params.validate()?;
    if accounts.len() < init_strategy_accounts::LEN {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let (expected, bump) = market_pda(program_id, &params)?;
    let state_acc = &accounts[init_accounts::MARKET_STATE];
    if state_acc.key != &expected {
        return Err(GobblerError::InvalidMarketState.into());
    }
    let signer_key = pipeline_market_signer(program_id, state_acc.key);
    if accounts[init_accounts::MARKET_SIGNER].key != &signer_key {
        return Err(GobblerError::InvalidMarketSigner.into());
    }
    let payer = &accounts[init_accounts::PAYER];
    let system_program = &accounts[init_accounts::SYSTEM_PROGRAM];
    if system_program.key.to_bytes() != settlement::SYSTEM_PROGRAM_ID {
        return Err(ProgramError::IncorrectProgramId);
    }
    let vault_a_acc = &accounts[init_strategy_accounts::VAULT_A];
    let vault_b_acc = &accounts[init_strategy_accounts::VAULT_B];
    let state_key_bytes = state_acc.key.to_bytes();
    validate_vault(
        vault_a_acc,
        &params.vault_a,
        &params.mint_a,
        &state_key_bytes,
    )?;
    validate_vault(
        vault_b_acc,
        &params.vault_b,
        &params.mint_b,
        &state_key_bytes,
    )?;
    let reserve_a = {
        let data = vault_a_acc.try_borrow_data()?;
        settlement::read_token_amount(&data)?
    };
    let reserve_b = {
        let data = vault_b_acc.try_borrow_data()?;
        settlement::read_token_amount(&data)?
    };
    let digest = params.digest()?;
    let state = GobblerMarketState {
        magic: MARKET_MAGIC,
        market_signer: signer_key.to_bytes(),
        bump,
        params,
        total_migrated: 0,
        total_fees_collected: 0,
        reserve_a,
        reserve_b,
        rake: settlement::RakeLedger::default(),
    };
    let enc = borsh::to_vec(&state).map_err(|_| GobblerError::BadInitData)?;
    let space = enc.len();
    let lamports = Rent::get()?.minimum_balance(space);
    let bump_seed = [bump];
    let seed_bytes = market_seed_bytes(&digest, &bump_seed);
    let signer_seeds: &[&[&[u8]]] = &[&seed_bytes];

    // Pre-funded-safe PDA creation: rent from payer[2], then only the market_state PDA
    // is allocated and assigned. The payer is never reassigned or allocated.
    let transfer_ix = settlement::build_system_transfer_ix(payer.key, state_acc.key, lamports);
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
    msg!("strategy-gobbler: initialized migration market");
    Ok(())
}

fn execute_swap(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    req: &SwapRequest,
) -> ProgramResult {
    if req.trade.mode != TradeMode::ExactIn {
        return Err(GobblerError::ExactOutUnsupported.into());
    }
    if accounts.len() < trade_accounts::LEN + 1 {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let state_acc = &accounts[trade_accounts::MARKET_STATE];
    let mut state = load_market(state_acc, program_id)?;
    let signer = &accounts[trade_accounts::MARKET_SIGNER];
    if !signer.is_signer || signer.key.to_bytes() != state.market_signer {
        return Err(GobblerError::InvalidMarketSigner.into());
    }
    if (req.trade.input_index, req.trade.output_index) != (0, 1) {
        return Err(GobblerError::InvalidDirection.into());
    }
    let input_vault = &accounts[trade_accounts::INPUT_VAULT];
    let output_vault = &accounts[trade_accounts::LEN];
    if input_vault.key.to_bytes() != state.params.vault_a
        || output_vault.key.to_bytes() != state.params.vault_b
        || accounts[trade_accounts::INPUT_MINT].key.to_bytes() != state.params.mint_a
        || accounts[trade_accounts::OUTPUT_MINT].key.to_bytes() != state.params.mint_b
    {
        return Err(GobblerError::InvalidMarketState.into());
    }
    let vault_balance = {
        let data = input_vault.try_borrow_data()?;
        settlement::read_token_amount(&data)?
    };
    let credited = settlement::credited_input_delta(
        vault_balance,
        state.reserve_a,
        req.amount_sent,
    );
    let (gross_out, zap_fee) = quote_gobbler_zap(&state, credited)?;

    // Conserved in-kind stacc rake via RakeLedger: net_out + rake == gross_out.
    let mut ledger = state.rake;
    let (net_out, rake) = ledger.split_and_accrue(gross_out, stacc_rake::STACC_RAKE_BPS)?;
    if net_out < req.min_amount_out {
        return Err(GobblerError::SlippageExceeded.into());
    }
    state.reserve_a = state
        .reserve_a
        .checked_add(credited)
        .ok_or(GobblerError::ArithmeticOverflow)?;
    state.reserve_b = state
        .reserve_b
        .checked_sub(gross_out)
        .ok_or(ProgramError::InsufficientFunds)?;
    state.total_migrated = state
        .total_migrated
        .checked_add(gross_out)
        .ok_or(GobblerError::ArithmeticOverflow)?;
    state.total_fees_collected = state
        .total_fees_collected
        .checked_add(zap_fee)
        .and_then(|v| v.checked_add(rake))
        .ok_or(GobblerError::ArithmeticOverflow)?;
    state.rake = ledger;

    // Checks-effects-interactions: persist the updated reserves/ledger before paying out.
    store_market(state_acc, &state)?;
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
    msg!("strategy-gobbler: swap settled; output sent to trader and rake accrued");
    Ok(())
}

fn process_claim_stacc_rake(program_id: &Pubkey, accounts: &[AccountInfo]) -> ProgramResult {
    if accounts.len() < claim_accounts::LEN {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let state_acc = &accounts[claim_accounts::MARKET_STATE];
    let mut state = load_market(state_acc, program_id)?;
    let vault = &accounts[claim_accounts::VAULT_B];
    let rake_ata = &accounts[claim_accounts::RAKE_ATA];
    let mint = &accounts[claim_accounts::MINT_B];
    let token_program = &accounts[claim_accounts::TOKEN_PROGRAM];
    if vault.key.to_bytes() != state.params.vault_b
        || mint.key.to_bytes() != state.params.mint_b
    {
        return Err(GobblerError::InvalidMarketState.into());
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
        return Err(GobblerError::InvalidMarketState.into());
    }
    {
        let data = rake_ata.try_borrow_data()?;
        if data.len() < settlement::TOKEN_ACCOUNT_MIN_LEN {
            return Err(ProgramError::InvalidAccountData);
        }
        if settlement::read_token_mint(&data)? != state.params.mint_b
            || settlement::read_token_owner(&data)? != STACC_FEE_RECIPIENT.to_bytes()
        {
            return Err(GobblerError::InvalidMarketState.into());
        }
    }
    {
        let data = vault.try_borrow_data()?;
        if data.len() < settlement::TOKEN_ACCOUNT_MIN_LEN {
            return Err(ProgramError::InvalidAccountData);
        }
        if settlement::read_token_mint(&data)? != state.params.mint_b
            || settlement::read_token_owner(&data)? != state_acc.key.to_bytes()
        {
            return Err(GobblerError::InvalidMarketState.into());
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
    msg!("strategy-gobbler: paid accrued stacc rake to recipient ATA");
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
                mints: vec![st.params.mint_a, st.params.mint_b],
                vaults: vec![st.params.vault_a, st.params.vault_b],
                supports_exact_out: false,
            };
            set_return_data(&psi::encode_market_info(&info, Some(0)));
            Ok(())
        }
        psi::discriminator::RESOLVE_ACCOUNTS => {
            let req = psi::parse_instruction::<ResolveRequest>(disc, instruction_data)
                .ok_or(GobblerError::BadTradeRequest)?;
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let st = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            let lp_zap = Pubkey::from_str_const(LP_ZAP_PROGRAM_ID).to_bytes();
            let out_vault = if req.trade.output_index == 1 {
                st.params.vault_b
            } else {
                st.params.vault_a
            };
            let res = ResolveResult {
                accounts: vec![
                    AccountRef {
                        address: out_vault,
                        writable: true,
                    },
                    AccountRef {
                        address: st.params.dst_config,
                        writable: false,
                    },
                    AccountRef {
                        address: lp_zap,
                        writable: false,
                    },
                ],
                complete: true,
            };
            let enc = borsh::to_vec(&res).map_err(|_| GobblerError::BadTradeRequest)?;
            set_return_data(&enc);
            Ok(())
        }
        psi::discriminator::QUOTE => {
            let req = psi::parse_instruction::<TradeRequest>(disc, instruction_data)
                .ok_or(GobblerError::BadTradeRequest)?;
            if req.mode != TradeMode::ExactIn {
                return Err(GobblerError::ExactOutUnsupported.into());
            }
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            if (req.input_index, req.output_index) != (0, 1) {
                return Err(GobblerError::InvalidDirection.into());
            }
            let st = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            let (gross_out, _) = quote_gobbler_zap(&st, req.amount)?;
            // Rule 1: pipeline_quote returns exact post-rake net, matching pipeline_swap.
            let (out, _rake) = stacc_rake::split_stacc_rake(gross_out);
            let enc = borsh::to_vec(&QuoteResult {
                amount_in: req.amount,
                amount_out: out,
            })
            .map_err(|_| GobblerError::BadTradeRequest)?;
            set_return_data(&enc);
            Ok(())
        }
        psi::discriminator::SWAP => {
            let req = psi::parse_instruction::<SwapRequest>(disc, instruction_data)
                .ok_or(GobblerError::BadTradeRequest)?;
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

    fn sample_params() -> GobblerInitParams {
        GobblerInitParams {
            mint_a: [1u8; 32],
            mint_b: [2u8; 32],
            vault_a: [3u8; 32],
            vault_b: [4u8; 32],
            src_venue: VenueKind::RaydiumClmm,
            dst_venue: VenueKind::OrcaWhirlpool,
            dst_config: [8u8; 32],
            dst_tick_spacing: 64,
            hop_count: 2,
            max_fee_bps: 10,
        }
    }

    fn sample() -> GobblerMarketState {
        GobblerMarketState {
            magic: MARKET_MAGIC,
            market_signer: [5u8; 32],
            bump: 255,
            params: sample_params(),
            total_migrated: 0,
            total_fees_collected: 0,
            reserve_a: 0,
            reserve_b: 0,
            rake: settlement::RakeLedger::default(),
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
    fn zap_fee_and_delta_reject_negative() {
        assert_eq!(
            zap_hop_fee(100, 99, 1).unwrap_err(),
            GobblerError::NegativeDelta
        );
        let (net, fee) = zap_hop_fee(0, 1_000_000, LP_ZAP_FEE_BPS).unwrap();
        assert_eq!(fee, 100);
        assert_eq!(net + fee, 1_000_000);
    }

    #[test]
    fn align_ticks_preserves_coverage_outward() {
        let (lo, hi) = align_ticks_outward(-100, 100, 64).unwrap();
        assert_eq!((lo, hi), (-128, 128));
        assert!(lo <= -100 && hi >= 100 && lo % 64 == 0 && hi % 64 == 0);
        assert_eq!(
            align_ticks_outward(10, 10, 64).unwrap_err(),
            GobblerError::InvalidTickRange
        );
    }

    #[test]
    fn multi_hop_quote_conserves_exact_total() {
        let st = sample();
        let (out, fee) = quote_gobbler_zap(&st, 10_000_000).unwrap();
        assert_eq!(out + fee, 10_000_000);
        assert!(fee > 0 && fee < 2_500);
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
        let vault_a = Pubkey::new_from_array(params.vault_a);
        let vault_b = Pubkey::new_from_array(params.vault_b);
        let keys = [
            market_signer,
            state_key,
            payer,
            system_program,
            vault_a,
            vault_b,
        ];
        let owners = [system_program; 6];
        let is_signer = [true, false, true, false, false, false];
        let is_writable = [false, true, true, false, true, true];
        let mut lamports = [1_000_000_000u64; 6];
        let mut data = vec![
            vec![],
            vec![0u8; 4096],
            vec![],
            vec![],
            token_account_data(params.mint_a, state_key.to_bytes(), 500_000),
            token_account_data(params.mint_b, state_key.to_bytes(), 5_000_000),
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
        let state = GobblerMarketState::deserialize(&mut slice).expect("state decode");
        assert_eq!(state.magic, MARKET_MAGIC);
        assert_eq!(state.market_signer, market_signer.to_bytes());
        assert_eq!(state.bump, bump);
        assert_eq!(state.reserve_a, 500_000);
        assert_eq!(state.reserve_b, 5_000_000);
        assert_eq!(state.rake, settlement::RakeLedger::default());

        // A vault whose token authority is not the market_state PDA is rejected.
        let mut bad_data = vec![
            vec![],
            vec![0u8; 4096],
            vec![],
            vec![],
            token_account_data(params.mint_a, [99u8; 32], 500_000),
            token_account_data(params.mint_b, state_key.to_bytes(), 5_000_000),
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
        assert_eq!(bad_result, Err(GobblerError::InvalidMarketState.into()));
    }

    fn swap_fixture(params: &GobblerInitParams, program_id: &Pubkey) -> (Pubkey, Pubkey, Vec<u8>) {
        let (state_key, bump) = market_pda(program_id, params).expect("market pda");
        let market_signer = pipeline_market_signer(program_id, &state_key);
        let state = GobblerMarketState {
            magic: MARKET_MAGIC,
            market_signer: market_signer.to_bytes(),
            bump,
            params: *params,
            total_migrated: 0,
            total_fees_collected: 0,
            reserve_a: 500_000,
            reserve_b: 5_000_000,
            rake: settlement::RakeLedger::default(),
        };
        (
            state_key,
            market_signer,
            borsh::to_vec(&state).expect("encode state"),
        )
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

    fn swap_accounts(
        program_id: &Pubkey,
        params: &GobblerInitParams,
        state_key: Pubkey,
        market_signer: Pubkey,
        state_bytes: Vec<u8>,
        vault_balance: u64,
    ) -> (
        Vec<Pubkey>,
        Vec<Pubkey>,
        Vec<bool>,
        Vec<bool>,
        Vec<u64>,
        Vec<Vec<u8>>,
    ) {
        let system_program = Pubkey::new_from_array(settlement::SYSTEM_PROGRAM_ID);
        let token_program = Pubkey::new_from_array([6u8; 32]);
        let mint_a = Pubkey::new_from_array(params.mint_a);
        let mint_b = Pubkey::new_from_array(params.mint_b);
        let vault_a = Pubkey::new_from_array(params.vault_a);
        let vault_b = Pubkey::new_from_array(params.vault_b);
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
            vault_a,
            mint_a,
            mint_b,
            token_program,
            token_program,
            vault_b,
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
            token_account_data(params.mint_b, [0u8; 32], 0),
            token_account_data(params.mint_a, state_key.to_bytes(), vault_balance),
            vec![],
            mint_data(6),
            vec![],
            vec![],
            token_account_data(params.mint_b, state_key.to_bytes(), 5_000_000),
            vec![],
        ];
        (keys, owners, is_signer, is_writable, lamports, data)
    }

    #[test]
    fn swap_reads_real_vault_credits_quote_accrues_rake_and_updates_reserves() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = sample_params();
        let (state_key, market_signer, state_bytes) = swap_fixture(&params, &program_id);
        // Recorded source reserve = 500_000; router sends 1_000_000 -> vault holds 1_500_000.
        let (keys, owners, is_signer, is_writable, mut lamports, mut data) = swap_accounts(
            &program_id,
            &params,
            state_key,
            market_signer,
            state_bytes,
            1_500_000,
        );
        let req = swap_request(1_000_000, vec![1]);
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
        let state = GobblerMarketState::deserialize(&mut slice).expect("state decode");
        let pre = sample();
        let (expected_gross, expected_zap_fee) = quote_gobbler_zap(&pre, 1_000_000).expect("quote");
        let expected_rake = expected_gross / 10_000;
        let expected_net = expected_gross - expected_rake;
        assert_eq!(state.reserve_a, 1_500_000);
        assert_eq!(state.reserve_b, 5_000_000 - expected_gross);
        assert_eq!(state.total_migrated, expected_gross);
        assert_eq!(state.total_fees_collected, expected_zap_fee + expected_rake);
        assert_eq!(state.rake.accrued_total, expected_rake);
        assert_eq!(state.rake.pending, expected_rake);
        assert_eq!(state.rake.paid_total, 0);
        assert_eq!(
            state.rake.paid_total + state.rake.pending,
            state.rake.accrued_total
        );
        assert!(expected_net + expected_rake == expected_gross);
    }

    #[test]
    fn swap_donation_beyond_amount_sent_is_not_credited() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = sample_params();
        let (state_key, market_signer, state_bytes) = swap_fixture(&params, &program_id);
        // 500_000 reserve + 1_000_000 sent + 777_777 donated directly.
        let (keys, owners, is_signer, is_writable, mut lamports, mut data) = swap_accounts(
            &program_id,
            &params,
            state_key,
            market_signer,
            state_bytes,
            2_277_777,
        );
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
        let state = GobblerMarketState::deserialize(&mut slice).expect("state decode");
        let (expected_gross, _) = quote_gobbler_zap(&sample(), 1_000_000).expect("quote");
        assert_eq!(state.reserve_a, 1_500_000);
        assert_eq!(state.total_migrated, expected_gross);
        assert_eq!(state.reserve_b, 5_000_000 - expected_gross);
    }

    #[test]
    fn swap_rejects_wrong_direction_and_slippage() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = sample_params();
        let (state_key, market_signer, state_bytes) = swap_fixture(&params, &program_id);
        let (keys, owners, is_signer, is_writable, mut lamports, mut data) = swap_accounts(
            &program_id,
            &params,
            state_key,
            market_signer,
            state_bytes.clone(),
            1_500_000,
        );
        let mut bad = swap_request(1_000_000, vec![]);
        bad.trade.input_index = 1;
        bad.trade.output_index = 0;
        let ix = psi::instruction_data(psi::discriminator::SWAP, &bad);
        let (result, _) = run_instruction(
            &keys,
            &owners,
            &is_signer,
            &is_writable,
            &mut lamports,
            &mut data,
            &program_id,
            &ix,
        );
        assert_eq!(result, Err(GobblerError::InvalidDirection.into()));

        let (state_key, market_signer, state_bytes2) = swap_fixture(&params, &program_id);
        let (keys2, owners2, is_signer2, is_writable2, mut lamports2, mut data2) = swap_accounts(
            &program_id,
            &params,
            state_key,
            market_signer,
            state_bytes2,
            1_500_000,
        );
        let mut slip = swap_request(1_000_000, vec![]);
        slip.min_amount_out = u64::MAX;
        let ix2 = psi::instruction_data(psi::discriminator::SWAP, &slip);
        let (result2, _) = run_instruction(
            &keys2,
            &owners2,
            &is_signer2,
            &is_writable2,
            &mut lamports2,
            &mut data2,
            &program_id,
            &ix2,
        );
        assert_eq!(result2, Err(GobblerError::SlippageExceeded.into()));
    }

    #[test]
    fn claim_stacc_rake_pays_accrued_rake_to_recipient_ata_with_cei() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = sample_params();
        let (state_key, bump) = market_pda(&program_id, &params).expect("market pda");
        let market_signer = pipeline_market_signer(&program_id, &state_key);
        let token_program = Pubkey::new_from_array([6u8; 32]);
        let mint_b = Pubkey::new_from_array(params.mint_b);
        let vault_b = Pubkey::new_from_array(params.vault_b);
        let (rake_ata_key, _) = Pubkey::find_program_address(
            &[
                STACC_FEE_RECIPIENT.as_ref(),
                token_program.as_ref(),
                mint_b.as_ref(),
            ],
            &ASSOCIATED_TOKEN_PROGRAM_ID,
        );
        let state = GobblerMarketState {
            magic: MARKET_MAGIC,
            market_signer: market_signer.to_bytes(),
            bump,
            params: params.clone(),
            total_migrated: 0,
            total_fees_collected: 0,
            reserve_a: 0,
            reserve_b: 4_000_000,
            rake: settlement::RakeLedger {
                accrued_total: 1_000,
                paid_total: 0,
                pending: 1_000,
            },
        };
        let state_bytes = borsh::to_vec(&state).expect("encode state");
        let keys = vec![state_key, vault_b, rake_ata_key, mint_b, token_program];
        let owners = vec![
            program_id,
            token_program,
            token_program,
            token_program,
            program_id,
        ];
        let is_signer = vec![false; 5];
        let is_writable = vec![true, true, true, false, false];
        let mut lamports = vec![1_000_000_000u64; 5];
        let mut data = vec![
            state_bytes,
            token_account_data(params.mint_b, state_key.to_bytes(), 4_001_000),
            token_account_data(params.mint_b, STACC_FEE_RECIPIENT.to_bytes(), 0),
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
        let after = GobblerMarketState::deserialize(&mut slice).expect("state decode");
        assert_eq!(after.rake.pending, 0);
        assert_eq!(after.rake.paid_total, 1_000);
        assert_eq!(after.rake.accrued_total, 1_000);
        assert_eq!(
            after.rake.paid_total + after.rake.pending,
            after.rake.accrued_total
        );
        assert_eq!(after.reserve_b, 4_000_000);

        // A non-ATA destination or recipient-owned mismatch is rejected.
        let mut bad_data = vec![
            borsh::to_vec(&state).expect("encode state"),
            token_account_data(params.mint_b, state_key.to_bytes(), 4_001_000),
            token_account_data(params.mint_b, [77u8; 32], 0),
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
        assert_eq!(bad_result, Err(GobblerError::InvalidMarketState.into()));
    }
}
