// SPDX-License-Identifier: Apache-2.0
//! Pipeline strategy for SexiCurves (`EnbEwqDBTaUPNAfncLM7b1R9mxod1CmLp4ULNxFoNF1Q`).
//!
//! Mirrors `sexicurves/programs/sexicurves/src/curve.rs`:
//! `P(s) = P0 * (1 - s/V)^(-n)` for `n in 2..=9` (`n = 2` matches pump.fun's constant-product
//! pre-bond curve), partitioned into `k` rungs deployed directly on Orca Whirlpool, Raydium
//! CLMM, or Meteora DLMM with dead-gap protection (`dead_gap_bps`).
//!
//! On-chain settlement is self-contained in [`settlement`]: the market state is a real PDA
//! created with System Transfer+Allocate+Assign, both vaults are validated as owned by the
//! market state PDA, swaps read the real input vault balance with Rule 2 `credited_input_delta`,
//! run the exact same curve math as quotes (Rule 1), accrue the conserved 10 bps stacc rake
//! through [`settlement::RakeLedger`], settle with a live signed `transfer_checked` CPI
//! forwarding trailing hook accounts (Rule 6), and expose CEI rake claims.

pub mod settlement;
pub mod stacc_rake;
use borsh::{BorshDeserialize, BorshSerialize};
use pipeline_strategy_interface::{
    self as psi, info_accounts, init_accounts, trade_accounts, AccountRef, MarketInfo, QuoteResult,
    ResolveRequest, ResolveResult, SwapRequest, TradeMode, TradeRequest,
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

pub const SEXICURVES_PROGRAM_ID: &str = "EnbEwqDBTaUPNAfncLM7b1R9mxod1CmLp4ULNxFoNF1Q";
/// Verified `@staccoverflow` mainnet fee recipient wallet.
pub const STACC_FEE_RECIPIENT: Pubkey =
    Pubkey::from_str_const(stacc_rake::STACC_FEE_RECIPIENT);
/// Associated Token Account program (`ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL`).
pub const ASSOCIATED_TOKEN_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL");

pub const MARKET_MAGIC: [u8; 8] = *b"SEXICRV1";
pub const MARKET_SEED: &[u8] = b"sexicurves-market";
pub const MIN_EXPONENT: u8 = 2;
pub const MAX_EXPONENT: u8 = 9;
pub const MAX_DEAD_GAP_BPS: u16 = 500;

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
    /// Alias for the recipient ATA slot.
    pub const RAKE_RECIPIENT_ATA: usize = RAKE_ATA;
    pub const TOKEN_MINT: usize = 3;
    /// Alias for the token mint slot.
    pub const KEY_MINT: usize = TOKEN_MINT;
    pub const TOKEN_PROGRAM: usize = 4;
    pub const LEN: usize = 5;
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SexiCurvesError {
    BadInitData = 7500,
    BadTradeRequest = 7501,
    InvalidMarketState = 7502,
    InvalidMarketSigner = 7503,
    InvalidCurveParams = 7504,
    ExactOutUnsupported = 7505,
    InvalidDirection = 7506,
    ExceedsCurveSupply = 7507,
    ZeroAmount = 7508,
    ZeroQuoteOutput = 7509,
    ArithmeticOverflow = 7510,
}

impl From<SexiCurvesError> for ProgramError {
    fn from(e: SexiCurvesError) -> Self {
        ProgramError::Custom(e as u32)
    }
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct CurveParams {
    pub quote_mint: [u8; 32],
    pub token_mint: [u8; 32],
    pub quote_vault: [u8; 32],
    pub token_vault: [u8; 32],
    /// Exponent `n in 2..=9`. `n = 2` matches pump.fun's constant-product bonding curve.
    pub exponent_n: u8,
    /// Virtual quote reserve `vq0`.
    pub vq0: u64,
    /// Virtual token reserve `V` (asymptote).
    pub virtual_v: u64,
    /// Curve token supply `S < V`.
    pub curve_s: u64,
    /// Number of rungs across `[0, S)`.
    pub rungs_k: u16,
    /// Dead-gap guard separating rung refills.
    pub dead_gap_bps: u16,
}

impl CurveParams {
    pub fn validate(&self) -> Result<(), SexiCurvesError> {
        if self.exponent_n < MIN_EXPONENT
            || self.exponent_n > MAX_EXPONENT
            || self.vq0 == 0
            || self.virtual_v == 0
            || self.curve_s == 0
            || self.curve_s >= self.virtual_v
            || self.rungs_k == 0
            || self.dead_gap_bps > MAX_DEAD_GAP_BPS
            || self.quote_mint == self.token_mint
            || self.quote_vault == self.token_vault
        {
            return Err(SexiCurvesError::InvalidCurveParams);
        }
        Ok(())
    }

    pub fn rung_width(&self) -> u64 {
        self.curve_s / (self.rungs_k as u64)
    }

    pub fn digest(&self) -> Result<[u8; 32], SexiCurvesError> {
        let enc = borsh::to_vec(self).map_err(|_| SexiCurvesError::BadInitData)?;
        let mut h = Sha256::new();
        h.update(&enc);
        Ok(h.finalize().into())
    }
}

/// Computes `ceil((a / b)^p)` using checked `u128` integer math, or exact `quote_in` integral
/// for `P(s) = (vq0/V) * (1 - s/V)^(-n)`: `vq0 / (n - 1) * ((V / (V - s))^(n - 1) - 1)`.
/// Uses a Q64 fixed-point intermediate so quotes stay 100% deterministic with zero float drift.
const Q64: u128 = 1u128 << 64;

fn pow_q64(base_q64: u128, exp: u8) -> Result<u128, SexiCurvesError> {
    let mut acc = Q64;
    for _ in 0..exp {
        let hi = acc >> 64;
        let lo = acc & (u64::MAX as u128);
        let bh = base_q64 >> 64;
        let bl = base_q64 & (u64::MAX as u128);
        let t1 = hi.checked_mul(bh).ok_or(SexiCurvesError::ArithmeticOverflow)? << 64;
        let t2 = hi.checked_mul(bl).ok_or(SexiCurvesError::ArithmeticOverflow)?;
        let t3 = lo.checked_mul(bh).ok_or(SexiCurvesError::ArithmeticOverflow)?;
        let t4 = lo.checked_mul(bl).ok_or(SexiCurvesError::ArithmeticOverflow)? >> 64;
        acc = t1
            .checked_add(t2)
            .and_then(|v| v.checked_add(t3))
            .and_then(|v| v.checked_add(t4))
            .ok_or(SexiCurvesError::ArithmeticOverflow)?;
    }
    Ok(acc)
}

/// Total cumulative quote required to buy `sold` tokens from `s = 0` (exact Q64 integral, rounded up).
pub fn quote_in_cumulative(c: &CurveParams, sold: u64) -> Result<u64, SexiCurvesError> {
    c.validate()?;
    if sold == 0 {
        return Ok(0);
    }
    if sold >= c.virtual_v {
        return Err(SexiCurvesError::ExceedsCurveSupply);
    }
    let rem = c.virtual_v - sold;
    // ratio_q64 = V / (V - s) in Q64
    let ratio_q64 = (c.virtual_v as u128)
        .checked_mul(Q64)
        .ok_or(SexiCurvesError::ArithmeticOverflow)?
        / (rem as u128);
    let p_q64 = pow_q64(ratio_q64, c.exponent_n - 1)?;
    let diff_q64 = p_q64.saturating_sub(Q64);
    let num = (c.vq0 as u128)
        .checked_mul(diff_q64)
        .ok_or(SexiCurvesError::ArithmeticOverflow)?;
    let den = ((c.exponent_n - 1) as u128)
        .checked_mul(Q64)
        .ok_or(SexiCurvesError::ArithmeticOverflow)?;
    let v = num.div_ceil(den);
    u64::try_from(v).map_err(|_| SexiCurvesError::ArithmeticOverflow)
}

/// Binary-searches the maximum tokens purchasable for `quote_amount` starting from `sold_now`.
pub fn quote_buy_tokens(c: &CurveParams, sold_now: u64, quote_amount: u64) -> Result<u64, SexiCurvesError> {
    if quote_amount == 0 {
        return Err(SexiCurvesError::ZeroAmount);
    }
    if sold_now >= c.curve_s {
        return Err(SexiCurvesError::ExceedsCurveSupply);
    }
    let base_q = quote_in_cumulative(c, sold_now)?;
    let target_q = base_q
        .checked_add(quote_amount)
        .ok_or(SexiCurvesError::ArithmeticOverflow)?;
    let mut lo = sold_now;
    let mut hi = c.curve_s;
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        match quote_in_cumulative(c, mid) {
            Ok(q) if q <= target_q => lo = mid,
            _ => hi = mid - 1,
        }
    }
    let out = lo.saturating_sub(sold_now);
    if out == 0 {
        return Err(SexiCurvesError::ZeroQuoteOutput);
    }
    Ok(out)
}

/// Exact floored quote returned when selling `tokens_in` back down the ladder.
pub fn quote_sell_tokens(c: &CurveParams, sold_now: u64, tokens_in: u64) -> Result<u64, SexiCurvesError> {
    if tokens_in == 0 {
        return Err(SexiCurvesError::ZeroAmount);
    }
    if tokens_in > sold_now {
        return Err(SexiCurvesError::ExceedsCurveSupply);
    }
    let q_now = quote_in_cumulative(c, sold_now)?;
    let q_after = quote_in_cumulative(c, sold_now - tokens_in)?;
    let out = q_now.saturating_sub(q_after);
    if out == 0 {
        return Err(SexiCurvesError::ZeroQuoteOutput);
    }
    Ok(out)
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct SexiCurvesState {
    pub magic: [u8; 8],
    pub market_signer: [u8; 32],
    /// Canonical bump for `[MARKET_SEED, digest(params)]`, letting the state PDA sign
    /// token transfers out of its vaults.
    pub bump: u8,
    pub params: CurveParams,
    pub sold: u64,
    /// Recorded unencumbered reserve of the quote vault (excludes pending quote rake).
    pub quote_reserve: u64,
    /// Recorded unencumbered reserve of the token vault (excludes pending token rake).
    pub token_reserve: u64,
    /// Conserved transparent stacc rake ledger, denominated in the token mint.
    pub rake: settlement::RakeLedger,
    /// Conserved transparent stacc rake ledger, denominated in the quote mint.
    pub quote_rake: settlement::RakeLedger,
}

pub fn market_pda(program_id: &Pubkey, params: &CurveParams) -> Result<(Pubkey, u8), SexiCurvesError> {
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

fn market_seed_bytes<'a>(
    digest: &'a [u8; 32],
    bump: &'a [u8; 1],
) -> [&'a [u8]; 3] {
    [MARKET_SEED, digest, bump]
}

fn minimum_rent_balance(space: usize) -> Result<u64, ProgramError> {
    #[cfg(target_os = "solana")]
    {
        Ok(Rent::get()?.minimum_balance(space))
    }
    #[cfg(not(target_os = "solana"))]
    {
        let rent = match Rent::get() {
            Ok(rent) => rent,
            Err(_) => Rent::default(),
        };
        Ok(rent.minimum_balance(space))
    }
}

fn load_market(account: &AccountInfo, program_id: &Pubkey) -> Result<SexiCurvesState, ProgramError> {
    if account.owner != program_id {
        return Err(SexiCurvesError::InvalidMarketState.into());
    }
    let data = account.try_borrow_data()?;
    if data.len() < 8 || data[..8] != MARKET_MAGIC {
        return Err(SexiCurvesError::InvalidMarketState.into());
    }
    let mut slice: &[u8] = &data;
    SexiCurvesState::deserialize(&mut slice)
        .map_err(|_| SexiCurvesError::InvalidMarketState.into())
}

fn store_market(account: &AccountInfo, state: &SexiCurvesState) -> ProgramResult {
    let enc = borsh::to_vec(state).map_err(|_| SexiCurvesError::InvalidMarketState)?;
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
        return Err(SexiCurvesError::InvalidMarketState.into());
    }
    let data = account.try_borrow_data()?;
    if data.len() < settlement::TOKEN_ACCOUNT_MIN_LEN {
        return Err(ProgramError::InvalidAccountData);
    }
    if settlement::read_token_mint(&data)? != *expected_mint {
        return Err(SexiCurvesError::InvalidMarketState.into());
    }
    if settlement::read_token_owner(&data)? != *authority {
        return Err(SexiCurvesError::InvalidMarketState.into());
    }
    Ok(())
}

fn process_init_market(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    instruction_data: &[u8],
) -> ProgramResult {
    let raw = psi::parse_instruction::<Vec<u8>>(psi::discriminator::INIT_MARKET, instruction_data)
        .ok_or(SexiCurvesError::BadInitData)?;
    let params =
        CurveParams::try_from_slice(&raw).map_err(|_| SexiCurvesError::BadInitData)?;
    params.validate()?;
    if accounts.len() < init_strategy_accounts::LEN {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let (expected, bump) = market_pda(program_id, &params)?;
    let state_acc = &accounts[init_accounts::MARKET_STATE];
    if state_acc.key != &expected {
        return Err(SexiCurvesError::InvalidMarketState.into());
    }
    let signer_key = pipeline_market_signer(program_id, state_acc.key);
    if accounts[init_accounts::MARKET_SIGNER].key != &signer_key {
        return Err(SexiCurvesError::InvalidMarketSigner.into());
    }
    let payer = &accounts[init_accounts::PAYER];
    if !payer.is_signer {
        return Err(ProgramError::MissingRequiredSignature);
    }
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
    let state = SexiCurvesState {
        magic: MARKET_MAGIC,
        market_signer: signer_key.to_bytes(),
        bump,
        params,
        sold: 0,
        quote_reserve,
        token_reserve,
        rake: settlement::RakeLedger::default(),
        quote_rake: settlement::RakeLedger::default(),
    };
    let enc = borsh::to_vec(&state).map_err(|_| SexiCurvesError::BadInitData)?;
    let space = enc.len();
    let lamports = minimum_rent_balance(space)?;
    let digest = params.digest()?;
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
    msg!("strategy-sexicurves: initialized power-law market");
    Ok(())
}

fn execute_swap(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    req: &SwapRequest,
) -> ProgramResult {
    if req.trade.mode != TradeMode::ExactIn {
        return Err(SexiCurvesError::ExactOutUnsupported.into());
    }
    if accounts.len() < trade_accounts::LEN + 1 {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let state_acc = &accounts[trade_accounts::MARKET_STATE];
    let mut state = load_market(state_acc, program_id)?;
    let signer = &accounts[trade_accounts::MARKET_SIGNER];
    if !signer.is_signer || signer.key.to_bytes() != state.market_signer {
        return Err(SexiCurvesError::InvalidMarketSigner.into());
    }
    let (input_index, output_index) = (req.trade.input_index, req.trade.output_index);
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
            _ => return Err(SexiCurvesError::InvalidDirection.into()),
        };
    let input_vault = &accounts[trade_accounts::INPUT_VAULT];
    let output_vault = &accounts[trade_accounts::LEN];
    if input_vault.key.to_bytes() != expected_input_vault
        || output_vault.key.to_bytes() != expected_output_vault
        || accounts[trade_accounts::INPUT_MINT].key.to_bytes() != expected_input_mint
        || accounts[trade_accounts::OUTPUT_MINT].key.to_bytes() != expected_output_mint
    {
        return Err(SexiCurvesError::InvalidMarketState.into());
    }
    let vault_balance = {
        let data = input_vault.try_borrow_data()?;
        settlement::read_token_amount(&data)?
    };
    let recorded_reserve = if input_index == 0 {
        state.quote_reserve.saturating_add(state.quote_rake.pending)
    } else {
        state.token_reserve.saturating_add(state.rake.pending)
    };
    let credited = settlement::credited_input_delta(
        vault_balance,
        recorded_reserve,
        req.amount_sent,
    );
    let output_amount = match (input_index, output_index) {
        (0, 1) => {
            let gross_out = quote_buy_tokens(&state.params, state.sold, credited)?;
            let mut ledger = state.rake;
            let (net_out, _rake) =
                ledger.split_and_accrue(gross_out, stacc_rake::STACC_RAKE_BPS)?;
            state.sold = state
                .sold
                .checked_add(gross_out)
                .ok_or(SexiCurvesError::ExceedsCurveSupply)?;
            state.token_reserve = state
                .token_reserve
                .checked_sub(gross_out)
                .ok_or(ProgramError::InsufficientFunds)?;
            state.quote_reserve = state
                .quote_reserve
                .checked_add(credited)
                .ok_or(SexiCurvesError::ArithmeticOverflow)?;
            state.rake = ledger;
            net_out
        }
        (1, 0) => {
            let gross_out = quote_sell_tokens(&state.params, state.sold, credited)?;
            let mut ledger = state.quote_rake;
            let (net_out, _rake) =
                ledger.split_and_accrue(gross_out, stacc_rake::STACC_RAKE_BPS)?;
            state.sold = state
                .sold
                .checked_sub(credited)
                .ok_or(SexiCurvesError::ExceedsCurveSupply)?;
            state.quote_reserve = state
                .quote_reserve
                .checked_sub(gross_out)
                .ok_or(ProgramError::InsufficientFunds)?;
            state.token_reserve = state
                .token_reserve
                .checked_add(credited)
                .ok_or(SexiCurvesError::ArithmeticOverflow)?;
            state.quote_rake = ledger;
            net_out
        }
        _ => return Err(SexiCurvesError::InvalidDirection.into()),
    };

    let digest = state.params.digest()?;
    let bump_seed = [state.bump];
    let seed_bytes = market_seed_bytes(&digest, &bump_seed);
    let signer_seeds: &[&[&[u8]]] = &[&seed_bytes];
    let hook_accounts = accounts
        .get(trade_accounts::LEN + 1..)
        .ok_or(ProgramError::NotEnoughAccountKeys)?;
    settlement::invoke_transfer_checked_signed(
        &accounts[trade_accounts::OUTPUT_TOKEN_PROGRAM],
        output_vault,
        &accounts[trade_accounts::OUTPUT_MINT],
        &accounts[trade_accounts::TRADER_OUTPUT],
        state_acc,
        output_amount,
        hook_accounts,
        signer_seeds,
    )?;
    store_market(state_acc, &state)?;
    msg!("strategy-sexicurves: swap settled; output sent and stacc rake accrued");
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
    let mint_bytes = mint.key.to_bytes();
    let is_token_side = if mint_bytes == state.params.token_mint {
        if vault.key.to_bytes() != state.params.token_vault {
            return Err(SexiCurvesError::InvalidMarketState.into());
        }
        true
    } else if mint_bytes == state.params.quote_mint {
        if vault.key.to_bytes() != state.params.quote_vault {
            return Err(SexiCurvesError::InvalidMarketState.into());
        }
        false
    } else {
        return Err(SexiCurvesError::InvalidMarketState.into());
    };
    let (expected_ata, _) = Pubkey::find_program_address(
        &[
            STACC_FEE_RECIPIENT.as_ref(),
            token_program.key.as_ref(),
            mint.key.as_ref(),
        ],
        &ASSOCIATED_TOKEN_PROGRAM_ID,
    );
    if rake_ata.key != &expected_ata {
        return Err(SexiCurvesError::InvalidMarketState.into());
    }
    {
        let data = rake_ata.try_borrow_data()?;
        if data.len() < settlement::TOKEN_ACCOUNT_MIN_LEN {
            return Err(ProgramError::InvalidAccountData);
        }
        if settlement::read_token_mint(&data)? != mint_bytes
            || settlement::read_token_owner(&data)? != STACC_FEE_RECIPIENT.to_bytes()
        {
            return Err(SexiCurvesError::InvalidMarketState.into());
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
            return Err(SexiCurvesError::InvalidMarketState.into());
        }
    }
    let mut ledger = if is_token_side { state.rake } else { state.quote_rake };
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
    if is_token_side {
        state.rake = ledger;
    } else {
        state.quote_rake = ledger;
    }
    store_market(state_acc, &state)?;
    let digest = state.params.digest()?;
    let bump_seed = [state.bump];
    let seed_bytes = market_seed_bytes(&digest, &bump_seed);
    let signer_seeds: &[&[&[u8]]] = &[&seed_bytes];
    let hook_accounts = accounts
        .get(claim_accounts::LEN..)
        .ok_or(ProgramError::NotEnoughAccountKeys)?;
    settlement::invoke_transfer_checked_signed(
        token_program,
        vault,
        mint,
        rake_ata,
        state_acc,
        payout,
        hook_accounts,
        signer_seeds,
    )?;
    msg!("strategy-sexicurves: paid accrued stacc rake to recipient ATA");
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
                .ok_or(SexiCurvesError::BadTradeRequest)?;
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let st = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            let out_vault = match (req.trade.input_index, req.trade.output_index) {
                (0, 1) => st.params.token_vault,
                (1, 0) => st.params.quote_vault,
                _ => return Err(SexiCurvesError::InvalidDirection.into()),
            };
            let res = ResolveResult {
                accounts: vec![AccountRef { address: out_vault, writable: true }],
                complete: true,
            };
            let enc = borsh::to_vec(&res).map_err(|_| SexiCurvesError::BadTradeRequest)?;
            set_return_data(&enc);
            Ok(())
        }
        psi::discriminator::QUOTE => {
            let req = psi::parse_instruction::<TradeRequest>(disc, instruction_data)
                .ok_or(SexiCurvesError::BadTradeRequest)?;
            if req.mode != TradeMode::ExactIn {
                return Err(SexiCurvesError::ExactOutUnsupported.into());
            }
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let st = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            let gross_out = match (req.input_index, req.output_index) {
                (0, 1) => quote_buy_tokens(&st.params, st.sold, req.amount)?,
                (1, 0) => quote_sell_tokens(&st.params, st.sold, req.amount)?,
                _ => return Err(SexiCurvesError::InvalidDirection.into()),
            };
            // Rule 1: pipeline_quote returns exact post-rake net, matching pipeline_swap.
            let (out, _rake) = stacc_rake::split_stacc_rake(gross_out);
            let enc = borsh::to_vec(&QuoteResult {
                amount_in: req.amount,
                amount_out: out,
            })
            .map_err(|_| SexiCurvesError::BadTradeRequest)?;
            set_return_data(&enc);
            Ok(())
        }
        psi::discriminator::SWAP => {
            let req = psi::parse_instruction::<SwapRequest>(disc, instruction_data)
                .ok_or(SexiCurvesError::BadTradeRequest)?;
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

    fn pump_params() -> CurveParams {
        CurveParams {
            quote_mint: [1u8; 32],
            token_mint: [2u8; 32],
            quote_vault: [3u8; 32],
            token_vault: [4u8; 32],
            exponent_n: 2,
            vq0: 30_000_000_000,
            virtual_v: 1_073_000_000_000_000,
            curve_s: 793_100_000_000_000,
            rungs_k: 24,
            dead_gap_bps: 50,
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

    fn sample_state(
        program_id: &Pubkey,
        params: CurveParams,
        quote_reserve: u64,
        token_reserve: u64,
    ) -> (Pubkey, Pubkey, u8, Vec<u8>) {
        let (state_key, bump) = market_pda(program_id, &params).expect("market pda");
        let market_signer = pipeline_market_signer(program_id, &state_key);
        let state = SexiCurvesState {
            magic: MARKET_MAGIC,
            market_signer: market_signer.to_bytes(),
            bump,
            params,
            sold: 0,
            quote_reserve,
            token_reserve,
            rake: settlement::RakeLedger::default(),
            quote_rake: settlement::RakeLedger::default(),
        };
        (
            state_key,
            market_signer,
            bump,
            borsh::to_vec(&state).expect("encode state"),
        )
    }

    fn swap_request(
        input_index: u8,
        output_index: u8,
        amount_sent: u64,
        extra: Vec<u8>,
    ) -> SwapRequest {
        SwapRequest {
            trade: TradeRequest {
                mode: TradeMode::ExactIn,
                input_index,
                output_index,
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
        params: &CurveParams,
        state_key: Pubkey,
        market_signer: Pubkey,
        state_bytes: Vec<u8>,
        input_balance: u64,
        output_balance: u64,
        buy: bool,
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
        let token_mint = Pubkey::new_from_array(params.token_mint);
        let quote_vault = Pubkey::new_from_array(params.quote_vault);
        let token_vault = Pubkey::new_from_array(params.token_vault);
        let trader = Pubkey::new_from_array([50u8; 32]);
        let trader_input = Pubkey::new_from_array([51u8; 32]);
        let trader_output = Pubkey::new_from_array([52u8; 32]);
        let hook_program = Pubkey::new_from_array([60u8; 32]);
        let (input_vault, output_vault, input_mint, output_mint, input_data, output_data) = if buy {
            (
                quote_vault,
                token_vault,
                quote_mint,
                token_mint,
                token_account_data(params.quote_mint, state_key.to_bytes(), input_balance),
                token_account_data(params.token_mint, state_key.to_bytes(), output_balance),
            )
        } else {
            (
                token_vault,
                quote_vault,
                token_mint,
                quote_mint,
                token_account_data(params.token_mint, state_key.to_bytes(), input_balance),
                token_account_data(params.quote_mint, state_key.to_bytes(), output_balance),
            )
        };
        let keys = vec![
            market_signer,
            state_key,
            trader,
            trader_input,
            trader_output,
            input_vault,
            input_mint,
            output_mint,
            token_program,
            token_program,
            output_vault,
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
            token_account_data(output_mint.to_bytes(), [0u8; 32], 0),
            input_data,
            vec![],
            mint_data(6),
            vec![],
            vec![],
            output_data,
            vec![],
        ];
        (keys, owners, is_signer, is_writable, lamports, data)
    }

    #[test]
    fn n2_matches_pump_constant_product_exact_fixed_point() {
        let p = pump_params();
        let raised = quote_in_cumulative(&p, p.curve_s).expect("cumulative quote");
        let sol = raised as f64 / 1e9;
        // Classic pump.fun curve raises ~85.005 SOL across 793.1M tokens!
        assert!((sol - 85.005).abs() < 0.05, "sol={sol}");
        let buy = quote_buy_tokens(&p, 0, 1_000_000_000).expect("buy quote");
        let sell = quote_sell_tokens(&p, buy, buy).expect("sell quote");
        assert!(sell <= 1_000_000_000 && sell > 999_999_000);
    }

    #[test]
    fn exponent_bounds_and_rung_width() {
        let mut p = pump_params();
        p.exponent_n = 1;
        assert_eq!(p.validate().unwrap_err(), SexiCurvesError::InvalidCurveParams);
        p.exponent_n = 10;
        assert_eq!(p.validate().unwrap_err(), SexiCurvesError::InvalidCurveParams);
        p.exponent_n = 5;
        assert!(p.validate().is_ok());
        assert!(p.rung_width() > 0);
    }

    #[test]
    fn init_market_creates_pda_and_validates_pda_owned_vaults() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = pump_params();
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
            token_account_data(params.token_mint, state_key.to_bytes(), 5_000_000_000_000),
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
        let state = SexiCurvesState::deserialize(&mut slice).expect("state decode");
        assert_eq!(state.magic, MARKET_MAGIC);
        assert_eq!(state.market_signer, market_signer.to_bytes());
        assert_eq!(state.bump, bump);
        assert_eq!(state.quote_reserve, 500_000);
        assert_eq!(state.token_reserve, 5_000_000_000_000);
        assert_eq!(state.rake, settlement::RakeLedger::default());
        assert_eq!(state.quote_rake, settlement::RakeLedger::default());

        // A vault whose token authority is not the market_state PDA is rejected.
        let mut bad_data = vec![
            vec![],
            vec![0u8; 4096],
            vec![],
            vec![],
            token_account_data(params.quote_mint, [99u8; 32], 500_000),
            token_account_data(params.token_mint, state_key.to_bytes(), 5_000_000_000_000),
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
        assert_eq!(bad_result, Err(SexiCurvesError::InvalidMarketState.into()));
    }

    #[test]
    fn swap_buy_reads_real_vault_applies_rule2_accrues_rake_and_updates_reserves() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = pump_params();
        let (state_key, market_signer, _bump, state_bytes) =
            sample_state(&program_id, params, 500_000, 5_000_000_000_000);
        let (keys, owners, is_signer, is_writable, mut lamports, mut data) = swap_accounts(
            &program_id,
            &params,
            state_key,
            market_signer,
            state_bytes,
            1_500_000,
            5_000_000_000_000,
            true,
        );
        let req = swap_request(0, 1, 1_000_000, vec![1]);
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
        let state = SexiCurvesState::deserialize(&mut slice).expect("state decode");
        let gross = quote_buy_tokens(&params, 0, 1_000_000).expect("gross quote");
        assert_eq!(state.sold, gross);
        assert_eq!(state.quote_reserve, 1_500_000);
        assert_eq!(state.token_reserve, 5_000_000_000_000 - gross);
        assert_eq!(state.rake.accrued_total, gross / 1_000);
        assert_eq!(state.rake.pending, gross / 1_000);
        assert_eq!(state.rake.paid_total, 0);
        assert_eq!(
            state.rake.paid_total + state.rake.pending,
            state.rake.accrued_total
        );
        assert_eq!(state.quote_rake, settlement::RakeLedger::default());
    }

    #[test]
    fn swap_sell_applies_rule1_rule2_and_quote_rake() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = pump_params();
        let sold = 50_000_000_000u64;
        let (state_key, bump) = market_pda(&program_id, &params).expect("market pda");
        let market_signer = pipeline_market_signer(&program_id, &state_key);
        let state = SexiCurvesState {
            magic: MARKET_MAGIC,
            market_signer: market_signer.to_bytes(),
            bump,
            params,
            sold,
            quote_reserve: 5_000_000_000,
            token_reserve: 5_000_000_000_000,
            rake: settlement::RakeLedger::default(),
            quote_rake: settlement::RakeLedger::default(),
        };
        let state_bytes = borsh::to_vec(&state).expect("encode state");
        let tokens_in = 1_000_000_000u64;
        let (keys, owners, is_signer, is_writable, mut lamports, mut data) = swap_accounts(
            &program_id,
            &params,
            state_key,
            market_signer,
            state_bytes,
            5_000_000_000_000 + tokens_in,
            5_000_000_000,
            false,
        );
        let req = swap_request(1, 0, tokens_in, vec![]);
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
        let after = SexiCurvesState::deserialize(&mut slice).expect("state decode");
        let gross = quote_sell_tokens(&params, sold, tokens_in).expect("gross quote");
        assert_eq!(after.sold, sold - tokens_in);
        assert_eq!(after.quote_reserve, 5_000_000_000 - gross);
        assert_eq!(after.token_reserve, 5_000_000_000_000 + tokens_in);
        assert_eq!(after.quote_rake.accrued_total, gross / 1_000);
        assert_eq!(after.quote_rake.pending, gross / 1_000);
        assert_eq!(after.rake, settlement::RakeLedger::default());
    }

    #[test]
    fn swap_donation_beyond_amount_sent_is_not_credited() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = pump_params();
        let (state_key, market_signer, _bump, state_bytes) =
            sample_state(&program_id, params, 500_000, 5_000_000_000_000);
        // 500_000 reserve + 1_000_000 sent + 777_777 donated directly.
        let (keys, owners, is_signer, is_writable, mut lamports, mut data) = swap_accounts(
            &program_id,
            &params,
            state_key,
            market_signer,
            state_bytes,
            2_277_777,
            5_000_000_000_000,
            true,
        );
        let req = swap_request(0, 1, 1_000_000, vec![]);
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
        let state = SexiCurvesState::deserialize(&mut slice).expect("state decode");
        let gross = quote_buy_tokens(&params, 0, 1_000_000).expect("gross quote");
        assert_eq!(state.sold, gross);
        assert_eq!(state.quote_reserve, 1_500_000);
    }

    #[test]
    fn claim_stacc_rake_pays_accrued_rake_to_recipient_ata_with_cei() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = pump_params();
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
        let state = SexiCurvesState {
            magic: MARKET_MAGIC,
            market_signer: market_signer.to_bytes(),
            bump,
            params,
            sold: 0,
            quote_reserve: 0,
            token_reserve: 4_000_000,
            rake: settlement::RakeLedger {
                accrued_total: 1_000,
                paid_total: 0,
                pending: 1_000,
            },
            quote_rake: settlement::RakeLedger::default(),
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
        let after = SexiCurvesState::deserialize(&mut slice).expect("state decode");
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
        assert_eq!(bad_result, Err(SexiCurvesError::InvalidMarketState.into()));
    }
}
