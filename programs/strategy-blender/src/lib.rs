// SPDX-License-Identifier: Apache-2.0
//! Pipeline strategy for BlenderVaults (`8gyrzc...8XXQ`, `9ENg28...43k7`, `55U6wi...Kwen`)
//! and `delta-LP` tokenized delta-neutral vaults on Solana.
//!
//! Implements the exact master hedge split from `staccDOTsol/blender-vaults`:
//! - Cash-and-Carry (`w_b = 1`): `f_spot = L / (L + 1)`, `f_perp = 1 / (L + 1)`.
//! - CPMM / CLMM Delta-Neutral LP (`w_b in [0, BPS]`): `f_LP = L / (L + w_b)`, `f_perp = w_b / (L + w_b)`.
//! - Holder-protective NAV share mint/redeem (`floor(net_in * supply / nav)`).
//!
//! On-chain settlement is self-contained in [`settlement`]: market state is a real PDA created
//! with System Transfer+Allocate+Assign (rent paid by `payer[2]`, never reassigning/allocating
//! the payer), vaults are validated as owned by the market state PDA, swaps execute live
//! `transfer_checked` CPIs signed by the market state PDA forwarding trailing hook accounts,
//! and the transparent `10 bps` stacc rake is conserved, accrued and claimable via CEI.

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

pub const BLENDER_VAULTS_ID: &str = "8gyrzcYivmXj4itFgTTbXbdnusVUQRQ6AyqhQvqo8XXQ";
pub const BLENDER_VENUE_ID: &str = "9ENg28pf5XrzQb9syLZyb9VWmUT4widnNyR3aaCN43k7";
pub const BLENDER_BINARY_ID: &str = "55U6wiXKCSjh8YzN1hmcaag2cEmRKW7NXGVpC15dKwen";
pub const MARKET_MAGIC: [u8; 8] = *b"BLENDRV1";
pub const MARKET_SEED: &[u8] = b"blender-market";
pub const MAX_LEVERAGE_BPS: u32 = 200_000; // 20x cap
pub const MAX_HEDGE_FEE_BPS: u16 = 500;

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
    /// Writable share vault, owned (token authority) by the `market_state` PDA.
    pub const SHARE_VAULT: usize = pipeline_strategy_interface::init_accounts::LEN + 1;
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
pub enum BlenderError {
    BadInitData = 7600,
    BadTradeRequest = 7601,
    InvalidMarketState = 7602,
    InvalidMarketSigner = 7603,
    InvalidParams = 7604,
    ExactOutUnsupported = 7605,
    InvalidDirection = 7606,
    ZeroAmount = 7607,
    ZeroQuoteOutput = 7608,
    InsufficientNav = 7609,
    ArithmeticOverflow = 7610,
}

