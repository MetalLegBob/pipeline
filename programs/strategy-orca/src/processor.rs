// SPDX-License-Identifier: Apache-2.0
//! Instruction processor implementing the five Pipeline strategy instructions
//! for Orca Whirlpools (canonical adapter and `stacc`-controlled pinned config mode).

use borsh::BorshSerialize;
use pipeline_strategy_interface::{
    self as psi, info_accounts, init_accounts, trade_accounts, AccountRef, MarketInfo, QuoteResult,
    ResolveRequest, ResolveResult, SwapRequest, TradeMode, TradeRequest,
};
use solana_account_info::AccountInfo;
use solana_address::Address as SysvarAddress;
use solana_cpi::{invoke_signed, set_return_data};
use solana_msg::msg;
use solana_program_error::{ProgramError, ProgramResult};
use solana_pubkey::Pubkey;

use crate::constants::{
    is_token_program, ASSOCIATED_TOKEN_PROGRAM_ID, MEMO_PROGRAM_ID, SYSTEM_PROGRAM_ID,
    TOKEN_PROGRAM_ID,
};
use crate::cpi::{
    create_ata_idempotent_ix, orca_swap_v2_ix, system_allocate_ix, system_assign_ix,
    system_transfer_ix, transfer_checked_ix,
};
use crate::error::OrcaStrategyError;
use crate::math::{quote_whirlpool_swap, WhirlpoolQuote};
use crate::state::{
    market_pda_seeds, mode_seed_byte, InitParams, OrcaMarketState, OrcaSwapExtra,
};
use crate::token2022::{
    apply_fee_excluded, apply_fee_included, detect_active_transfer_hook,
    parse_transfer_fee_for_epoch, read_mint_decimals, read_token_account, TransferFeeParams,
};
use crate::whirlpool_layout::{
    start_tick_indexes_for_swap, verify_pool_against_policy, TickArrayView, WhirlpoolAccount,
    WhirlpoolsConfigAccount,
};

/// Strategy-specific account offsets after the fixed trade accounts (`trade_accounts::LEN = 10`).
pub mod swap_extra_accounts {
    pub const WHIRLPOOL: usize = 0;
    pub const ORCA_VAULT_A: usize = 1;
    pub const ORCA_VAULT_B: usize = 2;
    pub const TICK_ARRAY_0: usize = 3;
    pub const TICK_ARRAY_1: usize = 4;
    pub const TICK_ARRAY_2: usize = 5;
    pub const ORACLE: usize = 6;
    pub const WHIRLPOOL_PROGRAM: usize = 7;
    pub const MEMO_PROGRAM: usize = 8;
    pub const BASE_LEN: usize = 9;
}

/// Strategy-specific account offsets after the fixed init accounts (`init_accounts::LEN = 4`).
pub mod init_extra_accounts {
    pub const WHIRLPOOL: usize = 0;
    pub const WHIRLPOOL_PROGRAM: usize = 1;
    pub const MINT_A: usize = 2;
    pub const MINT_B: usize = 3;
    pub const ADAPTER_VAULT_A: usize = 4;
    pub const ADAPTER_VAULT_B: usize = 5;
    pub const TOKEN_PROGRAM_A: usize = 6;
    pub const TOKEN_PROGRAM_B: usize = 7;
    pub const ASSOCIATED_TOKEN_PROGRAM: usize = 8;
    pub const BASE_LEN: usize = 9;
    /// Optional (required whenever `policy.pins_config(mode)` or authority pins are set).
    pub const CONFIG: usize = 9;
}

/// Main program entrypoint dispatcher. Unknown discriminators are rejected.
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
            let init_data = psi::parse_instruction::<Vec<u8>>(disc, instruction_data)
                .ok_or(OrcaStrategyError::BadInitData)?;
            process_init_market(program_id, accounts, &init_data)
        }
        psi::discriminator::MARKET_INFO => {
            if instruction_data.len() != 8 {
                return Err(ProgramError::InvalidInstructionData);
            }
            process_market_info(program_id, accounts)
        }
        psi::discriminator::RESOLVE_ACCOUNTS => {
            let req = psi::parse_instruction::<ResolveRequest>(disc, instruction_data)
                .ok_or(OrcaStrategyError::BadTradeRequest)?;
            process_resolve_accounts(program_id, accounts, &req)
        }
        psi::discriminator::QUOTE => {
            let req = psi::parse_instruction::<TradeRequest>(disc, instruction_data)
                .ok_or(OrcaStrategyError::BadTradeRequest)?;
            process_quote(program_id, accounts, &req)
        }
        psi::discriminator::SWAP => {
            let req = psi::parse_instruction::<SwapRequest>(disc, instruction_data)
                .ok_or(OrcaStrategyError::BadTradeRequest)?;
            process_swap(program_id, accounts, &req)
        }
        _ => Err(ProgramError::InvalidInstructionData),
    }
}

