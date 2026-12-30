// SPDX-License-Identifier: Apache-2.0
//! Pipeline strategy modeling the `sneds.fun` / `freemoney.fun` feature set
//! associated with the live mainnet Pinocchio program
//! `2wC42SyLrdC5xSXsuUPzx6tPFaA8dTR7EPiAreeo7cbf` (confirmed executable on
//! mainnet-beta).
//!
//! Implemented models:
//! 1. `nxn_class_composer`: N class routing with an N x N bps matrix and exact
//!    conserved flow allocation.
//! 2. 5-knob PDA cascade (`K1..K5`) with bounded knobs and chained PDAs.
//! 3. Tag 12 `AssertMinEv`: hard floor reverts when `expected_out < min_ev`.
//! 4. Tag 13 recursive referral tree split: `sum(payouts) + dust == fee`,
//!    with root / unreferred residual defaulting to `STACC_FEE_RECIPIENT`.
//! 5. Tag 15 zero-oracle Whirlpool `sqrt_price_x64` sanity band check.
//! 6. Explicit transparent 10 bps stacc protocol rake deducted inside both
//!    quote and swap, conserving `net_out + rake == amount_in`.
//!
//! Production paths contain no unwrap calls.

pub mod settlement;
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

/// Live mainnet Pinocchio program modeled by this strategy.
pub const SNEDS_PROGRAM_ID_STR: &str = "2wC42SyLrdC5xSXsuUPzx6tPFaA8dTR7EPiAreeo7cbf";
pub const SNEDS_SITE: &str = "https://sneds.fun";
pub const FREEMONEY_SITE: &str = "https://freemoney.fun";

/// Explicit transparent `@staccoverflow` protocol rake configuration.
pub const STACC_FEE_RECIPIENT: &str = "331nEBz4i3XjyaUHVyHnpw9xBoW7D6P1qMPnUPd76Mth";
pub const STACC_RAKE_BPS: u16 = 10;
/// Verified `@staccoverflow` mainnet fee recipient wallet as a Pubkey.
pub const STACC_FEE_RECIPIENT_PUBKEY: Pubkey =
    Pubkey::from_str_const(STACC_FEE_RECIPIENT);
/// Associated Token Account program (`ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL`).
pub const ASSOCIATED_TOKEN_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL");

pub const MARKET_MAGIC: [u8; 8] = *b"SNEDSMK1";
pub const MARKET_SEED: &[u8] = b"sneds-market";

/// Strategy-specific accounts passed after `pipeline_init_market`'s fixed accounts.
/// One writable vault account follows for each mint in `SnedsInitParams.mints`, in order.
/// Each vault is owned (token authority) by the `market_state` PDA.
pub mod init_strategy_accounts {
    pub const VAULT_START: usize = pipeline_strategy_interface::init_accounts::LEN;
}

/// Strategy-specific accounts of `pipeline_swap`.
pub mod swap_strategy_accounts {
    /// Writable output vault, owned (token authority) by the `market_state` PDA.
    /// Trailing accounts after this one are forwarded to `transfer_checked` as hook accounts.
    pub const OUTPUT_VAULT: usize = pipeline_strategy_interface::trade_accounts::LEN;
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

/// Extra data tags.
pub const TAG_ASSERT_MIN_EV: u8 = 12;
pub const TAG_REFERRAL_TREE: u8 = 13;
pub const TAG_SQRT_PRICE_BAND: u8 = 15;

/// Orca Whirlpool global sqrt price bounds in Q64.64.
pub const MIN_SQRT_PRICE_X64: u128 = 4_295_048_016;
pub const MAX_SQRT_PRICE_X64: u128 = 79_226_673_515_401_279_992_447_579_055;
/// Maximum sanity band around the configured reference, in bps.
pub const MAX_SQRT_PRICE_BAND_BPS: u16 = 5_000;
pub const DEFAULT_SQRT_PRICE_BAND_BPS: u16 = 500;

/// N class composer bounds.
pub const MIN_CLASSES: usize = 2;
pub const MAX_CLASSES: usize = 8;

/// Five-knob cascade bounds in basis points.
pub const KNOB_COUNT: usize = 5;
pub const K1_MAX_BPS: u16 = 2_500;
pub const K2_MAX_BPS: u16 = 2_000;
pub const K3_MAX_BPS: u16 = 1_500;
pub const K4_MAX_BPS: u16 = 1_000;
pub const K5_MAX_BPS: u16 = 500;
pub const MAX_CASCADE_BPS: u16 = 5_000;

/// Recursive referral tree bounds.
pub const MAX_REFERRAL_NODES: usize = 16;
pub const MAX_REFERRAL_DEPTH: u8 = 8;

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnedsError {
    BadInitData = 8200,
    BadTradeRequest = 8201,
    InvalidMarketState = 8202,
    InvalidMarketSigner = 8203,
    InvalidParams = 8204,
    ExactOutUnsupported = 8205,
    InvalidMintIndex = 8206,
    InvalidClassRoute = 8207,
    InvalidClassComposer = 8208,
    InvalidKnobConfig = 8209,
    InvalidExtra = 8210,
    MinEvNotMet = 8211,
    InvalidReferralTree = 8212,
    SqrtPriceOutOfBounds = 8213,
    SqrtPriceOutsideBand = 8214,
    ZeroAmount = 8215,
    ZeroQuoteOutput = 8216,
    SlippageExceeded = 8217,
    ArithmeticOverflow = 8218,
    InvalidFeeRecipient = 8219,
    InvalidProgramId = 8220,
}

impl From<SnedsError> for ProgramError {
    fn from(error: SnedsError) -> Self {
        ProgramError::Custom(error as u32)
    }
}

/// Decodes a base58 Solana address into 32 bytes without panicking.
pub fn decode_pubkey(base58: &str) -> Option<[u8; 32]> {
    const ALPHABET: &[u8; 58] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
    if base58.is_empty() {
        return None;
    }
    let mut out = [0u8; 32];
    for byte in base58.bytes() {
        let value = ALPHABET.iter().position(|&c| c == byte)? as u32;
        let mut carry = value;
        for slot in out.iter_mut().rev() {
            let acc = (*slot as u32) * 58 + carry;
            *slot = (acc & 0xFF) as u8;
            carry = acc >> 8;
        }
        if carry != 0 {
            return None;
        }
    }
    Some(out)
}

pub fn stacc_fee_recipient_bytes() -> Result<[u8; 32], SnedsError> {
    decode_pubkey(STACC_FEE_RECIPIENT).ok_or(SnedsError::InvalidFeeRecipient)
}

pub fn sneds_program_id_bytes() -> Result<[u8; 32], SnedsError> {
    decode_pubkey(SNEDS_PROGRAM_ID_STR).ok_or(SnedsError::InvalidProgramId)
}

/// Splits gross input into `(net_out, rake)` with exact conservation
/// `net_out + rake == gross` and floor rounding so dust stays with the trader.
pub fn split_stacc_rake(gross: u64) -> (u64, u64) {
    let numerator = (gross as u128) * (STACC_RAKE_BPS as u128);
    let rake = (numerator / (BPS_DENOMINATOR as u128)) as u64;
    (gross.saturating_sub(rake), rake)
}

/// Tag 12 hard floor: revert when `expected_out < min_ev`.
pub fn assert_min_ev(expected_out: u64, min_ev: u64) -> Result<(), SnedsError> {
    if expected_out < min_ev {
        return Err(SnedsError::MinEvNotMet);
    }
    Ok(())
}

/// N x N class composer configuration.
#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct ClassComposer {
    pub class_count: u8,
    /// Row-major N x N matrix of bps weights. Every row sums to `10_000`.
    pub matrix_bps: Vec<Vec<u16>>,
}

impl ClassComposer {
    pub fn equal(class_count: u8) -> Result<Self, SnedsError> {
        let n = class_count as usize;
        if !(MIN_CLASSES..=MAX_CLASSES).contains(&n) {
            return Err(SnedsError::InvalidClassComposer);
        }
        let base = (BPS_DENOMINATOR as usize / n) as u16;
        let remainder = BPS_DENOMINATOR as usize - (base as usize) * n;
        let mut row = vec![base; n];
        if let Some(last) = row.last_mut() {
            *last = last
                .checked_add(remainder as u16)
                .ok_or(SnedsError::InvalidClassComposer)?;
        }
        let composer = Self {
            class_count,
            matrix_bps: vec![row; n],
        };
        composer.validate()?;
        Ok(composer)
    }

    pub fn validate(&self) -> Result<(), SnedsError> {
        let n = self.class_count as usize;
        if !(MIN_CLASSES..=MAX_CLASSES).contains(&n) {
            return Err(SnedsError::InvalidClassComposer);
        }
        if self.matrix_bps.len() != n {
            return Err(SnedsError::InvalidClassComposer);
        }
        for row in &self.matrix_bps {
            if row.len() != n {
                return Err(SnedsError::InvalidClassComposer);
            }
            let mut sum = 0u32;
            for &weight in row {
                if weight as u32 > BPS_DENOMINATOR as u32 {
                    return Err(SnedsError::InvalidClassComposer);
                }
                sum = sum
                    .checked_add(weight as u32)
                    .ok_or(SnedsError::InvalidClassComposer)?;
            }
            if sum != BPS_DENOMINATOR as u32 {
                return Err(SnedsError::InvalidClassComposer);
            }
        }
        Ok(())
    }
}

/// Routes `amount` from `input_class` across all N classes according to the
/// selected matrix row. Allocations always sum to `amount` exactly.
pub fn nxn_class_composer(
    composer: &ClassComposer,
    input_class: u8,
    amount: u64,
) -> Result<Vec<u64>, SnedsError> {
    composer.validate()?;
    let n = composer.class_count as usize;
    let index = input_class as usize;
    if index >= n {
        return Err(SnedsError::InvalidClassRoute);
    }
    let row = composer
        .matrix_bps
        .get(index)
        .ok_or(SnedsError::InvalidClassComposer)?;
    let mut allocations = Vec::with_capacity(n);
    let mut allocated_sum = 0u64;
    let mut last_nonzero = None;
    for (slot, &weight) in row.iter().enumerate() {
        if weight != 0 {
            last_nonzero = Some(slot);
        }
        let product = (amount as u128)
            .checked_mul(weight as u128)
            .ok_or(SnedsError::ArithmeticOverflow)?;
        let part = u64::try_from(product / (BPS_DENOMINATOR as u128))
            .map_err(|_| SnedsError::ArithmeticOverflow)?;
        allocations.push(part);
        allocated_sum = allocated_sum
            .checked_add(part)
            .ok_or(SnedsError::ArithmeticOverflow)?;
    }
    if amount > 0 {
        let remainder = amount
            .checked_sub(allocated_sum)
            .ok_or(SnedsError::ArithmeticOverflow)?;
        let target = last_nonzero.ok_or(SnedsError::InvalidClassComposer)?;
        let slot = allocations
            .get_mut(target)
            .ok_or(SnedsError::InvalidClassComposer)?;
        *slot = slot
            .checked_add(remainder)
            .ok_or(SnedsError::ArithmeticOverflow)?;
    }
    let total = allocations
        .iter()
        .try_fold(0u64, |acc, &value| acc.checked_add(value))
        .ok_or(SnedsError::ArithmeticOverflow)?;
    if total != amount {
        return Err(SnedsError::ArithmeticOverflow);
    }
    Ok(allocations)
}

/// Five bounded knobs used to derive a deterministic cascade of five PDAs.
#[derive(BorshSerialize, BorshDeserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct KnobConfig {
    pub k1: u16,
    pub k2: u16,
    pub k3: u16,
    pub k4: u16,
    pub k5: u16,
}

