// SPDX-License-Identifier: Apache-2.0
//! Zero-unsafe SPL Token and Token-2022 TLV extension helpers.
//!
//! Layout verified against SPL Token-2022 Mint/Account layouts and Orca's
//! `programs/whirlpool/src/util/v2/token.rs`.

use crate::constants::{
    EXT_TYPE_TRANSFER_FEE_CONFIG, EXT_TYPE_TRANSFER_HOOK, EXT_TYPE_UNINITIALIZED,
    MAX_TRANSFER_FEE_BPS, MINT_BASE_LEN, TOKEN_2022_ACCOUNT_TYPE_MINT,
    TOKEN_2022_ACCOUNT_TYPE_OFFSET, TOKEN_2022_PROGRAM_ID, TOKEN_2022_TLV_START_OFFSET,
    TOKEN_ACCOUNT_MIN_LEN, TRANSFER_FEE_CONFIG_DATA_LEN, TRANSFER_HOOK_DATA_LEN,
};
use crate::error::OrcaStrategyError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TransferFeeParams {
    pub epoch: u64,
    pub maximum_fee: u64,
    pub transfer_fee_basis_points: u16,
}

impl TransferFeeParams {
    pub fn calculate_fee(self, pre_fee_amount: u64) -> Result<u64, OrcaStrategyError> {
        let bps = self.transfer_fee_basis_points as u128;
        if bps == 0 || pre_fee_amount == 0 {
            return Ok(0);
        }
        let numerator = (pre_fee_amount as u128)
            .checked_mul(bps)
            .ok_or(OrcaStrategyError::TransferFeeCalculationError)?;
        let raw_fee = numerator
            .checked_add(MAX_TRANSFER_FEE_BPS as u128 - 1)
            .ok_or(OrcaStrategyError::TransferFeeCalculationError)?
            / MAX_TRANSFER_FEE_BPS as u128;
        let capped = raw_fee.min(self.maximum_fee as u128);
        u64::try_from(capped).map_err(|_| OrcaStrategyError::TransferFeeCalculationError)
    }

    pub fn calculate_fee_excluded(self, gross_amount: u64) -> Result<(u64, u64), OrcaStrategyError> {
        let fee = self.calculate_fee(gross_amount)?;
        let net = gross_amount
            .checked_sub(fee)
            .ok_or(OrcaStrategyError::TransferFeeCalculationError)?;
        Ok((net, fee))
    }

    pub fn calculate_fee_included(self, net_amount: u64) -> Result<(u64, u64), OrcaStrategyError> {
        if net_amount == 0 || self.transfer_fee_basis_points == 0 {
            return Ok((net_amount, 0));
        }
        if self.transfer_fee_basis_points > MAX_TRANSFER_FEE_BPS {
            return Err(OrcaStrategyError::TransferFeeCalculationError);
        }
        let mut fee = if self.transfer_fee_basis_points == MAX_TRANSFER_FEE_BPS {
            // Mirrors Orca's fix for the 100% transfer-fee inverse edge case.
            self.maximum_fee
        } else {
            let bps = self.transfer_fee_basis_points as u128;
            let denom = MAX_TRANSFER_FEE_BPS as u128 - bps;
            let raw = (net_amount as u128)
                .checked_mul(bps)
                .ok_or(OrcaStrategyError::TransferFeeCalculationError)?
                .checked_add(denom - 1)
                .ok_or(OrcaStrategyError::TransferFeeCalculationError)?
                / denom;
            let capped = raw.min(self.maximum_fee as u128);
            u64::try_from(capped).map_err(|_| OrcaStrategyError::TransferFeeCalculationError)?
        };

        let mut gross = net_amount
            .checked_add(fee)
            .ok_or(OrcaStrategyError::TransferFeeCalculationError)?;
        let check = self.calculate_fee(gross)?;
        if check != fee {
            if check > fee {
                fee = check;
                gross = net_amount
                    .checked_add(fee)
                    .ok_or(OrcaStrategyError::TransferFeeCalculationError)?;
            } else {
                fee = check;
                gross = net_amount
                    .checked_add(fee)
                    .ok_or(OrcaStrategyError::TransferFeeCalculationError)?;
            }
            if self.calculate_fee(gross)? != fee {
                return Err(OrcaStrategyError::TransferFeeCalculationError);
            }
        }
        Ok((gross, fee))
    }
}

/// Reads decimals from a verified initialized SPL Token or Token-2022 mint.
pub fn read_mint_decimals(data: &[u8]) -> Result<u8, OrcaStrategyError> {
    if data.len() < MINT_BASE_LEN || data[45] != 1 {
        return Err(OrcaStrategyError::WrongTokenProgram);
    }
    Ok(data[44])
}

/// Reads `(mint, owner, amount)` from an initialized SPL Token or Token-2022 token account.
pub fn read_token_account(data: &[u8]) -> Result<([u8; 32], [u8; 32], u64), OrcaStrategyError> {
    if data.len() < TOKEN_ACCOUNT_MIN_LEN {
        return Err(OrcaStrategyError::WrongAccount);
    }
    let state = data[108];
    if state != 1 && state != 2 {
        return Err(OrcaStrategyError::WrongAccount);
    }
    let mint: [u8; 32] = data[0..32]
        .try_into()
        .map_err(|_| OrcaStrategyError::WrongAccount)?;
    let owner: [u8; 32] = data[32..64]
        .try_into()
        .map_err(|_| OrcaStrategyError::WrongAccount)?;
    let amount = u64::from_le_bytes(
        data[64..72]
            .try_into()
            .map_err(|_| OrcaStrategyError::WrongAccount)?,
    );
    Ok((mint, owner, amount))
}