fn pipeline_market_signer(strategy_program: &Pubkey, market_state: &Pubkey) -> Pubkey {
    let router = Pubkey::new_from_array(psi::PIPELINE_PROGRAM_ID);
    Pubkey::find_program_address(
        &[psi::seeds::MARKET, strategy_program.as_ref(), market_state.as_ref()],
        &router,
    )
    .0
}

fn derive_ata(owner: &Pubkey, mint: &Pubkey, token_program: &Pubkey) -> Pubkey {
    let ata_program = Pubkey::new_from_array(ASSOCIATED_TOKEN_PROGRAM_ID);
    Pubkey::find_program_address(
        &[owner.as_ref(), token_program.as_ref(), mint.as_ref()],
        &ata_program,
    )
    .0
}

fn derive_oracle_pda(whirlpool_program: &Pubkey, whirlpool: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[b"oracle", whirlpool.as_ref()], whirlpool_program).0
}

fn derive_tick_array_pda(
    whirlpool_program: &Pubkey,
    whirlpool: &Pubkey,
    start_tick_index: i32,
) -> Pubkey {
    Pubkey::find_program_address(
        &[
            b"tick_array",
            whirlpool.as_ref(),
            start_tick_index.to_string().as_bytes(),
        ],
        whirlpool_program,
    )
    .0
}

/// Returns the 3 tick-array PDAs expected by Orca `swap_v2` for `(tick_current_index, tick_spacing, a_to_b)`.
pub fn expected_tick_array_pdas(
    whirlpool_program: &Pubkey,
    whirlpool: &Pubkey,
    tick_current_index: i32,
    tick_spacing: u16,
    a_to_b: bool,
) -> Result<[(i32, Pubkey); 3], OrcaStrategyError> {
    let starts = start_tick_indexes_for_swap(tick_current_index, tick_spacing, a_to_b);
    if starts.is_empty() {
        return Err(OrcaStrategyError::InvalidTickArraySequence);
    }
    let s0 = starts[0];
    let s1 = *starts.get(1).unwrap_or(&s0);
    let s2 = *starts.get(2).unwrap_or(&s1);
    Ok([
        (s0, derive_tick_array_pda(whirlpool_program, whirlpool, s0)),
        (s1, derive_tick_array_pda(whirlpool_program, whirlpool, s1)),
        (s2, derive_tick_array_pda(whirlpool_program, whirlpool, s2)),
    ])
}

fn get_account<'a, 'b>(
    accounts: &'a [AccountInfo<'b>],
    idx: usize,
) -> Result<&'a AccountInfo<'b>, ProgramError> {
    accounts
        .get(idx)
        .ok_or_else(|| OrcaStrategyError::WrongAccount.into())
}

fn load_market_state(
    program_id: &Pubkey,
    market_state_info: &AccountInfo,
) -> Result<OrcaMarketState, ProgramError> {
    if market_state_info.owner != program_id {
        return Err(OrcaStrategyError::WrongProgramOwner.into());
    }
    let data = market_state_info.try_borrow_data()?;
    Ok(OrcaMarketState::deserialize_with_discriminator(&data)?)
}

fn current_epoch() -> u64 {
    #[cfg(target_os = "solana")]
    {
        let mut buf = [0u8; 8];
        let clock_id = SysvarAddress::new_from_array(
            Pubkey::from_str_const("SysvarC1ock11111111111111111111111111111111").to_bytes(),
        );
        // Clock layout: slot (0..8), epoch_start_timestamp (8..16), epoch (16..24).
        if solana_get_sysvar::get_sysvar(&mut buf, &clock_id, 16, 8).is_ok() {
            return u64::from_le_bytes(buf);
        }
        0
    }
    #[cfg(not(target_os = "solana"))]
    {
        let _ = SysvarAddress::new_from_array([0u8; 32]);
        0
    }
}

fn rent_minimum_balance(space: usize) -> Result<u64, ProgramError> {
    #[cfg(target_os = "solana")]
    {
        let mut rent_bytes = [0u8; 16];
        let rent_id = SysvarAddress::new_from_array(
            Pubkey::from_str_const("SysvarRent111111111111111111111111111111111").to_bytes(),
        );
        if solana_get_sysvar::get_sysvar(&mut rent_bytes, &rent_id, 0, 16).is_ok() {
            let lamports_per_byte_year =
                u64::from_le_bytes(rent_bytes[0..8].try_into().unwrap_or([0; 8]));
            let exemption_threshold =
                f64::from_le_bytes(rent_bytes[8..16].try_into().unwrap_or([0; 8]));
            let burn = (128u64.saturating_add(space as u64)) as f64
                * lamports_per_byte_year as f64
                * exemption_threshold;
            return Ok(burn.ceil() as u64);
        }
    }
    Ok((space as u64 + 128).saturating_mul(6960))
}

fn borsh_encode<T: BorshSerialize>(value: &T) -> Result<Vec<u8>, ProgramError> {
    borsh::to_vec(value).map_err(|_| ProgramError::InvalidInstructionData)
}

