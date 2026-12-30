// SPDX-License-Identifier: Apache-2.0
//! Pipeline strategy unifying stacc's distribution, identity and fair-launch
//! Solana primitives behind the exact five `pipeline-strategy-interface`
//! instructions.
//!
//! Modules in this crate:
//! - `brickr`: SHA-256 Merkle pro-rata wallet-unlock claims, sticky qualification
//!   and redistribution round math.
//! - `nash`: launch-composer Nash-table fee splitter with exact conservation.
//! - `rarity`: nfting deterministic Bubblegum cNFT rarity-threshold mint gate.
//! - `identity`: SIMD-0385 TransactionV1 (0x81) envelope validation and Ouija
//!   Ed25519 <-> Tor v3 domain metadata hook.
//!
//! Production paths avoid panicking unwrap calls and use checked arithmetic. This crate is
//! a host-tested prototype and is not deployed or audited.

pub mod settlement;
pub mod stacc_rake;
use borsh::{BorshDeserialize, BorshSerialize};
use pipeline_strategy_interface::{
    self as psi, info_accounts, init_accounts, trade_accounts, AccountRef, MarketInfo, QuoteResult,
    ResolveRequest, ResolveResult, SwapRequest, TradeMode, TradeRequest, BPS_DENOMINATOR,
};
use sha2::{Digest, Sha256};
use sha3::{Keccak256, Sha3_256};
use solana_account_info::AccountInfo;
use solana_cpi::set_return_data;
use solana_msg::msg;
use solana_program_error::{ProgramError, ProgramResult};
use solana_pubkey::Pubkey;

#[cfg(not(feature = "no-entrypoint"))]
use solana_program_entrypoint::entrypoint;

/// Market state magic.
pub const MARKET_MAGIC: [u8; 8] = *b"DISTUNLK";
/// Market PDA seed: `["distribution-market", sha256(borsh(params))]`.
pub const MARKET_SEED: &[u8] = b"distribution-market";

/// nfting rarity-gate program ID.
pub const NFTING_PROGRAM_ID: &str = "14m2HBX8Y3FVNwdxGLhnDBHhsHG9QhjNfP7thXqm8iRb";
/// Metaplex Bubblegum program ID used for deterministic cNFT asset IDs.
pub const BUBBLEGUM_PROGRAM_ID: &str = "BGUMAp9Gq7iTEuizy4pqaxsTyUCBK68MDfK752saRPUY";
/// Ouija on-chain group program ID.
pub const OUIJA_GROUP_PROGRAM_ID: &str = "EsrqfUpGRmYppZJ6spQtQJ2QzdSCQHYhvYXXHgpBRqhG";

/// Maximum Merkle proof depth.
pub const MAX_PROOF_DEPTH: usize = 32;
/// Minimum redistribution round timeout: 7 days.
pub const MIN_ROUND_TIMEOUT_SECONDS: u32 = 7 * 24 * 60 * 60;
/// Maximum redistribution round timeout: 365 days.
pub const MAX_ROUND_TIMEOUT_SECONDS: u32 = 365 * 24 * 60 * 60;
/// Maximum accepted rarity score.
pub const MAX_RARITY_SCORE: u8 = 100;

/// SIMD-0385 TransactionV1 version prefix.
pub const V1_VERSION_PREFIX: u8 = 0x81;
/// SIMD-0385 TransactionV1 size ceiling.
pub const V1_MAX_TX_BYTES: usize = 4_096;
/// SIMD-0385 TransactionV1 static account ceiling.
pub const V1_MAX_ACCOUNTS: usize = 64;
/// Config mask bit pair for priority fee (`u64` little endian).
pub const V1_CFG_PRIORITY_FEE: u32 = 0x03;
/// Config mask bit for compute unit limit (`u32` little endian).
pub const V1_CFG_CU_LIMIT: u32 = 0x04;
/// Config mask bit for loaded accounts data size limit (`u32` little endian).
pub const V1_CFG_LOADED_ACCOUNTS_DATA_SIZE: u32 = 0x08;
/// Config mask bit for heap size (`u32` little endian).
pub const V1_CFG_HEAP_SIZE: u32 = 0x10;

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DistributionError {
    BadInitData = 8100,
    BadTradeRequest = 8101,
    InvalidMarketState = 8102,
    InvalidMarketSigner = 8103,
    InvalidParams = 8104,
    ExactOutUnsupported = 8105,
    InvalidPairIndices = 8106,
    ZeroAmount = 8107,
    ArithmeticOverflow = 8108,
    ZeroQuoteOutput = 8109,
    SlippageExceeded = 8110,
    ProofTooDeep = 8111,
    InvalidMerkleProof = 8112,
    NotUnlocked = 8113,
    RoundTimeoutNotElapsed = 8114,
    NoClaimsInPreviousRound = 8115,
    SnapshotNotTaken = 8116,
    SnapshotAlreadyTaken = 8117,
    WrongRound = 8118,
    NotQualified = 8119,
    AlreadyClaimed = 8120,
    InvalidLeafIndex = 8121,
    BitmapOutOfRange = 8122,
    EmptyNashTable = 8123,
    ZeroNashWeight = 8124,
    NashLengthMismatch = 8125,
    NoRarityData = 8126,
    RarityBelowThreshold = 8127,
    InvalidRarityThreshold = 8128,
    InvalidOnion = 8129,
    InvalidTransactionV1 = 8130,
    TxTooLarge = 8131,
    InvalidDomainHook = 8132,
    ZeroDenominator = 8133,
}

impl From<DistributionError> for ProgramError {
    fn from(error: DistributionError) -> Self {
        ProgramError::Custom(error as u32)
    }
}

/// Checked floor `a * b / c`.
pub fn mul_div_floor(a: u64, b: u64, c: u64) -> Result<u64, DistributionError> {
    if c == 0 {
        return Err(DistributionError::ZeroDenominator);
    }
    let product = (a as u128)
        .checked_mul(b as u128)
        .ok_or(DistributionError::ArithmeticOverflow)?;
    let result = product / (c as u128);
    u64::try_from(result).map_err(|_| DistributionError::ArithmeticOverflow)
}

/// Checked ceil `a * bps / 10_000`.
pub fn ceil_bps(amount: u64, bps: u64) -> Result<u64, DistributionError> {
    let numerator = (amount as u128)
        .checked_mul(bps as u128)
        .ok_or(DistributionError::ArithmeticOverflow)?;
    let denominator = BPS_DENOMINATOR as u128;
    let adjusted = numerator
        .checked_add(denominator - 1)
        .ok_or(DistributionError::ArithmeticOverflow)?;
    let result = adjusted / denominator;
    u64::try_from(result).map_err(|_| DistributionError::ArithmeticOverflow)
}

// ---------------------------------------------------------------------------
// brickr: SHA-256 Merkle pro-rata unlock and redistribution rounds
// ---------------------------------------------------------------------------

/// SHA-256 Merkle leaf: `sha256(leaf_index_le || recipient || shares_le)`.
pub fn merkle_leaf_hash(leaf_index: u32, recipient: &[u8; 32], shares: u64) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(leaf_index.to_le_bytes());
    hasher.update(recipient);
    hasher.update(shares.to_le_bytes());
    hasher.finalize().into()
}

/// SHA-256 sorted pair hash: `sha256(min(a, b) || max(a, b))`.
pub fn merkle_pair_hash(a: &[u8; 32], b: &[u8; 32]) -> [u8; 32] {
    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
    let mut hasher = Sha256::new();
    hasher.update(lo);
    hasher.update(hi);
    hasher.finalize().into()
}

/// Verify a SHA-256 Merkle proof for `(leaf_index, recipient, shares)`.
pub fn verify_merkle_proof(
    proof: &[[u8; 32]],
    root: &[u8; 32],
    leaf_index: u32,
    recipient: &[u8; 32],
    shares: u64,
) -> Result<(), DistributionError> {
    if proof.len() > MAX_PROOF_DEPTH {
        return Err(DistributionError::ProofTooDeep);
    }
    let mut node = merkle_leaf_hash(leaf_index, recipient, shares);
    for sibling in proof {
        node = merkle_pair_hash(&node, sibling);
    }
    if &node != root {
        return Err(DistributionError::InvalidMerkleProof);
    }
    Ok(())
}

/// Bitmap byte count for `total_leaves`.
pub fn bitmap_bytes(total_leaves: u32) -> usize {
    (total_leaves as usize).div_ceil(8)
}

/// Read a leaf bit from a raw bitmap.
pub fn bitmap_get(
    data: &[u8],
    leaf_index: u32,
    total_leaves: u32,
) -> Result<bool, DistributionError> {
    if leaf_index >= total_leaves {
        return Err(DistributionError::InvalidLeafIndex);
    }
    let byte_offset = (leaf_index as usize) / 8;
    let bit_offset = (leaf_index as u8) & 0b0000_0111;
    let byte = *data
        .get(byte_offset)
        .ok_or(DistributionError::BitmapOutOfRange)?;
    Ok((byte >> bit_offset) & 1 == 1)
}

/// Set a leaf bit in a raw bitmap, returning the previous bit value.
pub fn bitmap_set(
    data: &mut [u8],
    leaf_index: u32,
    total_leaves: u32,
) -> Result<bool, DistributionError> {
    if leaf_index >= total_leaves {
        return Err(DistributionError::InvalidLeafIndex);
    }
    let byte_offset = (leaf_index as usize) / 8;
    let bit_offset = (leaf_index as u8) & 0b0000_0111;
    let byte = data
        .get_mut(byte_offset)
        .ok_or(DistributionError::BitmapOutOfRange)?;
    let was_set = (*byte >> bit_offset) & 1 == 1;
    *byte |= 1 << bit_offset;
    Ok(was_set)
}