impl KnobConfig {
    pub fn default_sneds() -> Self {
        Self {
            k1: 100,
            k2: 80,
            k3: 60,
            k4: 40,
            k5: 20,
        }
    }

    pub fn validate(&self) -> Result<(), SnedsError> {
        if self.k1 > K1_MAX_BPS
            || self.k2 > K2_MAX_BPS
            || self.k3 > K3_MAX_BPS
            || self.k4 > K4_MAX_BPS
            || self.k5 > K5_MAX_BPS
        {
            return Err(SnedsError::InvalidKnobConfig);
        }
        let total = (self.k1 as u32)
            .checked_add(self.k2 as u32)
            .and_then(|value| value.checked_add(self.k3 as u32))
            .and_then(|value| value.checked_add(self.k4 as u32))
            .and_then(|value| value.checked_add(self.k5 as u32))
            .ok_or(SnedsError::InvalidKnobConfig)?;
        if total > MAX_CASCADE_BPS as u32 {
            return Err(SnedsError::InvalidKnobConfig);
        }
        Ok(())
    }

    pub fn total_bps(&self) -> Result<u16, SnedsError> {
        self.validate()?;
        let total = (self.k1 as u32)
            .checked_add(self.k2 as u32)
            .and_then(|value| value.checked_add(self.k3 as u32))
            .and_then(|value| value.checked_add(self.k4 as u32))
            .and_then(|value| value.checked_add(self.k5 as u32))
            .ok_or(SnedsError::InvalidKnobConfig)?;
        u16::try_from(total).map_err(|_| SnedsError::InvalidKnobConfig)
    }
}

/// Derives the K1..K5 PDA cascade chained from the market state address.
pub fn derive_knob_cascade(
    program_id: &Pubkey,
    market_state: &Pubkey,
    knobs: &KnobConfig,
) -> Result<[Pubkey; KNOB_COUNT], SnedsError> {
    knobs.validate()?;
    let domain: &[u8] = b"sneds-knob";
    let values = [knobs.k1, knobs.k2, knobs.k3, knobs.k4, knobs.k5];
    let tags: [[u8; 2]; KNOB_COUNT] = [*b"K1", *b"K2", *b"K3", *b"K4", *b"K5"];
    let mut chain = [Pubkey::new_from_array([0u8; 32]); KNOB_COUNT];
    let mut parent = market_state.to_bytes();
    for i in 0..KNOB_COUNT {
        let value_le = values[i].to_le_bytes();
        let seeds: [&[u8]; 4] = [domain, &tags[i][..], &parent[..], &value_le[..]];
        let (pda, _bump) = Pubkey::find_program_address(&seeds, program_id);
        chain[i] = pda;
        parent = pda.to_bytes();
    }
    Ok(chain)
}

/// One node of the recursive referral tree.
#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct ReferralNode {
    pub recipient: [u8; 32],
    /// `None` only for the root at index 0; otherwise an earlier node index.
    pub parent: Option<u8>,
    /// Portion of the parent pool assigned to this node, in bps.
    pub share_bps: u16,
}

