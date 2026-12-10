//! What this strategy reads from and sends to MetaDAO's futarchy v0.6 program.
//!
//! Only the leading fields of futarchy's accounts are decoded: the DAO's embedded AMM
//! and a proposal's vaults and conditional mints. Those fields come first in every
//! deployed layout, so later additions to either account don't affect this strategy.

use anchor_lang::prelude::*;
use anchor_lang::solana_program::instruction::{AccountMeta, Instruction};

use crate::amm::{Market, Pool, PoolState, SwapType};

pub const FUTARCHY_PROGRAM_ID: Pubkey = pubkey!("FUTARELBfJfQ8RDGhg1wdhddq1odMAJUePHFuBYfUxKq");
pub const CONDITIONAL_VAULT_PROGRAM_ID: Pubkey =
    pubkey!("VLTX1ishMBbcX3rdBWGssxawAo1Q2X2qxYFYqiGodVg");
/// `["__event_authority"]` of the futarchy program.
pub const FUTARCHY_EVENT_AUTHORITY: Pubkey =
    pubkey!("DGEympSS4qLvdr9r3uGHTfACdN8snShk4iGdJtZPxuBC");
/// `["__event_authority"]` of the conditional vault program.
pub const VAULT_EVENT_AUTHORITY: Pubkey = pubkey!("63vUM8JABqSBRiyxzaKF2mwe1m63DuYKB8EUsbukf3Vg");

/// `sha256("account:Dao")[..8]`.
pub const DAO_DISCRIMINATOR: [u8; 8] = [163, 9, 47, 31, 52, 85, 197, 49];
/// `sha256("account:Proposal")[..8]`.
pub const PROPOSAL_DISCRIMINATOR: [u8; 8] = [26, 94, 189, 187, 116, 136, 53, 33];
/// `sha256("global:spot_swap")[..8]`.
pub const SPOT_SWAP_DISCRIMINATOR: [u8; 8] = [167, 97, 12, 231, 237, 78, 166, 251];
/// `sha256("global:conditional_swap")[..8]`.
pub const CONDITIONAL_SWAP_DISCRIMINATOR: [u8; 8] = [194, 136, 220, 89, 242, 169, 130, 157];

/// `ProposalState::Pending`'s Borsh tag: the proposal's markets are trading.
pub const PROPOSAL_PENDING: u8 = 1;

/// The DAO's embedded AMM: futarchy's `FutarchyAmm`, without the oracles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DaoAmm {
    pub state: PoolState,
    pub base_mint: Pubkey,
    pub quote_mint: Pubkey,
    pub amm_base_vault: Pubkey,
    pub amm_quote_vault: Pubkey,
}

/// The leading fields of futarchy's `Proposal`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProposalPrefix {
    /// `ProposalState`'s Borsh tag (0 draft, 1 pending, 2 passed, 3 failed, 4 removed).
    pub state: u8,
    pub base_vault: Pubkey,
    pub quote_vault: Pubkey,
    pub dao: Pubkey,
    pub question: Pubkey,
    pub pass_base_mint: Pubkey,
    pub pass_quote_mint: Pubkey,
    pub fail_base_mint: Pubkey,
    pub fail_quote_mint: Pubkey,
}

struct Reader<'a> {
    data: &'a [u8],
    offset: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8], discriminator: &[u8; 8]) -> Option<Self> {
        (data.get(..8)? == discriminator).then_some(Reader { data, offset: 8 })
    }

    fn bytes(&mut self, len: usize) -> Option<&'a [u8]> {
        let slice = self.data.get(self.offset..self.offset.checked_add(len)?)?;
        self.offset += len;
        Some(slice)
    }

    fn u8(&mut self) -> Option<u8> {
        Some(self.bytes(1)?[0])
    }

    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.bytes(8)?.try_into().ok()?))
    }

    fn pubkey(&mut self) -> Option<Pubkey> {
        Some(Pubkey::new_from_array(self.bytes(32)?.try_into().ok()?))
    }

    fn skip(&mut self, len: usize) -> Option<()> {
        self.bytes(len).map(|_| ())
    }
}