/// Floored pro-rata payout `amount * shares / total_shares`.
pub fn pro_rata_payout(
    amount: u64,
    shares: u64,
    total_shares: u64,
) -> Result<u64, DistributionError> {
    mul_div_floor(amount, shares, total_shares)
}

/// brickr-compatible multi-round distribution state.
#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct DistributionRound {
    pub merkle_root: [u8; 32],
    pub unlock_timestamp: i64,
    pub total_shares: u64,
    pub total_leaves: u32,
    pub round_timeout_seconds: u32,
    pub current_round: u16,
    pub round_open_timestamp: i64,
    pub round_total_shares: u64,
    pub round_claimed_shares: u64,
    pub qualified_shares_total: u64,
    pub round_snapshot_taken: bool,
    pub round_snapshot_amount: u64,
    pub claims_bitmap: Vec<u8>,
    pub qualified_bitmap: Vec<u8>,
}

impl DistributionRound {
    pub fn from_params(
        params: &DistributionInitParams,
    ) -> Result<Self, DistributionError> {
        let bytes = bitmap_bytes(params.total_leaves);
        Ok(Self {
            merkle_root: params.merkle_root,
            unlock_timestamp: params.unlock_timestamp,
            total_shares: params.total_shares,
            total_leaves: params.total_leaves,
            round_timeout_seconds: params.round_timeout_seconds,
            current_round: 1,
            round_open_timestamp: 0,
            round_total_shares: params.total_shares,
            round_claimed_shares: 0,
            qualified_shares_total: 0,
            round_snapshot_taken: false,
            round_snapshot_amount: 0,
            claims_bitmap: vec![0u8; bytes],
            qualified_bitmap: vec![0u8; bytes],
        })
    }

    /// Freeze the round snapshot after unlock.
    pub fn snapshot_round(
        &mut self,
        now_ts: i64,
        amount: u64,
    ) -> Result<(), DistributionError> {
        if now_ts < self.unlock_timestamp {
            return Err(DistributionError::NotUnlocked);
        }
        if self.round_snapshot_taken {
            return Err(DistributionError::SnapshotAlreadyTaken);
        }
        self.round_snapshot_amount = amount;
        self.round_snapshot_taken = true;
        self.round_open_timestamp = now_ts;
        Ok(())
    }

    /// Verify a Merkle leaf and pay its pro-rata share of the round snapshot.
    pub fn claim_pro_rata(
        &mut self,
        now_ts: i64,
        round: u16,
        leaf_index: u32,
        recipient: &[u8; 32],
        shares: u64,
        proof: &[[u8; 32]],
        mint_amount: u64,
    ) -> Result<u64, DistributionError> {
        if now_ts < self.unlock_timestamp {
            return Err(DistributionError::NotUnlocked);
        }
        if round != self.current_round {
            return Err(DistributionError::WrongRound);
        }
        if !self.round_snapshot_taken {
            return Err(DistributionError::SnapshotNotTaken);
        }
        if shares == 0 {
            return Err(DistributionError::ZeroAmount);
        }
        verify_merkle_proof(proof, &self.merkle_root, leaf_index, recipient, shares)?;

        let already_qualified =
            bitmap_get(&self.qualified_bitmap, leaf_index, self.total_leaves)?;
        if round > 1 && !already_qualified {
            return Err(DistributionError::NotQualified);
        }

        if bitmap_get(&self.claims_bitmap, leaf_index, self.total_leaves)? {
            return Err(DistributionError::AlreadyClaimed);
        }
        bitmap_set(&mut self.claims_bitmap, leaf_index, self.total_leaves)?;

        if !already_qualified {
            bitmap_set(&mut self.qualified_bitmap, leaf_index, self.total_leaves)?;
            self.qualified_shares_total = self
                .qualified_shares_total
                .checked_add(shares)
                .ok_or(DistributionError::ArithmeticOverflow)?;
        }

        self.round_claimed_shares = self
            .round_claimed_shares
            .checked_add(shares)
            .ok_or(DistributionError::ArithmeticOverflow)?;

        pro_rata_payout(mint_amount, shares, self.round_total_shares)
    }

    /// Roll unclaimed dust into the next round for sticky-qualified claimers.
    pub fn start_redistribution_round(
        &mut self,
        now_ts: i64,
    ) -> Result<(), DistributionError> {
        if now_ts < self.unlock_timestamp {
            return Err(DistributionError::NotUnlocked);
        }
        let close_at = self
            .round_open_timestamp
            .checked_add(self.round_timeout_seconds as i64)
            .ok_or(DistributionError::ArithmeticOverflow)?;
        if now_ts < close_at {
            return Err(DistributionError::RoundTimeoutNotElapsed);
        }
        if self.round_claimed_shares == 0 {
            return Err(DistributionError::NoClaimsInPreviousRound);
        }
        self.current_round = self
            .current_round
            .checked_add(1)
            .ok_or(DistributionError::ArithmeticOverflow)?;
        self.round_open_timestamp = now_ts;
        self.round_total_shares = self.qualified_shares_total;
        self.round_claimed_shares = 0;
        self.round_snapshot_taken = false;
        self.round_snapshot_amount = 0;
        self.claims_bitmap.fill(0);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// toro-compose / launch-composer: Nash-table conserved fee splitter
// ---------------------------------------------------------------------------

#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct NashEntry {
    pub recipient: [u8; 32],
    pub weight_bps: u16,
}

/// Deterministic largest-remainder fee splitter. `split(fee)` always returns
/// values whose sum equals `fee` exactly.
#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct NashTable {
    pub entries: Vec<NashEntry>,
}

impl NashTable {
    pub fn default_launch(creator: [u8; 32], referrer: [u8; 32], stacc: [u8; 32]) -> Self {
        Self {
            entries: vec![
                NashEntry {
                    recipient: creator,
                    weight_bps: 7_000,
                },
                NashEntry {
                    recipient: referrer,
                    weight_bps: 2_000,
                },
                NashEntry {
                    recipient: stacc,
                    weight_bps: 1_000,
                },
            ],
        }
    }

    pub fn total_weight(&self) -> Result<u128, DistributionError> {
        if self.entries.is_empty() {
            return Err(DistributionError::EmptyNashTable);
        }
        let mut total: u128 = 0;
        for entry in &self.entries {
            total = total
                .checked_add(entry.weight_bps as u128)
                .ok_or(DistributionError::ArithmeticOverflow)?;
        }
        if total == 0 {
            return Err(DistributionError::ZeroNashWeight);
        }
        Ok(total)
    }

    pub fn split(&self, fee: u64) -> Result<Vec<u64>, DistributionError> {
        let total = self.total_weight()?;
        let fee_u128 = fee as u128;
        let count = self.entries.len();
        let mut outputs: Vec<u64> = Vec::with_capacity(count);
        let mut remainders: Vec<(u128, usize)> = Vec::with_capacity(count);
        let mut assigned: u128 = 0;

        for (index, entry) in self.entries.iter().enumerate() {
            let product = fee_u128
                .checked_mul(entry.weight_bps as u128)
                .ok_or(DistributionError::ArithmeticOverflow)?;
            let base = product / total;
            let remainder = product % total;
            let base_u64 =
                u64::try_from(base).map_err(|_| DistributionError::ArithmeticOverflow)?;
            outputs.push(base_u64);
            remainders.push((remainder, index));
            assigned = assigned
                .checked_add(base)
                .ok_or(DistributionError::ArithmeticOverflow)?;
        }

        let leftover_u128 = fee_u128
            .checked_sub(assigned)
            .ok_or(DistributionError::ArithmeticOverflow)?;
        let leftover =
            usize::try_from(leftover_u128).map_err(|_| DistributionError::ArithmeticOverflow)?;

        remainders.sort_by(|left, right| {
            right
                .0
                .cmp(&left.0)
                .then_with(|| left.1.cmp(&right.1))
        });

        for &(_, index) in remainders.iter().take(leftover) {
            let slot = outputs
                .get_mut(index)
                .ok_or(DistributionError::NashLengthMismatch)?;
            *slot = slot
                .checked_add(1)
                .ok_or(DistributionError::ArithmeticOverflow)?;
        }

        let mut sum: u64 = 0;
        for value in &outputs {
            sum = sum
                .checked_add(*value)
                .ok_or(DistributionError::ArithmeticOverflow)?;
        }
        if sum != fee {
            return Err(DistributionError::ArithmeticOverflow);
        }
        Ok(outputs)
    }
}

// ---------------------------------------------------------------------------
// nfting: deterministic Bubblegum cNFT rarity-threshold mint gate
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RarityGateResult {
    pub asset_id: [u8; 32],
    pub mint_index: u64,
    pub rarity_score: u8,
    pub min_rarity: u8,
}

/// Deterministic Bubblegum asset ID for `(merkle_tree, nonce)`.
pub fn bubblegum_asset_id(merkle_tree: &[u8; 32], nonce: u64) -> [u8; 32] {
    let bubblegum = Pubkey::from_str_const(BUBBLEGUM_PROGRAM_ID);
    let tree = Pubkey::new_from_array(*merkle_tree);
    let (asset, _bump) = Pubkey::find_program_address(
        &[b"asset", tree.as_ref(), &nonce.to_le_bytes()],
        &bubblegum,
    );
    asset.to_bytes()
}

