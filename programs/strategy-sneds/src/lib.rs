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
use solana_cpi::set_return_data;
use solana_msg::msg;
use solana_program_error::{ProgramError, ProgramResult};
use solana_pubkey::Pubkey;

#[cfg(not(feature = "no-entrypoint"))]
use solana_program_entrypoint::entrypoint;

/// Live mainnet Pinocchio program modeled by this strategy.
pub const SNEDS_PROGRAM_ID_STR: &str = "2wC42SyLrdC5xSXsuUPzx6tPFaA8dTR7EPiAreeo7cbf";
pub const SNEDS_SITE: &str = "https://sneds.fun";
pub const FREEMONEY_SITE: &str = "https://freemoney.fun";

/// Explicit transparent `@staccoverflow` protocol rake configuration.
pub const STACC_FEE_RECIPIENT: &str = "331nEBz4i3XjyaUHVyHnpw9xBoW7D6P1qMPnUPd76Mth";
pub const STACC_RAKE_BPS: u16 = 10;

pub const MARKET_MAGIC: [u8; 8] = *b"SNEDSMK1";
pub const MARKET_SEED: &[u8] = b"sneds-market";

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
    pub params: SnedsInitParams,
    pub swap_count: u64,
    pub total_in: u64,
    pub total_out: u64,
    pub total_rake: u64,
    pub total_referral_paid: u64,
    pub total_referral_dust: u64,
    pub class_routed_totals: Vec<u64>,
}