pub fn validate_referral_nodes(nodes: &[ReferralNode]) -> Result<(), SnedsError> {
    if nodes.is_empty() {
        return Ok(());
    }
    if nodes.len() > MAX_REFERRAL_NODES {
        return Err(SnedsError::InvalidReferralTree);
    }
    let mut child_share_sums = vec![0u32; nodes.len()];
    for (index, node) in nodes.iter().enumerate() {
        if node.share_bps == 0 || node.share_bps as u32 > BPS_DENOMINATOR as u32 {
            return Err(SnedsError::InvalidReferralTree);
        }
        if node.recipient == [0u8; 32] {
            return Err(SnedsError::InvalidReferralTree);
        }
        match node.parent {
            None => {
                if index != 0 {
                    return Err(SnedsError::InvalidReferralTree);
                }
            }
            Some(parent) => {
                let parent_index = parent as usize;
                if index == 0 || parent_index >= index {
                    return Err(SnedsError::InvalidReferralTree);
                }
                let mut depth = 1u8;
                let mut cursor = parent_index;
                loop {
                    match nodes.get(cursor).and_then(|item| item.parent) {
                        Some(next) => {
                            depth = depth
                                .checked_add(1)
                                .ok_or(SnedsError::InvalidReferralTree)?;
                            if depth > MAX_REFERRAL_DEPTH {
                                return Err(SnedsError::InvalidReferralTree);
                            }
                            cursor = next as usize;
                        }
                        None => break,
                    }
                }
                let sum = child_share_sums
                    .get_mut(parent_index)
                    .ok_or(SnedsError::InvalidReferralTree)?;
                *sum = sum
                    .checked_add(node.share_bps as u32)
                    .ok_or(SnedsError::InvalidReferralTree)?;
                if *sum > BPS_DENOMINATOR as u32 {
                    return Err(SnedsError::InvalidReferralTree);
                }
            }
        }
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReferralPayout {
    pub recipient: [u8; 32],
    pub amount: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReferralSplit {
    pub payouts: Vec<ReferralPayout>,
    pub dust: u64,
    pub dust_recipient: [u8; 32],
}

impl ReferralSplit {
    pub fn total_paid(&self) -> Result<u64, SnedsError> {
        self.payouts
            .iter()
            .try_fold(0u64, |acc, payout| acc.checked_add(payout.amount))
            .ok_or(SnedsError::ArithmeticOverflow)
    }
}

/// Recursive referral split with exact conservation: `sum(payouts) + dust == fee`.
/// Any root share below 100% or unreferred remainder (including an empty tree)
/// becomes dust sent to `STACC_FEE_RECIPIENT`.
pub fn split_referral_tree(fee: u64, nodes: &[ReferralNode]) -> Result<ReferralSplit, SnedsError> {
    validate_referral_nodes(nodes)?;
    let dust_recipient = stacc_fee_recipient_bytes()?;
    if nodes.is_empty() {
        return Ok(ReferralSplit {
            payouts: Vec::new(),
            dust: fee,
            dust_recipient,
        });
    }
    let mut allocations = vec![0u64; nodes.len()];
    let root = nodes.get(0).ok_or(SnedsError::InvalidReferralTree)?;
    let root_alloc = (fee as u128)
        .checked_mul(root.share_bps as u128)
        .ok_or(SnedsError::ArithmeticOverflow)?
        / (BPS_DENOMINATOR as u128);
    allocations[0] =
        u64::try_from(root_alloc).map_err(|_| SnedsError::ArithmeticOverflow)?;
    let mut child_sums = vec![0u64; nodes.len()];
    for index in 1..nodes.len() {
        let node = nodes.get(index).ok_or(SnedsError::InvalidReferralTree)?;
        let parent = node.parent.ok_or(SnedsError::InvalidReferralTree)? as usize;
        let parent_alloc = *allocations
            .get(parent)
            .ok_or(SnedsError::InvalidReferralTree)?;
        let child_alloc = (parent_alloc as u128)
            .checked_mul(node.share_bps as u128)
            .ok_or(SnedsError::ArithmeticOverflow)?
            / (BPS_DENOMINATOR as u128);
        let child_alloc = u64::try_from(child_alloc).map_err(|_| SnedsError::ArithmeticOverflow)?;
        *allocations
            .get_mut(index)
            .ok_or(SnedsError::InvalidReferralTree)? = child_alloc;
        let sum = child_sums
            .get_mut(parent)
            .ok_or(SnedsError::InvalidReferralTree)?;
        *sum = sum
            .checked_add(child_alloc)
            .ok_or(SnedsError::ArithmeticOverflow)?;
    }
    let mut payouts = Vec::with_capacity(nodes.len());
    for (index, node) in nodes.iter().enumerate() {
        let alloc = *allocations
            .get(index)
            .ok_or(SnedsError::InvalidReferralTree)?;
        let child_sum = *child_sums
            .get(index)
            .ok_or(SnedsError::InvalidReferralTree)?;
        let amount = alloc
            .checked_sub(child_sum)
            .ok_or(SnedsError::ArithmeticOverflow)?;
        payouts.push(ReferralPayout {
            recipient: node.recipient,
            amount,
        });
    }
    let split = ReferralSplit {
        payouts,
        dust: 0,
        dust_recipient,
    };
    let total_paid = split.total_paid()?;
    let dust = fee
        .checked_sub(total_paid)
        .ok_or(SnedsError::ArithmeticOverflow)?;
    Ok(ReferralSplit {
        payouts: split.payouts,
        dust,
        dust_recipient: split.dust_recipient,
    })
}

/// Tag 15 zero-oracle Whirlpool `sqrt_price_x64` sanity band check.
pub fn check_whirlpool_sqrt_price_band(
    observed: u128,
    reference: u128,
    band_bps: u16,
) -> Result<(), SnedsError> {
    if band_bps > MAX_SQRT_PRICE_BAND_BPS {
        return Err(SnedsError::InvalidParams);
    }
    if !(MIN_SQRT_PRICE_X64..=MAX_SQRT_PRICE_X64).contains(&observed)
        || !(MIN_SQRT_PRICE_X64..=MAX_SQRT_PRICE_X64).contains(&reference)
    {
        return Err(SnedsError::SqrtPriceOutOfBounds);
    }
    let denom = BPS_DENOMINATOR as u128;
    let band = band_bps as u128;
    let lower = reference
        .checked_mul(denom - band)
        .ok_or(SnedsError::ArithmeticOverflow)?
        / denom;
    let upper = reference
        .checked_mul(denom + band)
        .ok_or(SnedsError::ArithmeticOverflow)?
        / denom;
    if observed < lower || observed > upper {
        return Err(SnedsError::SqrtPriceOutsideBand);
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct SnedsTags {
    pub min_ev: Option<u64>,
    pub referral_tree: bool,
    pub sqrt_price_x64: Option<u128>,
}

pub fn encode_assert_min_ev(min_ev: u64) -> Vec<u8> {
    let mut out = vec![TAG_ASSERT_MIN_EV, 8];
    out.extend_from_slice(&min_ev.to_le_bytes());
    out
}

pub fn encode_referral_tree() -> Vec<u8> {
    vec![TAG_REFERRAL_TREE, 0]
}

pub fn encode_sqrt_price_band(sqrt_price_x64: u128) -> Vec<u8> {
    let mut out = vec![TAG_SQRT_PRICE_BAND, 16];
    out.extend_from_slice(&sqrt_price_x64.to_le_bytes());
    out
}

/// Parses TLV entries `[tag, length, payload...]` from `TradeRequest.extra`.
pub fn parse_sneds_tags(extra: &[u8]) -> Result<SnedsTags, SnedsError> {
    let mut tags = SnedsTags::default();
    let mut offset = 0usize;
    while offset < extra.len() {
        let tag = *extra.get(offset).ok_or(SnedsError::InvalidExtra)?;
        let length = *extra
            .get(offset.checked_add(1).ok_or(SnedsError::InvalidExtra)?)
            .ok_or(SnedsError::InvalidExtra)? as usize;
        let start = offset.checked_add(2).ok_or(SnedsError::InvalidExtra)?;
        let end = start.checked_add(length).ok_or(SnedsError::InvalidExtra)?;
        let payload = extra.get(start..end).ok_or(SnedsError::InvalidExtra)?;
        match tag {
            TAG_ASSERT_MIN_EV => {
                if tags.min_ev.is_some() || payload.len() != 8 {
                    return Err(SnedsError::InvalidExtra);
                }
                let bytes: [u8; 8] = payload
                    .try_into()
                    .map_err(|_| SnedsError::InvalidExtra)?;
                tags.min_ev = Some(u64::from_le_bytes(bytes));
            }
            TAG_REFERRAL_TREE => {
                if tags.referral_tree || !payload.is_empty() {
                    return Err(SnedsError::InvalidExtra);
                }
                tags.referral_tree = true;
            }
            TAG_SQRT_PRICE_BAND => {
                if tags.sqrt_price_x64.is_some() || payload.len() != 16 {
                    return Err(SnedsError::InvalidExtra);
                }
                let bytes: [u8; 16] = payload
                    .try_into()
                    .map_err(|_| SnedsError::InvalidExtra)?;
                tags.sqrt_price_x64 = Some(u128::from_le_bytes(bytes));
            }
            _ => return Err(SnedsError::InvalidExtra),
        }
        offset = end;
    }
    Ok(tags)
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct SnedsInitParams {
    pub mints: Vec<[u8; 32]>,
    pub vaults: Vec<[u8; 32]>,
    pub mint_classes: Vec<u8>,
    pub class_composer: ClassComposer,
    pub knobs: KnobConfig,
    pub sqrt_price_reference_x64: u128,
    pub sqrt_price_band_bps: u16,
    pub referral_nodes: Vec<ReferralNode>,
}

impl SnedsInitParams {
    pub fn validate(&self) -> Result<(), SnedsError> {
        if self.mints.len() < psi::MIN_MARKET_MINTS
            || self.mints.len() > psi::MAX_MARKET_MINTS
            || self.vaults.len() != self.mints.len()
            || self.mint_classes.len() != self.mints.len()
        {
            return Err(SnedsError::InvalidParams);
        }
        for i in 0..self.mints.len() {
            for j in (i + 1)..self.mints.len() {
                if self.mints[i] == self.mints[j] || self.vaults[i] == self.vaults[j] {
                    return Err(SnedsError::InvalidParams);
                }
            }
        }
        self.class_composer.validate()?;
        let class_count = self.class_composer.class_count;
        for &class in &self.mint_classes {
            if class >= class_count {
                return Err(SnedsError::InvalidClassRoute);
            }
        }
        self.knobs.validate()?;
        if !(MIN_SQRT_PRICE_X64..=MAX_SQRT_PRICE_X64).contains(&self.sqrt_price_reference_x64) {
            return Err(SnedsError::SqrtPriceOutOfBounds);
        }
        if self.sqrt_price_band_bps > MAX_SQRT_PRICE_BAND_BPS {
            return Err(SnedsError::InvalidParams);
        }
        validate_referral_nodes(&self.referral_nodes)?;
        Ok(())
    }

    pub fn digest(&self) -> Result<[u8; 32], SnedsError> {
        let encoded = borsh::to_vec(self).map_err(|_| SnedsError::BadInitData)?;
        let mut hasher = Sha256::new();
        hasher.update(&encoded);
        Ok(hasher.finalize().into())
    }
}

#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct SnedsMarketState {
    pub magic: [u8; 8],
    pub market_signer: [u8; 32],
    /// Canonical bump for `[MARKET_SEED, digest(params)]`, letting the state PDA sign
    /// token transfers out of its vaults.
    pub bump: u8,
    pub params: SnedsInitParams,
    pub swap_count: u64,
    pub total_in: u64,
    pub total_out: u64,
    pub total_rake: u64,
    pub total_referral_paid: u64,
    pub total_referral_dust: u64,
    pub class_routed_totals: Vec<u64>,
    /// Recorded unencumbered reserve of each vault, indexed by mint index. Excludes
    /// pending stacc rake sitting in the same vault.
    pub reserves: Vec<u64>,
    /// Conserved transparent stacc rake ledger per vault/mint, indexed by mint index.
    pub rakes: Vec<settlement::RakeLedger>,
}

impl SnedsMarketState {
    pub fn validate(&self) -> Result<(), SnedsError> {
        if self.magic != MARKET_MAGIC {
            return Err(SnedsError::InvalidMarketState);
        }
        self.params.validate()?;
        let mint_count = self.params.mints.len();
        if self.class_routed_totals.len() != self.params.class_composer.class_count as usize
            || self.reserves.len() != mint_count
            || self.rakes.len() != mint_count
        {
            return Err(SnedsError::InvalidMarketState);
        }
        Ok(())
    }
}

pub fn market_pda(
    program_id: &Pubkey,
    params: &SnedsInitParams,
) -> Result<(Pubkey, u8), SnedsError> {
    let digest = params.digest()?;
    Ok(Pubkey::find_program_address(
        &[MARKET_SEED, &digest],
        program_id,
    ))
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
) -> Result<SnedsMarketState, ProgramError> {
    if account.owner != program_id {
        return Err(SnedsError::InvalidMarketState.into());
    }
    let data = account.try_borrow_data()?;
    if data.len() < 8 || data[..8] != MARKET_MAGIC {
        return Err(SnedsError::InvalidMarketState.into());
    }
    let mut slice: &[u8] = &data;
    let state = SnedsMarketState::deserialize(&mut slice)
        .map_err(|_| ProgramError::from(SnedsError::InvalidMarketState))?;
    state.validate()?;
    Ok(state)
}

fn store_market(account: &AccountInfo, state: &SnedsMarketState) -> ProgramResult {
    let encoded = borsh::to_vec(state).map_err(|_| SnedsError::InvalidMarketState)?;
    let mut dst = account.try_borrow_mut_data()?;
    if dst.len() < encoded.len() {
        return Err(ProgramError::AccountDataTooSmall);
    }
    dst[..encoded.len()].copy_from_slice(&encoded);
    Ok(())
}

fn market_seed_bytes<'a>(
    digest: &'a [u8; 32],
    bump: &'a [u8; 1],
) -> [&'a [u8]; 3] {
    [MARKET_SEED, digest, bump]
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
        return Err(SnedsError::InvalidMarketState.into());
    }
    let data = account.try_borrow_data()?;
    if data.len() < settlement::TOKEN_ACCOUNT_MIN_LEN {
        return Err(ProgramError::InvalidAccountData);
    }
    if settlement::read_token_mint(&data)? != *expected_mint {
        return Err(SnedsError::InvalidMarketState.into());
    }
    if settlement::read_token_owner(&data)? != *authority {
        return Err(SnedsError::InvalidMarketState.into());
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnedsQuote {
    pub amount_in: u64,
    pub rake: u64,
    pub net_out: u64,
    pub amount_out: u64,
    pub class_allocations: Vec<u64>,
    pub referral_split: ReferralSplit,
    pub checked_sqrt_price_x64: Option<u128>,
}

/// Deterministic quote shared by `pipeline_quote` and `pipeline_swap`.
/// Applies the transparent stacc rake, conserved class routing, tags 12/13/15,
/// and enforces `net_out + rake == amount_in`.
pub fn quote_sneds(
    params: &SnedsInitParams,
    input_index: u8,
    output_index: u8,
    amount_in: u64,
    tags: &SnedsTags,
) -> Result<SnedsQuote, SnedsError> {
    params.validate()?;
    if amount_in == 0 {
        return Err(SnedsError::ZeroAmount);
    }
    let input = input_index as usize;
    let output = output_index as usize;
    let mint_count = params.mints.len();
    if input == output
        || input >= mint_count
        || output >= mint_count
        || input >= params.mint_classes.len()
        || output >= params.mint_classes.len()
    {
        return Err(SnedsError::InvalidMintIndex);
    }
    let input_class = *params
        .mint_classes
        .get(input)
        .ok_or(SnedsError::InvalidMintIndex)?;
    let output_class = *params
        .mint_classes
        .get(output)
        .ok_or(SnedsError::InvalidMintIndex)?;
    let class_count = params.class_composer.class_count as usize;
    if input_class as usize >= class_count || output_class as usize >= class_count {
        return Err(SnedsError::InvalidClassRoute);
    }
    let route_weight = params
        .class_composer
        .matrix_bps
        .get(input_class as usize)
        .and_then(|row| row.get(output_class as usize))
        .copied()
        .ok_or(SnedsError::InvalidClassComposer)?;
    if route_weight == 0 {
        return Err(SnedsError::InvalidClassRoute);
    }
    if let Some(observed) = tags.sqrt_price_x64 {
        check_whirlpool_sqrt_price_band(
            observed,
            params.sqrt_price_reference_x64,
            params.sqrt_price_band_bps,
        )?;
    }
    let (net_out, rake) = split_stacc_rake(amount_in);
    if net_out == 0 {
        return Err(SnedsError::ZeroQuoteOutput);
    }
    let class_allocations = nxn_class_composer(&params.class_composer, input_class, net_out)?;
    let amount_out = class_allocations
        .iter()
        .try_fold(0u64, |acc, &value| acc.checked_add(value))
        .ok_or(SnedsError::ArithmeticOverflow)?;
    if amount_out != net_out {
        return Err(SnedsError::ArithmeticOverflow);
    }
    if amount_out.checked_add(rake).ok_or(SnedsError::ArithmeticOverflow)? != amount_in {
        return Err(SnedsError::ArithmeticOverflow);
    }
    if let Some(min_ev) = tags.min_ev {
        assert_min_ev(amount_out, min_ev)?;
    }
    let referral_split = if tags.referral_tree {
        split_referral_tree(rake, &params.referral_nodes)?
    } else {
        split_referral_tree(rake, &[])?
    };
    let paid = referral_split.total_paid()?;
    if paid
        .checked_add(referral_split.dust)
        .ok_or(SnedsError::ArithmeticOverflow)?
        != rake
    {
        return Err(SnedsError::ArithmeticOverflow);
    }
    Ok(SnedsQuote {
        amount_in,
        rake,
        net_out,
        amount_out,
        class_allocations,
        referral_split,
        checked_sqrt_price_x64: tags.sqrt_price_x64,
    })
}

fn validate_cascade_accounts(
    program_id: &Pubkey,
    market_state_key: &Pubkey,
    knobs: &KnobConfig,
    accounts: &[AccountInfo],
) -> ProgramResult {
    if accounts.len() < trade_accounts::LEN + KNOB_COUNT {
        return Ok(());
    }
    let derived = derive_knob_cascade(program_id, market_state_key, knobs)?;
    for (index, expected) in derived.iter().enumerate() {
        let account = accounts
            .get(trade_accounts::LEN + index)
            .ok_or(ProgramError::NotEnoughAccountKeys)?;
        if account.key != expected {
            return Err(SnedsError::InvalidKnobConfig.into());
        }
    }
    Ok(())
}

fn process_init_market(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    instruction_data: &[u8],
) -> ProgramResult {
    let raw = psi::parse_instruction::<Vec<u8>>(psi::discriminator::INIT_MARKET, instruction_data)
        .ok_or(SnedsError::BadInitData)?;
    let params = SnedsInitParams::try_from_slice(&raw).map_err(|_| SnedsError::BadInitData)?;
    params.validate()?;
    if accounts.len() < init_accounts::LEN {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let mint_count = params.mints.len();
    if accounts.len() < init_strategy_accounts::VAULT_START + mint_count {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let (expected_state, bump) = market_pda(program_id, &params)?;
    let state_acc = &accounts[init_accounts::MARKET_STATE];
    if state_acc.key != &expected_state {
        return Err(SnedsError::InvalidMarketState.into());
    }
    let signer_key = pipeline_market_signer(program_id, state_acc.key);
    if accounts[init_accounts::MARKET_SIGNER].key != &signer_key {
        return Err(SnedsError::InvalidMarketSigner.into());
    }
    let payer = &accounts[init_accounts::PAYER];
    let system_program = &accounts[init_accounts::SYSTEM_PROGRAM];
    if system_program.key.to_bytes() != settlement::SYSTEM_PROGRAM_ID {
        return Err(ProgramError::IncorrectProgramId);
    }
    let state_key_bytes = state_acc.key.to_bytes();
    let mut reserves = Vec::with_capacity(mint_count);
    for index in 0..mint_count {
        let vault_acc = &accounts[init_strategy_accounts::VAULT_START + index];
        validate_vault(
            vault_acc,
            &params.vaults[index],
            &params.mints[index],
            &state_key_bytes,
        )?;
        let balance = {
            let data = vault_acc.try_borrow_data()?;
            settlement::read_token_amount(&data)?
        };
        reserves.push(balance);
    }
    let class_count = params.class_composer.class_count as usize;
    let state = SnedsMarketState {
        magic: MARKET_MAGIC,
        market_signer: signer_key.to_bytes(),
        bump,
        params,
        swap_count: 0,
        total_in: 0,
        total_out: 0,
        total_rake: 0,
        total_referral_paid: 0,
        total_referral_dust: 0,
        class_routed_totals: vec![0u64; class_count],
        reserves,
        rakes: vec![settlement::RakeLedger::default(); mint_count],
    };
    let enc = borsh::to_vec(&state).map_err(|_| SnedsError::BadInitData)?;
    let space = enc.len();
    let lamports = Rent::get()?.minimum_balance(space);
    let digest = state.params.digest()?;
    let bump_seed = [bump];
    let seed_bytes = market_seed_bytes(&digest, &bump_seed);
    let signer_seeds: &[&[&[u8]]] = &[&seed_bytes];

    // Pre-funded-safe PDA creation: rent from payer[2], then only the market_state PDA
    // is allocated and assigned. The payer is never reassigned or allocated.
    let transfer_ix = settlement::build_system_transfer_ix(payer.key, state_acc.key, lamports);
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
    msg!("strategy-sneds: initialized sneds market");
    Ok(())
}

fn execute_swap(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    req: &SwapRequest,
) -> ProgramResult {
    if req.trade.mode != TradeMode::ExactIn {
        return Err(SnedsError::ExactOutUnsupported.into());
    }
    if accounts.len() < swap_strategy_accounts::OUTPUT_VAULT + 1 {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let state_acc = &accounts[trade_accounts::MARKET_STATE];
    let mut state = load_market(state_acc, program_id)?;
    let signer = &accounts[trade_accounts::MARKET_SIGNER];
    if !signer.is_signer || signer.key.to_bytes() != state.market_signer {
        return Err(SnedsError::InvalidMarketSigner.into());
    }
    let mint_count = state.params.mints.len();
    if state.params.vaults.len() != mint_count
        || state.reserves.len() != mint_count
        || state.rakes.len() != mint_count
    {
        return Err(SnedsError::InvalidMarketState.into());
    }
    let input_idx = req.trade.input_index as usize;
    let output_idx = req.trade.output_index as usize;
    if input_idx == output_idx || input_idx >= mint_count || output_idx >= mint_count {
        return Err(SnedsError::InvalidMintIndex.into());
    }
    let input_vault = &accounts[trade_accounts::INPUT_VAULT];
    let output_vault = &accounts[swap_strategy_accounts::OUTPUT_VAULT];
    if input_vault.key.to_bytes() != state.params.vaults[input_idx]
        || output_vault.key.to_bytes() != state.params.vaults[output_idx]
        || accounts[trade_accounts::INPUT_MINT].key.to_bytes() != state.params.mints[input_idx]
        || accounts[trade_accounts::OUTPUT_MINT].key.to_bytes() != state.params.mints[output_idx]
    {
        return Err(SnedsError::InvalidMarketState.into());
    }
    let vault_balance = {
        let data = input_vault.try_borrow_data()?;
        settlement::read_token_amount(&data)?
    };
    // Rule 2 baseline includes any pending rake sitting in the same vault so only the
    // present call's arrival can ever be credited.
    let recorded_reserve = state.reserves[input_idx]
        .checked_add(state.rakes[input_idx].pending)
        .ok_or(SnedsError::ArithmeticOverflow)?;
    let credited = settlement::credited_input_delta(vault_balance, recorded_reserve, req.amount_sent);
    let tags = parse_sneds_tags(&req.trade.extra)?;
    let quote = quote_sneds(
        &state.params,
        req.trade.input_index,
        req.trade.output_index,
        credited,
        &tags,
    )?;
    if quote.amount_out < req.min_amount_out {
        return Err(SnedsError::SlippageExceeded.into());
    }

    // Conserved in-kind stacc rake via the input vault's RakeLedger: net_out + rake ==
    // credited amount exactly as computed by the shared quote.
    let mut ledger = state.rakes[input_idx];
    let (net_in, rake) = ledger.split_and_accrue(credited, STACC_RAKE_BPS)?;
    if net_in != quote.net_out || rake != quote.rake || quote.amount_out != net_in {
        return Err(SnedsError::ArithmeticOverflow.into());
    }
    state.rakes[input_idx] = ledger;
    let next_in_reserve = state.reserves[input_idx]
        .checked_add(net_in)
        .ok_or(SnedsError::ArithmeticOverflow)?;
    let next_out_reserve = state.reserves[output_idx]
        .checked_sub(quote.amount_out)
        .ok_or(ProgramError::InsufficientFunds)?;
    state.reserves[input_idx] = next_in_reserve;
    state.reserves[output_idx] = next_out_reserve;
    state.swap_count = state
        .swap_count
        .checked_add(1)
        .ok_or(SnedsError::ArithmeticOverflow)?;
    state.total_in = state
        .total_in
        .checked_add(credited)
        .ok_or(SnedsError::ArithmeticOverflow)?;
    state.total_out = state
        .total_out
        .checked_add(quote.amount_out)
        .ok_or(SnedsError::ArithmeticOverflow)?;
    state.total_rake = state
        .total_rake
        .checked_add(quote.rake)
        .ok_or(SnedsError::ArithmeticOverflow)?;
    let paid = quote.referral_split.total_paid()?;
    state.total_referral_paid = state
        .total_referral_paid
        .checked_add(paid)
        .ok_or(SnedsError::ArithmeticOverflow)?;
    state.total_referral_dust = state
        .total_referral_dust
        .checked_add(quote.referral_split.dust)
        .ok_or(SnedsError::ArithmeticOverflow)?;
    if state.class_routed_totals.len() != quote.class_allocations.len() {
        return Err(SnedsError::InvalidMarketState.into());
    }
    for (total, allocation) in state
        .class_routed_totals
        .iter_mut()
        .zip(quote.class_allocations.iter())
    {
        *total = total
            .checked_add(*allocation)
            .ok_or(SnedsError::ArithmeticOverflow)?;
    }

    // Checks-effects-interactions: persist reserves and rake ledger before the transfer CPI.
    store_market(state_acc, &state)?;
    let digest = state.params.digest()?;
    let bump_seed = [state.bump];
    let seed_bytes = market_seed_bytes(&digest, &bump_seed);
    let signer_seeds: &[&[&[u8]]] = &[&seed_bytes];
    settlement::invoke_transfer_checked_signed(
        &accounts[trade_accounts::OUTPUT_TOKEN_PROGRAM],
        output_vault,
        &accounts[trade_accounts::OUTPUT_MINT],
        &accounts[trade_accounts::TRADER_OUTPUT],
        state_acc,
        quote.amount_out,
        &accounts[swap_strategy_accounts::OUTPUT_VAULT + 1..],
        signer_seeds,
    )?;
    msg!("strategy-sneds: swap settled with conserved rake and class flow");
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
        .ok_or(SnedsError::InvalidMarketState)?;
    let (expected_ata, _) = Pubkey::find_program_address(
        &[
            STACC_FEE_RECIPIENT_PUBKEY.as_ref(),
            token_program.key.as_ref(),
            mint.key.as_ref(),
        ],
        &ASSOCIATED_TOKEN_PROGRAM_ID,
    );
    if rake_ata.key != &expected_ata {
        return Err(SnedsError::InvalidMarketState.into());
    }
    {
        let data = rake_ata.try_borrow_data()?;
        if data.len() < settlement::TOKEN_ACCOUNT_MIN_LEN {
            return Err(ProgramError::InvalidAccountData);
        }
        if settlement::read_token_mint(&data)? != state.params.mints[mint_index]
            || settlement::read_token_owner(&data)? != STACC_FEE_RECIPIENT_PUBKEY.to_bytes()
        {
            return Err(SnedsError::InvalidMarketState.into());
        }
    }
    validate_vault(
        vault,
        &state.params.vaults[mint_index],
        &state.params.mints[mint_index],
        &state_acc.key.to_bytes(),
    )?;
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
    // Checks-effects-interactions: persist the claimed ledger before paying out rake.
    state.rakes[mint_index] = ledger;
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
    msg!("strategy-sneds: paid accrued stacc rake to recipient ATA");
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
    let discriminator: [u8; 8] = instruction_data[..8]
        .try_into()
        .map_err(|_| ProgramError::InvalidInstructionData)?;
    match discriminator {
        psi::discriminator::INIT_MARKET => {
            process_init_market(program_id, accounts, instruction_data)
        }
        psi::discriminator::MARKET_INFO => {
            if accounts.len() < info_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let state = load_market(&accounts[info_accounts::MARKET_STATE], program_id)?;
            let info = MarketInfo {
                mints: state.params.mints.clone(),
                vaults: state.params.vaults.clone(),
                supports_exact_out: false,
            };
            set_return_data(&psi::encode_market_info(&info, Some(0)));
            Ok(())
        }
        psi::discriminator::RESOLVE_ACCOUNTS => {
            let request = psi::parse_instruction::<ResolveRequest>(discriminator, instruction_data)
                .ok_or(SnedsError::BadTradeRequest)?;
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let state = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            let _ = parse_sneds_tags(&request.trade.extra)?;
            let input = request.trade.input_index as usize;
            let output = request.trade.output_index as usize;
            if input == output
                || input >= state.params.mints.len()
                || output >= state.params.mints.len()
            {
                return Err(SnedsError::InvalidMintIndex.into());
            }
            let input_class = *state
                .params
                .mint_classes
                .get(input)
                .ok_or(SnedsError::InvalidMintIndex)?;
            let output_class = *state
                .params
                .mint_classes
                .get(output)
                .ok_or(SnedsError::InvalidMintIndex)?;
            let route_weight = state
                .params
                .class_composer
                .matrix_bps
                .get(input_class as usize)
                .and_then(|row| row.get(output_class as usize))
                .copied()
                .ok_or(SnedsError::InvalidClassComposer)?;
            if route_weight == 0 {
                return Err(SnedsError::InvalidClassRoute.into());
            }
            let output_vault = *state
                .params
                .vaults
                .get(output)
                .ok_or(SnedsError::InvalidMintIndex)?;
            let result = ResolveResult {
                accounts: vec![AccountRef {
                    address: output_vault,
                    writable: true,
                }],
                complete: true,
            };
            let encoded = borsh::to_vec(&result).map_err(|_| SnedsError::BadTradeRequest)?;
            set_return_data(&encoded);
            Ok(())
        }
        psi::discriminator::QUOTE => {
            let request = psi::parse_instruction::<TradeRequest>(discriminator, instruction_data)
                .ok_or(SnedsError::BadTradeRequest)?;
            if request.mode != TradeMode::ExactIn {
                return Err(SnedsError::ExactOutUnsupported.into());
            }
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let state = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            validate_cascade_accounts(
                program_id,
                accounts[trade_accounts::MARKET_STATE].key,
                &state.params.knobs,
                accounts,
            )?;
            let tags = parse_sneds_tags(&request.extra)?;
            let quote = quote_sneds(
                &state.params,
                request.input_index,
                request.output_index,
                request.amount,
                &tags,
            )?;
            let result = QuoteResult {
                amount_in: quote.amount_in,
                amount_out: quote.amount_out,
            };
            let encoded = borsh::to_vec(&result).map_err(|_| SnedsError::BadTradeRequest)?;
            set_return_data(&encoded);
            Ok(())
        }
        psi::discriminator::SWAP => {
            let request = psi::parse_instruction::<SwapRequest>(discriminator, instruction_data)
                .ok_or(SnedsError::BadTradeRequest)?;
            execute_swap(program_id, accounts, &request)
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

    const AMOUNT: u64 = 1_000_000;

    fn sample_nodes() -> Vec<ReferralNode> {
        vec![
            ReferralNode {
                recipient: [11u8; 32],
                parent: None,
                share_bps: 10_000,
            },
            ReferralNode {
                recipient: [12u8; 32],
                parent: Some(0),
                share_bps: 5_000,
            },
            ReferralNode {
                recipient: [13u8; 32],
                parent: Some(0),
                share_bps: 2_500,
            },
            ReferralNode {
                recipient: [14u8; 32],
                parent: Some(1),
                share_bps: 5_000,
            },
        ]
    }

    fn sample_params() -> SnedsInitParams {
        SnedsInitParams {
            mints: vec![[1u8; 32], [2u8; 32]],
            vaults: vec![[3u8; 32], [4u8; 32]],
            mint_classes: vec![0, 1],
            class_composer: ClassComposer {
                class_count: 2,
                matrix_bps: vec![vec![9_000, 1_000], vec![1_000, 9_000]],
            },
            knobs: KnobConfig::default_sneds(),
            sqrt_price_reference_x64: 1u128 << 64,
            sqrt_price_band_bps: DEFAULT_SQRT_PRICE_BAND_BPS,
            referral_nodes: sample_nodes(),
        }
    }

    fn trade_request(
        mode: TradeMode,
        input_index: u8,
        output_index: u8,
        amount: u64,
        extra: Vec<u8>,
    ) -> TradeRequest {
        TradeRequest {
            mode,
            input_index,
            output_index,
            amount,
            trader: None,
            extra,
        }
    }

    struct TestSyscallStubs;

    impl solana_sysvar::program_stubs::SyscallStubs for TestSyscallStubs {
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
        static INIT: std::sync::OnceLock<()> = std::sync::OnceLock::new();
        let _ = INIT.get_or_init(|| {
            let _ = solana_sysvar::program_stubs::set_syscall_stubs(Box::new(TestSyscallStubs));
        });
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
    fn program_id_fee_recipient_and_metadata_are_pinned() {
        let sneds = Pubkey::from_str_const(SNEDS_PROGRAM_ID_STR).to_bytes();
        assert_eq!(decode_pubkey(SNEDS_PROGRAM_ID_STR), Some(sneds));
        assert_eq!(sneds_program_id_bytes().unwrap(), sneds);
        let stacc = Pubkey::from_str_const(STACC_FEE_RECIPIENT).to_bytes();
        assert_eq!(decode_pubkey(STACC_FEE_RECIPIENT), Some(stacc));
        assert_eq!(stacc_fee_recipient_bytes().unwrap(), stacc);
        assert_ne!(sneds, [0u8; 32]);
        assert_ne!(stacc, [0u8; 32]);
        assert_eq!(STACC_RAKE_BPS, 10);
        assert_eq!(SNEDS_SITE, "https://sneds.fun");
        assert_eq!(FREEMONEY_SITE, "https://freemoney.fun");
        assert_eq!(decode_pubkey(""), None);
        assert_eq!(decode_pubkey("0OIl"), None);

        let metadata = include_str!("../metadata.json");
        assert!(metadata.contains("2wC42SyLrdC5xSXsuUPzx6tPFaA8dTR7EPiAreeo7cbf"));
        assert!(metadata.contains("331nEBz4i3XjyaUHVyHnpw9xBoW7D6P1qMPnUPd76Mth"));
        assert!(metadata.contains("\"bps\": 10"));
        assert!(metadata.contains("\"audits\": 0"));
    }

    #[test]
    fn stacc_rake_is_conserved_floor_and_matches_reference() {
        let cases = [
            (0u64, 0u64, 0u64),
            (1, 1, 0),
            (9, 9, 0),
            (10, 10, 0),
            (9_999, 9_990, 9),
            (10_000, 9_990, 10),
            (10_001, 9_991, 10),
            (1_000_000, 999_000, 1_000),
            (u64::MAX, 18_428_297_329_635_842_064, 18_446_744_073_709_551),
        ];
        for (gross, expected_net, expected_rake) in cases {
            let (net, rake) = split_stacc_rake(gross);
            assert_eq!((net, rake), (expected_net, expected_rake), "gross {gross}");
            assert_eq!(net + rake, gross);
        }
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        for _ in 0..50_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let (net, rake) = split_stacc_rake(x);
            assert_eq!(net + rake, x);
            let reference = ((x as u128 * 10u128) / 10_000u128) as u64;
            assert_eq!(rake, reference);
            assert!(rake <= x / 1_000);
        }
    }

    #[test]
    fn tags_parse_encode_and_tag12_hard_floor() {
        let min_tag = encode_assert_min_ev(999_000);
        assert_eq!(min_tag.len(), 10);
        assert_eq!(min_tag[0], TAG_ASSERT_MIN_EV);
        assert_eq!(parse_sneds_tags(&min_tag).unwrap().min_ev, Some(999_000));
        let ref_tag = encode_referral_tree();
        assert_eq!(parse_sneds_tags(&ref_tag).unwrap().referral_tree, true);
        let sqrt_tag = encode_sqrt_price_band(1u128 << 64);
        assert_eq!(sqrt_tag.len(), 18);
        assert_eq!(
            parse_sneds_tags(&sqrt_tag).unwrap().sqrt_price_x64,
            Some(1u128 << 64)
        );
        let mut combined = min_tag.clone();
        combined.extend_from_slice(&ref_tag);
        combined.extend_from_slice(&sqrt_tag);
        let parsed = parse_sneds_tags(&combined).unwrap();
        assert_eq!(parsed.min_ev, Some(999_000));
        assert!(parsed.referral_tree);
        assert_eq!(parsed.sqrt_price_x64, Some(1u128 << 64));
        assert_eq!(parse_sneds_tags(&[]).unwrap(), SnedsTags::default());

        assert_eq!(
            parse_sneds_tags(&[TAG_ASSERT_MIN_EV, 7, 0, 0, 0, 0, 0, 0, 0]).unwrap_err(),
            SnedsError::InvalidExtra
        );
        assert_eq!(
            parse_sneds_tags(&[TAG_REFERRAL_TREE, 1, 0]).unwrap_err(),
            SnedsError::InvalidExtra
        );
        assert_eq!(
            parse_sneds_tags(&[99, 0]).unwrap_err(),
            SnedsError::InvalidExtra
        );
        let mut duplicate = min_tag.clone();
        duplicate.extend_from_slice(&min_tag);
        assert_eq!(
            parse_sneds_tags(&duplicate).unwrap_err(),
            SnedsError::InvalidExtra
        );
        assert_eq!(
            parse_sneds_tags(&[TAG_SQRT_PRICE_BAND, 16, 1]).unwrap_err(),
            SnedsError::InvalidExtra
        );

        assert_eq!(assert_min_ev(999_000, 999_000), Ok(()));
        assert_eq!(assert_min_ev(1_000_000, 999_000), Ok(()));
        assert_eq!(assert_min_ev(998_999, 999_000), Err(SnedsError::MinEvNotMet));
    }

    #[test]
    fn class_composer_validates_and_conserves_flow() {
        for n in MIN_CLASSES..=MAX_CLASSES {
            let composer = ClassComposer::equal(n as u8).unwrap();
            composer.validate().unwrap();
            for amount in [0u64, 1, 7, 9_999, 10_000, AMOUNT, u64::MAX] {
                let allocations = nxn_class_composer(&composer, 0, amount).unwrap();
                assert_eq!(allocations.len(), n);
                assert_eq!(allocations.iter().sum::<u64>(), amount);
            }
        }
        assert_eq!(
            ClassComposer::equal(1).unwrap_err(),
            SnedsError::InvalidClassComposer
        );
        assert_eq!(
            ClassComposer::equal(9).unwrap_err(),
            SnedsError::InvalidClassComposer
        );

        let weighted = ClassComposer {
            class_count: 3,
            matrix_bps: vec![
                vec![3_333, 3_333, 3_334],
                vec![5_000, 5_000, 0],
                vec![0, 10_000, 0],
            ],
        };
        weighted.validate().unwrap();
        assert_eq!(
            nxn_class_composer(&weighted, 0, 10).unwrap(),
            vec![3, 3, 4]
        );
        assert_eq!(
            nxn_class_composer(&weighted, 1, 3).unwrap(),
            vec![1, 2, 0]
        );
        assert_eq!(
            nxn_class_composer(&weighted, 2, 5).unwrap(),
            vec![0, 5, 0]
        );
        assert_eq!(
            nxn_class_composer(&weighted, 3, 5).unwrap_err(),
            SnedsError::InvalidClassRoute
        );

        let mut bad_row_sum = weighted.clone();
        bad_row_sum.matrix_bps[0] = vec![3_333, 3_333, 3_333];
        assert_eq!(
            bad_row_sum.validate().unwrap_err(),
            SnedsError::InvalidClassComposer
        );
        let mut bad_weight = weighted.clone();
        bad_weight.matrix_bps[0] = vec![10_001, 0, 0];
        assert_eq!(
            bad_weight.validate().unwrap_err(),
            SnedsError::InvalidClassComposer
        );
        let mut bad_shape = weighted.clone();
        bad_shape.matrix_bps.pop();
        assert_eq!(
            bad_shape.validate().unwrap_err(),
            SnedsError::InvalidClassComposer
        );
        let mut bad_row_len = weighted.clone();
        bad_row_len.matrix_bps[0].pop();
        assert_eq!(
            bad_row_len.validate().unwrap_err(),
            SnedsError::InvalidClassComposer
        );
        let bad_count = ClassComposer {
            class_count: 1,
            matrix_bps: vec![vec![10_000]],
        };
        assert_eq!(
            bad_count.validate().unwrap_err(),
            SnedsError::InvalidClassComposer
        );
    }

    #[test]
    fn knob_bounds_and_pda_cascade_are_safe_and_deterministic() {
        let knobs = KnobConfig::default_sneds();
        assert_eq!(knobs.validate(), Ok(()));
        assert_eq!(knobs.total_bps().unwrap(), 300);

        assert_eq!(
            KnobConfig {
                k1: K1_MAX_BPS + 1,
                ..knobs
            }
            .validate(),
            Err(SnedsError::InvalidKnobConfig)
        );
        assert_eq!(
            KnobConfig {
                k2: K2_MAX_BPS + 1,
                ..knobs
            }
            .validate(),
            Err(SnedsError::InvalidKnobConfig)
        );
        assert_eq!(
            KnobConfig {
                k3: K3_MAX_BPS + 1,
                ..knobs
            }
            .validate(),
            Err(SnedsError::InvalidKnobConfig)
        );
        assert_eq!(
            KnobConfig {
                k4: K4_MAX_BPS + 1,
                ..knobs
            }
            .validate(),
            Err(SnedsError::InvalidKnobConfig)
        );
        assert_eq!(
            KnobConfig {
                k5: K5_MAX_BPS + 1,
                ..knobs
            }
            .validate(),
            Err(SnedsError::InvalidKnobConfig)
        );
        let over_cascade = KnobConfig {
            k1: K1_MAX_BPS,
            k2: K2_MAX_BPS,
            k3: K3_MAX_BPS,
            k4: K4_MAX_BPS,
            k5: K5_MAX_BPS,
        };
        assert_eq!(
            over_cascade.validate(),
            Err(SnedsError::InvalidKnobConfig)
        );
        let at_cap = KnobConfig {
            k1: 2_000,
            k2: 1_500,
            k3: 1_000,
            k4: 500,
            k5: 0,
        };
        assert_eq!(at_cap.validate(), Ok(()));
        assert_eq!(at_cap.total_bps().unwrap(), MAX_CASCADE_BPS);

        let program_id = Pubkey::new_from_array([7u8; 32]);
        let market_state = Pubkey::new_from_array([9u8; 32]);
        let chain = derive_knob_cascade(&program_id, &market_state, &knobs).unwrap();
        let chain_again = derive_knob_cascade(&program_id, &market_state, &knobs).unwrap();
        assert_eq!(chain, chain_again);
        for i in 0..KNOB_COUNT {
            assert_ne!(chain[i], market_state);
            for j in (i + 1)..KNOB_COUNT {
                assert_ne!(chain[i], chain[j]);
            }
        }
        let mut changed = knobs;
        changed.k5 = knobs.k5 + 1;
        let changed_chain = derive_knob_cascade(&program_id, &market_state, &changed).unwrap();
        assert_ne!(chain, changed_chain);
        assert_ne!(chain[4], changed_chain[4]);
        assert_eq!(
            derive_knob_cascade(&program_id, &market_state, &over_cascade).unwrap_err(),
            SnedsError::InvalidKnobConfig
        );

        let value_le = knobs.k1.to_le_bytes();
        let parent = market_state.to_bytes();
        let seeds: [&[u8]; 4] = [b"sneds-knob", b"K1", &parent, &value_le];
        let (expected_first, _) = Pubkey::find_program_address(&seeds, &program_id);
        assert_eq!(chain[0], expected_first);
    }

    #[test]
    fn referral_tree_conserves_and_defaults_residual_to_stacc() {
        let stacc = stacc_fee_recipient_bytes().unwrap();
        let empty = split_referral_tree(1_000, &[]).unwrap();
        assert!(empty.payouts.is_empty());
        assert_eq!(empty.dust, 1_000);
        assert_eq!(empty.dust_recipient, stacc);
        assert_eq!(empty.total_paid().unwrap() + empty.dust, 1_000);

        let nodes = sample_nodes();
        validate_referral_nodes(&nodes).unwrap();
        for fee in [0u64, 1, 2, 7, 100, 101, 1_000, 1_001, 123_456_789] {
            let split = split_referral_tree(fee, &nodes).unwrap();
            let paid = split.total_paid().unwrap();
            assert_eq!(paid + split.dust, fee, "fee {fee}");
            assert_eq!(split.dust_recipient, stacc);
        }
        let split = split_referral_tree(1_000, &nodes).unwrap();
        assert_eq!(split.dust, 0);
        let amounts: Vec<u64> = split.payouts.iter().map(|p| p.amount).collect();
        assert_eq!(amounts, vec![250, 250, 250, 250]);

        let partial = vec![
            ReferralNode {
                recipient: [21u8; 32],
                parent: None,
                share_bps: 5_000,
            },
            ReferralNode {
                recipient: [22u8; 32],
                parent: Some(0),
                share_bps: 2_500,
            },
        ];
        let split = split_referral_tree(101, &partial).unwrap();
        assert_eq!(split.payouts[0].amount, 38);
        assert_eq!(split.payouts[1].amount, 12);
        assert_eq!(split.dust, 51);
        assert_eq!(split.total_paid().unwrap() + split.dust, 101);

        let invalid_cases: Vec<Vec<ReferralNode>> = vec![
            vec![ReferralNode {
                recipient: [1u8; 32],
                parent: Some(0),
                share_bps: 10_000,
            }],
            vec![
                ReferralNode {
                    recipient: [1u8; 32],
                    parent: None,
                    share_bps: 10_000,
                },
                ReferralNode {
                    recipient: [2u8; 32],
                    parent: None,
                    share_bps: 100,
                },
            ],
            vec![
                ReferralNode {
                    recipient: [1u8; 32],
                    parent: None,
                    share_bps: 10_000,
                },
                ReferralNode {
                    recipient: [2u8; 32],
                    parent: Some(1),
                    share_bps: 100,
                },
            ],
            vec![
                ReferralNode {
                    recipient: [1u8; 32],
                    parent: None,
                    share_bps: 10_000,
                },
                ReferralNode {
                    recipient: [2u8; 32],
                    parent: Some(0),
                    share_bps: 6_000,
                },
                ReferralNode {
                    recipient: [3u8; 32],
                    parent: Some(0),
                    share_bps: 5_000,
                },
            ],
            vec![ReferralNode {
                recipient: [1u8; 32],
                parent: None,
                share_bps: 0,
            }],
            vec![ReferralNode {
                recipient: [0u8; 32],
                parent: None,
                share_bps: 1_000,
            }],
        ];
        for bad in invalid_cases {
            assert_eq!(
                validate_referral_nodes(&bad),
                Err(SnedsError::InvalidReferralTree)
            );
        }
        let too_many = vec![
            ReferralNode {
                recipient: [1u8; 32],
                parent: None,
                share_bps: 10_000,
            };
            MAX_REFERRAL_NODES + 1
        ];
        assert_eq!(
            validate_referral_nodes(&too_many),
            Err(SnedsError::InvalidReferralTree)
        );
        let mut deep = vec![ReferralNode {
            recipient: [1u8; 32],
            parent: None,
            share_bps: 10_000,
        }];
        for i in 1..=9u8 {
            deep.push(ReferralNode {
                recipient: [i + 10; 32],
                parent: Some(i - 1),
                share_bps: 10_000,
            });
        }
        assert_eq!(
            validate_referral_nodes(&deep),
            Err(SnedsError::InvalidReferralTree)
        );
    }

    #[test]
    fn sqrt_price_band_zero_oracle_checks_both_bounds() {
        let reference = 1u128 << 64;
        let band = 500u16;
        assert_eq!(
            check_whirlpool_sqrt_price_band(reference, reference, band),
            Ok(())
        );
        let lower = reference * (10_000 - band as u128) / 10_000;
        let upper = reference * (10_000 + band as u128) / 10_000;
        assert_eq!(
            check_whirlpool_sqrt_price_band(lower, reference, band),
            Ok(())
        );
        assert_eq!(
            check_whirlpool_sqrt_price_band(upper, reference, band),
            Ok(())
        );
        assert_eq!(
            check_whirlpool_sqrt_price_band(lower - 1, reference, band),
            Err(SnedsError::SqrtPriceOutsideBand)
        );
        assert_eq!(
            check_whirlpool_sqrt_price_band(upper + 1, reference, band),
            Err(SnedsError::SqrtPriceOutsideBand)
        );
        assert_eq!(
            check_whirlpool_sqrt_price_band(MIN_SQRT_PRICE_X64 - 1, MIN_SQRT_PRICE_X64, 0),
            Err(SnedsError::SqrtPriceOutOfBounds)
        );
        assert_eq!(
            check_whirlpool_sqrt_price_band(MAX_SQRT_PRICE_X64 + 1, MAX_SQRT_PRICE_X64, 0),
            Err(SnedsError::SqrtPriceOutOfBounds)
        );
        assert_eq!(
            check_whirlpool_sqrt_price_band(MIN_SQRT_PRICE_X64, MIN_SQRT_PRICE_X64, 0),
            Ok(())
        );
        assert_eq!(
            check_whirlpool_sqrt_price_band(MAX_SQRT_PRICE_X64, MAX_SQRT_PRICE_X64, 0),
            Ok(())
        );
        assert_eq!(
            check_whirlpool_sqrt_price_band(reference, reference + 1, 0),
            Err(SnedsError::SqrtPriceOutsideBand)
        );
        assert_eq!(
            check_whirlpool_sqrt_price_band(
                reference,
                reference,
                MAX_SQRT_PRICE_BAND_BPS + 1
            ),
            Err(SnedsError::InvalidParams)
        );
        let mid_reference = 1u128 << 64;
        let max_band_upper = mid_reference
            * (10_000 + MAX_SQRT_PRICE_BAND_BPS as u128)
            / 10_000;
        assert_eq!(
            check_whirlpool_sqrt_price_band(max_band_upper, mid_reference, MAX_SQRT_PRICE_BAND_BPS),
            Ok(())
        );
    }

    #[test]
    fn quote_conserves_rake_and_applies_all_tags() {
        let params = sample_params();
        let tags = SnedsTags {
            min_ev: Some(999_000),
            referral_tree: true,
            sqrt_price_x64: Some(1u128 << 64),
        };
        let quote = quote_sneds(&params, 0, 1, AMOUNT, &tags).unwrap();
        assert_eq!(quote.amount_in, AMOUNT);
        assert_eq!(quote.rake, 1_000);
        assert_eq!(quote.net_out, 999_000);
        assert_eq!(quote.amount_out, 999_000);
        assert_eq!(quote.net_out + quote.rake, quote.amount_in);
        assert_eq!(quote.class_allocations, vec![899_100, 99_900]);
        assert_eq!(quote.class_allocations.iter().sum::<u64>(), quote.net_out);
        assert_eq!(quote.class_allocations.len(), 2);
        assert_eq!(quote.referral_split.total_paid().unwrap() + quote.referral_split.dust, 1_000);
        assert_eq!(quote.checked_sqrt_price_x64, Some(1u128 << 64));

        let no_tags = quote_sneds(&params, 0, 1, AMOUNT, &SnedsTags::default()).unwrap();
        assert_eq!(no_tags.amount_out, 999_000);
        assert_eq!(no_tags.referral_split.dust, 1_000);
        assert!(no_tags.referral_split.payouts.is_empty());
        assert_eq!(
            no_tags.referral_split.dust_recipient,
            stacc_fee_recipient_bytes().unwrap()
        );

        let fail_min = SnedsTags {
            min_ev: Some(999_001),
            ..SnedsTags::default()
        };
        assert_eq!(
            quote_sneds(&params, 0, 1, AMOUNT, &fail_min).unwrap_err(),
            SnedsError::MinEvNotMet
        );

        let fail_band = SnedsTags {
            sqrt_price_x64: Some(1u128 << 70),
            ..SnedsTags::default()
        };
        assert_eq!(
            quote_sneds(&params, 0, 1, AMOUNT, &fail_band).unwrap_err(),
            SnedsError::SqrtPriceOutsideBand
        );

        assert_eq!(
            quote_sneds(&params, 0, 0, AMOUNT, &SnedsTags::default()).unwrap_err(),
            SnedsError::InvalidMintIndex
        );
        assert_eq!(
            quote_sneds(&params, 0, 2, AMOUNT, &SnedsTags::default()).unwrap_err(),
            SnedsError::InvalidMintIndex
        );
        assert_eq!(
            quote_sneds(&params, 0, 1, 0, &SnedsTags::default()).unwrap_err(),
            SnedsError::ZeroAmount
        );

        let mut no_route = sample_params();
        no_route.class_composer.matrix_bps = vec![vec![10_000, 0], vec![0, 10_000]];
        assert_eq!(
            quote_sneds(&no_route, 0, 1, AMOUNT, &SnedsTags::default()).unwrap_err(),
            SnedsError::InvalidClassRoute
        );
        no_route.mint_classes = vec![0, 0];
        let same_class = quote_sneds(&no_route, 0, 1, AMOUNT, &SnedsTags::default()).unwrap();
        assert_eq!(same_class.amount_out, 999_000);
        assert_eq!(same_class.class_allocations, vec![999_000, 0]);
    }

    #[test]
    fn init_params_validate_and_digest_is_pinned() {
        let params = sample_params();
        assert_eq!(params.validate(), Ok(()));
        let digest = params.digest().unwrap();
        assert_eq!(digest, params.digest().unwrap());
        let mut changed = params.clone();
        changed.sqrt_price_band_bps = 600;
        assert_ne!(changed.digest().unwrap(), digest);

        let mut duplicate_mints = params.clone();
        duplicate_mints.mints = vec![[1u8; 32], [1u8; 32]];
        assert_eq!(duplicate_mints.validate(), Err(SnedsError::InvalidParams));

        let mut duplicate_vaults = params.clone();
        duplicate_vaults.vaults = vec![[3u8; 32], [3u8; 32]];
        assert_eq!(duplicate_vaults.validate(), Err(SnedsError::InvalidParams));

        let mut too_few = params.clone();
        too_few.mints = vec![[1u8; 32]];
        too_few.vaults = vec![[3u8; 32]];
        too_few.mint_classes = vec![0];
        assert_eq!(too_few.validate(), Err(SnedsError::InvalidParams));

        let mut bad_class = params.clone();
        bad_class.mint_classes = vec![0, 2];
        assert_eq!(bad_class.validate(), Err(SnedsError::InvalidClassRoute));

        let mut bad_knobs = params.clone();
        bad_knobs.knobs.k1 = K1_MAX_BPS + 1;
        assert_eq!(bad_knobs.validate(), Err(SnedsError::InvalidKnobConfig));

        let mut bad_reference = params.clone();
        bad_reference.sqrt_price_reference_x64 = MIN_SQRT_PRICE_X64 - 1;
        assert_eq!(
            bad_reference.validate(),
            Err(SnedsError::SqrtPriceOutOfBounds)
        );

        let mut bad_band = params.clone();
        bad_band.sqrt_price_band_bps = MAX_SQRT_PRICE_BAND_BPS + 1;
        assert_eq!(bad_band.validate(), Err(SnedsError::InvalidParams));

        let mut bad_nodes = params.clone();
        bad_nodes.referral_nodes[1].parent = Some(1);
        assert_eq!(
            bad_nodes.validate(),
            Err(SnedsError::InvalidReferralTree)
        );

        let mut bad_composer = params.clone();
        bad_composer.class_composer.matrix_bps[0][0] = 8_999;
        assert_eq!(
            bad_composer.validate(),
            Err(SnedsError::InvalidClassComposer)
        );

        let program_id = Pubkey::new_from_array([7u8; 32]);
        let (pda_a, bump_a) = market_pda(&program_id, &params).unwrap();
        let (pda_b, bump_b) = market_pda(&program_id, &params).unwrap();
        assert_eq!(pda_a, pda_b);
        assert_eq!(bump_a, bump_b);
        let other_program = Pubkey::new_from_array([8u8; 32]);
        assert_ne!(market_pda(&other_program, &params).unwrap().0, pda_a);
    }

    fn init_fixture(
        program_id: &Pubkey,
        params: &SnedsInitParams,
    ) -> (Pubkey, Pubkey, Vec<Vec<u8>>) {
        ensure_syscall_stubs();
        let (state_key, _) = market_pda(program_id, params).unwrap();
        let market_signer = pipeline_market_signer(program_id, &state_key);
        let payer = Pubkey::new_from_array([40u8; 32]);
        let system_program = Pubkey::new_from_array(settlement::SYSTEM_PROGRAM_ID);
        let vault_keys: Vec<Pubkey> = params
            .vaults
            .iter()
            .map(|v| Pubkey::new_from_array(*v))
            .collect();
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
        let mut data = vec![
            vec![],
            vec![0u8; 4096],
            vec![],
            vec![],
        ];
        for (i, _vault) in params.vaults.iter().enumerate() {
            let balance = if i == 0 { 500_000 } else { 5_000_000 };
            data.push(token_account_data(
                params.mints[i],
                state_key.to_bytes(),
                balance,
            ));
        }
        let ix = psi::instruction_data(
            psi::discriminator::INIT_MARKET,
            &borsh::to_vec(params).expect("encode params"),
        );
        let (result, out) = run_instruction(
            &keys,
            &owners,
            &is_signer,
            &is_writable,
            &data,
            program_id,
            &ix,
        );
        assert_eq!(result, Ok(()));
        (state_key, market_signer, out)
    }

    #[test]
    fn init_market_creates_pda_and_validates_pda_owned_vaults() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = sample_params();
        let (state_key, bump) = market_pda(&program_id, &params).unwrap();
        let market_signer = pipeline_market_signer(&program_id, &state_key);
        let payer = Pubkey::new_from_array([40u8; 32]);
        let system_program = Pubkey::new_from_array(settlement::SYSTEM_PROGRAM_ID);
        let vault_keys: Vec<Pubkey> = params
            .vaults
            .iter()
            .map(|v| Pubkey::new_from_array(*v))
            .collect();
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
        let mut data = vec![vec![], vec![0u8; 4096], vec![], vec![]];
        for i in 0..params.vaults.len() {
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
            &data,
            &program_id,
            &ix,
        );
        assert_eq!(result, Ok(()));
        let state = decode_state(&out[init_accounts::MARKET_STATE]);
        assert_eq!(state.magic, MARKET_MAGIC);
        assert_eq!(state.market_signer, market_signer.to_bytes());
        assert_eq!(state.bump, bump);
        assert_eq!(state.reserves, vec![500_000, 500_001]);
        assert_eq!(state.rakes.len(), 2);
        assert_eq!(state.rakes[0], settlement::RakeLedger::default());

        // A vault whose token authority is not the market_state PDA is rejected.
        let mut bad_data = data.clone();
        bad_data[init_strategy_accounts::VAULT_START] =
            token_account_data(params.mints[0], [99u8; 32], 500_000);
        let (bad_result, _) = run_instruction(
            &keys,
            &owners,
            &is_signer,
            &is_writable,
            &bad_data,
            &program_id,
            &ix,
        );
        assert_eq!(bad_result, Err(SnedsError::InvalidMarketState.into()));
    }

    fn swap_fixture(
        params: &SnedsInitParams,
        program_id: &Pubkey,
    ) -> (Pubkey, Pubkey, SnedsMarketState) {
        let (state_key, bump) = market_pda(program_id, params).unwrap();
        let market_signer = pipeline_market_signer(program_id, &state_key);
        let state = SnedsMarketState {
            magic: MARKET_MAGIC,
            market_signer: market_signer.to_bytes(),
            bump,
            params: params.clone(),
            swap_count: 0,
            total_in: 0,
            total_out: 0,
            total_rake: 0,
            total_referral_paid: 0,
            total_referral_dust: 0,
            class_routed_totals: vec![0u64; params.class_composer.class_count as usize],
            reserves: vec![500_000, 5_000_000],
            rakes: vec![settlement::RakeLedger::default(); params.mints.len()],
        };
        (state_key, market_signer, state)
    }

    fn swap_request(amount_sent: u64, extra: Vec<u8>, min_amount_out: u64) -> SwapRequest {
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
            min_amount_out,
        }
    }

    fn swap_accounts(
        program_id: &Pubkey,
        params: &SnedsInitParams,
        state_key: Pubkey,
        market_signer: Pubkey,
        state_bytes: Vec<u8>,
        input_vault_balance: u64,
        output_vault_balance: u64,
    ) -> (
        Vec<Pubkey>,
        Vec<Pubkey>,
        Vec<bool>,
        Vec<bool>,
        Vec<Vec<u8>>,
    ) {
        let system_program = Pubkey::new_from_array(settlement::SYSTEM_PROGRAM_ID);
        let token_program = Pubkey::new_from_array([6u8; 32]);
        let quote_mint = Pubkey::new_from_array(params.mints[0]);
        let key_mint = Pubkey::new_from_array(params.mints[1]);
        let quote_vault = Pubkey::new_from_array(params.vaults[0]);
        let key_vault = Pubkey::new_from_array(params.vaults[1]);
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
            quote_vault,
            quote_mint,
            key_mint,
            token_program,
            token_program,
            key_vault,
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
        is_writable[swap_strategy_accounts::OUTPUT_VAULT] = true;
        let data = vec![
            vec![],
            state_bytes,
            vec![],
            vec![],
            token_account_data(params.mints[1], [0u8; 32], 0),
            token_account_data(params.mints[0], state_key.to_bytes(), input_vault_balance),
            mint_data(6),
            mint_data(6),
            vec![],
            vec![],
            token_account_data(params.mints[1], state_key.to_bytes(), output_vault_balance),
            vec![],
        ];
        (keys, owners, is_signer, is_writable, data)
    }

    #[test]
    fn swap_reads_real_vault_credits_rule2_accrues_rake_and_updates_reserves() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = sample_params();
        let (state_key, market_signer, state) = swap_fixture(&params, &program_id);
        let state_bytes = borsh::to_vec(&state).expect("encode state");
        // Recorded quote reserve = 500_000; router sends 1_000_000 -> vault holds 1_500_000.
        let (keys, owners, is_signer, is_writable, data) = swap_accounts(
            &program_id,
            &params,
            state_key,
            market_signer,
            state_bytes,
            1_500_000,
            5_000_000,
        );
        let mut extra = encode_referral_tree();
        extra.extend_from_slice(&encode_sqrt_price_band(1u128 << 64));
        extra.extend_from_slice(&encode_assert_min_ev(999_000));
        let req = swap_request(1_000_000, extra, 999_000);
        let ix = psi::instruction_data(psi::discriminator::SWAP, &req);
        let (result, out) = run_instruction(
            &keys,
            &owners,
            &is_signer,
            &is_writable,
            &data,
            &program_id,
            &ix,
        );
        assert_eq!(result, Ok(()));
        let after = decode_state(&out[trade_accounts::MARKET_STATE]);
        assert_eq!(after.swap_count, 1);
        assert_eq!(after.total_in, 1_000_000);
        assert_eq!(after.total_out, 999_000);
        assert_eq!(after.total_rake, 1_000);
        assert_eq!(after.total_out + after.total_rake, after.total_in);
        assert_eq!(after.total_referral_paid, 1_000);
        assert_eq!(after.total_referral_dust, 0);
        assert_eq!(after.class_routed_totals, vec![899_100, 99_900]);
        // Input reserve excludes pending rake; reserve + pending = old reserve + credited.
        assert_eq!(after.reserves[0], 1_499_000);
        assert_eq!(after.rakes[0].accrued_total, 1_000);
        assert_eq!(after.rakes[0].pending, 1_000);
        assert_eq!(after.rakes[0].paid_total, 0);
        assert_eq!(
            after.rakes[0].paid_total + after.rakes[0].pending,
            after.rakes[0].accrued_total
        );
        assert_eq!(after.reserves[1], 5_000_000 - 999_000);
        assert_eq!(after.rakes[1], settlement::RakeLedger::default());
    }

    #[test]
    fn swap_donation_beyond_amount_sent_is_not_credited() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = sample_params();
        let (state_key, market_signer, state) = swap_fixture(&params, &program_id);
        let state_bytes = borsh::to_vec(&state).expect("encode state");
        // 500_000 reserve + 1_000_000 sent + 777_777 donated directly.
        let (keys, owners, is_signer, is_writable, data) = swap_accounts(
            &program_id,
            &params,
            state_key,
            market_signer,
            state_bytes,
            2_277_777,
            5_000_000,
        );
        let req = swap_request(1_000_000, vec![], 0);
        let ix = psi::instruction_data(psi::discriminator::SWAP, &req);
        let (result, out) = run_instruction(
            &keys,
            &owners,
            &is_signer,
            &is_writable,
            &data,
            &program_id,
            &ix,
        );
        assert_eq!(result, Ok(()));
        let after = decode_state(&out[trade_accounts::MARKET_STATE]);
        assert_eq!(after.total_in, 1_000_000);
        assert_eq!(after.total_out, 999_000);
        assert_eq!(after.reserves[0], 1_499_000);
        assert_eq!(after.rakes[0].pending, 1_000);
        assert_eq!(after.total_referral_dust, 1_000);
        assert_eq!(after.total_referral_paid, 0);
    }

    #[test]
    fn claim_stacc_rake_pays_accrued_rake_to_recipient_ata_with_cei() {
        ensure_syscall_stubs();
        let program_id = Pubkey::new_from_array([7u8; 32]);
        let params = sample_params();
        let (state_key, bump) = market_pda(&program_id, &params).unwrap();
        let market_signer = pipeline_market_signer(&program_id, &state_key);
        let token_program = Pubkey::new_from_array([6u8; 32]);
        let mint = Pubkey::new_from_array(params.mints[0]);
        let vault = Pubkey::new_from_array(params.vaults[0]);
        let (rake_ata_key, _) = Pubkey::find_program_address(
            &[
                STACC_FEE_RECIPIENT_PUBKEY.as_ref(),
                token_program.as_ref(),
                mint.as_ref(),
            ],
            &ASSOCIATED_TOKEN_PROGRAM_ID,
        );
        let state = SnedsMarketState {
            magic: MARKET_MAGIC,
            market_signer: market_signer.to_bytes(),
            bump,
            params: params.clone(),
            swap_count: 1,
            total_in: 1_000_000,
            total_out: 999_000,
            total_rake: 1_000,
            total_referral_paid: 0,
            total_referral_dust: 1_000,
            class_routed_totals: vec![899_100, 99_900],
            reserves: vec![1_499_000, 4_001_000],
            rakes: vec![
                settlement::RakeLedger {
                    accrued_total: 1_000,
                    paid_total: 0,
                    pending: 1_000,
                },
                settlement::RakeLedger::default(),
            ],
        };
        let state_bytes = borsh::to_vec(&state).expect("encode state");
        let keys = vec![state_key, vault, rake_ata_key, mint, token_program];
        let owners = vec![program_id, token_program, token_program, token_program, token_program];
        let is_signer = vec![false; 5];
        let is_writable = vec![true, true, true, false, false];
        let data = vec![
            state_bytes,
            token_account_data(params.mints[0], state_key.to_bytes(), 1_500_000),
            token_account_data(params.mints[0], STACC_FEE_RECIPIENT_PUBKEY.to_bytes(), 0),
            mint_data(6),
            vec![],
        ];
        let ix = settlement::CLAIM_STACC_RAKE_DISC.to_vec();
        let (result, out) = run_instruction(
            &keys,
            &owners,
            &is_signer,
            &is_writable,
            &data,
            &program_id,
            &ix,
        );
        assert_eq!(result, Ok(()));
        let after = decode_state(&out[claim_accounts::MARKET_STATE]);
        assert_eq!(after.rakes[0].pending, 0);
        assert_eq!(after.rakes[0].paid_total, 1_000);
        assert_eq!(after.rakes[0].accrued_total, 1_000);
        assert_eq!(after.rakes[0].paid_total + after.rakes[0].pending, after.rakes[0].accrued_total);
        assert_eq!(after.rakes[1], settlement::RakeLedger::default());
        assert_eq!(after.reserves[0], 1_499_000);

        // A non-ATA destination or recipient-owned mismatch is rejected.
        let bad_data = vec![
            borsh::to_vec(&state).expect("encode state"),
            token_account_data(params.mints[0], state_key.to_bytes(), 1_500_000),
            token_account_data(params.mints[0], [77u8; 32], 0),
            mint_data(6),
            vec![],
        ];
        let (bad_result, _) = run_instruction(
            &keys,
            &owners,
            &is_signer,
            &is_writable,
            &bad_data,
            &program_id,
            &ix,
        );
        assert_eq!(bad_result, Err(SnedsError::InvalidMarketState.into()));
    }

    #[test]
    fn instruction_dispatch_and_full_init_quote_resolve_swap_flow() {
        let program_id = Pubkey::from_str_const(SNEDS_PROGRAM_ID_STR);
        let params = sample_params();
        let (state_key, market_signer, out) = init_fixture(&program_id, &params);
        let state_bytes = out[init_accounts::MARKET_STATE].clone();
        let state = decode_state(&state_bytes);
        assert_eq!(state.magic, MARKET_MAGIC);
        assert_eq!(state.market_signer, market_signer.to_bytes());
        assert_eq!(state.swap_count, 0);
        assert_eq!(state.reserves, vec![500_000, 5_000_000]);
        assert_eq!(state.class_routed_totals, vec![0, 0]);

        let market_info_data =
            psi::instruction_data(psi::discriminator::MARKET_INFO, &());
        let info_res = run_instruction(
            &[state_key],
            &[program_id],
            &[false],
            &[false],
            &[state_bytes.clone()],
            &program_id,
            &market_info_data,
        );
        assert_eq!(info_res.0, Ok(()));

        let system_program = Pubkey::new_from_array(settlement::SYSTEM_PROGRAM_ID);
        let token_program = Pubkey::new_from_array([6u8; 32]);
        let fixed_keys = vec![
            market_signer,
            state_key,
            Pubkey::new_from_array([50u8; 32]),
            Pubkey::new_from_array([51u8; 32]),
            Pubkey::new_from_array([52u8; 32]),
            Pubkey::new_from_array(params.vaults[0]),
            Pubkey::new_from_array(params.mints[0]),
            Pubkey::new_from_array(params.mints[1]),
            token_program,
            token_program,
        ];
        let mut fixed_owners = vec![system_program; trade_accounts::LEN];
        fixed_owners[trade_accounts::MARKET_STATE] = program_id;
        fixed_owners[trade_accounts::INPUT_MINT] = token_program;
        fixed_owners[trade_accounts::OUTPUT_MINT] = token_program;
        let fixed_signers = vec![false; trade_accounts::LEN];
        let mut fixed_writable = vec![false; trade_accounts::LEN];
        fixed_writable[trade_accounts::MARKET_STATE] = true;
        let fixed_data = vec![
            vec![],
            state_bytes.clone(),
            vec![],
            vec![],
            vec![],
            token_account_data(params.mints[0], state_key.to_bytes(), 500_000),
            mint_data(6),
            mint_data(6),
            vec![],
            vec![],
        ];

        let quote_req = trade_request(TradeMode::ExactIn, 0, 1, AMOUNT, encode_referral_tree());
        let quote_data = psi::instruction_data(psi::discriminator::QUOTE, &quote_req);
        let (quote_res, _) = run_instruction(
            &fixed_keys,
            &fixed_owners,
            &fixed_signers,
            &fixed_writable,
            &fixed_data,
            &program_id,
            &quote_data,
        );
        assert_eq!(quote_res, Ok(()));

        let resolve_req = ResolveRequest {
            trade: quote_req.clone(),
            round: 0,
        };
        let resolve_data =
            psi::instruction_data(psi::discriminator::RESOLVE_ACCOUNTS, &resolve_req);
        let (resolve_res, _) = run_instruction(
            &fixed_keys,
            &fixed_owners,
            &fixed_signers,
            &fixed_writable,
            &fixed_data,
            &program_id,
            &resolve_data,
        );
        assert_eq!(resolve_res, Ok(()));

        let (swap_keys, swap_owners, swap_signers, swap_writable, mut swap_data) = swap_accounts(
            &program_id,
            &params,
            state_key,
            market_signer,
            state_bytes.clone(),
            1_500_000,
            5_000_000,
        );
        let mut swap_extra = encode_referral_tree();
        swap_extra.extend_from_slice(&encode_sqrt_price_band(1u128 << 64));
        swap_extra.extend_from_slice(&encode_assert_min_ev(999_000));
        let swap_req = swap_request(AMOUNT, swap_extra, 999_000);
        let swap_ix = psi::instruction_data(psi::discriminator::SWAP, &swap_req);
        let (swap_res, swap_out) = run_instruction(
            &swap_keys,
            &swap_owners,
            &swap_signers,
            &swap_writable,
            &swap_data,
            &program_id,
            &swap_ix,
        );
        assert_eq!(swap_res, Ok(()));
        let state_after = decode_state(&swap_out[trade_accounts::MARKET_STATE]);
        assert_eq!(state_after.swap_count, 1);
        assert_eq!(state_after.total_in, AMOUNT);
        assert_eq!(state_after.total_out, 999_000);
        assert_eq!(state_after.total_rake, 1_000);
        assert_eq!(state_after.class_routed_totals, vec![899_100, 99_900]);
        assert_eq!(state_after.reserves[0], 1_499_000);
        assert_eq!(state_after.reserves[1], 4_001_000);

        let after_bytes = borsh::to_vec(&state_after).expect("encode state");
        swap_data[trade_accounts::MARKET_STATE] = after_bytes;
        swap_data[trade_accounts::INPUT_VAULT] =
            token_account_data(params.mints[0], state_key.to_bytes(), 2_500_000);

        let fail_min_req = SwapRequest {
            trade: trade_request(
                TradeMode::ExactIn,
                0,
                1,
                AMOUNT,
                encode_assert_min_ev(1_000_000),
            ),
            amount_sent: AMOUNT,
            min_amount_out: 0,
        };
        let fail_min_ix = psi::instruction_data(psi::discriminator::SWAP, &fail_min_req);
        let (fail_min_res, _) = run_instruction(
            &swap_keys,
            &swap_owners,
            &swap_signers,
            &swap_writable,
            &swap_data,
            &program_id,
            &fail_min_ix,
        );
        assert_eq!(error_code(fail_min_res), Some(8211));

        let slip_req = swap_request(AMOUNT, vec![], 999_001);
        let slip_ix = psi::instruction_data(psi::discriminator::SWAP, &slip_req);
        let (slip_res, _) = run_instruction(
            &swap_keys,
            &swap_owners,
            &swap_signers,
            &swap_writable,
            &swap_data,
            &program_id,
            &slip_ix,
        );
        assert_eq!(error_code(slip_res), Some(8217));

        let mut bad_signers = swap_signers.clone();
        bad_signers[0] = false;
        let (bad_signer_res, _) = run_instruction(
            &swap_keys,
            &swap_owners,
            &bad_signers,
            &swap_writable,
            &swap_data,
            &program_id,
            &swap_ix,
        );
        assert_eq!(error_code(bad_signer_res), Some(8203));

        let mut bad_keys = swap_keys.clone();
        bad_keys[swap_strategy_accounts::OUTPUT_VAULT] = Pubkey::new_from_array([99u8; 32]);
        let (bad_output_res, _) = run_instruction(
            &bad_keys,
            &swap_owners,
            &swap_signers,
            &swap_writable,
            &swap_data,
            &program_id,
            &swap_ix,
        );
        assert_eq!(error_code(bad_output_res), Some(8202));

        assert_eq!(
            process_instruction(&program_id, &[], &[0u8; 4]),
            Err(ProgramError::InvalidInstructionData)
        );
        assert_eq!(
            process_instruction(&program_id, &[], &[9u8; 8]),
            Err(ProgramError::InvalidInstructionData)
        );
        let exact_out = trade_request(TradeMode::ExactOut, 0, 1, AMOUNT, Vec::new());
        let exact_out_data = psi::instruction_data(psi::discriminator::QUOTE, &exact_out);
        assert_eq!(
            process_instruction(&program_id, &[], &exact_out_data),
            Err(SnedsError::ExactOutUnsupported.into())
        );
        let quote_short_data = psi::instruction_data(psi::discriminator::QUOTE, &quote_req);
        assert_eq!(
            process_instruction(&program_id, &[], &quote_short_data),
            Err(ProgramError::NotEnoughAccountKeys)
        );
    }

    fn decode_state(bytes: &[u8]) -> SnedsMarketState {
        let mut slice = bytes;
        SnedsMarketState::deserialize(&mut slice).expect("state decodes")
    }
}