fn find_tlv_extension<'a>(
    mint_data: &'a [u8],
    mint_owner: &[u8; 32],
    target_type: u16,
) -> Result<Option<&'a [u8]>, OrcaStrategyError> {
    if *mint_owner != TOKEN_2022_PROGRAM_ID || mint_data.len() <= TOKEN_2022_ACCOUNT_TYPE_OFFSET {
        return Ok(None);
    }
    if mint_data[TOKEN_2022_ACCOUNT_TYPE_OFFSET] != TOKEN_2022_ACCOUNT_TYPE_MINT {
        return Err(OrcaStrategyError::WrongTokenProgram);
    }
    let mut cursor = TOKEN_2022_TLV_START_OFFSET;
    while cursor + 4 <= mint_data.len() {
        let ext_type = u16::from_le_bytes([mint_data[cursor], mint_data[cursor + 1]]);
        let ext_len = u16::from_le_bytes([mint_data[cursor + 2], mint_data[cursor + 3]]) as usize;
        if ext_type == EXT_TYPE_UNINITIALIZED {
            break;
        }
        let val_start = cursor + 4;
        let val_end = val_start
            .checked_add(ext_len)
            .ok_or(OrcaStrategyError::TransferFeeCalculationError)?;
        if val_end > mint_data.len() {
            return Err(OrcaStrategyError::TransferFeeCalculationError);
        }
        if ext_type == target_type {
            return Ok(Some(&mint_data[val_start..val_end]));
        }
        cursor = val_end;
    }
    Ok(None)
}

/// Parses `TransferFeeConfig` on a Token-2022 mint and selects the active fee for `epoch`.
pub fn parse_transfer_fee_for_epoch(
    mint_data: &[u8],
    mint_owner: &[u8; 32],
    epoch: u64,
) -> Result<Option<TransferFeeParams>, OrcaStrategyError> {
    let Some(ext) = find_tlv_extension(mint_data, mint_owner, EXT_TYPE_TRANSFER_FEE_CONFIG)? else {
        return Ok(None);
    };
    if ext.len() < TRANSFER_FEE_CONFIG_DATA_LEN {
        return Err(OrcaStrategyError::TransferFeeCalculationError);
    }
    let older = TransferFeeParams {
        epoch: u64::from_le_bytes(
            ext[72..80]
                .try_into()
                .map_err(|_| OrcaStrategyError::TransferFeeCalculationError)?,
        ),
        maximum_fee: u64::from_le_bytes(
            ext[80..88]
                .try_into()
                .map_err(|_| OrcaStrategyError::TransferFeeCalculationError)?,
        ),
        transfer_fee_basis_points: u16::from_le_bytes(
            ext[88..90]
                .try_into()
                .map_err(|_| OrcaStrategyError::TransferFeeCalculationError)?,
        ),
    };
    let newer = TransferFeeParams {
        epoch: u64::from_le_bytes(
            ext[90..98]
                .try_into()
                .map_err(|_| OrcaStrategyError::TransferFeeCalculationError)?,
        ),
        maximum_fee: u64::from_le_bytes(
            ext[98..106]
                .try_into()
                .map_err(|_| OrcaStrategyError::TransferFeeCalculationError)?,
        ),
        transfer_fee_basis_points: u16::from_le_bytes(
            ext[106..108]
                .try_into()
                .map_err(|_| OrcaStrategyError::TransferFeeCalculationError)?,
        ),
    };
    let active = if epoch >= newer.epoch { newer } else { older };
    if active.transfer_fee_basis_points > MAX_TRANSFER_FEE_BPS {
        return Err(OrcaStrategyError::TransferFeeCalculationError);
    }
    Ok(Some(active))
}

/// Returns `Some(hook_program_id)` if the mint enables an active Token-2022 `TransferHook`.
pub fn detect_active_transfer_hook(
    mint_data: &[u8],
    mint_owner: &[u8; 32],
) -> Result<Option<[u8; 32]>, OrcaStrategyError> {
    let Some(ext) = find_tlv_extension(mint_data, mint_owner, EXT_TYPE_TRANSFER_HOOK)? else {
        return Ok(None);
    };
    if ext.len() < TRANSFER_HOOK_DATA_LEN {
        return Err(OrcaStrategyError::WrongTokenProgram);
    }
    let program_id: [u8; 32] = ext[32..64]
        .try_into()
        .map_err(|_| OrcaStrategyError::WrongTokenProgram)?;
    if program_id == [0u8; 32] {
        Ok(None)
    } else {
        Ok(Some(program_id))
    }
}

pub fn apply_fee_excluded(
    amount: u64,
    fee: Option<TransferFeeParams>,
) -> Result<u64, OrcaStrategyError> {
    match fee {
        Some(f) => Ok(f.calculate_fee_excluded(amount)?.0),
        None => Ok(amount),
    }
}

pub fn apply_fee_included(
    net_amount: u64,
    fee: Option<TransferFeeParams>,
) -> Result<u64, OrcaStrategyError> {
    match fee {
        Some(f) => Ok(f.calculate_fee_included(net_amount)?.0),
        None => Ok(net_amount),
    }
}