/// nfting rarity gate: derive the next Bubblegum asset ID, hash it with Keccak256,
/// take the first eight big-endian bytes modulo the rarity map length and require
/// the selected score to meet `min_rarity`.
pub fn rarity_gate(
    merkle_tree: &[u8; 32],
    nonce: u64,
    rarity_scores: &[u8],
    min_rarity: u8,
) -> Result<RarityGateResult, DistributionError> {
    if rarity_scores.is_empty() {
        return Err(DistributionError::NoRarityData);
    }
    if min_rarity > MAX_RARITY_SCORE {
        return Err(DistributionError::InvalidRarityThreshold);
    }
    let asset_id = bubblegum_asset_id(merkle_tree, nonce);
    let hash = Keccak256::digest(asset_id);
    let first = hash
        .get(..8)
        .ok_or(DistributionError::InvalidRarityThreshold)?;
    let seed_bytes: [u8; 8] = first
        .try_into()
        .map_err(|_| DistributionError::InvalidRarityThreshold)?;
    let seed = u64::from_be_bytes(seed_bytes);
    let length = rarity_scores.len() as u64;
    if length == 0 {
        return Err(DistributionError::NoRarityData);
    }
    let mint_index = seed % length;
    let rarity_score = *rarity_scores
        .get(mint_index as usize)
        .ok_or(DistributionError::NoRarityData)?;
    if rarity_score < min_rarity {
        return Err(DistributionError::RarityBelowThreshold);
    }
    Ok(RarityGateResult {
        asset_id,
        mint_index,
        rarity_score,
        min_rarity,
    })
}