fn decode_optional_config<'a>(
    config_info: Option<&'a AccountInfo<'_>>,
) -> Result<Option<(Pubkey, Pubkey, WhirlpoolsConfigAccount)>, ProgramError> {
    let Some(info) = config_info else {
        return Ok(None);
    };
    let data = info.try_borrow_data()?;
    let decoded = WhirlpoolsConfigAccount::decode(&data)?;
    Ok(Some((*info.key, *info.owner, decoded)))
}

fn process_init_market(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    init_data: &[u8],
) -> ProgramResult {
    let params = InitParams::decode(init_data)?;
    let policy_digest = params.policy_digest();

    let market_signer = get_account(accounts, init_accounts::MARKET_SIGNER)?;
    let market_state = get_account(accounts, init_accounts::MARKET_STATE)?;
    let payer = get_account(accounts, init_accounts::PAYER)?;
    let system_program = get_account(accounts, init_accounts::SYSTEM_PROGRAM)?;

    if system_program.key.to_bytes() != SYSTEM_PROGRAM_ID {
        return Err(OrcaStrategyError::WrongAccount.into());
    }
    if !payer.is_signer || !payer.is_writable || !market_state.is_writable {
        return Err(OrcaStrategyError::WrongAccount.into());
    }

    let expected_signer = pipeline_market_signer(program_id, market_state.key);
    if *market_signer.key != expected_signer {
        return Err(OrcaStrategyError::NotPipelineSigner.into());
    }

    let extra = accounts
        .get(init_accounts::LEN..)
        .ok_or(OrcaStrategyError::WrongAccount)?;
    if extra.len() < init_extra_accounts::BASE_LEN {
        return Err(OrcaStrategyError::WrongAccount.into());
    }

    let whirlpool_info = &extra[init_extra_accounts::WHIRLPOOL];
    let whirlpool_program_info = &extra[init_extra_accounts::WHIRLPOOL_PROGRAM];
    let mint_a_info = &extra[init_extra_accounts::MINT_A];
    let mint_b_info = &extra[init_extra_accounts::MINT_B];
    let adapter_vault_a = &extra[init_extra_accounts::ADAPTER_VAULT_A];
    let adapter_vault_b = &extra[init_extra_accounts::ADAPTER_VAULT_B];
    let token_program_a = &extra[init_extra_accounts::TOKEN_PROGRAM_A];
    let token_program_b = &extra[init_extra_accounts::TOKEN_PROGRAM_B];
    let ata_program = &extra[init_extra_accounts::ASSOCIATED_TOKEN_PROGRAM];
    let config_info = extra.get(init_extra_accounts::CONFIG);

    if ata_program.key.to_bytes() != ASSOCIATED_TOKEN_PROGRAM_ID {
        return Err(OrcaStrategyError::WrongAccount.into());
    }
    if whirlpool_program_info.key.to_bytes() != params.policy.expected_whirlpool_program {
        return Err(OrcaStrategyError::WrongProgramOwner.into());
    }

    let mode_byte = [mode_seed_byte(params.mode)];
    let whirlpool_bytes = whirlpool_info.key.to_bytes();
    let (expected_market_state, bump) = Pubkey::find_program_address(
        &market_pda_seeds(&whirlpool_bytes, &mode_byte, &policy_digest),
        program_id,
    );
    if *market_state.key != expected_market_state {
        return Err(OrcaStrategyError::InvalidMarketStatePda.into());
    }

    // Verify whirlpool layout and pinning policy (canonical or stacc-controlled config).
    let pool_data = whirlpool_info.try_borrow_data()?;
    let pool = WhirlpoolAccount::decode(&pool_data)?;
    drop(pool_data);

    let cfg_decoded = decode_optional_config(config_info)?;
    let cfg_ref = cfg_decoded
        .as_ref()
        .map(|(k, o, c)| (k.as_array(), o.as_array(), c));
    verify_pool_against_policy(
        params.mode,
        &params.policy,
        whirlpool_info.owner.as_array(),
        &pool,
        cfg_ref,
    )?;

    // Validate mints and token programs.
    if mint_a_info.key.to_bytes() != pool.token_mint_a
        || mint_b_info.key.to_bytes() != pool.token_mint_b
    {
        return Err(OrcaStrategyError::WrongAccount.into());
    }
    if !is_token_program(token_program_a.key.as_array())
        || !is_token_program(token_program_b.key.as_array())
        || mint_a_info.owner != token_program_a.key
        || mint_b_info.owner != token_program_b.key
    {
        return Err(OrcaStrategyError::WrongTokenProgram.into());
    }

    // Reject mints with active transfer hooks due to Solana CPI depth 4 limit.
    {
        let ma = mint_a_info.try_borrow_data()?;
        let mb = mint_b_info.try_borrow_data()?;
        if detect_active_transfer_hook(&ma, mint_a_info.owner.as_array())?.is_some()
            || detect_active_transfer_hook(&mb, mint_b_info.owner.as_array())?.is_some()
        {
            return Err(OrcaStrategyError::TransferHookUnsupported.into());
        }
    }

    // Verify deterministic adapter custody vaults (ATAs owned by market_state).
    let expected_vault_a = derive_ata(market_state.key, mint_a_info.key, token_program_a.key);
    let expected_vault_b = derive_ata(market_state.key, mint_b_info.key, token_program_b.key);
    if *adapter_vault_a.key != expected_vault_a || *adapter_vault_b.key != expected_vault_b {
        return Err(OrcaStrategyError::WrongAccount.into());
    }

    let state = OrcaMarketState {
        mode: params.mode,
        whirlpool: whirlpool_bytes,
        whirlpool_program: whirlpool_program_info.key.to_bytes(),
        whirlpools_config: pool.whirlpools_config,
        mint_a: pool.token_mint_a,
        mint_b: pool.token_mint_b,
        orca_vault_a: pool.token_vault_a,
        orca_vault_b: pool.token_vault_b,
        adapter_vault_a: expected_vault_a.to_bytes(),
        adapter_vault_b: expected_vault_b.to_bytes(),
        token_program_a: token_program_a.key.to_bytes(),
        token_program_b: token_program_b.key.to_bytes(),
        tick_spacing: pool.tick_spacing,
        fee_tier_index: pool.fee_tier_index,
        market_signer: expected_signer.to_bytes(),
        dust_a: 0,
        dust_b: 0,
        policy: params.policy,
        policy_digest,
        bump,
    };

    let serialized = state.serialize_with_discriminator();
    let bump_slice = [bump];
    let pda_seeds = state.market_seeds(&bump_slice);

    // Create market_state safely (transfer + allocate + assign tolerates pre-funding).
    if market_state.data_is_empty() {
        let min_rent = rent_minimum_balance(serialized.len())?;
        let current_lamports = market_state.lamports();
        if current_lamports < min_rent {
            let diff = min_rent - current_lamports;
            invoke_signed(
                &system_transfer_ix(payer.key, market_state.key, diff),
                &[payer.clone(), market_state.clone(), system_program.clone()],
                &[],
            )?;
        }
        invoke_signed(
            &system_allocate_ix(market_state.key, serialized.len() as u64),
            &[market_state.clone(), system_program.clone()],
            &[&pda_seeds],
        )?;
        invoke_signed(
            &system_assign_ix(market_state.key, program_id),
            &[market_state.clone(), system_program.clone()],
            &[&pda_seeds],
        )?;
    } else {
        return Err(ProgramError::AccountAlreadyInitialized);
    }

    // Create adapter custody ATAs idempotently (rule 8: pre-created ATAs must not block init).
    invoke_signed(
        &create_ata_idempotent_ix(
            payer.key,
            adapter_vault_a.key,
            market_state.key,
            mint_a_info.key,
            token_program_a.key,
        ),
        &[
            payer.clone(),
            adapter_vault_a.clone(),
            market_state.clone(),
            mint_a_info.clone(),
            system_program.clone(),
            token_program_a.clone(),
            ata_program.clone(),
        ],
        &[],
    )?;
    invoke_signed(
        &create_ata_idempotent_ix(
            payer.key,
            adapter_vault_b.key,
            market_state.key,
            mint_b_info.key,
            token_program_b.key,
        ),
        &[
            payer.clone(),
            adapter_vault_b.clone(),
            market_state.clone(),
            mint_b_info.clone(),
            system_program.clone(),
            token_program_b.clone(),
            ata_program.clone(),
        ],
        &[],
    )?;

    // Record any pre-existing donated dust in the custody vaults.
    let dust_a = {
        let d = adapter_vault_a.try_borrow_data()?;
        read_token_account(&d)?.2
    };
    let dust_b = {
        let d = adapter_vault_b.try_borrow_data()?;
        read_token_account(&d)?.2
    };

    let mut final_state = state;
    final_state.dust_a = dust_a;
    final_state.dust_b = dust_b;
    let final_bytes = final_state.serialize_with_discriminator();
    if final_bytes.len() != serialized.len() {
        return Err(OrcaStrategyError::MathOverflow.into());
    }
    let mut dst = market_state.try_borrow_mut_data()?;
    dst[..final_bytes.len()].copy_from_slice(&final_bytes);
    Ok(())
}