/// `TwapOracle`: u128, i64, i64, u128 × 4, u32.
const ORACLE_LEN: usize = 16 + 8 + 8 + 16 * 4 + 4;

fn read_pool(reader: &mut Reader) -> Option<Pool> {
    reader.skip(ORACLE_LEN)?;
    Some(Pool {
        quote_reserves: reader.u64()?,
        base_reserves: reader.u64()?,
        quote_protocol_fee_balance: reader.u64()?,
        base_protocol_fee_balance: reader.u64()?,
    })
}

/// Decodes the AMM at the start of a futarchy `Dao` account.
pub fn decode_dao_amm(data: &[u8]) -> Option<DaoAmm> {
    let mut reader = Reader::new(data, &DAO_DISCRIMINATOR)?;
    let state = match reader.u8()? {
        0 => PoolState::Spot {
            spot: read_pool(&mut reader)?,
        },
        1 => PoolState::Futarchy {
            spot: read_pool(&mut reader)?,
            pass: read_pool(&mut reader)?,
            fail: read_pool(&mut reader)?,
        },
        _ => return None,
    };
    reader.skip(16)?; // total_liquidity
    Some(DaoAmm {
        state,
        base_mint: reader.pubkey()?,
        quote_mint: reader.pubkey()?,
        amm_base_vault: reader.pubkey()?,
        amm_quote_vault: reader.pubkey()?,
    })
}

/// Decodes the leading fields of a futarchy `Proposal` account.
pub fn decode_proposal(data: &[u8]) -> Option<ProposalPrefix> {
    let mut reader = Reader::new(data, &PROPOSAL_DISCRIMINATOR)?;
    reader.skip(4 + 32 + 8)?; // number, proposer, timestamp_enqueued
    let state = reader.u8()?;
    match state {
        0 => reader.skip(8)?, // Draft { amount_staked }
        1..=4 => {}
        _ => return None,
    }
    let base_vault = reader.pubkey()?;
    let quote_vault = reader.pubkey()?;
    let dao = reader.pubkey()?;
    reader.skip(1)?; // pda_bump
    let question = reader.pubkey()?;
    reader.skip(4 + 32)?; // duration_in_seconds, squads_proposal
    Some(ProposalPrefix {
        state,
        base_vault,
        quote_vault,
        dao,
        question,
        pass_base_mint: reader.pubkey()?,
        pass_quote_mint: reader.pubkey()?,
        fail_base_mint: reader.pubkey()?,
        fail_quote_mint: reader.pubkey()?,
    })
}

fn swap_type_byte(swap_type: SwapType) -> u8 {
    match swap_type {
        SwapType::Buy => 0,
        SwapType::Sell => 1,
    }
}

/// The accounts of a `spot_swap` call, in futarchy's order.
pub struct SpotSwapAccounts {
    pub dao: Pubkey,
    pub user_base_account: Pubkey,
    pub user_quote_account: Pubkey,
    pub amm_base_vault: Pubkey,
    pub amm_quote_vault: Pubkey,
    pub user: Pubkey,
    pub token_program: Pubkey,
}

pub fn spot_swap(
    accounts: &SpotSwapAccounts,
    input_amount: u64,
    swap_type: SwapType,
    min_output_amount: u64,
) -> Instruction {
    let mut data = SPOT_SWAP_DISCRIMINATOR.to_vec();
    data.extend_from_slice(&input_amount.to_le_bytes());
    data.push(swap_type_byte(swap_type));
    data.extend_from_slice(&min_output_amount.to_le_bytes());
    Instruction {
        program_id: FUTARCHY_PROGRAM_ID,
        accounts: vec![
            AccountMeta::new(accounts.dao, false),
            AccountMeta::new(accounts.user_base_account, false),
            AccountMeta::new(accounts.user_quote_account, false),
            AccountMeta::new(accounts.amm_base_vault, false),
            AccountMeta::new(accounts.amm_quote_vault, false),
            AccountMeta::new_readonly(accounts.user, true),
            AccountMeta::new_readonly(accounts.token_program, false),
            AccountMeta::new_readonly(FUTARCHY_EVENT_AUTHORITY, false),
            AccountMeta::new_readonly(FUTARCHY_PROGRAM_ID, false),
        ],
        data,
    }
}

