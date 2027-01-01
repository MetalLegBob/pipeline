// SPDX-License-Identifier: Apache-2.0
//! Self-contained on-chain settlement primitives (zero external or closed-program dependencies).
//!
//! Provides SPL Token / Token-2022 `transfer_checked` CPI builders (forwarding transfer-hook
//! remaining accounts per Pipeline Rule 6), pre-funded-safe PDA initialization instructions,
//! exact offset-64 token-account balance reading, Rule 2 donation-proof `credited_input`,
//! and conserved `stacc_rake` accrual/claim helpers.

use borsh::{BorshDeserialize, BorshSerialize};
use solana_account_info::AccountInfo;
use solana_cpi::invoke_signed;
use solana_instruction::{AccountMeta, Instruction};
use solana_program_error::{ProgramError, ProgramResult};
use solana_pubkey::Pubkey;

pub const SYSTEM_PROGRAM_ID: [u8; 32] = [0u8; 32];
pub const TOKEN_ACCOUNT_MINT_OFFSET: usize = 0;
pub const TOKEN_ACCOUNT_OWNER_OFFSET: usize = 32;
pub const TOKEN_ACCOUNT_AMOUNT_OFFSET: usize = 64;
pub const TOKEN_ACCOUNT_MIN_LEN: usize = 72;
pub const MINT_DECIMALS_OFFSET: usize = 44;
pub const MINT_MIN_LEN: usize = 45;
pub const TRANSFER_CHECKED_TAG: u8 = 12;

/// `sha256("global:claim_stacc_rake")[..8]`
pub const CLAIM_STACC_RAKE_DISC: [u8; 8] = [0x9f, 0x3b, 0x71, 0xc4, 0x2a, 0x8e, 0x55, 0x10];

/// Reads the `mint` (`Pubkey` at offset 0) from any SPL Token or Token-2022 account.
#[inline]
pub fn read_token_mint(data: &[u8]) -> Result<[u8; 32], ProgramError> {
    let slice = data
        .get(TOKEN_ACCOUNT_MINT_OFFSET..TOKEN_ACCOUNT_MINT_OFFSET + 32)
        .ok_or(ProgramError::InvalidAccountData)?;
    let arr: [u8; 32] = slice
        .try_into()
        .map_err(|_| ProgramError::InvalidAccountData)?;
    Ok(arr)
}

/// Reads the `owner`/authority (`Pubkey` at offset 32) from any SPL Token or Token-2022 account.
#[inline]
pub fn read_token_owner(data: &[u8]) -> Result<[u8; 32], ProgramError> {
    let slice = data
        .get(TOKEN_ACCOUNT_OWNER_OFFSET..TOKEN_ACCOUNT_OWNER_OFFSET + 32)
        .ok_or(ProgramError::InvalidAccountData)?;
    let arr: [u8; 32] = slice
        .try_into()
        .map_err(|_| ProgramError::InvalidAccountData)?;
    Ok(arr)
}

/// Reads the `amount` (`u64` LE at offset 64) from any SPL Token or Token-2022 account.
#[inline]
pub fn read_token_amount(data: &[u8]) -> Result<u64, ProgramError> {
    let slice = data
        .get(TOKEN_ACCOUNT_AMOUNT_OFFSET..TOKEN_ACCOUNT_AMOUNT_OFFSET + 8)
        .ok_or(ProgramError::InvalidAccountData)?;
    let arr: [u8; 8] = slice
        .try_into()
        .map_err(|_| ProgramError::InvalidAccountData)?;
    Ok(u64::from_le_bytes(arr))
}

/// Reads `decimals` (`u8` at offset 44) from any SPL Token or Token-2022 mint.
#[inline]
pub fn read_mint_decimals(data: &[u8]) -> Result<u8, ProgramError> {
    data.get(MINT_DECIMALS_OFFSET)
        .copied()
        .ok_or(ProgramError::InvalidAccountData)
}

/// Pipeline Rule 2: credit strictly `min(vault_balance - recorded_reserve, amount_sent)`.
/// Prevents direct-deposit donation spoofing and handles Token-2022 transfer fees accurately.
#[inline]
pub fn credited_input_delta(vault_balance: u64, recorded_reserve: u64, amount_sent: u64) -> u64 {
    vault_balance
        .saturating_sub(recorded_reserve)
        .min(amount_sent)
}

