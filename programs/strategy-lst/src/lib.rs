// SPDX-License-Identifier: Apache-2.0
//! Pipeline strategy for all SOL-backed LSTs (vanilla SPL/Sanctum Stake Pools + permissionless
//! multi-LST Infinity-style basket), modeled on `staccDOTsol/permissionless-lst-engine`
//! (`5f7YRhNMtZxAANQQV4B78keMFGiz8gTvAHA4p3Dj3kLp`) and `okxlabs/Web3-DEX-Router-Solana-V1/pull/4`.
//!
//! On-chain settlement is self-contained in [`settlement`]: market state is a real PDA created
//! with System Transfer+Allocate+Assign, vaults are validated as owned by the market state PDA,
//! swaps read the real input vault balance and execute live `transfer_checked` CPIs signed by
//! the market state PDA (forwarding trailing transfer-hook accounts), and `stacc_rake` is
//! conserved, accrued and claimable.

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
use solana_sysvar::rent::Rent;
use solana_sysvar::Sysvar;

#[cfg(not(feature = "no-entrypoint"))]
use solana_program_entrypoint::entrypoint;

pub const SPL_STAKE_POOL_PROGRAM_ID: &str = "SPoo1Ku8WFXoNDMHPsrGSTSG1Y47rzgn41SLUNakuHy";
pub const SANCTUM_STAKE_POOL_PROGRAM_ID: &str = "SP12tWFxD9oJsVWNavTTBZvMbA6gkAmxtVgxdqvyvhY";
pub const PERMISSIONLESS_LST_ENGINE_ID: &str = "5f7YRhNMtZxAANQQV4B78keMFGiz8gTvAHA4p3Dj3kLp";
pub const MARKET_MAGIC: [u8; 8] = *b"LSTMKT01";
pub const MARKET_SEED: &[u8] = b"lst-market";
pub const MAX_POOL_FEE_BPS: u16 = 500;
pub const MAX_BASKET_LSTS: usize = 4;

/// Verified `@staccoverflow` mainnet fee recipient wallet.
pub const STACC_FEE_RECIPIENT: Pubkey =
    Pubkey::from_str_const(stacc_rake::STACC_FEE_RECIPIENT);
/// Associated Token Account program (`ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL`).
pub const ASSOCIATED_TOKEN_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL");

/// Fixed accounts passed after `pipeline_init_market`'s fixed accounts: one writable vault
/// account per mint in `params.mints` order, each owned (token authority) by the
/// `market_state` PDA.
pub mod init_strategy_accounts {
    pub const VAULT_START: usize = pipeline_strategy_interface::init_accounts::LEN;
    /// Minimum two vaults (the interface requires at least two mints).
    pub const LEN: usize = pipeline_strategy_interface::init_accounts::LEN + 2;
}