impl SnedsMarketState {
    pub fn validate(&self) -> Result<(), SnedsError> {
        if self.magic != MARKET_MAGIC {
            return Err(SnedsError::InvalidMarketState);
        }
        self.params.validate()?;
        if self.class_routed_totals.len() != self.params.class_composer.class_count as usize {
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
            let raw = psi::parse_instruction::<Vec<u8>>(discriminator, instruction_data)
                .ok_or(SnedsError::BadInitData)?;
            let params =
                SnedsInitParams::try_from_slice(&raw).map_err(|_| SnedsError::BadInitData)?;
            params.validate()?;
            if accounts.len() < init_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let (expected_state, _) = market_pda(program_id, &params)?;
            let state_account = &accounts[init_accounts::MARKET_STATE];
            if state_account.key != &expected_state {
                return Err(SnedsError::InvalidMarketState.into());
            }
            let expected_signer = pipeline_market_signer(program_id, state_account.key);
            if accounts[init_accounts::MARKET_SIGNER].key != &expected_signer {
                return Err(SnedsError::InvalidMarketSigner.into());
            }
            let class_count = params.class_composer.class_count as usize;
            let state = SnedsMarketState {
                magic: MARKET_MAGIC,
                market_signer: expected_signer.to_bytes(),
                params,
                swap_count: 0,
                total_in: 0,
                total_out: 0,
                total_rake: 0,
                total_referral_paid: 0,
                total_referral_dust: 0,
                class_routed_totals: vec![0u64; class_count],
            };
            let encoded = borsh::to_vec(&state).map_err(|_| SnedsError::BadInitData)?;
            let mut dst = state_account.try_borrow_mut_data()?;
            if dst.len() < encoded.len() {
                return Err(ProgramError::AccountDataTooSmall);
            }
            dst[..encoded.len()].copy_from_slice(&encoded);
            msg!("strategy-sneds: initialized sneds market");
            Ok(())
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
            let program_bytes = sneds_program_id_bytes()?;
            let cascade = derive_knob_cascade(
                program_id,
                accounts[trade_accounts::MARKET_STATE].key,
                &state.params.knobs,
            )?;
            let mut resolved = vec![
                AccountRef {
                    address: output_vault,
                    writable: true,
                },
                AccountRef {
                    address: program_bytes,
                    writable: false,
                },
            ];
            for pda in cascade {
                resolved.push(AccountRef {
                    address: pda.to_bytes(),
                    writable: false,
                });
            }
            let result = ResolveResult {
                accounts: resolved,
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
            if request.trade.mode != TradeMode::ExactIn {
                return Err(SnedsError::ExactOutUnsupported.into());
            }
            if accounts.len() < trade_accounts::LEN {
                return Err(ProgramError::NotEnoughAccountKeys);
            }
            let mut state = load_market(&accounts[trade_accounts::MARKET_STATE], program_id)?;
            let signer = &accounts[trade_accounts::MARKET_SIGNER];
            if !signer.is_signer || signer.key.to_bytes() != state.market_signer {
                return Err(SnedsError::InvalidMarketSigner.into());
            }
            validate_cascade_accounts(
                program_id,
                accounts[trade_accounts::MARKET_STATE].key,
                &state.params.knobs,
                accounts,
            )?;
            let tags = parse_sneds_tags(&request.trade.extra)?;
            let credited = psi::credited_input(request.trade.amount, 0, request.amount_sent);
            let quote = quote_sneds(
                &state.params,
                request.trade.input_index,
                request.trade.output_index,
                credited,
                &tags,
            )?;
            if quote.amount_out < request.min_amount_out {
                return Err(SnedsError::SlippageExceeded.into());
            }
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
            let encoded = borsh::to_vec(&state).map_err(|_| SnedsError::InvalidMarketState)?;
            let mut dst = accounts[trade_accounts::MARKET_STATE].try_borrow_mut_data()?;
            if dst.len() < encoded.len() {
                return Err(ProgramError::AccountDataTooSmall);
            }
            dst[..encoded.len()].copy_from_slice(&encoded);
            msg!("strategy-sneds: swap settled with conserved rake and class flow");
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

    #[test]
    fn instruction_dispatch_and_full_init_quote_resolve_swap_flow() {
        let program_id = Pubkey::from_str_const(SNEDS_PROGRAM_ID_STR);
        let params = sample_params();
        let (state_key, _) = market_pda(&program_id, &params).unwrap();
        let market_signer = pipeline_market_signer(&program_id, &state_key);
        let payer = Pubkey::new_from_array([40u8; 32]);
        let system_program = Pubkey::new_from_array([0u8; 32]);
        let data = psi::instruction_data(
            psi::discriminator::INIT_MARKET,
            &borsh::to_vec(&params).unwrap(),
        );
        let init_keys = [market_signer, state_key, payer, system_program];
        let init_owners = [system_program, system_program, system_program, system_program];
        let init_signers = [true, false, false, false];
        let init_writable = [false, true, false, false];
        let init_data = [vec![0u8; 0], vec![0u8; 4096], vec![0u8; 0], vec![0u8; 0]];
        let (result, out) = run_instruction(
            &init_keys,
            &init_owners,
            &init_signers,
            &init_writable,
            &init_data,
            &program_id,
            &data,
        );
        assert_eq!(result, Ok(()));

        let state_bytes = out[1].clone();
        let state = decode_state(&state_bytes);
        assert_eq!(state.magic, MARKET_MAGIC);
        assert_eq!(state.market_signer, market_signer.to_bytes());
        assert_eq!(state.swap_count, 0);
        assert_eq!(state.class_routed_totals, vec![0, 0]);

        let market_info_data = psi::instruction_data(
            psi::discriminator::MARKET_INFO,
            &(),
        );
        let info_owners = [program_id];
        let info_res = run_instruction(
            &[state_key],
            &info_owners,
            &[false],
            &[false],
            &[state_bytes.clone()],
            &program_id,
            &market_info_data,
        );
        assert_eq!(info_res.0, Ok(()));

        let fixed_keys = vec![
            market_signer,
            state_key,
            Pubkey::new_from_array([50u8; 32]),
            Pubkey::new_from_array([51u8; 32]),
            Pubkey::new_from_array([52u8; 32]),
            Pubkey::new_from_array([53u8; 32]),
            Pubkey::new_from_array(params.mints[0]),
            Pubkey::new_from_array(params.mints[1]),
            Pubkey::new_from_array([54u8; 32]),
            Pubkey::new_from_array([55u8; 32]),
        ];
        let mut fixed_owners = vec![system_program; trade_accounts::LEN];
        fixed_owners[trade_accounts::MARKET_STATE] = program_id;
        let fixed_signers = vec![false; trade_accounts::LEN];
        let mut fixed_writable = vec![false; trade_accounts::LEN];
        fixed_writable[trade_accounts::MARKET_STATE] = true;
        let fixed_data = vec![
            vec![0u8; 0],
            state_bytes.clone(),
            vec![0u8; 0],
            vec![0u8; 0],
            vec![0u8; 0],
            vec![0u8; 0],
            vec![0u8; 0],
            vec![0u8; 0],
            vec![0u8; 0],
            vec![0u8; 0],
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
        let resolve_data = psi::instruction_data(psi::discriminator::RESOLVE_ACCOUNTS, &resolve_req);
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

        let cascade = derive_knob_cascade(&program_id, &state_key, &params.knobs).unwrap();
        let mut swap_keys = fixed_keys.clone();
        for pda in cascade {
            swap_keys.push(pda);
        }
        let mut swap_owners = fixed_owners.clone();
        swap_owners.extend(vec![system_program; swap_keys.len() - trade_accounts::LEN]);
        let mut swap_signers = vec![false; swap_keys.len()];
        swap_signers[0] = true;
        let mut swap_writable = vec![false; swap_keys.len()];
        swap_writable[1] = true;
        swap_writable[3] = true;
        swap_writable[4] = true;
        swap_writable[5] = true;
        let swap_init_data = vec![vec![0u8; 0]; swap_keys.len()];

        let mut swap_extra = encode_referral_tree();
        swap_extra.extend_from_slice(&encode_sqrt_price_band(1u128 << 64));
        swap_extra.extend_from_slice(&encode_assert_min_ev(999_000));
        let swap_req = SwapRequest {
            trade: trade_request(TradeMode::ExactIn, 0, 1, AMOUNT, swap_extra.clone()),
            amount_sent: AMOUNT,
            min_amount_out: 999_000,
        };
        let swap_data = psi::instruction_data(psi::discriminator::SWAP, &swap_req);
        let (swap_res, swap_out) = run_instruction(
            &swap_keys,
            &swap_owners,
            &swap_signers,
            &swap_writable,
            &[vec![0u8; 0], state_bytes.clone()]
                .into_iter()
                .chain(swap_init_data.iter().skip(2).cloned())
                .collect::<Vec<_>>(),
            &program_id,
            &swap_data,
        );
        assert_eq!(swap_res, Ok(()));
        let state_after = decode_state(&swap_out[1]);
        assert_eq!(state_after.swap_count, 1);
        assert_eq!(state_after.total_in, AMOUNT);
        assert_eq!(state_after.total_out, 999_000);
        assert_eq!(state_after.total_rake, 1_000);
        assert_eq!(state_after.class_routed_totals, vec![899_100, 99_900]);
        assert_eq!(state_after.total_referral_dust, 0);
        assert_eq!(state_after.total_referral_paid, 1_000);
        assert_eq!(state_after.total_out + state_after.total_rake, state_after.total_in);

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
        let fail_min_data = psi::instruction_data(psi::discriminator::SWAP, &fail_min_req);
        let (fail_min_res, fail_min_out) = run_instruction(
            &swap_keys,
            &swap_owners,
            &swap_signers,
            &swap_writable,
            &[vec![0u8; 0], state_after_bytes(&state_after)]
                .into_iter()
                .chain(swap_init_data.iter().skip(2).cloned())
                .collect::<Vec<_>>(),
            &program_id,
            &fail_min_data,
        );
        assert_eq!(error_code(fail_min_res), Some(8211));
        assert_eq!(fail_min_out[1], state_after_bytes(&state_after));

        let slip_req = SwapRequest {
            trade: trade_request(TradeMode::ExactIn, 0, 1, AMOUNT, Vec::new()),
            amount_sent: AMOUNT,
            min_amount_out: 999_001,
        };
        let slip_data = psi::instruction_data(psi::discriminator::SWAP, &slip_req);
        let (slip_res, _) = run_instruction(
            &swap_keys,
            &swap_owners,
            &swap_signers,
            &swap_writable,
            &[vec![0u8; 0], state_after_bytes(&state_after)]
                .into_iter()
                .chain(swap_init_data.iter().skip(2).cloned())
                .collect::<Vec<_>>(),
            &program_id,
            &slip_data,
        );
        assert_eq!(error_code(slip_res), Some(8217));

        let mut bad_signers = swap_signers.clone();
        bad_signers[0] = false;
        let (bad_signer_res, _) = run_instruction(
            &swap_keys,
            &swap_owners,
            &bad_signers,
            &swap_writable,
            &[vec![0u8; 0], state_after_bytes(&state_after)]
                .into_iter()
                .chain(swap_init_data.iter().skip(2).cloned())
                .collect::<Vec<_>>(),
            &program_id,
            &swap_data,
        );
        assert_eq!(error_code(bad_signer_res), Some(8203));

        let mut bad_keys = swap_keys.clone();
        bad_keys[10] = Pubkey::new_from_array([99u8; 32]);
        let (bad_cascade_res, _) = run_instruction(
            &bad_keys,
            &swap_owners,
            &swap_signers,
            &swap_writable,
            &[vec![0u8; 0], state_after_bytes(&state_after)]
                .into_iter()
                .chain(swap_init_data.iter().skip(2).cloned())
                .collect::<Vec<_>>(),
            &program_id,
            &swap_data,
        );
        assert_eq!(error_code(bad_cascade_res), Some(8209));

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

    fn state_after_bytes(state: &SnedsMarketState) -> Vec<u8> {
        borsh::to_vec(state).expect("state encodes")
    }

    fn decode_state(bytes: &[u8]) -> SnedsMarketState {
        let mut slice = bytes;
        SnedsMarketState::deserialize(&mut slice).expect("state decodes")
    }
}