// ---------------------------------------------------------------------------
// savings-wallet / Swig SIMD-0385 TransactionV1 (0x81)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct V1AccountMeta {
    pub address: [u8; 32],
    pub is_signer: bool,
    pub is_writable: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct V1Instruction {
    pub program_id: [u8; 32],
    pub accounts: Vec<V1AccountMeta>,
    pub data: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct V1Config {
    pub priority_fee: Option<u64>,
    pub compute_unit_limit: Option<u32>,
    pub loaded_accounts_data_size_limit: Option<u32>,
    pub heap_size: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AccountEntry {
    address: [u8; 32],
    is_signer: bool,
    is_writable: bool,
}

fn touch_entry(entries: &mut Vec<AccountEntry>, address: [u8; 32], signer: bool, writable: bool) {
    if let Some(existing) = entries.iter_mut().find(|entry| entry.address == address) {
        existing.is_signer |= signer;
        existing.is_writable |= writable;
    } else {
        entries.push(AccountEntry {
            address,
            is_signer: signer,
            is_writable: writable,
        });
    }
}

fn account_index(addresses: &[[u8; 32]], address: &[u8; 32]) -> Result<u8, DistributionError> {
    let position = addresses
        .iter()
        .position(|candidate| candidate == address)
        .ok_or(DistributionError::InvalidTransactionV1)?;
    u8::try_from(position).map_err(|_| DistributionError::InvalidTransactionV1)
}

/// Compile a canonical unsigned SIMD-0385 TransactionV1 (0x81) wire message.
/// Signatures are zero-filled placeholders of `64 * required_signatures` bytes.
pub fn compile_unsigned_transaction_v1(
    fee_payer: [u8; 32],
    recent_blockhash: [u8; 32],
    instructions: &[V1Instruction],
    config: &V1Config,
) -> Result<Vec<u8>, DistributionError> {
    if instructions.is_empty() || instructions.len() > 255 {
        return Err(DistributionError::InvalidTransactionV1);
    }

    let mut entries: Vec<AccountEntry> = Vec::new();
    touch_entry(&mut entries, fee_payer, true, true);
    for instruction in instructions {
        touch_entry(&mut entries, instruction.program_id, false, false);
        for account in &instruction.accounts {
            touch_entry(&mut entries, account.address, account.is_signer, account.is_writable);
        }
    }

    let mut writable_signers: Vec<[u8; 32]> = vec![fee_payer];
    let mut readonly_signers: Vec<[u8; 32]> = Vec::new();
    let mut writable_unsigned: Vec<[u8; 32]> = Vec::new();
    let mut readonly_unsigned: Vec<[u8; 32]> = Vec::new();

    for entry in &entries {
        if entry.address == fee_payer {
            continue;
        }
        if entry.is_signer && entry.is_writable {
            writable_signers.push(entry.address);
        } else if entry.is_signer {
            readonly_signers.push(entry.address);
        } else if entry.is_writable {
            writable_unsigned.push(entry.address);
        } else {
            readonly_unsigned.push(entry.address);
        }
    }

    let mut static_addresses: Vec<[u8; 32]> = Vec::new();
    static_addresses.extend_from_slice(&writable_signers);
    static_addresses.extend_from_slice(&readonly_signers);
    static_addresses.extend_from_slice(&writable_unsigned);
    static_addresses.extend_from_slice(&readonly_unsigned);
    if static_addresses.len() > V1_MAX_ACCOUNTS {
        return Err(DistributionError::InvalidTransactionV1);
    }

    let required_signatures = writable_signers
        .len()
        .checked_add(readonly_signers.len())
        .ok_or(DistributionError::ArithmeticOverflow)?;
    let num_required = u8::try_from(required_signatures)
        .map_err(|_| DistributionError::InvalidTransactionV1)?;
    let num_readonly_signed = u8::try_from(readonly_signers.len())
        .map_err(|_| DistributionError::InvalidTransactionV1)?;
    let num_readonly_unsigned = u8::try_from(readonly_unsigned.len())
        .map_err(|_| DistributionError::InvalidTransactionV1)?;
    let num_addresses = u8::try_from(static_addresses.len())
        .map_err(|_| DistributionError::InvalidTransactionV1)?;
    let num_instructions = u8::try_from(instructions.len())
        .map_err(|_| DistributionError::InvalidTransactionV1)?;

    let mut config_mask: u32 = 0;
    let mut config_bytes: Vec<u8> = Vec::new();
    if let Some(priority_fee) = config.priority_fee {
        config_mask |= V1_CFG_PRIORITY_FEE;
        config_bytes.extend_from_slice(&priority_fee.to_le_bytes());
    }
    if let Some(limit) = config.compute_unit_limit {
        config_mask |= V1_CFG_CU_LIMIT;
        config_bytes.extend_from_slice(&limit.to_le_bytes());
    }
    if let Some(limit) = config.loaded_accounts_data_size_limit {
        config_mask |= V1_CFG_LOADED_ACCOUNTS_DATA_SIZE;
        config_bytes.extend_from_slice(&limit.to_le_bytes());
    }
    if let Some(heap) = config.heap_size {
        config_mask |= V1_CFG_HEAP_SIZE;
        config_bytes.extend_from_slice(&heap.to_le_bytes());
    }

    let mut header_bytes: Vec<u8> = Vec::new();
    let mut payload_bytes: Vec<u8> = Vec::new();
    for instruction in instructions {
        let program_index = account_index(&static_addresses, &instruction.program_id)?;
        let num_accounts = u8::try_from(instruction.accounts.len())
            .map_err(|_| DistributionError::InvalidTransactionV1)?;
        let data_len = u16::try_from(instruction.data.len())
            .map_err(|_| DistributionError::InvalidTransactionV1)?;
        header_bytes.push(program_index);
        header_bytes.push(num_accounts);
        header_bytes.extend_from_slice(&data_len.to_le_bytes());
        for account in &instruction.accounts {
            payload_bytes.push(account_index(&static_addresses, &account.address)?);
        }
        payload_bytes.extend_from_slice(&instruction.data);
    }

    let mut message: Vec<u8> = Vec::new();
    message.push(V1_VERSION_PREFIX);
    message.push(num_required);
    message.push(num_readonly_signed);
    message.push(num_readonly_unsigned);
    message.extend_from_slice(&config_mask.to_le_bytes());
    message.extend_from_slice(&recent_blockhash);
    message.push(num_instructions);
    message.push(num_addresses);
    for address in &static_addresses {
        message.extend_from_slice(address);
    }
    message.extend_from_slice(&config_bytes);
    message.extend_from_slice(&header_bytes);
    message.extend_from_slice(&payload_bytes);

    let signature_bytes = required_signatures
        .checked_mul(64)
        .ok_or(DistributionError::ArithmeticOverflow)?;
    let total_len = message
        .len()
        .checked_add(signature_bytes)
        .ok_or(DistributionError::ArithmeticOverflow)?;
    if total_len > V1_MAX_TX_BYTES {
        return Err(DistributionError::TxTooLarge);
    }
    message.extend(std::iter::repeat(0u8).take(signature_bytes));
    Ok(message)
}

struct WireCursor<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> WireCursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, position: 0 }
    }

    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.position)
    }

    fn read_u8(&mut self) -> Result<u8, DistributionError> {
        let value = *self
            .bytes
            .get(self.position)
            .ok_or(DistributionError::InvalidTransactionV1)?;
        self.position = self
            .position
            .checked_add(1)
            .ok_or(DistributionError::InvalidTransactionV1)?;
        Ok(value)
    }

    fn read_exact(&mut self, length: usize) -> Result<&'a [u8], DistributionError> {
        let end = self
            .position
            .checked_add(length)
            .ok_or(DistributionError::InvalidTransactionV1)?;
        let slice = self
            .bytes
            .get(self.position..end)
            .ok_or(DistributionError::InvalidTransactionV1)?;
        self.position = end;
        Ok(slice)
    }

    fn read_u16_le(&mut self) -> Result<u16, DistributionError> {
        let raw = self.read_exact(2)?;
        let bytes: [u8; 2] = raw
            .try_into()
            .map_err(|_| DistributionError::InvalidTransactionV1)?;
        Ok(u16::from_le_bytes(bytes))
    }

    fn read_u32_le(&mut self) -> Result<u32, DistributionError> {
        let raw = self.read_exact(4)?;
        let bytes: [u8; 4] = raw
            .try_into()
            .map_err(|_| DistributionError::InvalidTransactionV1)?;
        Ok(u32::from_le_bytes(bytes))
    }

    fn read_u64_le(&mut self) -> Result<u64, DistributionError> {
        let raw = self.read_exact(8)?;
        let bytes: [u8; 8] = raw
            .try_into()
            .map_err(|_| DistributionError::InvalidTransactionV1)?;
        Ok(u64::from_le_bytes(bytes))
    }

    fn read_key(&mut self) -> Result<[u8; 32], DistributionError> {
        let raw = self.read_exact(32)?;
        raw.try_into()
            .map_err(|_| DistributionError::InvalidTransactionV1)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParsedInstructionHeaderV1 {
    pub program_id_index: u8,
    pub num_accounts: u8,
    pub data_len: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedInstructionV1 {
    pub program_id_index: u8,
    pub account_indices: Vec<u8>,
    pub data: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedTransactionV1 {
    pub num_required_signatures: u8,
    pub num_readonly_signed_accounts: u8,
    pub num_readonly_unsigned_accounts: u8,
    pub config_mask: u32,
    pub recent_blockhash: [u8; 32],
    pub static_addresses: Vec<[u8; 32]>,
    pub config: V1Config,
    pub instruction_headers: Vec<ParsedInstructionHeaderV1>,
    pub instructions: Vec<ParsedInstructionV1>,
    pub signatures_offset: usize,
    pub wire_length: usize,
}

/// Parse and validate a SIMD-0385 TransactionV1 (0x81) wire envelope.
pub fn parse_transaction_v1(wire: &[u8]) -> Result<ParsedTransactionV1, DistributionError> {
    if wire.len() > V1_MAX_TX_BYTES {
        return Err(DistributionError::TxTooLarge);
    }
    let mut cursor = WireCursor::new(wire);
    let version = cursor.read_u8()?;
    if version != V1_VERSION_PREFIX {
        return Err(DistributionError::InvalidTransactionV1);
    }
    let num_required = cursor.read_u8()?;
    let num_readonly_signed = cursor.read_u8()?;
    let num_readonly_unsigned = cursor.read_u8()?;
    let config_mask = cursor.read_u32_le()?;
    let recent_blockhash = cursor.read_key()?;
    let num_instructions = cursor.read_u8()?;
    let num_addresses = cursor.read_u8()?;

    if num_required == 0
        || num_instructions == 0
        || num_addresses == 0
        || num_addresses as usize > V1_MAX_ACCOUNTS
        || num_required > num_addresses
        || num_readonly_signed > num_required
    {
        return Err(DistributionError::InvalidTransactionV1);
    }
    let unsigned_count = num_addresses - num_required;
    if num_readonly_unsigned > unsigned_count {
        return Err(DistributionError::InvalidTransactionV1);
    }

    let known_mask =
        V1_CFG_PRIORITY_FEE | V1_CFG_CU_LIMIT | V1_CFG_LOADED_ACCOUNTS_DATA_SIZE | V1_CFG_HEAP_SIZE;
    if config_mask & !known_mask != 0 {
        return Err(DistributionError::InvalidTransactionV1);
    }
    let priority_bits = config_mask & V1_CFG_PRIORITY_FEE;
    if priority_bits != 0 && priority_bits != V1_CFG_PRIORITY_FEE {
        return Err(DistributionError::InvalidTransactionV1);
    }

    let mut static_addresses: Vec<[u8; 32]> = Vec::with_capacity(num_addresses as usize);
    for _ in 0..num_addresses {
        static_addresses.push(cursor.read_key()?);
    }

    let mut config = V1Config::default();
    if priority_bits == V1_CFG_PRIORITY_FEE {
        config.priority_fee = Some(cursor.read_u64_le()?);
    }
    if config_mask & V1_CFG_CU_LIMIT != 0 {
        config.compute_unit_limit = Some(cursor.read_u32_le()?);
    }
    if config_mask & V1_CFG_LOADED_ACCOUNTS_DATA_SIZE != 0 {
        config.loaded_accounts_data_size_limit = Some(cursor.read_u32_le()?);
    }
    if config_mask & V1_CFG_HEAP_SIZE != 0 {
        config.heap_size = Some(cursor.read_u32_le()?);
    }

    let mut instruction_headers: Vec<ParsedInstructionHeaderV1> =
        Vec::with_capacity(num_instructions as usize);
    for _ in 0..num_instructions {
        let program_id_index = cursor.read_u8()?;
        let num_accounts = cursor.read_u8()?;
        let data_len = cursor.read_u16_le()?;
        if program_id_index as usize >= static_addresses.len() {
            return Err(DistributionError::InvalidTransactionV1);
        }
        instruction_headers.push(ParsedInstructionHeaderV1 {
            program_id_index,
            num_accounts,
            data_len,
        });
    }

    let mut instructions: Vec<ParsedInstructionV1> =
        Vec::with_capacity(instruction_headers.len());
    for header in &instruction_headers {
        let account_bytes = cursor.read_exact(header.num_accounts as usize)?;
        let mut account_indices: Vec<u8> = Vec::with_capacity(account_bytes.len());
        for &index in account_bytes {
            if index as usize >= static_addresses.len() {
                return Err(DistributionError::InvalidTransactionV1);
            }
            account_indices.push(index);
        }
        let data = cursor.read_exact(header.data_len as usize)?.to_vec();
        instructions.push(ParsedInstructionV1 {
            program_id_index: header.program_id_index,
            account_indices,
            data,
        });
    }

    let signatures_offset = cursor.position;
    let expected_signature_bytes = (num_required as usize)
        .checked_mul(64)
        .ok_or(DistributionError::ArithmeticOverflow)?;
    if cursor.remaining() != expected_signature_bytes {
        return Err(DistributionError::InvalidTransactionV1);
    }

    Ok(ParsedTransactionV1 {
        num_required_signatures: num_required,
        num_readonly_signed_accounts: num_readonly_signed,
        num_readonly_unsigned_accounts: num_readonly_unsigned,
        config_mask,
        recent_blockhash,
        static_addresses,
        config,
        instruction_headers,
        instructions,
        signatures_offset,
        wire_length: wire.len(),
    })
}

// ---------------------------------------------------------------------------
// Ouija: Ed25519 <-> Tor v3 onion and domain metadata hook
// ---------------------------------------------------------------------------

const BASE32_ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";

fn base32_encode_lower(bytes: &[u8]) -> String {
    let mut output = String::with_capacity((bytes.len() * 8).div_ceil(5));
    let mut buffer: u64 = 0;
    let mut bits: u32 = 0;
    for &byte in bytes {
        buffer = (buffer << 8) | byte as u64;
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            let index = ((buffer >> bits) & 31) as usize;
            output.push(BASE32_ALPHABET[index] as char);
            let mask = if bits == 0 { 0u64 } else { (1u64 << bits) - 1 };
            buffer &= mask;
        }
    }
    if bits > 0 {
        let index = ((buffer << (5 - bits)) & 31) as usize;
        output.push(BASE32_ALPHABET[index] as char);
    }
    output
}

fn base32_decode_lower(input: &str) -> Result<Vec<u8>, DistributionError> {
    let mut output: Vec<u8> = Vec::new();
    let mut buffer: u64 = 0;
    let mut bits: u32 = 0;
    for byte in input.bytes() {
        let value = match byte {
            b'a'..=b'z' => (byte - b'a') as u64,
            b'2'..=b'7' => (byte - b'2' + 26) as u64,
            _ => return Err(DistributionError::InvalidOnion),
        };
        if value >= 32 {
            return Err(DistributionError::InvalidOnion);
        }
        buffer = (buffer << 5) | value;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            output.push(((buffer >> bits) & 0xff) as u8);
            let mask = if bits == 0 { 0u64 } else { (1u64 << bits) - 1 };
            buffer &= mask;
        }
    }
    Ok(output)
}

fn tor_v3_checksum(pubkey: &[u8; 32]) -> [u8; 2] {
    let mut hasher = Sha3_256::new();
    hasher.update(b".onion checksum");
    hasher.update(pubkey);
    hasher.update([3u8]);
    let digest = hasher.finalize();
    let mut checksum = [0u8; 2];
    if let Some(first) = digest.get(..2) {
        for (slot, value) in checksum.iter_mut().zip(first.iter()) {
            *slot = *value;
        }
    }
    checksum
}

/// Convert a 32-byte Ed25519 public key to its Tor v3 `.onion` address.
pub fn ed25519_pubkey_to_onion(pubkey: &[u8; 32]) -> Result<String, DistributionError> {
    let checksum = tor_v3_checksum(pubkey);
    let mut onion_bytes: Vec<u8> = Vec::with_capacity(35);
    onion_bytes.extend_from_slice(pubkey);
    onion_bytes.extend_from_slice(&checksum);
    onion_bytes.push(3);
    let mut onion = base32_encode_lower(&onion_bytes);
    onion.push_str(".onion");
    Ok(onion)
}

/// Convert a Tor v3 `.onion` address back to its 32-byte Ed25519 public key.
pub fn onion_to_ed25519_pubkey(onion: &str) -> Result<[u8; 32], DistributionError> {
    let lowered = onion.to_ascii_lowercase();
    let body = lowered
        .strip_suffix(".onion")
        .ok_or(DistributionError::InvalidOnion)?;
    if body.len() != 56 {
        return Err(DistributionError::InvalidOnion);
    }
    let decoded = base32_decode_lower(body)?;
    if decoded.len() != 35 {
        return Err(DistributionError::InvalidOnion);
    }
    let pubkey_slice = decoded.get(..32).ok_or(DistributionError::InvalidOnion)?;
    let pubkey: [u8; 32] = pubkey_slice
        .try_into()
        .map_err(|_| DistributionError::InvalidOnion)?;
    let version = *decoded.get(34).ok_or(DistributionError::InvalidOnion)?;
    if version != 3 {
        return Err(DistributionError::InvalidOnion);
    }
    let checksum_slice = decoded.get(32..34).ok_or(DistributionError::InvalidOnion)?;
    let checksum: [u8; 2] = checksum_slice
        .try_into()
        .map_err(|_| DistributionError::InvalidOnion)?;
    let expected = tor_v3_checksum(&pubkey);
    let mut difference: u8 = 0;
    for (left, right) in checksum.iter().zip(expected.iter()) {
        difference |= left ^ right;
    }
    if difference != 0 {
        return Err(DistributionError::InvalidOnion);
    }
    Ok(pubkey)
}

/// Validate an Ouija domain hook and derive its SHA-256 metadata digest.
pub fn validate_domain_hook(
    pubkey: &[u8; 32],
    onion_bytes: &[u8],
    domain_label: &[u8],
) -> Result<[u8; 32], DistributionError> {
    if domain_label.is_empty() {
        return Err(DistributionError::InvalidDomainHook);
    }
    let onion = core::str::from_utf8(onion_bytes)
        .map_err(|_| DistributionError::InvalidDomainHook)?;
    let derived = onion_to_ed25519_pubkey(onion)?;
    if &derived != pubkey {
        return Err(DistributionError::InvalidDomainHook);
    }
    let mut hasher = Sha256::new();
    hasher.update(b"ouija:domain-metadata:v1");
    hasher.update(pubkey);
    hasher.update([0u8]);
    hasher.update(onion_bytes);
    hasher.update([0u8]);
    hasher.update(domain_label);
    Ok(hasher.finalize().into())
}

// ---------------------------------------------------------------------------
// Pipeline strategy state and the exact five instructions
// ---------------------------------------------------------------------------

#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct DistributionInitParams {
    pub mint_a: [u8; 32],
    pub mint_b: [u8; 32],
    pub vault_a: [u8; 32],
    pub vault_b: [u8; 32],
    pub merkle_tree: [u8; 32],
    pub merkle_root: [u8; 32],
    pub unlock_timestamp: i64,
    pub total_shares: u64,
    pub total_leaves: u32,
    pub round_timeout_seconds: u32,
    pub price_num: u64,
    pub price_den: u64,
    pub fee_bps: u16,
    pub creator: [u8; 32],
    pub referrer: [u8; 32],
    pub stacc_recipient: [u8; 32],
    pub rarity_scores: Vec<u8>,
    pub min_rarity: u8,
    pub identity_pubkey: [u8; 32],
    pub identity_onion: Vec<u8>,
    pub domain_label: Vec<u8>,
}