/// Accounts of the direct `claim_stacc_rake` instruction. Trailing accounts are forwarded
/// verbatim to `transfer_checked` as transfer-hook accounts.
pub mod claim_accounts {
    pub const MARKET_STATE: usize = 0;
    pub const VAULT: usize = 1;
    pub const RAKE_ATA: usize = 2;
    pub const MINT: usize = 3;
    pub const TOKEN_PROGRAM: usize = 4;
    pub const LEN: usize = 5;
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LstStrategyError {
    BadInitData = 7300,
    BadTradeRequest = 7301,
    InvalidMarketState = 7302,
    InvalidMarketSigner = 7303,
    InvalidFee = 7304,
    ExactOutUnsupported = 7305,
    InvalidMintIndex = 7306,
    ZeroSupply = 7307,
    ZeroAmount = 7308,
    ArithmeticOverflow = 7309,
    UnbackedLstRejected = 7310,
    ZeroQuoteOutput = 7311,
    InvalidProgramPin = 7312,
}

impl From<LstStrategyError> for ProgramError {
    fn from(e: LstStrategyError) -> Self {
        ProgramError::Custom(e as u32)
    }
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum LstMode {
    /// Single SPL / Sanctum Stake Pool pair (`mints[0]=wSOL`, `mints[1]=LST`).
    SingleStakePool,
    /// Permissionless multi-LST basket (`mints[0..k]` any verified SOL-backed LSTs).
    MultiLstBasket,
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct StakePoolSnapshot {
    pub stake_pool_program: [u8; 32],
    pub total_lamports: u64,
    pub pool_token_supply: u64,
    pub deposit_fee_bps: u16,
    pub withdraw_fee_bps: u16,
    pub t22_transfer_fee_bps: u16,
    /// Verified SOL-backed stake-pool flag (rejects unbacked/spoofed mints).
    pub verified_sol_backed: bool,
}

impl StakePoolSnapshot {
    pub fn validate(&self) -> Result<(), LstStrategyError> {
        let spl = Pubkey::from_str_const(SPL_STAKE_POOL_PROGRAM_ID).to_bytes();
        let sanctum = Pubkey::from_str_const(SANCTUM_STAKE_POOL_PROGRAM_ID).to_bytes();
        let engine = Pubkey::from_str_const(PERMISSIONLESS_LST_ENGINE_ID).to_bytes();
        if self.stake_pool_program != spl
            && self.stake_pool_program != sanctum
            && self.stake_pool_program != engine
        {
            return Err(LstStrategyError::InvalidProgramPin);
        }
        if !self.verified_sol_backed {
            return Err(LstStrategyError::UnbackedLstRejected);
        }
        if self.pool_token_supply == 0 || self.total_lamports == 0 {
            return Err(LstStrategyError::ZeroSupply);
        }
        if self.deposit_fee_bps > MAX_POOL_FEE_BPS
            || self.withdraw_fee_bps > MAX_POOL_FEE_BPS
            || self.t22_transfer_fee_bps as u64 >= BPS_DENOMINATOR
        {
            return Err(LstStrategyError::InvalidFee);
        }
        Ok(())
    }

    /// Backing value in lamports (rounded down strictly against attacker).
    pub fn lst_to_lamports(&self, lst_amount: u64) -> Result<u64, LstStrategyError> {
        self.validate()?;
        let t22 = ceil_bps(lst_amount, self.t22_transfer_fee_bps)?;
        let net_lst = lst_amount.saturating_sub(t22);
        let raw_lamports = mul_div_floor(net_lst, self.total_lamports, self.pool_token_supply)?;
        let wfee = ceil_bps(raw_lamports, self.withdraw_fee_bps)?;
        Ok(raw_lamports.saturating_sub(wfee))
    }

    /// Minted LSTs for `lamports_in` (rounded down strictly against attacker).
    pub fn lamports_to_lst(&self, lamports_in: u64) -> Result<u64, LstStrategyError> {
        self.validate()?;
        let dfee = ceil_bps(lamports_in, self.deposit_fee_bps)?;
        let net_lamports = lamports_in.saturating_sub(dfee);
        mul_div_floor(net_lamports, self.pool_token_supply, self.total_lamports)
    }
}

pub fn mul_div_floor(a: u64, b: u64, den: u64) -> Result<u64, LstStrategyError> {
    if den == 0 {
        return Err(LstStrategyError::ZeroSupply);
    }
    let v = (a as u128)
        .checked_mul(b as u128)
        .ok_or(LstStrategyError::ArithmeticOverflow)?
        / (den as u128);
    u64::try_from(v).map_err(|_| LstStrategyError::ArithmeticOverflow)
}

pub fn ceil_bps(amount: u64, bps: u16) -> Result<u64, LstStrategyError> {
    if amount == 0 || bps == 0 {
        return Ok(0);
    }
    let n = (amount as u128)
        .checked_mul(bps as u128)
        .ok_or(LstStrategyError::ArithmeticOverflow)?;
    u64::try_from(n.div_ceil(BPS_DENOMINATOR as u128))
        .map_err(|_| LstStrategyError::ArithmeticOverflow)
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct LstInitParams {
    pub mode: LstMode,
    pub mints: Vec<[u8; 32]>,
    pub vaults: Vec<[u8; 32]>,
    /// Index 0 is wSOL in `SingleStakePool` mode; each entry maps to its backing pool snapshot.
    pub pools: Vec<Option<StakePoolSnapshot>>,
    pub basket_fee_bps: u16,
    /// Optional creator referrer pubkey aligning with `programs/pipeline/src/referral.rs`.
    pub creator_referrer: [u8; 32],
}

impl LstInitParams {
    pub fn validate(&self) -> Result<(), LstStrategyError> {
        if self.mints.len() < 2
            || self.mints.len() > MAX_BASKET_LSTS
            || self.vaults.len() != self.mints.len()
            || self.pools.len() != self.mints.len()
            || self.basket_fee_bps > MAX_POOL_FEE_BPS
        {
            return Err(LstStrategyError::BadInitData);
        }
        for p in self.pools.iter().flatten() {
            p.validate()?;
        }
        Ok(())
    }

    pub fn digest(&self) -> Result<[u8; 32], LstStrategyError> {
        let enc = borsh::to_vec(self).map_err(|_| LstStrategyError::BadInitData)?;
        let mut h = Sha256::new();
        h.update(&enc);
        Ok(h.finalize().into())
    }
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct LstMarketState {
    pub magic: [u8; 8],
    pub market_signer: [u8; 32],
    /// Canonical bump for `[MARKET_SEED, digest(params)]`, letting the state PDA sign
    /// token transfers out of its vaults.
    pub bump: u8,
    pub params: LstInitParams,
    pub swap_count: u64,
    /// Recorded physical reserve of every vault in `params.vaults` order. Used as the
    /// donation-proof baseline for Pipeline Rule 2 input crediting.
    pub reserves: Vec<u64>,
    /// Conserved in-kind stacc rake ledger per vault/mint, with exact conservation
    /// `paid_total + pending == accrued_total` for each ledger.
    pub rakes: Vec<settlement::RakeLedger>,
}

/// Shared backing-value pricing function for both `pipeline_quote` and `pipeline_swap`.
/// Supports `wSOL <-> LST` AND direct `LST_A <-> LST_B` via lamport internal valuation.
pub fn quote_lst_swap(
    state: &LstMarketState,
    in_idx: u8,
    out_idx: u8,
    amount_in: u64,
) -> Result<u64, LstStrategyError> {
    if amount_in == 0 {
        return Err(LstStrategyError::ZeroAmount);
    }
    state.params.validate()?;
    let ii = in_idx as usize;
    let oi = out_idx as usize;
    if ii == oi || ii >= state.params.mints.len() || oi >= state.params.mints.len() {
        return Err(LstStrategyError::InvalidMintIndex);
    }

    let lamports = match state.params.pools[ii] {
        Some(in_pool) => in_pool.lst_to_lamports(amount_in)?,
        None => amount_in, // wSOL leg
    };
    let basket_fee = ceil_bps(lamports, state.params.basket_fee_bps)?;
    let net_lamports = lamports.saturating_sub(basket_fee);
    let out = match state.params.pools[oi] {
        Some(out_pool) => out_pool.lamports_to_lst(net_lamports)?,
        None => net_lamports, // wSOL leg
    };
    if out == 0 {
        return Err(LstStrategyError::ZeroQuoteOutput);
    }
    Ok(out)
}

pub fn market_pda(program_id: &Pubkey, params: &LstInitParams) -> Result<(Pubkey, u8), LstStrategyError> {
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

fn load_market(account: &AccountInfo, program_id: &Pubkey) -> Result<LstMarketState, ProgramError> {
    if account.owner != program_id {
        return Err(LstStrategyError::InvalidMarketState.into());
    }
    let data = account.try_borrow_data()?;
    if data.len() < 8 || data[..8] != MARKET_MAGIC {
        return Err(LstStrategyError::InvalidMarketState.into());
    }
    let mut slice: &[u8] = &data;
    LstMarketState::deserialize(&mut slice)
        .map_err(|_| LstStrategyError::InvalidMarketState.into())
}

fn store_market(account: &AccountInfo, state: &LstMarketState) -> ProgramResult {
    let enc = borsh::to_vec(state).map_err(|_| LstStrategyError::InvalidMarketState)?;
    let mut dst = account.try_borrow_mut_data()?;
    if dst.len() < enc.len() {
        return Err(ProgramError::AccountDataTooSmall);
    }
    dst[..enc.len()].copy_from_slice(&enc);
    Ok(())
}

/// Validates that `account` is the expected token account, holds `expected_mint`, and is
/// owned by `authority` (the `market_state` PDA owns every strategy vault).
fn validate_vault(
    account: &AccountInfo,
    expected_key: &[u8; 32],
    expected_mint: &[u8; 32],
    authority: &[u8; 32],
) -> ProgramResult {
    if account.key.to_bytes() != *expected_key {
        return Err(LstStrategyError::InvalidMarketState.into());
    }
    let data = account.try_borrow_data()?;
    if data.len() < settlement::TOKEN_ACCOUNT_MIN_LEN {
        return Err(ProgramError::InvalidAccountData);
    }
    if settlement::read_token_mint(&data)? != *expected_mint {
        return Err(LstStrategyError::InvalidMarketState.into());
    }
    if settlement::read_token_owner(&data)? != *authority {
        return Err(LstStrategyError::InvalidMarketState.into());
    }
    Ok(())
}

fn market_seed_bytes<'a>(
    digest: &'a [u8; 32],
    bump: &'a [u8; 1],
) -> [&'a [u8]; 3] {
    [MARKET_SEED, digest, bump]
}

fn process_init_market(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    instruction_data: &[u8],
) -> ProgramResult {
    let raw = psi::parse_instruction::<Vec<u8>>(psi::discriminator::INIT_MARKET, instruction_data)
        .ok_or(LstStrategyError::BadInitData)?;
    let params =
        LstInitParams::try_from_slice(&raw).map_err(|_| LstStrategyError::BadInitData)?;
    params.validate()?;
    if accounts.len() < init_accounts::LEN + params.mints.len() {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let (expected, bump) = market_pda(program_id, &params)?;
    let state_acc = &accounts[init_accounts::MARKET_STATE];
    if state_acc.key != &expected {
        return Err(LstStrategyError::InvalidMarketState.into());
    }
    let signer_key = pipeline_market_signer(program_id, state_acc.key);
    if accounts[init_accounts::MARKET_SIGNER].key != &signer_key {
        return Err(LstStrategyError::InvalidMarketSigner.into());
    }
    let payer = &accounts[init_accounts::PAYER];
    let system_program = &accounts[init_accounts::SYSTEM_PROGRAM];
    if system_program.key.to_bytes() != settlement::SYSTEM_PROGRAM_ID {
        return Err(ProgramError::IncorrectProgramId);
    }
    let state_key_bytes = state_acc.key.to_bytes();
    let mut reserves = Vec::with_capacity(params.mints.len());
    for (index, mint) in params.mints.iter().enumerate() {
        let vault_acc = &accounts[init_strategy_accounts::VAULT_START + index];
        validate_vault(
            vault_acc,
            &params.vaults[index],
            mint,
            &state_key_bytes,
        )?;
        let balance = {
            let data = vault_acc.try_borrow_data()?;
            settlement::read_token_amount(&data)?
        };
        reserves.push(balance);
    }
    let digest = params.digest()?;
    let rakes = vec![settlement::RakeLedger::default(); params.mints.len()];
    let state = LstMarketState {
        magic: MARKET_MAGIC,
        market_signer: signer_key.to_bytes(),
        bump,
        params,
        swap_count: 0,
        reserves,
        rakes,
    };
    let enc = borsh::to_vec(&state).map_err(|_| LstStrategyError::BadInitData)?;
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
    msg!("strategy-lst: initialized permissionless LST market");
    Ok(())
}

fn execute_swap(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    req: &SwapRequest,
) -> ProgramResult {
    if req.trade.mode != TradeMode::ExactIn {
        return Err(LstStrategyError::ExactOutUnsupported.into());
    }
    if accounts.len() < trade_accounts::LEN + 1 {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let state_acc = &accounts[trade_accounts::MARKET_STATE];
    let mut state = load_market(state_acc, program_id)?;
    let signer = &accounts[trade_accounts::MARKET_SIGNER];
    if !signer.is_signer || signer.key.to_bytes() != state.market_signer {
        return Err(LstStrategyError::InvalidMarketSigner.into());
    }
    let ii = req.trade.input_index as usize;
    let oi = req.trade.output_index as usize;
    if ii == oi || ii >= state.params.mints.len() || oi >= state.params.mints.len() {
        return Err(LstStrategyError::InvalidMintIndex.into());
    }
    let input_vault = &accounts[trade_accounts::INPUT_VAULT];
    let output_vault = &accounts[trade_accounts::LEN];
    let input_mint = &accounts[trade_accounts::INPUT_MINT];
    let output_mint = &accounts[trade_accounts::OUTPUT_MINT];
    let authority = state_acc.key.to_bytes();
    validate_vault(input_vault, &state.params.vaults[ii], &state.params.mints[ii], &authority)?;
    validate_vault(output_vault, &state.params.vaults[oi], &state.params.mints[oi], &authority)?;
    if input_mint.key.to_bytes() != state.params.mints[ii]
        || output_mint.key.to_bytes() != state.params.mints[oi]
    {
        return Err(LstStrategyError::InvalidMarketState.into());
    }
    let input_vault_balance = {
        let data = input_vault.try_borrow_data()?;
        settlement::read_token_amount(&data)?
    };
    let recorded_in_reserve = *state
        .reserves
        .get(ii)
        .ok_or(LstStrategyError::InvalidMarketState)?;
    let credited = settlement::credited_input_delta(
        input_vault_balance,
        recorded_in_reserve,
        req.amount_sent,
    );
    let gross_out = quote_lst_swap(&state, req.trade.input_index, req.trade.output_index, credited)?;

    // Conserved in-kind stacc rake via RakeLedger: net_out + rake == gross_out.
    let mut ledger = *state
        .rakes
        .get(oi)
        .ok_or(LstStrategyError::InvalidMarketState)?;
    let (net_out, _rake) =
        ledger.split_and_accrue(gross_out, stacc_rake::STACC_RAKE_BPS)?;
    if net_out.checked_add(_rake) != Some(gross_out) {
        return Err(LstStrategyError::ArithmeticOverflow.into());
    }

    let output_vault_balance = {
        let data = output_vault.try_borrow_data()?;
        settlement::read_token_amount(&data)?
    };
    if output_vault_balance < net_out {
        return Err(ProgramError::InsufficientFunds);
    }
    let next_output_reserve = output_vault_balance
        .checked_sub(net_out)
        .ok_or(ProgramError::InsufficientFunds)?;

    state.swap_count = state
        .swap_count
        .checked_add(1)
        .ok_or(LstStrategyError::ArithmeticOverflow)?;
    state.reserves[ii] = input_vault_balance;
    state.reserves[oi] = next_output_reserve;
    state.rakes[oi] = ledger;

    // Checks-effects-interactions: persist reserves and rake ledger before the transfer CPI.
    store_market(state_acc, &state)?;

    let digest = state.params.digest()?;
    let bump_seed = [state.bump];
    let seed_bytes = market_seed_bytes(&digest, &bump_seed);
    let signer_seeds: &[&[&[u8]]] = &[&seed_bytes];
    settlement::invoke_transfer_checked_signed(
        &accounts[trade_accounts::OUTPUT_TOKEN_PROGRAM],
        output_vault,
        output_mint,
        &accounts[trade_accounts::TRADER_OUTPUT],
        state_acc,
        net_out,
        &accounts[trade_accounts::LEN + 1..],
        signer_seeds,
    )?;
    msg!("strategy-lst: swap settled; output sent to trader and rake accrued");
    Ok(())
}

fn process_claim_stacc_rake(program_id: &Pubkey, accounts: &[AccountInfo]) -> ProgramResult {
    if accounts.len() < claim_accounts::LEN {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let state_acc = &accounts[claim_accounts::MARKET_STATE];
    let mut state = load_market(state_acc, program_id)?;
    let vault = &accounts[claim_accounts::VAULT];
    let rake_ata = &accounts[claim_accounts::RAKE_ATA];
    let mint = &accounts[claim_accounts::MINT];
    let token_program = &accounts[claim_accounts::TOKEN_PROGRAM];
    let vault_key = vault.key.to_bytes();
    let mint_key = mint.key.to_bytes();
    let mint_index = state
        .params
        .vaults
        .iter()
        .zip(state.params.mints.iter())
        .position(|(v, m)| *v == vault_key && *m == mint_key)
        .ok_or(LstStrategyError::InvalidMarketState)?;
    let (expected_ata, _) = Pubkey::find_program_address(
        &[
            STACC_FEE_RECIPIENT.as_ref(),
            token_program.key.as_ref(),
            mint.key.as_ref(),
        ],
        &ASSOCIATED_TOKEN_PROGRAM_ID,
    );
    if rake_ata.key != &expected_ata {
        return Err(LstStrategyError::InvalidMarketState.into());
    }
    {
        let data = rake_ata.try_borrow_data()?;
        if data.len() < settlement::TOKEN_ACCOUNT_MIN_LEN {
            return Err(ProgramError::InvalidAccountData);
        }
        if settlement::read_token_mint(&data)? != state.params.mints[mint_index]
            || settlement::read_token_owner(&data)? != STACC_FEE_RECIPIENT.to_bytes()
        {
            return Err(LstStrategyError::InvalidMarketState.into());
        }
    }
    validate_vault(vault, &state.params.vaults[mint_index], &state.params.mints[mint_index], &state_acc.key.to_bytes())?;
    let mut ledger = state.rakes[mint_index];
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
    // Checks-effects-interactions: persist claimed ledger and post-payout reserve before CPI.
    state.rakes[mint_index] = ledger;
    state.reserves[mint_index] = vault_balance
        .checked_sub(payout)
        .ok_or(ProgramError::InsufficientFunds)?;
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
    msg!("strategy-lst: paid accrued stacc rake to recipient ATA");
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
                mints: st.params.mints,
                vaults: st.params.vaults,
                supports_exact_out: false,
            };
            set_return_data(&psi::encode_market_info(&info, Some(0)));
            Ok(())
        }
        psi::discriminator::RESOLVE_ACCOUNTS => {
            let req = psi::parse_instruction::<ResolveRequest>(disc, instruction_data)
                .ok_or(LstStrategyError::BadTradeRequest)?;
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let st = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            let oi = req.trade.output_index as usize;
            let vault = *st
                .params
                .vaults
                .get(oi)
                .ok_or(LstStrategyError::InvalidMintIndex)?;
            let res = ResolveResult {
                accounts: vec![AccountRef { address: vault, writable: true }],
                complete: true,
            };
            let enc = borsh::to_vec(&res).map_err(|_| LstStrategyError::BadTradeRequest)?;
            set_return_data(&enc);
            Ok(())
        }
        psi::discriminator::QUOTE => {
            let req = psi::parse_instruction::<TradeRequest>(disc, instruction_data)
                .ok_or(LstStrategyError::BadTradeRequest)?;
            if req.mode != TradeMode::ExactIn {
                return Err(LstStrategyError::ExactOutUnsupported.into());
            }
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let st = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            let gross_out =
                quote_lst_swap(&st, req.input_index, req.output_index, req.amount)?;
            // Rule 1: pipeline_quote returns exact post-rake net, matching pipeline_swap.
            let (out, _rake) = stacc_rake::split_stacc_rake(gross_out);
            let enc = borsh::to_vec(&QuoteResult {
                amount_in: req.amount,
                amount_out: out,
            })
            .map_err(|_| LstStrategyError::BadTradeRequest)?;
            set_return_data(&enc);
            Ok(())
        }
        psi::discriminator::SWAP => {
            let req = psi::parse_instruction::<SwapRequest>(disc, instruction_data)
                .ok_or(LstStrategyError::BadTradeRequest)?;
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

    fn pool_a() -> StakePoolSnapshot {
        StakePoolSnapshot {
            stake_pool_program: Pubkey::from_str_const(SANCTUM_STAKE_POOL_PROGRAM_ID).to_bytes(),
            total_lamports: 20_240_000_000,
            pool_token_supply: 6_087_584_215,
            deposit_fee_bps: 10,
            withdraw_fee_bps: 22,
            t22_transfer_fee_bps: 150,
            verified_sol_backed: true,
        }
    }

    fn pool_b() -> StakePoolSnapshot {
        StakePoolSnapshot {
            stake_pool_program: Pubkey::from_str_const(SPL_STAKE_POOL_PROGRAM_ID).to_bytes(),
            total_lamports: 1_100_000_000_000,
            pool_token_supply: 1_000_000_000_000,
            deposit_fee_bps: 0,
            withdraw_fee_bps: 10,
            t22_transfer_fee_bps: 0,
            verified_sol_backed: true,
        }
    }

    fn basket_params() -> LstInitParams {
        LstInitParams {
            mode: LstMode::MultiLstBasket,
            mints: vec![[0u8; 32], [1u8; 32], [2u8; 32]],
            vaults: vec![[10u8; 32], [11u8; 32], [12u8; 32]],
            pools: vec![None, Some(pool_a()), Some(pool_b())],
            basket_fee_bps: 1,
            creator_referrer: [42u8; 32],
        }
    }

    fn basket() -> LstMarketState {
        LstMarketState {
            magic: MARKET_MAGIC,
            market_signer: [3u8; 32],
            bump: 255,
            params: basket_params(),
            swap_count: 0,
            reserves: vec![0; 3],
            rakes: vec![settlement::RakeLedger::default(); 3],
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
    fn single_and_multi_lst_roundtrip_never_creates_value() {
        let st = basket();
        let in_sol = 1_000_000_000u64;
        let lst_a = quote_lst_swap(&st, 0, 1, in_sol).expect("sol to lst a");
        let lst_b = quote_lst_swap(&st, 1, 2, lst_a).expect("lst a to lst b");
        let back_sol = quote_lst_swap(&st, 2, 0, lst_b).expect("lst b to sol");
        assert!(back_sol < in_sol, "roundtrip must never mint lamports");
        assert!(lst_a > 0 && lst_b > 0);
    }

    #[test]
    fn rejects_unbacked_and_unpinned_stake_pools() {
        let mut st = basket();
        if let Some(ref mut p) = st.params.pools[1] {
            p.verified_sol_backed = false;
        }
        assert_eq!(
            quote_lst_swap(&st, 0, 1, 1_000_000).unwrap_err(),
            LstStrategyError::UnbackedLstRejected
        );
        let mut st2 = basket();
        if let Some(ref mut p) = st2.params.pools[2] {
            p.stake_pool_program = [99u8; 32];
        }
        assert_eq!(
            quote_lst_swap(&st2, 0, 2, 1_000_000).unwrap_err(),
            LstStrategyError::InvalidProgramPin
        );
    }

    #[test]
    fn handles_zero_supply_and_large_values_safely() {
        let mut st = basket();
        if let Some(ref mut p) = st.params.pools[2] {
            p.pool_token_supply = 0;
        }
        assert_eq!(
            quote_lst_swap(&st, 0, 2, 1_000_000).unwrap_err(),
            LstStrategyError::ZeroSupply
        );
        let st_ok = basket();
        assert!(quote_lst_swap(&st_ok, 0, 2, u64::MAX / 1000).is_ok());
    }

    #[test]
    fn init_market_creates_pda_and_validates_pda_owned_vaults() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = basket_params();
        let (state_key, bump) = market_pda(&program_id, &params).expect("market pda");
        let market_signer = pipeline_market_signer(&program_id, &state_key);
        let system_program = Pubkey::new_from_array(settlement::SYSTEM_PROGRAM_ID);
        let payer = Pubkey::new_from_array([40u8; 32]);
        let vault_keys: Vec<Pubkey> = params.vaults.iter().map(|v| Pubkey::new_from_array(*v)).collect();
        let mut keys = vec![market_signer, state_key, payer, system_program];
        keys.extend(vault_keys.iter().copied());
        let owners = vec![system_program; keys.len()];
        let mut is_signer = vec![false; keys.len()];
        is_signer[init_accounts::MARKET_SIGNER] = true;
        is_signer[init_accounts::PAYER] = true;
        let mut is_writable = vec![false; keys.len()];
        is_writable[init_accounts::MARKET_STATE] = true;
        is_writable[init_accounts::PAYER] = true;
        for i in 0..vault_keys.len() {
            is_writable[init_strategy_accounts::VAULT_START + i] = true;
        }
        let mut lamports = vec![1_000_000_000u64; keys.len()];
        let mut data = vec![
            vec![],
            vec![0u8; 4096],
            vec![],
            vec![],
        ];
        for (i, _vault) in params.vaults.iter().enumerate() {
            data.push(token_account_data(
                params.mints[i],
                state_key.to_bytes(),
                500_000 + i as u64,
            ));
        }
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
        let mut slice: &[u8] = &out[init_accounts::MARKET_STATE];
        let state = LstMarketState::deserialize(&mut slice).expect("state decode");
        assert_eq!(state.magic, MARKET_MAGIC);
        assert_eq!(state.market_signer, market_signer.to_bytes());
        assert_eq!(state.bump, bump);
        assert_eq!(state.reserves, vec![500_000, 500_001, 500_002]);
        assert_eq!(state.rakes.len(), 3);

        // A vault whose token authority is not the market_state PDA is rejected.
        let mut bad_data = data.clone();
        bad_data[init_strategy_accounts::VAULT_START] =
            token_account_data(params.mints[0], [99u8; 32], 500_000);
        let mut bad_lamports = vec![1_000_000_000u64; keys.len()];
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
        assert_eq!(bad_result, Err(LstStrategyError::InvalidMarketState.into()));
    }

    fn swap_fixture(
        params: &LstInitParams,
        program_id: &Pubkey,
    ) -> (Pubkey, Pubkey, LstMarketState) {
        let (state_key, bump) = market_pda(program_id, params).expect("market pda");
        let market_signer = pipeline_market_signer(program_id, &state_key);
        let state = LstMarketState {
            magic: MARKET_MAGIC,
            market_signer: market_signer.to_bytes(),
            bump,
            params: params.clone(),
            swap_count: 0,
            reserves: vec![500_000, 5_000_000, 2_000_000],
            rakes: vec![settlement::RakeLedger::default(); params.vaults.len()],
        };
        (state_key, market_signer, state)
    }

    fn swap_request(
        input_index: u8,
        output_index: u8,
        amount_sent: u64,
    ) -> SwapRequest {
        SwapRequest {
            trade: TradeRequest {
                mode: TradeMode::ExactIn,
                input_index,
                output_index,
                amount: amount_sent,
                trader: Some([8u8; 32]),
                extra: vec![],
            },
            amount_sent,
            min_amount_out: 1,
        }
    }

    fn swap_accounts(
        program_id: &Pubkey,
        params: &LstInitParams,
        state_key: Pubkey,
        market_signer: Pubkey,
        state_bytes: Vec<u8>,
        in_idx: usize,
        out_idx: usize,
        input_vault_balance: u64,
        output_vault_balance: u64,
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
        let in_mint = Pubkey::new_from_array(params.mints[in_idx]);
        let out_mint = Pubkey::new_from_array(params.mints[out_idx]);
        let in_vault = Pubkey::new_from_array(params.vaults[in_idx]);
        let out_vault = Pubkey::new_from_array(params.vaults[out_idx]);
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
            in_vault,
            in_mint,
            out_mint,
            token_program,
            token_program,
            out_vault,
            hook_program,
        ];
        let mut owners = vec![system_program; 12];
        owners[trade_accounts::MARKET_STATE] = *program_id;
        owners[trade_accounts::INPUT_MINT] = token_program;
        owners[trade_accounts::OUTPUT_MINT] = token_program;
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
            token_account_data(params.mints[out_idx], [0u8; 32], 0),
            token_account_data(params.mints[in_idx], state_key.to_bytes(), input_vault_balance),
            mint_data(6),
            mint_data(6),
            vec![],
            vec![],
            token_account_data(params.mints[out_idx], state_key.to_bytes(), output_vault_balance),
            vec![],
        ];
        (keys, owners, is_signer, is_writable, lamports, data)
    }

    #[test]
    fn swap_reads_real_vault_credits_quote_accrues_rake_and_updates_reserves() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = basket_params();
        let (state_key, market_signer, state) = swap_fixture(&params, &program_id);
        let expected_out =
            quote_lst_swap(&state, 0, 1, 1_000_000).expect("expected quote");
        let state_bytes = borsh::to_vec(&state).expect("encode state");
        // Recorded input reserve = 500_000; router sends 1_000_000 -> vault holds 1_500_000.
        let (keys, owners, is_signer, is_writable, mut lamports, mut data) = swap_accounts(
            &program_id,
            &params,
            state_key,
            market_signer,
            state_bytes,
            0,
            1,
            1_500_000,
            5_000_000,
        );
        let req = swap_request(0, 1, 1_000_000);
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
        let after = LstMarketState::deserialize(&mut slice).expect("state decode");
        assert_eq!(after.swap_count, 1);
        assert_eq!(after.reserves[0], 1_500_000);
        assert_eq!(after.reserves[1], 5_000_000 - (expected_out - expected_out * 1 / 10_000));
        let rake = after.rakes[1];
        assert_eq!(rake.accrued_total, expected_out * 1 / 10_000);
        assert_eq!(rake.pending, rake.accrued_total);
        assert_eq!(rake.paid_total, 0);
        assert_eq!(rake.paid_total + rake.pending, rake.accrued_total);
    }

    #[test]
    fn swap_donation_beyond_amount_sent_is_not_credited() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = basket_params();
        let (state_key, market_signer, state) = swap_fixture(&params, &program_id);
        let state_bytes = borsh::to_vec(&state).expect("encode state");
        // 500_000 reserve + 1_000_000 sent + 777_777 donated directly.
        let (keys, owners, is_signer, is_writable, mut lamports, mut data) = swap_accounts(
            &program_id,
            &params,
            state_key,
            market_signer,
            state_bytes,
            0,
            1,
            2_277_777,
            5_000_000,
        );
        let req = swap_request(0, 1, 1_000_000);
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
        let after = LstMarketState::deserialize(&mut slice).expect("state decode");
        let before_state = swap_fixture(&params, &program_id).2;
        let expected_gross =
            quote_lst_swap(&before_state, 0, 1, 1_000_000).expect("expected quote");
        assert_eq!(after.rakes[1].accrued_total, expected_gross * 1 / 10_000);
        assert_eq!(after.reserves[0], 2_277_777);
    }

    #[test]
    fn claim_stacc_rake_pays_accrued_rake_to_recipient_ata_with_cei() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = basket_params();
        let (state_key, bump) = market_pda(&program_id, &params).expect("market pda");
        let market_signer = pipeline_market_signer(&program_id, &state_key);
        let token_program = Pubkey::new_from_array([6u8; 32]);
        let mint = Pubkey::new_from_array(params.mints[1]);
        let vault = Pubkey::new_from_array(params.vaults[1]);
        let (rake_ata_key, _) = Pubkey::find_program_address(
            &[
                STACC_FEE_RECIPIENT.as_ref(),
                token_program.as_ref(),
                mint.as_ref(),
            ],
            &ASSOCIATED_TOKEN_PROGRAM_ID,
        );
        let mut state = basket();
        state.params = params.clone();
        state.market_signer = market_signer.to_bytes();
        state.bump = bump;
        state.reserves = vec![500_000, 4_001_000, 2_000_000];
        state.rakes = vec![
            settlement::RakeLedger::default(),
            settlement::RakeLedger {
                accrued_total: 1_000,
                paid_total: 0,
                pending: 1_000,
            },
            settlement::RakeLedger::default(),
        ];
        let state_bytes = borsh::to_vec(&state).expect("encode state");
        let keys = vec![state_key, vault, rake_ata_key, mint, token_program];
        let owners = vec![program_id, token_program, token_program, token_program, program_id];
        let is_signer = vec![false; 5];
        let is_writable = vec![true, true, true, false, false];
        let mut lamports = vec![1_000_000_000u64; 5];
        let mut data = vec![
            state_bytes,
            token_account_data(params.mints[1], state_key.to_bytes(), 4_001_000),
            token_account_data(params.mints[1], STACC_FEE_RECIPIENT.to_bytes(), 0),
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
        let after = LstMarketState::deserialize(&mut slice).expect("state decode");
        assert_eq!(after.rakes[1].pending, 0);
        assert_eq!(after.rakes[1].paid_total, 1_000);
        assert_eq!(after.rakes[1].accrued_total, 1_000);
        assert_eq!(after.reserves[1], 4_000_000);
        assert_eq!(after.rakes[0], settlement::RakeLedger::default());

        // A non-ATA destination or recipient-owned mismatch is rejected.
        let mut bad_data = vec![
            borsh::to_vec(&state).expect("encode state"),
            token_account_data(params.mints[1], state_key.to_bytes(), 4_001_000),
            token_account_data(params.mints[1], [77u8; 32], 0),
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
        assert_eq!(bad_result, Err(LstStrategyError::InvalidMarketState.into()));
    }
}