impl From<BlenderError> for ProgramError {
    fn from(e: BlenderError) -> Self {
        ProgramError::Custom(e as u32)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeltaNeutralSplit {
    pub lp_bps: u16,
    pub perp_bps: u16,
}

/// Exact conserved split `f_LP = L / (L + w_b)`, `f_perp = w_b / (L + w_b)`.
/// `leverage_bps`: `10_000` = 1x, `30_000` = 3x. `base_weight_bps`: `10_000` = spot, `5_000` = CPMM.
pub fn delta_neutral_split(leverage_bps: u32, base_weight_bps: u16) -> Result<DeltaNeutralSplit, BlenderError> {
    if leverage_bps == 0
        || leverage_bps > MAX_LEVERAGE_BPS
        || base_weight_bps as u64 > BPS_DENOMINATOR
    {
        return Err(BlenderError::InvalidParams);
    }
    let den = (leverage_bps as u128)
        .checked_add(base_weight_bps as u128)
        .ok_or(BlenderError::ArithmeticOverflow)?;
    let lp_bps = ((leverage_bps as u128)
        .checked_mul(BPS_DENOMINATOR as u128)
        .ok_or(BlenderError::ArithmeticOverflow)?
        / den) as u16;
    let perp_bps = (BPS_DENOMINATOR as u16).saturating_sub(lp_bps);
    Ok(DeltaNeutralSplit { lp_bps, perp_bps })
}

pub fn mul_div_floor(a: u64, b: u64, den: u64) -> Result<u64, BlenderError> {
    if den == 0 {
        return Err(BlenderError::InsufficientNav);
    }
    let v = (a as u128)
        .checked_mul(b as u128)
        .ok_or(BlenderError::ArithmeticOverflow)?
        / (den as u128);
    u64::try_from(v).map_err(|_| BlenderError::ArithmeticOverflow)
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlenderInitParams {
    pub quote_mint: [u8; 32],
    pub share_mint: [u8; 32],
    pub quote_vault: [u8; 32],
    pub share_vault: [u8; 32],
    pub leverage_bps: u32,
    pub base_weight_bps: u16,
    pub entry_fee_bps: u16,
    pub exit_fee_bps: u16,
    pub binary_hedge_enabled: bool,
}

impl BlenderInitParams {
    pub fn validate(&self) -> Result<(), BlenderError> {
        if self.quote_mint == self.share_mint
            || self.quote_vault == self.share_vault
            || self.entry_fee_bps > MAX_HEDGE_FEE_BPS
            || self.exit_fee_bps > MAX_HEDGE_FEE_BPS
        {
            return Err(BlenderError::InvalidParams);
        }
        let _ = delta_neutral_split(self.leverage_bps, self.base_weight_bps)?;
        Ok(())
    }

    pub fn digest(&self) -> Result<[u8; 32], BlenderError> {
        let enc = borsh::to_vec(self).map_err(|_| BlenderError::BadInitData)?;
        let mut h = Sha256::new();
        h.update(&enc);
        Ok(h.finalize().into())
    }
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct BlenderMarketState {
    pub magic: [u8; 8],
    pub market_signer: [u8; 32],
    /// Canonical bump for `[MARKET_SEED, digest(params)]`, letting the state PDA sign
    /// token transfers out of its vaults.
    pub bump: u8,
    pub params: BlenderInitParams,
    pub total_nav_quote: u64,
    pub share_supply: u64,
    pub last_sync_slot: u64,
    /// Recorded unencumbered reserve of the quote vault (Rule 2 baseline).
    pub quote_reserve: u64,
    /// Recorded unencumbered reserve of the share vault (Rule 2 baseline).
    pub share_reserve: u64,
    /// Conserved transparent stacc rake ledger denominated in share tokens.
    pub rake: settlement::RakeLedger,
    /// Conserved transparent stacc rake ledger denominated in quote tokens.
    pub quote_rake: settlement::RakeLedger,
}

pub fn quote_blender(
    st: &BlenderMarketState,
    in_idx: u8,
    out_idx: u8,
    amount_in: u64,
) -> Result<(u64, u64, u64), BlenderError> {
    if amount_in == 0 {
        return Err(BlenderError::ZeroAmount);
    }
    st.params.validate()?;
    match (in_idx, out_idx) {
        // Deposit quote -> mint vault shares (bVAULT / bSHORT-Lx / bLONG-Lx)
        (0, 1) => {
            let fee = ((amount_in as u128 * st.params.entry_fee_bps as u128)
                .div_ceil(BPS_DENOMINATOR as u128)) as u64;
            let net = amount_in.saturating_sub(fee);
            let shares = if st.share_supply == 0 || st.total_nav_quote == 0 {
                net
            } else {
                mul_div_floor(net, st.share_supply, st.total_nav_quote)?
            };
            if shares == 0 {
                return Err(BlenderError::ZeroQuoteOutput);
            }
            let next_nav = st.total_nav_quote.checked_add(amount_in).ok_or(BlenderError::ArithmeticOverflow)?;
            let next_sup = st.share_supply.checked_add(shares).ok_or(BlenderError::ArithmeticOverflow)?;
            Ok((shares, next_nav, next_sup))
        }
        // Redeem vault shares -> quote
        (1, 0) => {
            if st.share_supply == 0 || st.total_nav_quote == 0 || amount_in > st.share_supply {
                return Err(BlenderError::InsufficientNav);
            }
            let gross_out = mul_div_floor(amount_in, st.total_nav_quote, st.share_supply)?;
            let fee = ((gross_out as u128 * st.params.exit_fee_bps as u128)
                .div_ceil(BPS_DENOMINATOR as u128)) as u64;
            let out = gross_out.saturating_sub(fee);
            if out == 0 {
                return Err(BlenderError::ZeroQuoteOutput);
            }
            let next_nav = st.total_nav_quote.checked_sub(out).ok_or(BlenderError::InsufficientNav)?;
            let next_sup = st.share_supply.checked_sub(amount_in).ok_or(BlenderError::InsufficientNav)?;
            Ok((out, next_nav, next_sup))
        }
        _ => Err(BlenderError::InvalidDirection),
    }
}

pub fn market_pda(program_id: &Pubkey, params: &BlenderInitParams) -> Result<(Pubkey, u8), BlenderError> {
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

fn load_market(account: &AccountInfo, program_id: &Pubkey) -> Result<BlenderMarketState, ProgramError> {
    if account.owner != program_id {
        return Err(BlenderError::InvalidMarketState.into());
    }
    let data = account.try_borrow_data()?;
    if data.len() < 8 || data[..8] != MARKET_MAGIC {
        return Err(BlenderError::InvalidMarketState.into());
    }
    let mut slice: &[u8] = &data;
    BlenderMarketState::deserialize(&mut slice)
        .map_err(|_| BlenderError::InvalidMarketState.into())
}

fn store_market(account: &AccountInfo, state: &BlenderMarketState) -> ProgramResult {
    let enc = borsh::to_vec(state).map_err(|_| BlenderError::InvalidMarketState)?;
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
        return Err(BlenderError::InvalidMarketState.into());
    }
    let data = account.try_borrow_data()?;
    if data.len() < settlement::TOKEN_ACCOUNT_MIN_LEN {
        return Err(ProgramError::InvalidAccountData);
    }
    if settlement::read_token_mint(&data)? != *expected_mint {
        return Err(BlenderError::InvalidMarketState.into());
    }
    if settlement::read_token_owner(&data)? != *authority {
        return Err(BlenderError::InvalidMarketState.into());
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
        .ok_or(BlenderError::BadInitData)?;
    let params =
        BlenderInitParams::try_from_slice(&raw).map_err(|_| BlenderError::BadInitData)?;
    params.validate()?;
    if accounts.len() < init_strategy_accounts::LEN {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let (expected, bump) = market_pda(program_id, &params)?;
    let state_acc = &accounts[init_accounts::MARKET_STATE];
    if state_acc.key != &expected {
        return Err(BlenderError::InvalidMarketState.into());
    }
    let signer_key = pipeline_market_signer(program_id, state_acc.key);
    if accounts[init_accounts::MARKET_SIGNER].key != &signer_key {
        return Err(BlenderError::InvalidMarketSigner.into());
    }
    let payer = &accounts[init_accounts::PAYER];
    let system_program = &accounts[init_accounts::SYSTEM_PROGRAM];
    if system_program.key.to_bytes() != settlement::SYSTEM_PROGRAM_ID {
        return Err(ProgramError::IncorrectProgramId);
    }
    let quote_vault_acc = &accounts[init_strategy_accounts::QUOTE_VAULT];
    let share_vault_acc = &accounts[init_strategy_accounts::SHARE_VAULT];
    let state_key_bytes = state_acc.key.to_bytes();
    validate_vault(
        quote_vault_acc,
        &params.quote_vault,
        &params.quote_mint,
        &state_key_bytes,
    )?;
    validate_vault(
        share_vault_acc,
        &params.share_vault,
        &params.share_mint,
        &state_key_bytes,
    )?;
    let quote_reserve = {
        let data = quote_vault_acc.try_borrow_data()?;
        settlement::read_token_amount(&data)?
    };
    let share_reserve = {
        let data = share_vault_acc.try_borrow_data()?;
        settlement::read_token_amount(&data)?
    };
    let digest = params.digest()?;
    let state = BlenderMarketState {
        magic: MARKET_MAGIC,
        market_signer: signer_key.to_bytes(),
        bump,
        params,
        total_nav_quote: 0,
        share_supply: 0,
        last_sync_slot: 0,
        quote_reserve,
        share_reserve,
        rake: settlement::RakeLedger::default(),
        quote_rake: settlement::RakeLedger::default(),
    };
    let enc = borsh::to_vec(&state).map_err(|_| BlenderError::BadInitData)?;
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
    msg!("strategy-blender: initialized delta-neutral vault market");
    Ok(())
}

fn execute_swap(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    req: &SwapRequest,
) -> ProgramResult {
    if req.trade.mode != TradeMode::ExactIn {
        return Err(BlenderError::ExactOutUnsupported.into());
    }
    if accounts.len() < trade_accounts::LEN + 1 {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let state_acc = &accounts[trade_accounts::MARKET_STATE];
    let mut state = load_market(state_acc, program_id)?;
    let signer = &accounts[trade_accounts::MARKET_SIGNER];
    if !signer.is_signer || signer.key.to_bytes() != state.market_signer {
        return Err(BlenderError::InvalidMarketSigner.into());
    }
    let (expected_in_vault, expected_in_mint, expected_out_vault, expected_out_mint) =
        match (req.trade.input_index, req.trade.output_index) {
            (0, 1) => (
                state.params.quote_vault,
                state.params.quote_mint,
                state.params.share_vault,
                state.params.share_mint,
            ),
            (1, 0) => (
                state.params.share_vault,
                state.params.share_mint,
                state.params.quote_vault,
                state.params.quote_mint,
            ),
            _ => return Err(BlenderError::InvalidDirection.into()),
        };
    let input_vault = &accounts[trade_accounts::INPUT_VAULT];
    let output_vault = &accounts[trade_accounts::LEN];
    if input_vault.key.to_bytes() != expected_in_vault
        || output_vault.key.to_bytes() != expected_out_vault
        || accounts[trade_accounts::INPUT_MINT].key.to_bytes() != expected_in_mint
        || accounts[trade_accounts::OUTPUT_MINT].key.to_bytes() != expected_out_mint
    {
        return Err(BlenderError::InvalidMarketState.into());
    }
    let vault_balance = {
        let data = input_vault.try_borrow_data()?;
        settlement::read_token_amount(&data)?
    };
    // Rule 2 baseline includes any pending rake sitting in the same vault so only the
    // present call's arrival can ever be credited.
    let recorded_reserve = if req.trade.input_index == 0 {
        state
            .quote_reserve
            .checked_add(state.quote_rake.pending)
            .ok_or(BlenderError::ArithmeticOverflow)?
    } else {
        state
            .share_reserve
            .checked_add(state.rake.pending)
            .ok_or(BlenderError::ArithmeticOverflow)?
    };
    let credited = settlement::credited_input_delta(vault_balance, recorded_reserve, req.amount_sent);
    let (gross_out, next_nav, next_sup) = quote_blender(
        &state,
        req.trade.input_index,
        req.trade.output_index,
        credited,
    )?;

    // Conserved in-kind stacc rake via the matching RakeLedger: net_out + rake == gross_out.
    let (net_out, _rake) = if req.trade.output_index == 1 {
        state.rake.split_and_accrue(gross_out, stacc_rake::STACC_RAKE_BPS)?
    } else {
        state
            .quote_rake
            .split_and_accrue(gross_out, stacc_rake::STACC_RAKE_BPS)?
    };

    // Update recorded unencumbered reserves.
    if req.trade.input_index == 0 {
        state.quote_reserve = state
            .quote_reserve
            .checked_add(credited)
            .ok_or(BlenderError::ArithmeticOverflow)?;
    } else {
        state.share_reserve = state
            .share_reserve
            .checked_add(credited)
            .ok_or(BlenderError::ArithmeticOverflow)?;
    }
    if req.trade.output_index == 1 {
        state.share_reserve = state
            .share_reserve
            .checked_sub(gross_out)
            .ok_or(ProgramError::InsufficientFunds)?;
    } else {
        state.quote_reserve = state
            .quote_reserve
            .checked_sub(gross_out)
            .ok_or(ProgramError::InsufficientFunds)?;
    }
    state.total_nav_quote = next_nav;
    state.share_supply = next_sup;

    let digest = state.params.digest()?;
    let bump_seed = [state.bump];
    let seed_bytes = market_seed_bytes(&digest, &bump_seed);
    let signer_seeds: &[&[&[u8]]] = &[&seed_bytes];
    // Effects before interactions.
    store_market(state_acc, &state)?;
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
    msg!("strategy-blender: swap settled; output sent to trader and rake accrued");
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
    let mint_bytes = mint.key.to_bytes();
    let expected_vault = if mint_bytes == state.params.share_mint {
        state.params.share_vault
    } else if mint_bytes == state.params.quote_mint {
        state.params.quote_vault
    } else {
        return Err(BlenderError::InvalidMarketState.into());
    };
    if vault.key.to_bytes() != expected_vault {
        return Err(BlenderError::InvalidMarketState.into());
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
        return Err(BlenderError::InvalidMarketState.into());
    }
    {
        let data = rake_ata.try_borrow_data()?;
        if data.len() < settlement::TOKEN_ACCOUNT_MIN_LEN {
            return Err(ProgramError::InvalidAccountData);
        }
        if settlement::read_token_mint(&data)? != mint_bytes
            || settlement::read_token_owner(&data)? != STACC_FEE_RECIPIENT.to_bytes()
        {
            return Err(BlenderError::InvalidMarketState.into());
        }
    }
    {
        let data = vault.try_borrow_data()?;
        if data.len() < settlement::TOKEN_ACCOUNT_MIN_LEN {
            return Err(ProgramError::InvalidAccountData);
        }
        if settlement::read_token_mint(&data)? != mint_bytes
            || settlement::read_token_owner(&data)? != state_acc.key.to_bytes()
        {
            return Err(BlenderError::InvalidMarketState.into());
        }
    }
    let payout = if mint_bytes == state.params.share_mint {
        state.rake.take_claimable()?
    } else {
        state.quote_rake.take_claimable()?
    };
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
    msg!("strategy-blender: paid accrued stacc rake to recipient ATA");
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
                mints: vec![st.params.quote_mint, st.params.share_mint],
                vaults: vec![st.params.quote_vault, st.params.share_vault],
                supports_exact_out: false,
            };
            set_return_data(&psi::encode_market_info(&info, Some(0)));
            Ok(())
        }
        psi::discriminator::RESOLVE_ACCOUNTS => {
            let req = psi::parse_instruction::<ResolveRequest>(disc, instruction_data)
                .ok_or(BlenderError::BadTradeRequest)?;
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let st = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            let out_vault = if req.trade.output_index == 1 {
                st.params.share_vault
            } else {
                st.params.quote_vault
            };
            let res = ResolveResult {
                accounts: vec![AccountRef { address: out_vault, writable: true }],
                complete: true,
            };
            let enc = borsh::to_vec(&res).map_err(|_| BlenderError::BadTradeRequest)?;
            set_return_data(&enc);
            Ok(())
        }
        psi::discriminator::QUOTE => {
            let req = psi::parse_instruction::<TradeRequest>(disc, instruction_data)
                .ok_or(BlenderError::BadTradeRequest)?;
            if req.mode != TradeMode::ExactIn {
                return Err(BlenderError::ExactOutUnsupported.into());
            }
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let st = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            let (gross_out, _, _) =
                quote_blender(&st, req.input_index, req.output_index, req.amount)?;
            // Rule 1: pipeline_quote returns exact post-rake net, matching pipeline_swap.
            let (out, _rake) = stacc_rake::split_stacc_rake(gross_out);
            let enc = borsh::to_vec(&QuoteResult { amount_in: req.amount, amount_out: out })
                .map_err(|_| BlenderError::BadTradeRequest)?;
            set_return_data(&enc);
            Ok(())
        }
        psi::discriminator::SWAP => {
            let req = psi::parse_instruction::<SwapRequest>(disc, instruction_data)
                .ok_or(BlenderError::BadTradeRequest)?;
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

    fn must<T, E: std::fmt::Debug>(result: Result<T, E>, what: &str) -> T {
        match result {
            Ok(value) => value,
            Err(err) => panic!("{what}: {err:?}"),
        }
    }

    fn must_some<T>(value: Option<T>, what: &str) -> T {
        match value {
            Some(inner) => inner,
            None => panic!("{what}: missing"),
        }
    }

    fn sample_params() -> BlenderInitParams {
        BlenderInitParams {
            quote_mint: [1u8; 32],
            share_mint: [2u8; 32],
            quote_vault: [4u8; 32],
            share_vault: [5u8; 32],
            leverage_bps: 30_000,
            base_weight_bps: 5_000,
            entry_fee_bps: 10,
            exit_fee_bps: 10,
            binary_hedge_enabled: true,
        }
    }

    fn sample_state() -> BlenderMarketState {
        BlenderMarketState {
            magic: MARKET_MAGIC,
            market_signer: [3u8; 32],
            bump: 255,
            params: sample_params(),
            total_nav_quote: 10_000_000,
            share_supply: 9_000_000,
            last_sync_slot: 100,
            quote_reserve: 500_000,
            share_reserve: 5_000_000,
            rake: settlement::RakeLedger::default(),
            quote_rake: settlement::RakeLedger::default(),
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

    #[allow(clippy::too_many_arguments)]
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
            let lamport = must_some(lamport_iter.next(), "lamport slot");
            let buffer = must_some(data_iter.next(), "data slot");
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
                must(account.try_borrow_data(), "borrow account data").to_vec()
            })
            .collect();
        (result, output)
    }

    #[test]
    fn master_split_conserved_spot_and_cpmm() {
        let cc = must(delta_neutral_split(30_000, 10_000), "3x split");
        assert_eq!((cc.lp_bps, cc.perp_bps), (7_500, 2_500));
        assert_eq!(cc.lp_bps + cc.perp_bps, 10_000);
        let cpmm = must(delta_neutral_split(20_000, 5_000), "2x cpmm split");
        assert_eq!((cpmm.lp_bps, cpmm.perp_bps), (8_000, 2_000));
    }

    #[test]
    fn nav_share_roundtrip_protects_holders() {
        let st = sample_state();
        let (shares, nav1, sup1) = must(quote_blender(&st, 0, 1, 1_000_000), "deposit quote");
        assert!((nav1 as u128 * st.share_supply as u128) >= (st.total_nav_quote as u128 * sup1 as u128));
        let mut st2 = st;
        st2.total_nav_quote = nav1;
        st2.share_supply = sup1;
        let (out, _, _) = must(quote_blender(&st2, 1, 0, shares), "redeem shares");
        assert!(out < 1_000_000);
    }

    #[test]
    fn init_market_creates_pda_and_validates_pda_owned_vaults() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = sample_params();
        let (state_key, bump) = must(market_pda(&program_id, &params), "market pda");
        let market_signer = pipeline_market_signer(&program_id, &state_key);
        let system_program = Pubkey::new_from_array(settlement::SYSTEM_PROGRAM_ID);
        let payer = Pubkey::new_from_array([40u8; 32]);
        let quote_vault = Pubkey::new_from_array(params.quote_vault);
        let share_vault = Pubkey::new_from_array(params.share_vault);
        let keys = [market_signer, state_key, payer, system_program, quote_vault, share_vault];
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
            token_account_data(params.share_mint, state_key.to_bytes(), 5_000_000),
        ];
        let ix = psi::instruction_data(
            psi::discriminator::INIT_MARKET,
            &must(borsh::to_vec(&params), "encode params"),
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
        let state = must(BlenderMarketState::deserialize(&mut slice), "state decode");
        assert_eq!(state.magic, MARKET_MAGIC);
        assert_eq!(state.market_signer, market_signer.to_bytes());
        assert_eq!(state.bump, bump);
        assert_eq!(state.quote_reserve, 500_000);
        assert_eq!(state.share_reserve, 5_000_000);
        assert_eq!(state.rake, settlement::RakeLedger::default());
        assert_eq!(state.quote_rake, settlement::RakeLedger::default());

        // A vault whose token authority is not the market_state PDA is rejected.
        let mut bad_data = vec![
            vec![],
            vec![0u8; 4096],
            vec![],
            vec![],
            token_account_data(params.quote_mint, [99u8; 32], 500_000),
            token_account_data(params.share_mint, state_key.to_bytes(), 5_000_000),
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
        assert_eq!(bad_result, Err(BlenderError::InvalidMarketState.into()));
    }

    fn swap_fixture(
        params: &BlenderInitParams,
        program_id: &Pubkey,
    ) -> (Pubkey, Pubkey, Vec<u8>) {
        let (state_key, bump) = must(market_pda(program_id, params), "market pda");
        let market_signer = pipeline_market_signer(program_id, &state_key);
        let state = BlenderMarketState {
            magic: MARKET_MAGIC,
            market_signer: market_signer.to_bytes(),
            bump,
            params: *params,
            total_nav_quote: 0,
            share_supply: 0,
            last_sync_slot: 0,
            quote_reserve: 500_000,
            share_reserve: 5_000_000,
            rake: settlement::RakeLedger::default(),
            quote_rake: settlement::RakeLedger::default(),
        };
        (state_key, market_signer, must(borsh::to_vec(&state), "encode state"))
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

    #[allow(clippy::too_many_arguments)]
    fn swap_accounts(
        program_id: &Pubkey,
        params: &BlenderInitParams,
        state_key: Pubkey,
        market_signer: Pubkey,
        state_bytes: Vec<u8>,
        input_is_quote: bool,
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
        let quote_mint = Pubkey::new_from_array(params.quote_mint);
        let share_mint = Pubkey::new_from_array(params.share_mint);
        let quote_vault = Pubkey::new_from_array(params.quote_vault);
        let share_vault = Pubkey::new_from_array(params.share_vault);
        let trader = Pubkey::new_from_array([50u8; 32]);
        let trader_input = Pubkey::new_from_array([51u8; 32]);
        let trader_output = Pubkey::new_from_array([52u8; 32]);
        let hook_program = Pubkey::new_from_array([60u8; 32]);
        let (in_vault, in_mint, out_mint, out_vault, out_reserve) = if input_is_quote {
            (quote_vault, quote_mint, share_mint, share_vault, 5_000_000)
        } else {
            (share_vault, share_mint, quote_mint, quote_vault, 6_000_000)
        };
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
            token_account_data(out_mint.to_bytes(), [0u8; 32], 0),
            token_account_data(in_mint.to_bytes(), state_key.to_bytes(), vault_balance),
            vec![],
            mint_data(6),
            vec![],
            vec![],
            token_account_data(out_mint.to_bytes(), state_key.to_bytes(), out_reserve),
            vec![],
        ];
        (keys, owners, is_signer, is_writable, lamports, data)
    }

    #[test]
    fn swap_reads_real_vault_credits_entry_fee_accrues_rake_and_updates_reserves() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = sample_params();
        let (state_key, market_signer, state_bytes) = swap_fixture(&params, &program_id);
        // Recorded quote reserve = 500_000; router sends 1_000_000 -> vault holds 1_500_000.
        let (keys, owners, is_signer, is_writable, mut lamports, mut data) = swap_accounts(
            &program_id,
            &params,
            state_key,
            market_signer,
            state_bytes,
            true,
            1_500_000,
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
        let state = must(BlenderMarketState::deserialize(&mut slice), "state decode");
        // quote_blender deposit: fee = ceil(1_000_000 * 10 / 10_000) = 1_000,
        // net = 999_000, shares minted 1:1 on fresh supply = 999_000.
        // rake = floor(999_000 * 10 / 10_000) = 999, net_out = 998_001.
        assert_eq!(state.total_nav_quote, 1_000_000);
        assert_eq!(state.share_supply, 999_000);
        assert_eq!(state.quote_reserve, 1_500_000);
        assert_eq!(state.share_reserve, 5_000_000 - 999_000);
        assert_eq!(state.rake.accrued_total, 999);
        assert_eq!(state.rake.pending, 999);
        assert_eq!(state.rake.paid_total, 0);
        assert_eq!(state.rake.paid_total + state.rake.pending, state.rake.accrued_total);
        assert_eq!(state.quote_rake, settlement::RakeLedger::default());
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
            true,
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
        let state = must(BlenderMarketState::deserialize(&mut slice), "state decode");
        // Only the 1_000_000 sent is credited; the 777_777 donation is ignored.
        assert_eq!(state.total_nav_quote, 1_000_000);
        assert_eq!(state.share_supply, 999_000);
        assert_eq!(state.quote_reserve, 1_500_000);
    }

    #[test]
    fn swap_redeem_credits_shares_and_accrues_quote_rake() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = sample_params();
        let (state_key, bump) = must(market_pda(&program_id, &params), "market pda");
        let market_signer = pipeline_market_signer(&program_id, &state_key);
        let state = BlenderMarketState {
            magic: MARKET_MAGIC,
            market_signer: market_signer.to_bytes(),
            bump,
            params,
            total_nav_quote: 10_000_000,
            share_supply: 9_000_000,
            last_sync_slot: 0,
            quote_reserve: 6_000_000,
            share_reserve: 4_000_000,
            rake: settlement::RakeLedger::default(),
            quote_rake: settlement::RakeLedger::default(),
        };
        let state_bytes = must(borsh::to_vec(&state), "encode state");
        let (keys, owners, is_signer, is_writable, mut lamports, mut data) = swap_accounts(
            &program_id,
            &params,
            state_key,
            market_signer,
            state_bytes,
            false,
            5_000_000,
        );
        let req = SwapRequest {
            trade: TradeRequest {
                mode: TradeMode::ExactIn,
                input_index: 1,
                output_index: 0,
                amount: 1_000_000,
                trader: Some([8u8; 32]),
                extra: vec![],
            },
            amount_sent: 1_000_000,
            min_amount_out: 1,
        };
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
        let state = must(BlenderMarketState::deserialize(&mut slice), "state decode");
        // Redeem 1_000_000 shares: gross = floor(1_000_000 * 10_000_000 / 9_000_000) = 1_111_111.
        // Exit fee = ceil(1_111_111 * 10 / 10_000) = 1_112 -> out = 1_109_999.
        // Rake = floor(1_109_999 * 10 / 10_000) = 1_109.
        assert_eq!(state.total_nav_quote, 10_000_000 - 1_109_999);
        assert_eq!(state.share_supply, 8_000_000);
        assert_eq!(state.share_reserve, 5_000_000);
        assert_eq!(state.quote_reserve, 6_000_000 - 1_109_999);
        assert_eq!(state.quote_rake.accrued_total, 1_109);
        assert_eq!(state.quote_rake.pending, 1_109);
        assert_eq!(state.rake, settlement::RakeLedger::default());
    }

    #[test]
    fn claim_stacc_rake_pays_accrued_share_rake_to_recipient_ata_with_cei() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = sample_params();
        let (state_key, bump) = must(market_pda(&program_id, &params), "market pda");
        let market_signer = pipeline_market_signer(&program_id, &state_key);
        let token_program = Pubkey::new_from_array([6u8; 32]);
        let share_mint = Pubkey::new_from_array(params.share_mint);
        let share_vault = Pubkey::new_from_array(params.share_vault);
        let (rake_ata_key, _) = Pubkey::find_program_address(
            &[
                STACC_FEE_RECIPIENT.as_ref(),
                token_program.as_ref(),
                share_mint.as_ref(),
            ],
            &ASSOCIATED_TOKEN_PROGRAM_ID,
        );
        let state = BlenderMarketState {
            magic: MARKET_MAGIC,
            market_signer: market_signer.to_bytes(),
            bump,
            params,
            total_nav_quote: 1_000_000,
            share_supply: 999_000,
            last_sync_slot: 0,
            quote_reserve: 1_500_000,
            share_reserve: 4_001_000,
            rake: settlement::RakeLedger {
                accrued_total: 999,
                paid_total: 0,
                pending: 999,
            },
            quote_rake: settlement::RakeLedger::default(),
        };
        let state_bytes = must(borsh::to_vec(&state), "encode state");
        let keys = vec![state_key, share_vault, rake_ata_key, share_mint, token_program];
        let owners = vec![program_id, token_program, token_program, token_program, program_id];
        let is_signer = vec![false; 5];
        let is_writable = vec![true, true, true, false, false];
        let mut lamports = vec![1_000_000_000u64; 5];
        let mut data = vec![
            state_bytes,
            token_account_data(state.params.share_mint, state_key.to_bytes(), 4_001_999),
            token_account_data(state.params.share_mint, STACC_FEE_RECIPIENT.to_bytes(), 0),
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
        let after = must(BlenderMarketState::deserialize(&mut slice), "state decode");
        assert_eq!(after.rake.pending, 0);
        assert_eq!(after.rake.paid_total, 999);
        assert_eq!(after.rake.accrued_total, 999);
        assert_eq!(after.rake.paid_total + after.rake.pending, after.rake.accrued_total);
        assert_eq!(after.share_reserve, 4_001_000);
        assert_eq!(after.quote_rake, settlement::RakeLedger::default());

        // A non-ATA destination or recipient-owned mismatch is rejected.
        let mut bad_data = vec![
            must(borsh::to_vec(&state), "encode state"),
            token_account_data(state.params.share_mint, state_key.to_bytes(), 4_001_999),
            token_account_data(state.params.share_mint, [77u8; 32], 0),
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
        assert_eq!(bad_result, Err(BlenderError::InvalidMarketState.into()));
    }
}