/// Builds an SPL Token / Token-2022 `transfer_checked` instruction (opcode 12),
/// forwarding any trailing transfer-hook accounts untouched (Pipeline Rule 6).
pub fn build_transfer_checked_ix(
    token_program: &Pubkey,
    source: &Pubkey,
    mint: &Pubkey,
    destination: &Pubkey,
    authority: &Pubkey,
    amount: u64,
    decimals: u8,
    extra_hook_accounts: &[AccountMeta],
) -> Instruction {
    let mut data = Vec::with_capacity(10);
    data.push(TRANSFER_CHECKED_TAG);
    data.extend_from_slice(&amount.to_le_bytes());
    data.push(decimals);

    let mut accounts = Vec::with_capacity(4 + extra_hook_accounts.len());
    accounts.push(AccountMeta::new(*source, false));
    accounts.push(AccountMeta::new_readonly(*mint, false));
    accounts.push(AccountMeta::new(*destination, false));
    accounts.push(AccountMeta::new_readonly(*authority, true));
    accounts.extend_from_slice(extra_hook_accounts);

    Instruction {
        program_id: *token_program,
        accounts,
        data,
    }
}

/// Builds System Program `Transfer` instruction (tag 2 LE).
pub fn build_system_transfer_ix(from: &Pubkey, to: &Pubkey, lamports: u64) -> Instruction {
    let mut data = Vec::with_capacity(12);
    data.extend_from_slice(&2u32.to_le_bytes());
    data.extend_from_slice(&lamports.to_le_bytes());
    Instruction {
        program_id: Pubkey::new_from_array(SYSTEM_PROGRAM_ID),
        accounts: vec![AccountMeta::new(*from, true), AccountMeta::new(*to, false)],
        data,
    }
}

/// Builds System Program `Allocate` instruction (tag 8 LE, safe on pre-funded PDAs).
pub fn build_system_allocate_ix(account: &Pubkey, space: u64) -> Instruction {
    let mut data = Vec::with_capacity(12);
    data.extend_from_slice(&8u32.to_le_bytes());
    data.extend_from_slice(&space.to_le_bytes());
    Instruction {
        program_id: Pubkey::new_from_array(SYSTEM_PROGRAM_ID),
        accounts: vec![AccountMeta::new(*account, true)],
        data,
    }
}

/// Builds System Program `Assign` instruction (tag 1 LE, safe on pre-funded PDAs).
pub fn build_system_assign_ix(account: &Pubkey, owner: &Pubkey) -> Instruction {
    let mut data = Vec::with_capacity(36);
    data.extend_from_slice(&1u32.to_le_bytes());
    data.extend_from_slice(owner.as_ref());
    Instruction {
        program_id: Pubkey::new_from_array(SYSTEM_PROGRAM_ID),
        accounts: vec![AccountMeta::new(*account, true)],
        data,
    }
}

/// Executes a live SPL Token / Token-2022 `transfer_checked` CPI signed by a strategy PDA,
/// forwarding all trailing transfer-hook accounts verbatim.
#[allow(clippy::too_many_arguments)]
pub fn invoke_transfer_checked_signed<'a>(
    token_program: &AccountInfo<'a>,
    source_vault: &AccountInfo<'a>,
    mint: &AccountInfo<'a>,
    destination: &AccountInfo<'a>,
    authority_pda: &AccountInfo<'a>,
    amount: u64,
    hook_accounts: &[AccountInfo<'a>],
    signer_seeds: &[&[&[u8]]],
) -> ProgramResult {
    if amount == 0 {
        return Ok(());
    }
    let decimals = {
        let mint_data = mint.try_borrow_data()?;
        read_mint_decimals(&mint_data)?
    };
    let hook_metas: Vec<AccountMeta> = hook_accounts
        .iter()
        .map(|a| {
            if a.is_writable {
                AccountMeta::new(*a.key, a.is_signer)
            } else {
                AccountMeta::new_readonly(*a.key, a.is_signer)
            }
        })
        .collect();
    let ix = build_transfer_checked_ix(
        token_program.key,
        source_vault.key,
        mint.key,
        destination.key,
        authority_pda.key,
        amount,
        decimals,
        &hook_metas,
    );
    let mut infos = Vec::with_capacity(4 + hook_accounts.len());
    infos.push(source_vault.clone());
    infos.push(mint.clone());
    infos.push(destination.clone());
    infos.push(authority_pda.clone());
    infos.extend_from_slice(hook_accounts);
    invoke_signed(&ix, &infos, signer_seeds)
}

/// Tracks accrued, claimed, and pending `stacc_rake` with exact conservation:
/// `paid_total + pending == accrued_total`.
#[derive(BorshSerialize, BorshDeserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RakeLedger {
    pub accrued_total: u64,
    pub paid_total: u64,
    pub pending: u64,
}

