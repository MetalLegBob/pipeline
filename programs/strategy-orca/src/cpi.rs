// SPDX-License-Identifier: Apache-2.0
//! Minimal CPI instruction builders (SPL Token/Token-2022, ATA, and Orca `swap_v2`).

use solana_instruction::{AccountMeta, Instruction};
use solana_pubkey::Pubkey;

use crate::constants::{
    ASSOCIATED_TOKEN_PROGRAM_ID, MEMO_PROGRAM_ID, ORCA_SWAP_V2_DISCRIMINATOR, SYSTEM_PROGRAM_ID,
};

/// Builds a `transfer_checked` instruction compatible with SPL Token and Token-2022.
pub fn transfer_checked_ix(
    token_program: &Pubkey,
    source: &Pubkey,
    mint: &Pubkey,
    destination: &Pubkey,
    authority: &Pubkey,
    amount: u64,
    decimals: u8,
) -> Instruction {
    let mut data = Vec::with_capacity(10);
    data.push(12u8); // TransferChecked discriminator
    data.extend_from_slice(&amount.to_le_bytes());
    data.push(decimals);
    Instruction {
        program_id: *token_program,
        accounts: vec![
            AccountMeta::new(*source, false),
            AccountMeta::new_readonly(*mint, false),
            AccountMeta::new(*destination, false),
            AccountMeta::new_readonly(*authority, true),
        ],
        data,
    }
}

/// Builds an idempotent Associated Token Account creation instruction.
pub fn create_ata_idempotent_ix(
    payer: &Pubkey,
    ata: &Pubkey,
    owner: &Pubkey,
    mint: &Pubkey,
    token_program: &Pubkey,
) -> Instruction {
    Instruction {
        program_id: Pubkey::new_from_array(ASSOCIATED_TOKEN_PROGRAM_ID),
        accounts: vec![
            AccountMeta::new(*payer, true),
            AccountMeta::new(*ata, false),
            AccountMeta::new_readonly(*owner, false),
            AccountMeta::new_readonly(*mint, false),
            AccountMeta::new_readonly(Pubkey::new_from_array(SYSTEM_PROGRAM_ID), false),
            AccountMeta::new_readonly(*token_program, false),
        ],
        data: vec![1u8], // CreateIdempotent
    }
}

/// Builds a System Program `CreateAccount` instruction.
pub fn system_create_account_ix(
    from: &Pubkey,
    to: &Pubkey,
    lamports: u64,
    space: u64,
    owner: &Pubkey,
) -> Instruction {
    let mut data = Vec::with_capacity(52);
    data.extend_from_slice(&0u32.to_le_bytes()); // CreateAccount
    data.extend_from_slice(&lamports.to_le_bytes());
    data.extend_from_slice(&space.to_le_bytes());
    data.extend_from_slice(owner.as_ref());
    Instruction {
        program_id: Pubkey::new_from_array(SYSTEM_PROGRAM_ID),
        accounts: vec![AccountMeta::new(*from, true), AccountMeta::new(*to, true)],
        data,
    }
}

/// Builds System Program `Transfer` instruction.
pub fn system_transfer_ix(from: &Pubkey, to: &Pubkey, lamports: u64) -> Instruction {
    let mut data = Vec::with_capacity(12);
    data.extend_from_slice(&2u32.to_le_bytes()); // Transfer
    data.extend_from_slice(&lamports.to_le_bytes());
    Instruction {
        program_id: Pubkey::new_from_array(SYSTEM_PROGRAM_ID),
        accounts: vec![AccountMeta::new(*from, true), AccountMeta::new(*to, false)],
        data,
    }
}

/// Builds System Program `Allocate` instruction (safe for pre-funded PDAs).
pub fn system_allocate_ix(account: &Pubkey, space: u64) -> Instruction {
    let mut data = Vec::with_capacity(12);
    data.extend_from_slice(&8u32.to_le_bytes()); // Allocate
    data.extend_from_slice(&space.to_le_bytes());
    Instruction {
        program_id: Pubkey::new_from_array(SYSTEM_PROGRAM_ID),
        accounts: vec![AccountMeta::new(*account, true)],
        data,
    }
}

/// Builds System Program `Assign` instruction (safe for pre-funded PDAs).
pub fn system_assign_ix(account: &Pubkey, owner: &Pubkey) -> Instruction {
    let mut data = Vec::with_capacity(36);
    data.extend_from_slice(&1u32.to_le_bytes()); // Assign
    data.extend_from_slice(owner.as_ref());
    Instruction {
        program_id: Pubkey::new_from_array(SYSTEM_PROGRAM_ID),
        accounts: vec![AccountMeta::new(*account, true)],
        data,
    }
}

/// Builds Orca Whirlpool `swap_v2` instruction (exact 15-account layout).
#[allow(clippy::too_many_arguments)]
pub fn orca_swap_v2_ix(
    whirlpool_program: &Pubkey,
    token_program_a: &Pubkey,
    token_program_b: &Pubkey,
    token_authority: &Pubkey,
    whirlpool: &Pubkey,
    token_mint_a: &Pubkey,
    token_mint_b: &Pubkey,
    token_owner_account_a: &Pubkey,
    token_vault_a: &Pubkey,
    token_owner_account_b: &Pubkey,
    token_vault_b: &Pubkey,
    tick_array_0: &Pubkey,
    tick_array_1: &Pubkey,
    tick_array_2: &Pubkey,
    oracle: &Pubkey,
    amount: u64,
    other_amount_threshold: u64,
    sqrt_price_limit: u128,
    amount_specified_is_input: bool,
    a_to_b: bool,
) -> Instruction {
    let mut data = Vec::with_capacity(8 + 8 + 8 + 16 + 1 + 1 + 1);
    data.extend_from_slice(&ORCA_SWAP_V2_DISCRIMINATOR);
    data.extend_from_slice(&amount.to_le_bytes());
    data.extend_from_slice(&other_amount_threshold.to_le_bytes());
    data.extend_from_slice(&sqrt_price_limit.to_le_bytes());
    data.push(if amount_specified_is_input { 1 } else { 0 });
    data.push(if a_to_b { 1 } else { 0 });
    data.push(0u8); // remaining_accounts_info = None (Option::None in Borsh)

    Instruction {
        program_id: *whirlpool_program,
        accounts: vec![
            AccountMeta::new_readonly(*token_program_a, false),
            AccountMeta::new_readonly(*token_program_b, false),
            AccountMeta::new_readonly(Pubkey::new_from_array(MEMO_PROGRAM_ID), false),
            AccountMeta::new_readonly(*token_authority, true),
            AccountMeta::new(*whirlpool, false),
            AccountMeta::new_readonly(*token_mint_a, false),
            AccountMeta::new_readonly(*token_mint_b, false),
            AccountMeta::new(*token_owner_account_a, false),
            AccountMeta::new(*token_vault_a, false),
            AccountMeta::new(*token_owner_account_b, false),
            AccountMeta::new(*token_vault_b, false),
            AccountMeta::new(*tick_array_0, false),
            AccountMeta::new(*tick_array_1, false),
            AccountMeta::new(*tick_array_2, false),
            AccountMeta::new(*oracle, false),
        ],
        data,
    }
}