fn process_market_info(program_id: &Pubkey, accounts: &[AccountInfo]) -> ProgramResult {
    let market_state = get_account(accounts, info_accounts::MARKET_STATE)?;
    let state = load_market_state(program_id, market_state)?;
    let info = MarketInfo {
        mints: vec![state.mint_a, state.mint_b],
        vaults: vec![state.adapter_vault_a, state.adapter_vault_b],
        supports_exact_out: true,
    };
    set_return_data(&psi::encode_market_info(&info, None));
    Ok(())
}

fn process_resolve_accounts(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    request: &ResolveRequest,
) -> ProgramResult {
    let market_state = get_account(accounts, trade_accounts::MARKET_STATE)?;
    let state = load_market_state(program_id, market_state)?;
    let a_to_b = state.side_for_indices(request.trade.input_index, request.trade.output_index)?;

    match request.round {
        0 => {
            // Round 0: ask the client to fetch the live Whirlpool account so round 1
            // can derive the exact 3 tick-array PDAs around `tick_current_index`.
            let result = ResolveResult {
                accounts: vec![AccountRef {
                    address: state.whirlpool,
                    writable: true,
                }],
                complete: false,
            };
            set_return_data(&borsh_encode(&result)?);
            Ok(())
        }
        1 => {
            let whirlpool_info = get_account(accounts, trade_accounts::LEN)?;
            if whirlpool_info.key.to_bytes() != state.whirlpool
                || whirlpool_info.owner.to_bytes() != state.whirlpool_program
            {
                return Err(OrcaStrategyError::WrongProgramOwner.into());
            }
            let pool_data = whirlpool_info.try_borrow_data()?;
            let pool = WhirlpoolAccount::decode(&pool_data)?;
            if pool.is_adaptive_fee_pool() {
                return Err(OrcaStrategyError::UnsupportedAdaptiveFeePool.into());
            }
            let wp_program = Pubkey::new_from_array(state.whirlpool_program);
            let wp_key = Pubkey::new_from_array(state.whirlpool);
            let tick_pdas = expected_tick_array_pdas(
                &wp_program,
                &wp_key,
                pool.tick_current_index,
                pool.tick_spacing,
                a_to_b,
            )?;
            let oracle = derive_oracle_pda(&wp_program, &wp_key);

            let mut resolved = vec![
                AccountRef {
                    address: state.whirlpool,
                    writable: true,
                },
                AccountRef {
                    address: state.orca_vault_a,
                    writable: true,
                },
                AccountRef {
                    address: state.orca_vault_b,
                    writable: true,
                },
                AccountRef {
                    address: tick_pdas[0].1.to_bytes(),
                    writable: true,
                },
                AccountRef {
                    address: tick_pdas[1].1.to_bytes(),
                    writable: true,
                },
                AccountRef {
                    address: tick_pdas[2].1.to_bytes(),
                    writable: true,
                },
                AccountRef {
                    address: oracle.to_bytes(),
                    writable: true,
                },
                AccountRef {
                    address: state.whirlpool_program,
                    writable: false,
                },
                AccountRef {
                    address: MEMO_PROGRAM_ID,
                    writable: false,
                },
            ];
            if state.requires_config_account() {
                resolved.push(AccountRef {
                    address: state.whirlpools_config,
                    writable: false,
                });
            }
            if let Some(guard) = state.policy.access_guard {
                resolved.push(AccountRef {
                    address: guard,
                    writable: false,
                });
            }
            let result = ResolveResult {
                accounts: resolved,
                complete: true,
            };
            set_return_data(&borsh_encode(&result)?);
            Ok(())
        }
        _ => Err(OrcaStrategyError::InvalidResolveRound.into()),
    }
}

