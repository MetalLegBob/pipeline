// SPDX-License-Identifier: Apache-2.0
//! Pipeline strategy for all SOL-backed LSTs (vanilla SPL/Sanctum Stake Pools + permissionless
//! multi-LST Infinity-style basket), modeled on `staccDOTsol/permissionless-lst-engine`
//! (`5f7YRhNMtZxAANQQV4B78keMFGiz8gTvAHA4p3Dj3kLp`) and `okxlabs/Web3-DEX-Router-Solana-V1/pull/4`.

pub mod stacc_rake;
use borsh::{BorshDeserialize, BorshSerialize};
use pipeline_strategy_interface::{
    self as psi, info_accounts, init_accounts, trade_accounts, AccountRef, MarketInfo, QuoteResult,
    ResolveRequest, ResolveResult, SwapRequest, TradeMode, TradeRequest, BPS_DENOMINATOR,
};
use sha2::{Digest, Sha256};
use solana_account_info::AccountInfo;
use solana_cpi::set_return_data;
use solana_msg::msg;
use solana_program_error::{ProgramError, ProgramResult};
use solana_pubkey::Pubkey;

#[cfg(not(feature = "no-entrypoint"))]
use solana_program_entrypoint::entrypoint;

pub const SPL_STAKE_POOL_PROGRAM_ID: &str = "SPoo1Ku8WFXoNDMHPsrGSTSG1Y47rzgn41SLUNakuHy";
pub const SANCTUM_STAKE_POOL_PROGRAM_ID: &str = "SP12tWFxD9oJsVWNavTTBZvMbA6gkAmxtVgxdqvyvhY";
pub const PERMISSIONLESS_LST_ENGINE_ID: &str = "5f7YRhNMtZxAANQQV4B78keMFGiz8gTvAHA4p3Dj3kLp";
pub const MARKET_MAGIC: [u8; 8] = *b"LSTMKT01";
pub const MARKET_SEED: &[u8] = b"lst-market";
pub const MAX_POOL_FEE_BPS: u16 = 500;
pub const MAX_BASKET_LSTS: usize = 4;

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
    pub params: LstInitParams,
    pub swap_count: u64,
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
    LstMarketState::try_from_slice(&data).map_err(|_| LstStrategyError::InvalidMarketState.into())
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
            let raw = psi::parse_instruction::<Vec<u8>>(disc, instruction_data)
                .ok_or(LstStrategyError::BadInitData)?;
            let params = LstInitParams::try_from_slice(&raw)
                .map_err(|_| LstStrategyError::BadInitData)?;
            params.validate()?;
            if accounts.len() < init_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let (expected, _) = market_pda(program_id, &params)?;
            let state_acc = &accounts[init_accounts::MARKET_STATE];
            if state_acc.key != &expected {
                return Err(LstStrategyError::InvalidMarketState.into());
            }
            let signer = pipeline_market_signer(program_id, state_acc.key);
            if accounts[init_accounts::MARKET_SIGNER].key != &signer {
                return Err(LstStrategyError::InvalidMarketSigner.into());
            }
            let st = LstMarketState {
                magic: MARKET_MAGIC,
                market_signer: signer.to_bytes(),
                params,
                swap_count: 0,
            };
            let enc = borsh::to_vec(&st).map_err(|_| LstStrategyError::BadInitData)?;
            let mut dst = state_acc.try_borrow_mut_data()?;
            if dst.len() < enc.len() {
                return Err(ProgramError::AccountDataTooSmall);
            }
            dst[..enc.len()].copy_from_slice(&enc);
            msg!("strategy-lst: initialized permissionless LST market");
            Ok(())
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
            let out = quote_lst_swap(&st, req.input_index, req.output_index, req.amount)?;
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
            if req.trade.mode != TradeMode::ExactIn {
                return Err(LstStrategyError::ExactOutUnsupported.into());
            }
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let mut st = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            let signer = &accounts[trade_accounts::MARKET_SIGNER];
            if !signer.is_signer || signer.key.to_bytes() != st.market_signer {
                return Err(LstStrategyError::InvalidMarketSigner.into());
            }
            let credited = psi::credited_input(req.trade.amount, 0, req.amount_sent);
            let _out = quote_lst_swap(&st, req.trade.input_index, req.trade.output_index, credited)?;
            st.swap_count = st.swap_count.saturating_add(1);
            let enc = borsh::to_vec(&st).map_err(|_| LstStrategyError::InvalidMarketState)?;
            let mut dst = accounts[trade_accounts::MARKET_STATE].try_borrow_mut_data()?;
            if dst.len() < enc.len() {
                return Err(ProgramError::AccountDataTooSmall);
            }
            dst[..enc.len()].copy_from_slice(&enc);
            Ok(())
        }
        _ => Err(ProgramError::InvalidInstructionData),
    }
}

#[cfg(not(feature = "no-entrypoint"))]
entrypoint!(process_instruction);

#[cfg(test)]
mod tests {
    use super::*;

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

    fn basket() -> LstMarketState {
        LstMarketState {
            magic: MARKET_MAGIC,
            market_signer: [3u8; 32],
            params: LstInitParams {
                mode: LstMode::MultiLstBasket,
                mints: vec![[0u8; 32], [1u8; 32], [2u8; 32]],
                vaults: vec![[10u8; 32], [11u8; 32], [12u8; 32]],
                pools: vec![None, Some(pool_a()), Some(pool_b())],
                basket_fee_bps: 1,
                creator_referrer: [42u8; 32],
            },
            swap_count: 0,
        }
    }

    #[test]
    fn single_and_multi_lst_roundtrip_never_creates_value() {
        let st = basket();
        let in_sol = 1_000_000_000u64;
        let lst_a = quote_lst_swap(&st, 0, 1, in_sol).unwrap();
        let lst_b = quote_lst_swap(&st, 1, 2, lst_a).unwrap();
        let back_sol = quote_lst_swap(&st, 2, 0, lst_b).unwrap();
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
}