/// The accounts of a `conditional_swap` call, in futarchy's order.
pub struct ConditionalSwapAccounts {
    pub dao: Pubkey,
    pub amm_base_vault: Pubkey,
    pub amm_quote_vault: Pubkey,
    pub proposal: Pubkey,
    pub amm_pass_base_vault: Pubkey,
    pub amm_pass_quote_vault: Pubkey,
    pub amm_fail_base_vault: Pubkey,
    pub amm_fail_quote_vault: Pubkey,
    pub trader: Pubkey,
    pub user_input_account: Pubkey,
    pub user_output_account: Pubkey,
    pub base_vault: Pubkey,
    pub base_vault_underlying_token_account: Pubkey,
    pub quote_vault: Pubkey,
    pub quote_vault_underlying_token_account: Pubkey,
    pub pass_base_mint: Pubkey,
    pub fail_base_mint: Pubkey,
    pub pass_quote_mint: Pubkey,
    pub fail_quote_mint: Pubkey,
    pub question: Pubkey,
    pub token_program: Pubkey,
}

pub fn conditional_swap(
    accounts: &ConditionalSwapAccounts,
    market: Market,
    swap_type: SwapType,
    input_amount: u64,
    min_output_amount: u64,
) -> Instruction {
    let mut data = CONDITIONAL_SWAP_DISCRIMINATOR.to_vec();
    data.push(match market {
        Market::Spot => 0,
        Market::Pass => 1,
        Market::Fail => 2,
    });
    data.push(swap_type_byte(swap_type));
    data.extend_from_slice(&input_amount.to_le_bytes());
    data.extend_from_slice(&min_output_amount.to_le_bytes());
    let a = accounts;
    Instruction {
        program_id: FUTARCHY_PROGRAM_ID,
        accounts: vec![
            AccountMeta::new(a.dao, false),
            AccountMeta::new(a.amm_base_vault, false),
            AccountMeta::new(a.amm_quote_vault, false),
            AccountMeta::new_readonly(a.proposal, false),
            AccountMeta::new(a.amm_pass_base_vault, false),
            AccountMeta::new(a.amm_pass_quote_vault, false),
            AccountMeta::new(a.amm_fail_base_vault, false),
            AccountMeta::new(a.amm_fail_quote_vault, false),
            AccountMeta::new_readonly(a.trader, true),
            AccountMeta::new(a.user_input_account, false),
            AccountMeta::new(a.user_output_account, false),
            AccountMeta::new(a.base_vault, false),
            AccountMeta::new(a.base_vault_underlying_token_account, false),
            AccountMeta::new(a.quote_vault, false),
            AccountMeta::new(a.quote_vault_underlying_token_account, false),
            AccountMeta::new(a.pass_base_mint, false),
            AccountMeta::new(a.fail_base_mint, false),
            AccountMeta::new(a.pass_quote_mint, false),
            AccountMeta::new(a.fail_quote_mint, false),
            AccountMeta::new_readonly(CONDITIONAL_VAULT_PROGRAM_ID, false),
            AccountMeta::new_readonly(VAULT_EVENT_AUTHORITY, false),
            AccountMeta::new_readonly(a.question, false),
            AccountMeta::new_readonly(a.token_program, false),
            AccountMeta::new_readonly(FUTARCHY_EVENT_AUTHORITY, false),
            AccountMeta::new_readonly(FUTARCHY_PROGRAM_ID, false),
        ],
        data,
    }
}