struct PreparedQuote {
    #[allow(dead_code)]
    a_to_b: bool,
    sqrt_price_limit: u128,
    orca_quote: WhirlpoolQuote,
    pipeline_quote: QuoteResult,
    input_fee: Option<TransferFeeParams>,
    output_fee: Option<TransferFeeParams>,
}

fn prepare_and_quote(
    state: &OrcaMarketState,
    accounts: &[AccountInfo],
    trade: &TradeRequest,
    credited_input_override: Option<u64>,
    epoch: u64,
) -> Result<PreparedQuote, ProgramError> {
    let a_to_b = state.side_for_indices(trade.input_index, trade.output_index)?;
    let extra_req = OrcaSwapExtra::decode(&trade.extra)?;

    let input_vault_info = get_account(accounts, trade_accounts::INPUT_VAULT)?;
    let input_mint_info = get_account(accounts, trade_accounts::INPUT_MINT)?;
    let output_mint_info = get_account(accounts, trade_accounts::OUTPUT_MINT)?;
    let input_tp_info = get_account(accounts, trade_accounts::INPUT_TOKEN_PROGRAM)?;
    let output_tp_info = get_account(accounts, trade_accounts::OUTPUT_TOKEN_PROGRAM)?;

    let (expected_in_mint, expected_out_mint, expected_in_vault, expected_in_tp, expected_out_tp) =
        if a_to_b {
            (
                state.mint_a,
                state.mint_b,
                state.adapter_vault_a,
                state.token_program_a,
                state.token_program_b,
            )
        } else {
            (
                state.mint_b,
                state.mint_a,
                state.adapter_vault_b,
                state.token_program_b,
                state.token_program_a,
            )
        };

    if input_vault_info.key.to_bytes() != expected_in_vault
        || input_mint_info.key.to_bytes() != expected_in_mint
        || output_mint_info.key.to_bytes() != expected_out_mint
        || input_tp_info.key.to_bytes() != expected_in_tp
        || output_tp_info.key.to_bytes() != expected_out_tp
    {
        return Err(OrcaStrategyError::WrongAccount.into());
    }

    let extra = accounts
        .get(trade_accounts::LEN..)
        .ok_or(OrcaStrategyError::WrongAccount)?;
    let mut expected_len = swap_extra_accounts::BASE_LEN;
    let config_offset = if state.requires_config_account() {
        let off = expected_len;
        expected_len += 1;
        Some(off)
    } else {
        None
    };
    let guard_offset = if state.policy.access_guard.is_some() {
        let off = expected_len;
        expected_len += 1;
        Some(off)
    } else {
        None
    };
    if extra.len() < expected_len {
        return Err(OrcaStrategyError::WrongAccount.into());
    }

    let whirlpool_info = &extra[swap_extra_accounts::WHIRLPOOL];
    let orca_vault_a = &extra[swap_extra_accounts::ORCA_VAULT_A];
    let orca_vault_b = &extra[swap_extra_accounts::ORCA_VAULT_B];
    let ta0 = &extra[swap_extra_accounts::TICK_ARRAY_0];
    let ta1 = &extra[swap_extra_accounts::TICK_ARRAY_1];
    let ta2 = &extra[swap_extra_accounts::TICK_ARRAY_2];
    let oracle_info = &extra[swap_extra_accounts::ORACLE];
    let wp_prog_info = &extra[swap_extra_accounts::WHIRLPOOL_PROGRAM];
    let memo_info = &extra[swap_extra_accounts::MEMO_PROGRAM];

    if whirlpool_info.key.to_bytes() != state.whirlpool
        || orca_vault_a.key.to_bytes() != state.orca_vault_a
        || orca_vault_b.key.to_bytes() != state.orca_vault_b
        || wp_prog_info.key.to_bytes() != state.whirlpool_program
        || memo_info.key.to_bytes() != MEMO_PROGRAM_ID
    {
        return Err(OrcaStrategyError::WrongAccount.into());
    }
    if let Some(expected_guard) = state.policy.access_guard {
        let off = guard_offset.ok_or(OrcaStrategyError::AccessGuardRequired)?;
        let guard_info = extra
            .get(off)
            .ok_or(OrcaStrategyError::AccessGuardRequired)?;
        // Pipeline strips signer privileges on remaining accounts, so this enforces
        // exact account identity plus initialized (non-empty) state; full schema/pause
        // gating belongs in an explicit guard deserializer or external gatekeeper program.
        if guard_info.key.to_bytes() != expected_guard || guard_info.data_is_empty() {
            return Err(OrcaStrategyError::AccessGuardRequired.into());
        }
    }

    let wp_prog_key = Pubkey::new_from_array(state.whirlpool_program);
    let wp_key = Pubkey::new_from_array(state.whirlpool);
    if *oracle_info.key != derive_oracle_pda(&wp_prog_key, &wp_key) {
        return Err(OrcaStrategyError::WrongAccount.into());
    }

    let pool_data = whirlpool_info.try_borrow_data()?;
    let pool = WhirlpoolAccount::decode(&pool_data)?;

    let cfg_decoded = decode_optional_config(config_offset.map(|i| &extra[i]))?;
    let cfg_ref = cfg_decoded
        .as_ref()
        .map(|(k, o, c)| (k.as_array(), o.as_array(), c));
    verify_pool_against_policy(
        state.mode,
        &state.policy,
        whirlpool_info.owner.as_array(),
        &pool,
        cfg_ref,
    )?;

    // Parse Token-2022 extensions (transfer fee + reject active transfer hooks).
    let (input_fee, output_fee) = {
        let in_data = input_mint_info.try_borrow_data()?;
        let out_data = output_mint_info.try_borrow_data()?;
        if detect_active_transfer_hook(&in_data, input_mint_info.owner.as_array())?.is_some()
            || detect_active_transfer_hook(&out_data, output_mint_info.owner.as_array())?.is_some()
        {
            return Err(OrcaStrategyError::TransferHookUnsupported.into());
        }
        (
            parse_transfer_fee_for_epoch(&in_data, input_mint_info.owner.as_array(), epoch)?,
            parse_transfer_fee_for_epoch(&out_data, output_mint_info.owner.as_array(), epoch)?,
        )
    };

    // Derive and verify the 3 tick-array PDAs and account layouts.
    let expected_pdas = expected_tick_array_pdas(
        &wp_prog_key,
        &wp_key,
        pool.tick_current_index,
        pool.tick_spacing,
        a_to_b,
    )?;
    let ta_infos = [ta0, ta1, ta2];
    let d0 = ta0.try_borrow_data()?;
    let d1 = ta1.try_borrow_data()?;
    let d2 = ta2.try_borrow_data()?;
    let ta_slices: [&[u8]; 3] = [&d0, &d1, &d2];

    let mut views: Vec<TickArrayView<'_>> = Vec::with_capacity(3);
    let mut last_start: Option<i32> = None;
    for i in 0..3 {
        let (expected_start, expected_pda) = expected_pdas[i];
        if *ta_infos[i].key != expected_pda {
            return Err(OrcaStrategyError::InvalidTickArraySequence.into());
        }
        // Skip duplicated edge PDAs when near MIN_TICK_INDEX / MAX_TICK_INDEX.
        if last_start == Some(expected_start) {
            continue;
        }
        last_start = Some(expected_start);
        if ta_infos[i].owner.to_bytes() == SYSTEM_PROGRAM_ID && ta_slices[i].is_empty() {
            views.push(TickArrayView::Uninitialized {
                start_tick_index: expected_start,
            });
        } else {
            let view = TickArrayView::decode_and_verify(
                ta_slices[i],
                ta_infos[i].owner.as_array(),
                &state.whirlpool_program,
                &state.whirlpool,
                pool.tick_spacing,
            )?;
            if view.start_tick_index() != expected_start {
                return Err(OrcaStrategyError::InvalidStartTick.into());
            }
            views.push(view);
        }
    }

    let (orca_quote, pipeline_quote) = match trade.mode {
        TradeMode::ExactIn => {
            // In `pipeline_swap`, `credited_input_override` is what actually arrived in
            // `adapter_vault_in` after transfer fee #1. In `pipeline_quote`, apply fee #1
            // to `trade.amount` so quote and swap agree bit-for-bit.
            let arrived_in_adapter = match credited_input_override {
                Some(v) => v,
                None => apply_fee_excluded(trade.amount, input_fee)?,
            };
            // Transfer fee #2 applies on `adapter_vault_in -> whirlpool.token_vault_in`.
            let orca_in_net = apply_fee_excluded(arrived_in_adapter, input_fee)?;
            let q = quote_whirlpool_swap(
                pool.liquidity,
                pool.sqrt_price,
                pool.tick_current_index,
                pool.tick_spacing,
                pool.fee_rate,
                &views,
                orca_in_net,
                extra_req.sqrt_price_limit,
                true,
                a_to_b,
            )?;
            let consumed_gross = if q.amount_in == orca_in_net {
                arrived_in_adapter
            } else {
                apply_fee_included(q.amount_in, input_fee)?
            };
            let out_net_to_trader = apply_fee_excluded(q.amount_out, output_fee)?;
            (
                q,
                QuoteResult {
                    amount_in: consumed_gross,
                    amount_out: out_net_to_trader,
                },
            )
        }
        TradeMode::ExactOut => {
            // Orca `swap_v2` transfers output directly to `trader_output` (1 output transfer fee).
            let orca_out_gross = apply_fee_included(trade.amount, output_fee)?;
            let q = quote_whirlpool_swap(
                pool.liquidity,
                pool.sqrt_price,
                pool.tick_current_index,
                pool.tick_spacing,
                pool.fee_rate,
                &views,
                orca_out_gross,
                extra_req.sqrt_price_limit,
                false,
                a_to_b,
            )?;
            let adapter_in_gross = apply_fee_included(q.amount_in, input_fee)?;
            (
                q,
                QuoteResult {
                    amount_in: adapter_in_gross,
                    amount_out: trade.amount,
                },
            )
        }
    };

    Ok(PreparedQuote {
        a_to_b,
        sqrt_price_limit: extra_req.sqrt_price_limit,
        orca_quote,
        pipeline_quote,
        input_fee,
        output_fee,
    })
}