impl DistributionInitParams {
    pub fn validate(&self) -> Result<(), DistributionError> {
        if self.mint_a == self.mint_b
            || self.vault_a == self.vault_b
            || self.price_num == 0
            || self.price_den == 0
            || self.total_shares == 0
            || self.total_leaves == 0
            || self.unlock_timestamp == 0
            || self.merkle_root == [0u8; 32]
            || self.round_timeout_seconds < MIN_ROUND_TIMEOUT_SECONDS
            || self.round_timeout_seconds > MAX_ROUND_TIMEOUT_SECONDS
            || self.fee_bps as u64 > BPS_DENOMINATOR
            || self.min_rarity > MAX_RARITY_SCORE
        {
            return Err(DistributionError::InvalidParams);
        }
        if self.rarity_scores.iter().any(|score| *score > MAX_RARITY_SCORE) {
            return Err(DistributionError::InvalidParams);
        }
        NashTable::default_launch(self.creator, self.referrer, self.stacc_recipient)
            .total_weight()?;
        let _digest = validate_domain_hook(
            &self.identity_pubkey,
            &self.identity_onion,
            &self.domain_label,
        )?;
        Ok(())
    }

    pub fn digest(&self) -> Result<[u8; 32], DistributionError> {
        let bytes = borsh::to_vec(self).map_err(|_| DistributionError::BadInitData)?;
        let mut hasher = Sha256::new();
        hasher.update(&bytes);
        Ok(hasher.finalize().into())
    }
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct DistributionMarketState {
    pub magic: [u8; 8],
    pub market_signer: [u8; 32],
    pub params: DistributionInitParams,
    pub distribution: DistributionRound,
    pub identity_hook_digest: [u8; 32],
    pub nash_table: NashTable,
    pub fees_accrued: Vec<u64>,
    pub volume_in: u64,
    pub volume_out: u64,
    pub swaps: u64,
}

impl DistributionMarketState {
    pub fn new(
        market_signer: [u8; 32],
        params: DistributionInitParams,
    ) -> Result<Self, DistributionError> {
        params.validate()?;
        let distribution = DistributionRound::from_params(&params)?;
        let identity_hook_digest = validate_domain_hook(
            &params.identity_pubkey,
            &params.identity_onion,
            &params.domain_label,
        )?;
        let nash_table =
            NashTable::default_launch(params.creator, params.referrer, params.stacc_recipient);
        let _total = nash_table.total_weight()?;
        let fees_accrued = vec![0u64; nash_table.entries.len()];
        Ok(Self {
            magic: MARKET_MAGIC,
            market_signer,
            params,
            distribution,
            identity_hook_digest,
            nash_table,
            fees_accrued,
            volume_in: 0,
            volume_out: 0,
            swaps: 0,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DistributionQuote {
    pub amount_in: u64,
    pub fee: u64,
    pub net_in: u64,
    pub amount_out: u64,
    pub fee_splits: Vec<u64>,
    pub rarity: Option<RarityGateResult>,
}

/// Shared deterministic quote used by both `pipeline_quote` and `pipeline_swap`.
pub fn quote_distribution_swap(
    state: &DistributionMarketState,
    input_index: u8,
    output_index: u8,
    amount: u64,
    extra: &[u8],
) -> Result<DistributionQuote, DistributionError> {
    if amount == 0 {
        return Err(DistributionError::ZeroAmount);
    }
    if !((input_index == 0 && output_index == 1)
        || (input_index == 1 && output_index == 0))
    {
        return Err(DistributionError::InvalidPairIndices);
    }
    let fee = ceil_bps(amount, state.params.fee_bps as u64)?;
    let net_in = amount
        .checked_sub(fee)
        .ok_or(DistributionError::ArithmeticOverflow)?;
    let amount_out = if input_index == 0 {
        mul_div_floor(net_in, state.params.price_num, state.params.price_den)?
    } else {
        mul_div_floor(net_in, state.params.price_den, state.params.price_num)?
    };
    if amount_out == 0 {
        return Err(DistributionError::ZeroQuoteOutput);
    }
    let fee_splits = state.nash_table.split(fee)?;
    let mut split_sum: u64 = 0;
    for split in &fee_splits {
        split_sum = split_sum
            .checked_add(*split)
            .ok_or(DistributionError::ArithmeticOverflow)?;
    }
    if split_sum != fee {
        return Err(DistributionError::ArithmeticOverflow);
    }

    let rarity = if extra.is_empty() {
        None
    } else {
        if extra.len() != 8 {
            return Err(DistributionError::BadTradeRequest);
        }
        let nonce_bytes: [u8; 8] = extra
            .try_into()
            .map_err(|_| DistributionError::BadTradeRequest)?;
        let nonce = u64::from_le_bytes(nonce_bytes);
        Some(rarity_gate(
            &state.params.merkle_tree,
            nonce,
            &state.params.rarity_scores,
            state.params.min_rarity,
        )?)
    };

    Ok(DistributionQuote {
        amount_in: amount,
        fee,
        net_in,
        amount_out,
        fee_splits,
        rarity,
    })
}

pub fn market_pda(
    program_id: &Pubkey,
    params: &DistributionInitParams,
) -> Result<(Pubkey, u8), DistributionError> {
    let digest = params.digest()?;
    Ok(Pubkey::find_program_address(&[MARKET_SEED, &digest], program_id))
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

fn load_market(
    account: &AccountInfo,
    program_id: &Pubkey,
) -> Result<DistributionMarketState, ProgramError> {
    if account.owner != program_id {
        return Err(DistributionError::InvalidMarketState.into());
    }
    let data = account.try_borrow_data()?;
    if data.len() < 8 || data[..8] != MARKET_MAGIC {
        return Err(DistributionError::InvalidMarketState.into());
    }
    let mut slice = data.as_ref();
    DistributionMarketState::deserialize(&mut slice)
        .map_err(|_| DistributionError::InvalidMarketState.into())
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
                .ok_or(DistributionError::BadInitData)?;
            let params = DistributionInitParams::try_from_slice(&raw)
                .map_err(|_| DistributionError::BadInitData)?;
            params.validate()?;
            if accounts.len() < init_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let (expected, _bump) = market_pda(program_id, &params)?;
            let state_account = &accounts[init_accounts::MARKET_STATE];
            if state_account.key != &expected {
                return Err(DistributionError::InvalidMarketState.into());
            }
            let signer = pipeline_market_signer(program_id, state_account.key);
            if accounts[init_accounts::MARKET_SIGNER].key != &signer {
                return Err(DistributionError::InvalidMarketSigner.into());
            }
            let state = DistributionMarketState::new(signer.to_bytes(), params)?;
            let encoded =
                borsh::to_vec(&state).map_err(|_| DistributionError::BadInitData)?;
            let mut destination = state_account.try_borrow_mut_data()?;
            if destination.len() < encoded.len() {
                return Err(ProgramError::AccountDataTooSmall);
            }
            destination[..encoded.len()].copy_from_slice(&encoded);
            msg!("strategy-distribution: initialized distribution market");
            Ok(())
        }
        psi::discriminator::MARKET_INFO => {
            if accounts.len() < info_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let state = load_market(&accounts[info_accounts::MARKET_STATE], program_id)?;
            let info = MarketInfo {
                mints: vec![state.params.mint_a, state.params.mint_b],
                vaults: vec![state.params.vault_a, state.params.vault_b],
                supports_exact_out: false,
            };
            set_return_data(&psi::encode_market_info(&info, Some(0)));
            Ok(())
        }
        psi::discriminator::RESOLVE_ACCOUNTS => {
            let request = psi::parse_instruction::<ResolveRequest>(disc, instruction_data)
                .ok_or(DistributionError::BadTradeRequest)?;
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let state = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            let output_vault = match (request.trade.input_index, request.trade.output_index) {
                (0, 1) => state.params.vault_b,
                (1, 0) => state.params.vault_a,
                _ => return Err(DistributionError::InvalidPairIndices.into()),
            };
            let resolved = ResolveResult {
                accounts: vec![
                    AccountRef {
                        address: output_vault,
                        writable: true,
                    },
                    AccountRef {
                        address: state.params.merkle_tree,
                        writable: false,
                    },
                    AccountRef {
                        address: Pubkey::from_str_const(NFTING_PROGRAM_ID).to_bytes(),
                        writable: false,
                    },
                    AccountRef {
                        address: Pubkey::from_str_const(BUBBLEGUM_PROGRAM_ID).to_bytes(),
                        writable: false,
                    },
                ],
                complete: true,
            };
            let encoded =
                borsh::to_vec(&resolved).map_err(|_| DistributionError::BadTradeRequest)?;
            set_return_data(&encoded);
            Ok(())
        }
        psi::discriminator::QUOTE => {
            let request = psi::parse_instruction::<TradeRequest>(disc, instruction_data)
                .ok_or(DistributionError::BadTradeRequest)?;
            if request.mode != TradeMode::ExactIn {
                return Err(DistributionError::ExactOutUnsupported.into());
            }
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let state = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            let quote = quote_distribution_swap(
                &state,
                request.input_index,
                request.output_index,
                request.amount,
                &request.extra,
            )?;
            let result = QuoteResult {
                amount_in: request.amount,
                amount_out: quote.amount_out,
            };
            let encoded =
                borsh::to_vec(&result).map_err(|_| DistributionError::BadTradeRequest)?;
            set_return_data(&encoded);
            Ok(())
        }
        psi::discriminator::SWAP => {
            let request = psi::parse_instruction::<SwapRequest>(disc, instruction_data)
                .ok_or(DistributionError::BadTradeRequest)?;
            if request.trade.mode != TradeMode::ExactIn {
                return Err(DistributionError::ExactOutUnsupported.into());
            }
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let mut state =
                load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            let signer = &accounts[trade_accounts::MARKET_SIGNER];
            if !signer.is_signer || signer.key.to_bytes() != state.market_signer {
                return Err(DistributionError::InvalidMarketSigner.into());
            }
            let expected_hook = validate_domain_hook(
                &state.params.identity_pubkey,
                &state.params.identity_onion,
                &state.params.domain_label,
            )?;
            if expected_hook != state.identity_hook_digest {
                return Err(DistributionError::InvalidDomainHook.into());
            }
            let credited = psi::credited_input(request.trade.amount, 0, request.amount_sent);
            let quote = quote_distribution_swap(
                &state,
                request.trade.input_index,
                request.trade.output_index,
                credited,
                &request.trade.extra,
            )?;
            if quote.amount_out < request.min_amount_out {
                return Err(DistributionError::SlippageExceeded.into());
            }
            if state.fees_accrued.len() != quote.fee_splits.len() {
                return Err(DistributionError::InvalidMarketState.into());
            }
            for (accrued, split) in state.fees_accrued.iter_mut().zip(quote.fee_splits.iter()) {
                *accrued = accrued
                    .checked_add(*split)
                    .ok_or(DistributionError::ArithmeticOverflow)?;
            }
            state.volume_in = state
                .volume_in
                .checked_add(credited)
                .ok_or(DistributionError::ArithmeticOverflow)?;
            state.volume_out = state
                .volume_out
                .checked_add(quote.amount_out)
                .ok_or(DistributionError::ArithmeticOverflow)?;
            state.swaps = state
                .swaps
                .checked_add(1)
                .ok_or(DistributionError::ArithmeticOverflow)?;
            let encoded =
                borsh::to_vec(&state).map_err(|_| DistributionError::InvalidMarketState)?;
            let mut destination = accounts[trade_accounts::MARKET_STATE].try_borrow_mut_data()?;
            if destination.len() < encoded.len() {
                return Err(ProgramError::AccountDataTooSmall);
            }
            destination[..encoded.len()].copy_from_slice(&encoded);
            msg!("strategy-distribution: swap settled with conserved Nash fee split");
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

    const TEST_PUBKEY_HEX: &str =
        "f036276246a75b9de3349ed42b15e232f6518fc20f5fcd4f1d64e81f9bd258f7";
    const TEST_ONION: &str =
        "6a3coysgu5nz3yzut3kcwfpcgl3fdd6cb5p42ty5mtub7g6sld35qlid.onion";

    fn decode_hex_32(hex: &str) -> [u8; 32] {
        let bytes = hex.as_bytes();
        let mut output = [0u8; 32];
        for (index, slot) in output.iter_mut().enumerate() {
            let offset = index * 2;
            let hi = match bytes.get(offset) {
                Some(b'0'..=b'9') => bytes[offset] - b'0',
                Some(b'a'..=b'f') => bytes[offset] - b'a' + 10,
                Some(b'A'..=b'F') => bytes[offset] - b'A' + 10,
                _ => 0,
            };
            let lo = match bytes.get(offset + 1) {
                Some(b'0'..=b'9') => bytes[offset + 1] - b'0',
                Some(b'a'..=b'f') => bytes[offset + 1] - b'a' + 10,
                Some(b'A'..=b'F') => bytes[offset + 1] - b'A' + 10,
                _ => 0,
            };
            *slot = (hi << 4) | lo;
        }
        output
    }

    fn sample_params() -> DistributionInitParams {
        DistributionInitParams {
            mint_a: [1u8; 32],
            mint_b: [2u8; 32],
            vault_a: [3u8; 32],
            vault_b: [4u8; 32],
            merkle_tree: [9u8; 32],
            merkle_root: [0xABu8; 32],
            unlock_timestamp: 1_000,
            total_shares: 1_000,
            total_leaves: 4,
            round_timeout_seconds: MIN_ROUND_TIMEOUT_SECONDS,
            price_num: 1_000_000,
            price_den: 1_000_000,
            fee_bps: 100,
            creator: [5u8; 32],
            referrer: [6u8; 32],
            stacc_recipient: [7u8; 32],
            rarity_scores: vec![10, 50, 90, 100],
            min_rarity: 50,
            identity_pubkey: decode_hex_32(TEST_PUBKEY_HEX),
            identity_onion: TEST_ONION.as_bytes().to_vec(),
            domain_label: b"stacc".to_vec(),
        }
    }

    fn merkle_fixture() -> ([u8; 32], [u8; 32], [u8; 32], [u8; 32], [u8; 32]) {
        let leaves = [
            merkle_leaf_hash(0, &[1u8; 32], 100),
            merkle_leaf_hash(1, &[2u8; 32], 200),
            merkle_leaf_hash(2, &[3u8; 32], 300),
            merkle_leaf_hash(3, &[4u8; 32], 400),
        ];
        let left = merkle_pair_hash(&leaves[0], &leaves[1]);
        let right = merkle_pair_hash(&leaves[2], &leaves[3]);
        let root = merkle_pair_hash(&left, &right);
        (root, leaves[0], leaves[1], leaves[2], leaves[3])
    }

    #[test]
    fn sha256_merkle_proof_verification_real_hash_vectors() {
        let (root, leaf0, leaf1, leaf2, leaf3) = merkle_fixture();

        let mut manual = Sha256::new();
        manual.update(0u32.to_le_bytes());
        manual.update([1u8; 32]);
        manual.update(100u64.to_le_bytes());
        let manual_leaf: [u8; 32] = manual.finalize().into();
        assert_eq!(leaf0, manual_leaf);

        let left = merkle_pair_hash(&leaf0, &leaf1);
        let right = merkle_pair_hash(&leaf2, &leaf3);
        let mut manual_pair = Sha256::new();
        if left <= right {
            manual_pair.update(left);
            manual_pair.update(right);
        } else {
            manual_pair.update(right);
            manual_pair.update(left);
        }
        let manual_root: [u8; 32] = manual_pair.finalize().into();
        assert_eq!(root, manual_root);

        assert_eq!(
            verify_merkle_proof(&[leaf1, right], &root, 0, &[1u8; 32], 100),
            Ok(())
        );
        assert_eq!(
            verify_merkle_proof(&[leaf0, right], &root, 1, &[2u8; 32], 200),
            Ok(())
        );
        assert_eq!(
            verify_merkle_proof(&[leaf3, left], &root, 2, &[3u8; 32], 300),
            Ok(())
        );
        assert_eq!(
            verify_merkle_proof(&[leaf2, left], &root, 3, &[4u8; 32], 400),
            Ok(())
        );
        assert_eq!(
            verify_merkle_proof(&[leaf1, right], &root, 0, &[1u8; 32], 101),
            Err(DistributionError::InvalidMerkleProof)
        );
        assert_eq!(
            verify_merkle_proof(&[leaf1, right], &root, 0, &[2u8; 32], 100),
            Err(DistributionError::InvalidMerkleProof)
        );
        assert_eq!(
            verify_merkle_proof(&[leaf1, right], &root, 1, &[1u8; 32], 100),
            Err(DistributionError::InvalidMerkleProof)
        );
        assert_eq!(
            verify_merkle_proof(&[leaf0, root], &root, 0, &[1u8; 32], 100),
            Err(DistributionError::InvalidMerkleProof)
        );
        let too_deep = vec![[0u8; 32]; MAX_PROOF_DEPTH + 1];
        assert_eq!(
            verify_merkle_proof(&too_deep, &root, 0, &[1u8; 32], 100),
            Err(DistributionError::ProofTooDeep)
        );
    }

    #[test]
    fn brickr_unlock_pro_rata_and_redistribution_rounds() {
        let (root, leaf0, leaf1, leaf2, leaf3) = merkle_fixture();
        let left = merkle_pair_hash(&leaf0, &leaf1);
        let right = merkle_pair_hash(&leaf2, &leaf3);
        let mut params = sample_params();
        params.merkle_root = root;
        let mut round = DistributionRound::from_params(&params).expect("round init");

        assert_eq!(
            round.snapshot_round(999, 1_000_000),
            Err(DistributionError::NotUnlocked)
        );
        assert_eq!(round.snapshot_round(1_000, 1_000_000), Ok(()));
        assert_eq!(
            round.snapshot_round(1_001, 1_000_000),
            Err(DistributionError::SnapshotAlreadyTaken)
        );

        let payout0 = round
            .claim_pro_rata(1_001, 1, 0, &[1u8; 32], 100, &[leaf1, right], 1_000_000)
            .expect("leaf0 claim");
        assert_eq!(payout0, 100_000);
        assert_eq!(
            round.claim_pro_rata(1_002, 1, 0, &[1u8; 32], 100, &[leaf1, right], 1_000_000),
            Err(DistributionError::AlreadyClaimed)
        );
        assert_eq!(
            round.claim_pro_rata(1_002, 1, 1, &[2u8; 32], 200, &[leaf0, right], 1_000_000),
            Ok(200_000)
        );
        assert_eq!(
            round.claim_pro_rata(1_003, 1, 2, &[3u8; 32], 300, &[leaf3, leaf2], 1_000_000),
            Err(DistributionError::InvalidMerkleProof)
        );
        assert_eq!(
            round.start_redistribution_round(1_000 + MIN_ROUND_TIMEOUT_SECONDS as i64 - 1),
            Err(DistributionError::RoundTimeoutNotElapsed)
        );
        let next_open = 1_000 + MIN_ROUND_TIMEOUT_SECONDS as i64;
        assert_eq!(round.start_redistribution_round(next_open), Ok(()));
        assert_eq!(round.current_round, 2);
        assert_eq!(round.qualified_shares_total, 300);
        assert_eq!(round.round_total_shares, 300);
        assert_eq!(round.round_claimed_shares, 0);
        assert!(!round.round_snapshot_taken);
        assert_eq!(round.snapshot_round(next_open, 60_000), Ok(()));

        assert_eq!(
            round.claim_pro_rata(
                next_open + 1,
                2,
                2,
                &[3u8; 32],
                300,
                &[leaf3, left],
                60_000
            ),
            Err(DistributionError::NotQualified)
        );
        assert_eq!(
            round.claim_pro_rata(
                next_open + 1,
                2,
                0,
                &[1u8; 32],
                100,
                &[leaf1, right],
                60_000
            ),
            Ok(20_000)
        );

        let mut idle = DistributionRound::from_params(&params).expect("idle round");
        assert_eq!(idle.snapshot_round(1_000, 5_000), Ok(()));
        assert_eq!(
            idle.start_redistribution_round(1_000 + MIN_ROUND_TIMEOUT_SECONDS as i64),
            Err(DistributionError::NoClaimsInPreviousRound)
        );
    }

    #[test]
    fn nash_table_fee_split_conservation_and_rounding() {
        let table = NashTable::default_launch([5u8; 32], [6u8; 32], [7u8; 32]);
        assert_eq!(table.total_weight(), Ok(10_000));
        assert_eq!(table.split(1), Ok(vec![1, 0, 0]));
        assert_eq!(table.split(2), Ok(vec![2, 0, 0]));
        assert_eq!(table.split(3), Ok(vec![2, 1, 0]));
        for fee in [
            0u64,
            1,
            2,
            7,
            999,
            10_000,
            1_000_003,
            u64::MAX / 3,
            u64::MAX,
        ] {
            let split = table.split(fee).expect("split");
            let mut sum: u64 = 0;
            for part in &split {
                sum = sum.checked_add(*part).expect("sum");
            }
            assert_eq!(sum, fee, "fee {fee}");
        }
        let uneven = NashTable {
            entries: vec![
                NashEntry {
                    recipient: [1u8; 32],
                    weight_bps: 1,
                },
                NashEntry {
                    recipient: [2u8; 32],
                    weight_bps: 1,
                },
                NashEntry {
                    recipient: [3u8; 32],
                    weight_bps: 1,
                },
            ],
        };
        assert_eq!(uneven.split(1), Ok(vec![1, 0, 0]));
        assert_eq!(uneven.split(2), Ok(vec![1, 1, 0]));
        assert_eq!(uneven.split(3), Ok(vec![1, 1, 1]));
        let empty = NashTable { entries: vec![] };
        assert_eq!(empty.split(100), Err(DistributionError::EmptyNashTable));
        let zero = NashTable {
            entries: vec![NashEntry {
                recipient: [1u8; 32],
                weight_bps: 0,
            }],
        };
        assert_eq!(zero.split(100), Err(DistributionError::ZeroNashWeight));
    }

    #[test]
    fn nfting_rarity_gate_deterministic_thresholds() {
        let tree = [9u8; 32];
        let scores = [10u8, 50, 90, 100];
        let mut low_nonce: Option<u64> = None;
        let mut high_nonce: Option<u64> = None;
        for nonce in 0..1_000u64 {
            let asset = bubblegum_asset_id(&tree, nonce);
            let digest = Keccak256::digest(asset);
            let bytes: [u8; 8] = digest[..8].try_into().expect("8 bytes");
            let index = u64::from_be_bytes(bytes) % scores.len() as u64;
            if scores[index as usize] == 10 && low_nonce.is_none() {
                low_nonce = Some(nonce);
            }
            if scores[index as usize] == 100 && high_nonce.is_none() {
                high_nonce = Some(nonce);
            }
        }
        let low = low_nonce.expect("low nonce");
        let high = high_nonce.expect("high nonce");
        let low_result = rarity_gate(&tree, low, &scores, 10).expect("low accepted at 10");
        assert_eq!(low_result.rarity_score, 10);
        assert_eq!(
            rarity_gate(&tree, low, &scores, 11),
            Err(DistributionError::RarityBelowThreshold)
        );
        let high_result = rarity_gate(&tree, high, &scores, 100).expect("high accepted at 100");
        assert_eq!(high_result.rarity_score, 100);
        assert_eq!(high_result.asset_id, bubblegum_asset_id(&tree, high));
        assert_eq!(
            rarity_gate(&tree, high, &[], 50),
            Err(DistributionError::NoRarityData)
        );
        assert_eq!(
            rarity_gate(&tree, high, &scores, 101),
            Err(DistributionError::InvalidRarityThreshold)
        );
        let first = rarity_gate(&tree, 7, &scores, 0).expect("threshold zero");
        let second = rarity_gate(&tree, 7, &scores, 0).expect("deterministic repeat");
        assert_eq!(first, second);
        assert_eq!(first.asset_id, bubblegum_asset_id(&tree, 7));
    }

    #[test]
    fn transaction_v1_roundtrip_and_rejections() {
        let fee_payer = [11u8; 32];
        let program = [12u8; 32];
        let writable = [13u8; 32];
        let readonly = [14u8; 32];
        let blockhash = [15u8; 32];
        let instruction = V1Instruction {
            program_id: program,
            accounts: vec![
                V1AccountMeta {
                    address: writable,
                    is_signer: false,
                    is_writable: true,
                },
                V1AccountMeta {
                    address: readonly,
                    is_signer: false,
                    is_writable: false,
                },
            ],
            data: vec![1, 2, 3, 4, 5],
        };
        let config = V1Config {
            priority_fee: Some(1_000),
            compute_unit_limit: Some(200_000),
            loaded_accounts_data_size_limit: Some(65_536),
            heap_size: Some(32_768),
        };
        let wire = compile_unsigned_transaction_v1(
            fee_payer,
            blockhash,
            &[instruction.clone()],
            &config,
        )
        .expect("compile v1");
        assert_eq!(wire.first().copied(), Some(V1_VERSION_PREFIX));
        assert!(wire.len() <= V1_MAX_TX_BYTES);
        let parsed = parse_transaction_v1(&wire).expect("parse v1");
        assert_eq!(parsed.num_required_signatures, 1);
        assert_eq!(parsed.num_readonly_signed_accounts, 0);
        assert_eq!(parsed.recent_blockhash, blockhash);
        assert_eq!(parsed.config, config);
        assert_eq!(parsed.static_addresses.first().copied(), Some(fee_payer));
        assert_eq!(parsed.static_addresses.len(), 4);
        assert_eq!(parsed.instructions.len(), 1);
        assert_eq!(parsed.instructions[0].data, instruction.data);
        assert_eq!(parsed.instructions[0].account_indices.len(), 2);
        assert_eq!(
            parsed.signatures_offset + parsed.num_required_signatures as usize * 64,
            wire.len()
        );

        assert_eq!(
            parse_transaction_v1(&[]),
            Err(DistributionError::InvalidTransactionV1)
        );
        let mut wrong_prefix = wire.clone();
        wrong_prefix[0] = 0x80;
        assert_eq!(
            parse_transaction_v1(&wrong_prefix),
            Err(DistributionError::InvalidTransactionV1)
        );
        let mut bad_mask = wire.clone();
        bad_mask[4] |= 0x20;
        assert_eq!(
            parse_transaction_v1(&bad_mask),
            Err(DistributionError::InvalidTransactionV1)
        );
        let mut trailing = wire.clone();
        trailing.push(0);
        assert_eq!(
            parse_transaction_v1(&trailing),
            Err(DistributionError::InvalidTransactionV1)
        );
        let truncated = &wire[..wire.len() - 1];
        assert_eq!(
            parse_transaction_v1(truncated),
            Err(DistributionError::InvalidTransactionV1)
        );
        let oversized = V1Instruction {
            program_id: program,
            accounts: vec![],
            data: vec![0u8; V1_MAX_TX_BYTES],
        };
        assert_eq!(
            compile_unsigned_transaction_v1(fee_payer, blockhash, &[oversized], &V1Config::default()),
            Err(DistributionError::TxTooLarge)
        );
    }

    #[test]
    fn ouija_ed25519_tor_v3_and_domain_hook() {
        let pubkey = decode_hex_32(TEST_PUBKEY_HEX);
        let onion = ed25519_pubkey_to_onion(&pubkey).expect("onion");
        assert_eq!(onion, TEST_ONION);
        assert_eq!(onion_to_ed25519_pubkey(TEST_ONION), Ok(pubkey));

        let tampered = TEST_ONION.replacen('6', "7", 1);
        assert_eq!(
            onion_to_ed25519_pubkey(&tampered),
            Err(DistributionError::InvalidOnion)
        );
        assert_eq!(
            onion_to_ed25519_pubkey("not-an-onion"),
            Err(DistributionError::InvalidOnion)
        );

        let digest = validate_domain_hook(&pubkey, onion.as_bytes(), b"stacc")
            .expect("domain hook");
        let digest_repeat = validate_domain_hook(&pubkey, onion.as_bytes(), b"stacc")
            .expect("domain hook repeat");
        assert_eq!(digest, digest_repeat);
        let digest_other_label = validate_domain_hook(&pubkey, onion.as_bytes(), b"other")
            .expect("other label");
        assert_ne!(digest, digest_other_label);
        assert_eq!(
            validate_domain_hook(&[0u8; 32], onion.as_bytes(), b"stacc"),
            Err(DistributionError::InvalidDomainHook)
        );
        assert_eq!(
            validate_domain_hook(&pubkey, onion.as_bytes(), b""),
            Err(DistributionError::InvalidDomainHook)
        );
        assert_eq!(
            validate_domain_hook(&pubkey, b"garbage", b"stacc"),
            Err(DistributionError::InvalidOnion)
        );
    }

    fn run_instruction(
        keys: &[Pubkey],
        owners: &[Pubkey],
        is_signer: &[bool],
        is_writable: &[bool],
        initial_data: &[Vec<u8>],
        program_id: &Pubkey,
        instruction_data: &[u8],
    ) -> (ProgramResult, Vec<Vec<u8>>) {
        let count = keys.len();
        assert_eq!(owners.len(), count);
        assert_eq!(is_signer.len(), count);
        assert_eq!(is_writable.len(), count);
        assert_eq!(initial_data.len(), count);
        let mut buffers = initial_data.to_vec();
        let mut lamports = vec![1_000_000_000u64; count];
        let mut lamport_iter = lamports.iter_mut();
        let mut buffer_iter = buffers.iter_mut();
        let mut infos: Vec<AccountInfo> = Vec::with_capacity(count);
        for index in 0..count {
            let lamport = lamport_iter.next().expect("lamport slot");
            let buffer = buffer_iter.next().expect("buffer slot");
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
        let out = infos
            .iter()
            .map(|account| account.data.borrow().to_vec())
            .collect();
        (result, out)
    }

    fn error_code(result: ProgramResult) -> Option<u32> {
        match result {
            Err(ProgramError::Custom(code)) => Some(code),
            _ => None,
        }
    }

    #[test]
    fn five_pipeline_instructions_init_info_resolve_quote_swap() {
        let program_id = Pubkey::new_from_array([42u8; 32]);
        let params = sample_params();
        let (state_key, _) = market_pda(&program_id, &params).expect("market pda");
        let signer_key = pipeline_market_signer(&program_id, &state_key);
        let system_key = Pubkey::new_from_array([0u8; 32]);
        let payer_key = Pubkey::new_from_array([5u8; 32]);
        let raw_params = borsh::to_vec(&params).expect("params bytes");
        let init_data = psi::instruction_data(psi::discriminator::INIT_MARKET, &raw_params);
        let keys = vec![signer_key, state_key, payer_key, system_key];
        let owners = vec![system_key, program_id, system_key, system_key];
        let signers = vec![true, false, false, false];
        let writable = vec![false, true, true, false];
        let data = vec![vec![], vec![0u8; 4_096], vec![], vec![]];
        let (result, out) = run_instruction(
            &keys,
            &owners,
            &signers,
            &writable,
            &data,
            &program_id,
            &init_data,
        );
        assert_eq!(result, Ok(()));
        let mut state_slice = out[1].as_slice();
        let state = DistributionMarketState::deserialize(&mut state_slice).expect("state");
        assert_eq!(state.magic, MARKET_MAGIC);
        assert_eq!(state.market_signer, signer_key.to_bytes());
        assert_eq!(state.params, params);
        assert_eq!(state.distribution.current_round, 1);
        assert_eq!(state.distribution.claims_bitmap.len(), 1);
        assert_eq!(state.nash_table.entries.len(), 3);
        assert_eq!(state.fees_accrued, vec![0, 0, 0]);

        let state_data = out[1].clone();
        let info_data = psi::instruction_data(
            psi::discriminator::MARKET_INFO,
            &Vec::<u8>::new(),
        );
        let (info_result, _) = run_instruction(
            &[state_key],
            &[program_id],
            &[false],
            &[false],
            &[state_data.clone()],
            &program_id,
            &info_data,
        );
        assert_eq!(info_result, Ok(()));

        let mut trade_keys = Vec::new();
        let mut trade_owners = Vec::new();
        let trade_signers = vec![false; trade_accounts::LEN];
        let mut trade_writable = vec![false; trade_accounts::LEN];
        let mut trade_data = Vec::new();
        for index in 0..trade_accounts::LEN {
            if index == trade_accounts::MARKET_SIGNER {
                trade_keys.push(signer_key);
                trade_owners.push(system_key);
                trade_writable[index] = false;
            } else if index == trade_accounts::MARKET_STATE {
                trade_keys.push(state_key);
                trade_owners.push(program_id);
                trade_writable[index] = true;
            } else {
                trade_keys.push(Pubkey::new_from_array([60u8 + index as u8; 32]));
                trade_owners.push(system_key);
            }
            trade_data.push(if index == trade_accounts::MARKET_STATE {
                state_data.clone()
            } else {
                Vec::new()
            });
        }
        let resolve_request = ResolveRequest {
            trade: TradeRequest {
                mode: TradeMode::ExactIn,
                input_index: 0,
                output_index: 1,
                amount: 1_000_000,
                trader: None,
                extra: Vec::new(),
            },
            round: 0,
        };
        let resolve_data =
            psi::instruction_data(psi::discriminator::RESOLVE_ACCOUNTS, &resolve_request);
        let (resolve_result, _) = run_instruction(
            &trade_keys,
            &trade_owners,
            &trade_signers,
            &trade_writable,
            &trade_data,
            &program_id,
            &resolve_data,
        );
        assert_eq!(resolve_result, Ok(()));

        let quote_request = TradeRequest {
            mode: TradeMode::ExactIn,
            input_index: 0,
            output_index: 1,
            amount: 1_000_000,
            trader: None,
            extra: Vec::new(),
        };
        let quote_data = psi::instruction_data(psi::discriminator::QUOTE, &quote_request);
        let (quote_result, _) = run_instruction(
            &trade_keys,
            &trade_owners,
            &trade_signers,
            &trade_writable,
            &trade_data,
            &program_id,
            &quote_data,
        );
        assert_eq!(quote_result, Ok(()));

        let mut swap_signers = trade_signers.clone();
        swap_signers[trade_accounts::MARKET_SIGNER] = true;
        let swap_request = SwapRequest {
            trade: quote_request.clone(),
            amount_sent: 1_000_000,
            min_amount_out: 990_000,
        };
        let swap_data = psi::instruction_data(psi::discriminator::SWAP, &swap_request);
        let (swap_result, swap_out) = run_instruction(
            &trade_keys,
            &trade_owners,
            &swap_signers,
            &trade_writable,
            &trade_data,
            &program_id,
            &swap_data,
        );
        assert_eq!(swap_result, Ok(()));
        let mut after_slice = swap_out[trade_accounts::MARKET_STATE].as_slice();
        let after = DistributionMarketState::deserialize(&mut after_slice).expect("after swap");
        assert_eq!(after.volume_in, 1_000_000);
        assert_eq!(after.volume_out, 990_000);
        assert_eq!(after.swaps, 1);
        assert_eq!(after.fees_accrued.iter().sum::<u64>(), 10_000);

        let mut bad_signers = swap_signers.clone();
        bad_signers[trade_accounts::MARKET_SIGNER] = false;
        let (bad_signer, _) = run_instruction(
            &trade_keys,
            &trade_owners,
            &bad_signers,
            &trade_writable,
            &trade_data,
            &program_id,
            &swap_data,
        );
        assert_eq!(
            error_code(bad_signer),
            Some(DistributionError::InvalidMarketSigner as u32)
        );

        let mut slippage_request = swap_request.clone();
        slippage_request.min_amount_out = 990_001;
        let slippage_data = psi::instruction_data(psi::discriminator::SWAP, &slippage_request);
        let (slippage_result, _) = run_instruction(
            &trade_keys,
            &trade_owners,
            &swap_signers,
            &trade_writable,
            &trade_data,
            &program_id,
            &slippage_data,
        );
        assert_eq!(
            error_code(slippage_result),
            Some(DistributionError::SlippageExceeded as u32)
        );

        let exact_out = TradeRequest {
            mode: TradeMode::ExactOut,
            input_index: 0,
            output_index: 1,
            amount: 1_000,
            trader: None,
            extra: Vec::new(),
        };
        let exact_data = psi::instruction_data(psi::discriminator::QUOTE, &exact_out);
        assert_eq!(
            process_instruction(&program_id, &[], &exact_data),
            Err(DistributionError::ExactOutUnsupported.into())
        );
        assert!(process_instruction(&program_id, &[], &[0u8; 4]).is_err());
        assert_eq!(
            process_instruction(&program_id, &[], &[9u8; 8]),
            Err(ProgramError::InvalidInstructionData)
        );
    }
}