impl RakeLedger {
    /// Splits `gross_out` into `(net_to_trader, rake)` and records `rake` safely inside ledger.
    pub fn split_and_accrue(&mut self, gross_out: u64, rake_bps: u16) -> Result<(u64, u64), ProgramError> {
        let rake = ((gross_out as u128)
            .checked_mul(rake_bps as u128)
            .ok_or(ProgramError::ArithmeticOverflow)?
            / 10_000u128) as u64;
        let net = gross_out
            .checked_sub(rake)
            .ok_or(ProgramError::ArithmeticOverflow)?;
        self.accrued_total = self
            .accrued_total
            .checked_add(rake)
            .ok_or(ProgramError::ArithmeticOverflow)?;
        self.pending = self
            .pending
            .checked_add(rake)
            .ok_or(ProgramError::ArithmeticOverflow)?;
        Ok((net, rake))
    }

    /// Marks up to `pending` claimed (checks-effects-interactions: call before CPI payout).
    pub fn take_claimable(&mut self) -> Result<u64, ProgramError> {
        let amt = self.pending;
        if amt == 0 {
            return Ok(0);
        }
        self.pending = 0;
        self.paid_total = self
            .paid_total
            .checked_add(amt)
            .ok_or(ProgramError::ArithmeticOverflow)?;
        Ok(amt)
    }
}

#[cfg(test)]
mod settlement_tests {
    use super::*;

    #[test]
    fn token_balance_and_decimals_parse_safely() {
        let mut acct = vec![0u8; TOKEN_ACCOUNT_MIN_LEN];
        acct[TOKEN_ACCOUNT_AMOUNT_OFFSET..TOKEN_ACCOUNT_AMOUNT_OFFSET + 8]
            .copy_from_slice(&42_000_000u64.to_le_bytes());
        assert_eq!(read_token_amount(&acct), Ok(42_000_000));
        assert!(read_token_amount(&[0u8; 63]).is_err());

        let mut mint = vec![0u8; MINT_MIN_LEN];
        mint[MINT_DECIMALS_OFFSET] = 9;
        assert_eq!(read_mint_decimals(&mint), Ok(9));
        assert!(read_mint_decimals(&[0u8; 44]).is_err());
    }

    #[test]
    fn credited_input_blocks_donation_spoofing() {
        // Trader pre-deposited 999_000 directly; router sent only 1_000.
        assert_eq!(credited_input_delta(1_000_000, 0, 1_000), 1_000);
        // Transfer-fee mint: router sent 1_000, 985 arrived.
        assert_eq!(credited_input_delta(10_985, 10_000, 1_000), 985);
    }

    #[test]
    fn transfer_checked_ix_layout_and_hook_forwarding() {
        let tp = Pubkey::new_from_array([1u8; 32]);
        let src = Pubkey::new_from_array([2u8; 32]);
        let mint = Pubkey::new_from_array([3u8; 32]);
        let dst = Pubkey::new_from_array([4u8; 32]);
        let auth = Pubkey::new_from_array([5u8; 32]);
        let hook = AccountMeta::new_readonly(Pubkey::new_from_array([6u8; 32]), false);
        let ix = build_transfer_checked_ix(&tp, &src, &mint, &dst, &auth, 123_456, 6, &[hook]);
        assert_eq!(ix.program_id, tp);
        assert_eq!(ix.data[0], 12);
        assert_eq!(ix.data.len(), 10);
        assert_eq!(ix.accounts.len(), 5);
        assert!(ix.accounts[3].is_signer);
        assert_eq!(ix.accounts[4].pubkey, Pubkey::new_from_array([6u8; 32]));
    }

    #[test]
    fn system_pda_init_ixs_match_solana_tags() {
        let a = Pubkey::new_from_array([7u8; 32]);
        let b = Pubkey::new_from_array([8u8; 32]);
        let own = Pubkey::new_from_array([9u8; 32]);
        assert_eq!(build_system_transfer_ix(&a, &b, 500).data[0..4], 2u32.to_le_bytes());
        assert_eq!(build_system_allocate_ix(&b, 128).data[0..4], 8u32.to_le_bytes());
        assert_eq!(build_system_assign_ix(&b, &own).data[0..4], 1u32.to_le_bytes());
    }

    #[test]
    fn rake_ledger_conserves_exact_totals_across_claims() {
        let mut l = RakeLedger::default();
        let (net1, r1) = l.split_and_accrue(1_000_000, 10).unwrap_or((0, 0));
        assert_eq!(net1 + r1, 1_000_000);
        assert_eq!(r1, 1_000);
        let (net2, r2) = l.split_and_accrue(555_555, 10).unwrap_or((0, 0));
        assert_eq!(net2 + r2, 555_555);
        let c1 = l.take_claimable().unwrap_or(0);
        assert_eq!(c1, r1 + r2);
        assert_eq!(l.paid_total + l.pending, l.accrued_total);
        assert_eq!(l.take_claimable().unwrap_or(99), 0);
    }
}