fn process_quote(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    request: &TradeRequest,
) -> ProgramResult {
    let market_state = get_account(accounts, trade_accounts::MARKET_STATE)?;
    let state = load_market_state(program_id, market_state)?;
    let prepared = prepare_and_quote(&state, accounts, request, None, current_epoch())?;
    set_return_data(&borsh_encode(&prepared.pipeline_quote)?);
    Ok(())
}

fn process_swap(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    request: &SwapRequest,
) -> ProgramResult {
    let market_signer = get_account(accounts, trade_accounts::MARKET_SIGNER)?;
    let market_state = get_account(accounts, trade_accounts::MARKET_STATE)?;
    let trader_input = get_account(accounts, trade_accounts::TRADER_INPUT)?;
    let trader_output = get_account(accounts, trade_accounts::TRADER_OUTPUT)?;
    let input_vault = get_account(accounts, trade_accounts::INPUT_VAULT)?;
    let input_mint = get_account(accounts, trade_accounts::INPUT_MINT)?;
    let output_mint = get_account(accounts, trade_accounts::OUTPUT_MINT)?;
    let input_tp = get_account(accounts, trade_accounts::INPUT_TOKEN_PROGRAM)?;
    let output_tp = get_account(accounts, trade_accounts::OUTPUT_TOKEN_PROGRAM)?;

    let state = load_market_state(program_id, market_state)?;
    if !market_signer.is_signer || market_signer.key.to_bytes() != state.market_signer {
        return Err(OrcaStrategyError::NotPipelineSigner.into());
    }

    let a_to_b = state.side_for_indices(request.trade.input_index, request.trade.output_index)?;
    let recorded_dust = if a_to_b { state.dust_a } else { state.dust_b };

    // Credit only what arrived beyond recorded dust, capped at `request.amount_sent`.
    let vault_balance_before = {
        let d = input_vault.try_borrow_data()?;
        read_token_account(&d)?.2
    };
    let credited = psi::credited_input(vault_balance_before, recorded_dust, request.amount_sent);
    if credited == 0 {
        return Err(OrcaStrategyError::InsufficientInput.into());
    }

    let epoch = current_epoch();
    let prepared = prepare_and_quote(&state, accounts, &request.trade, Some(credited), epoch)?;

    // Defense-in-depth slippage & input checks before executing CPI.
    if prepared.pipeline_quote.amount_in > credited {
        return Err(OrcaStrategyError::InsufficientInput.into());
    }
    if prepared.pipeline_quote.amount_out < request.min_amount_out {
        return Err(OrcaStrategyError::SlippageExceeded.into());
    }

    let extra = &accounts[trade_accounts::LEN..];
    let whirlpool_info = &extra[swap_extra_accounts::WHIRLPOOL];
    let orca_vault_a = &extra[swap_extra_accounts::ORCA_VAULT_A];
    let orca_vault_b = &extra[swap_extra_accounts::ORCA_VAULT_B];
    let ta0 = &extra[swap_extra_accounts::TICK_ARRAY_0];
    let ta1 = &extra[swap_extra_accounts::TICK_ARRAY_1];
    let ta2 = &extra[swap_extra_accounts::TICK_ARRAY_2];
    let oracle_info = &extra[swap_extra_accounts::ORACLE];
    let wp_prog_info = &extra[swap_extra_accounts::WHIRLPOOL_PROGRAM];
    let memo_info = &extra[swap_extra_accounts::MEMO_PROGRAM];

    // Configure Orca `swap_v2` accounts so input is pulled from `adapter_vault_in`
    // (owned by `market_state` PDA) and output pays directly into `trader_output`.
    let (tp_a, tp_b, mint_a, mint_b, owner_acc_a, owner_acc_b) = if a_to_b {
        (
            input_tp,
            output_tp,
            input_mint,
            output_mint,
            input_vault,
            trader_output,
        )
    } else {
        (
            output_tp,
            input_tp,
            output_mint,
            input_mint,
            trader_output,
            input_vault,
        )
    };

    let (swap_amount, other_threshold, specified_is_input) = match request.trade.mode {
        TradeMode::ExactIn => {
            // Note: `swap_v2` expects transfer-fee-included input amount.
            (
                credited,
                prepared.pipeline_quote.amount_out,
                true,
            )
        }
        TradeMode::ExactOut => (
            request.trade.amount,
            credited,
            false,
        ),
    };

    let _ = (prepared.orca_quote, prepared.input_fee, prepared.output_fee);
    let bump = [state.bump];
    let pda_seeds = state.market_seeds(&bump);

    let swap_ix = orca_swap_v2_ix(
        wp_prog_info.key,
        tp_a.key,
        tp_b.key,
        market_state.key,
        whirlpool_info.key,
        mint_a.key,
        mint_b.key,
        owner_acc_a.key,
        orca_vault_a.key,
        owner_acc_b.key,
        orca_vault_b.key,
        ta0.key,
        ta1.key,
        ta2.key,
        oracle_info.key,
        swap_amount,
        other_threshold,
        prepared.sqrt_price_limit,
        specified_is_input,
        a_to_b,
    );

    invoke_signed(
        &swap_ix,
        &[
            tp_a.clone(),
            tp_b.clone(),
            memo_info.clone(),
            market_state.clone(),
            whirlpool_info.clone(),
            mint_a.clone(),
            mint_b.clone(),
            owner_acc_a.clone(),
            orca_vault_a.clone(),
            owner_acc_b.clone(),
            orca_vault_b.clone(),
            ta0.clone(),
            ta1.clone(),
            ta2.clone(),
            oracle_info.clone(),
            wp_prog_info.clone(),
        ],
        &[&pda_seeds],
    )?;

    // Refund any unconsumed credited input remaining in `adapter_vault_in` (ExactOut or partial fill).
    let vault_balance_after = {
        let d = input_vault.try_borrow_data()?;
        read_token_account(&d)?.2
    };
    let refund = vault_balance_after.saturating_sub(recorded_dust);
    if refund > 0 {
        let decimals = {
            let m = input_mint.try_borrow_data()?;
            read_mint_decimals(&m)?
        };
        invoke_signed(
            &transfer_checked_ix(
                input_tp.key,
                input_vault.key,
                input_mint.key,
                trader_input.key,
                market_state.key,
                refund,
                decimals,
            ),
            &[
                input_vault.clone(),
                input_mint.clone(),
                trader_input.clone(),
                market_state.clone(),
                input_tp.clone(),
            ],
            &[&pda_seeds],
        )?;
    }

    let vault_balance_final = {
        let d = input_vault.try_borrow_data()?;
        read_token_account(&d)?.2
    };
    if vault_balance_final < recorded_dust {
        msg!("strategy-orca: adapter custody vault dropped below recorded dust");
        return Err(OrcaStrategyError::VaultInvariantViolated.into());
    }

    Ok(())
}

// Keep unused TOKEN_PROGRAM_ID check referenced cleanly if needed by integrators.
#[allow(dead_code)]
fn _assert_constants() {
    let _ = TOKEN_PROGRAM_ID;
}
