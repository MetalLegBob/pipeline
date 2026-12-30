// SPDX-License-Identifier: Apache-2.0
//! On-chain state, initialization policy, and PDA derivation for `strategy-orca`.

use borsh::{BorshDeserialize, BorshSerialize};
use sha2::{Digest, Sha256};

use crate::constants::{
    CANONICAL_WHIRLPOOL_PROGRAM_ID, MARKET_SEED, MAX_FEE_RATE, MAX_PROTOCOL_FEE_RATE,
    ORCA_MARKET_DISCRIMINATOR,
};
use crate::error::OrcaStrategyError;

/// Operating mode for an adapter market.
#[derive(BorshSerialize, BorshDeserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[borsh(use_discriminant = true)]
#[repr(u8)]
pub enum AdapterMode {
    /// Wraps an existing pool owned by canonical Orca Whirlpools
    /// (`whirLbMiicVdio4qvUfM5KAg6Ct8VwpYzGff3uctyCc`).
    /// `expected_config` may be `None` (any config on the canonical program)
    /// or `Some(cfg)` (pinned to that canonical config).
    Canonical = 0,
    /// Strictly pins `pool.whirlpools_config == policy.expected_config` and
    /// verifies every configured authority, fee-rate, tick-spacing, reward,
    /// and optional access-guard constraint.
    /// Allows either the canonical Orca program ID or a dedicated custom
    /// Whirlpool-layout program ID controlled by `stacc`.
    PinnedConfig = 1,
}

/// Pinning policy enforced in `PinnedConfig` mode (and optional config pin in `Canonical`).
#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct ConfigPolicy {
    /// Required `whirlpool.whirlpools_config` pubkey.
    pub expected_config: [u8; 32],
    /// Required owner program ID of the `Whirlpool` and `TickArray` accounts.
    pub expected_whirlpool_program: [u8; 32],
    /// Optional required `config.fee_authority`.
    pub expected_fee_authority: Option<[u8; 32]>,
    /// Optional required `config.collect_protocol_fees_authority`.
    pub expected_protocol_fee_authority: Option<[u8; 32]>,
    /// Optional required `config.reward_emissions_super_authority`.
    pub expected_reward_super_authority: Option<[u8; 32]>,
    /// Optional required `whirlpool.reward_infos[0].extension` authority.
    pub expected_reward_authority: Option<[u8; 32]>,
    /// Inclusive lower bound on `whirlpool.tick_spacing` (must be >= 1).
    pub min_tick_spacing: u16,
    /// Inclusive upper bound on `whirlpool.tick_spacing` (must be >= `min_tick_spacing`).
    pub max_tick_spacing: u16,
    /// Upper bound on `whirlpool.fee_rate` (hundredths of a bp, max 60_000).
    pub max_fee_rate: u16,
    /// Upper bound on `whirlpool.protocol_fee_rate` (bps of fee, max 2_500).
    pub max_protocol_fee_rate: u16,
    /// Optional guard account pinned on every swap (`key == access_guard` and
    /// non-empty initialized data). Note: Pipeline forwards remaining accounts
    /// without signer privileges, so this is NOT a cryptographic signer check
    /// or external-schema allowlist check without adding explicit deserialization.
    pub access_guard: Option<[u8; 32]>,
}

impl ConfigPolicy {
    pub fn canonical_unpinned() -> Self {
        Self {
            expected_config: [0u8; 32],
            expected_whirlpool_program: CANONICAL_WHIRLPOOL_PROGRAM_ID,
            expected_fee_authority: None,
            expected_protocol_fee_authority: None,
            expected_reward_super_authority: None,
            expected_reward_authority: None,
            min_tick_spacing: 1,
            max_tick_spacing: u16::MAX,
            max_fee_rate: MAX_FEE_RATE,
            max_protocol_fee_rate: MAX_PROTOCOL_FEE_RATE,
            access_guard: None,
        }
    }

    pub fn validate(&self, mode: AdapterMode) -> Result<(), OrcaStrategyError> {
        if self.min_tick_spacing == 0 || self.min_tick_spacing > self.max_tick_spacing {
            return Err(OrcaStrategyError::TickSpacingOutOfBounds);
        }
        if self.max_fee_rate > MAX_FEE_RATE {
            return Err(OrcaStrategyError::FeeRateOutOfBounds);
        }
        if self.max_protocol_fee_rate > MAX_PROTOCOL_FEE_RATE {
            return Err(OrcaStrategyError::ProtocolFeeRateOutOfBounds);
        }
        match mode {
            AdapterMode::Canonical => {
                if self.expected_whirlpool_program != CANONICAL_WHIRLPOOL_PROGRAM_ID {
                    return Err(OrcaStrategyError::CanonicalProgramMismatch);
                }
            }
            AdapterMode::PinnedConfig => {
                if self.expected_config == [0u8; 32] {
                    return Err(OrcaStrategyError::ConfigMismatch);
                }
                if self.expected_whirlpool_program == [0u8; 32] {
                    return Err(OrcaStrategyError::WrongProgramOwner);
                }
            }
        }
        Ok(())
    }

    /// Returns a deterministic SHA-256 digest of the policy for PDA separation,
    /// preventing a market with weaker bounds from squatting a stricter market's address.
    pub fn digest(&self) -> [u8; 32] {
        let bytes = borsh::to_vec(self).expect("serializing ConfigPolicy to Vec cannot fail");
        let hash = Sha256::digest(&bytes);
        let mut out = [0u8; 32];
        out.copy_from_slice(&hash);
        out
    }

    /// Returns `true` if `expected_config` pinning is active.
    pub fn pins_config(&self, mode: AdapterMode) -> bool {
        mode == AdapterMode::PinnedConfig || self.expected_config != [0u8; 32]
    }
}

/// Borsh-encoded `data` argument passed to `pipeline_init_market`.
#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct InitParams {
    pub mode: AdapterMode,
    pub policy: ConfigPolicy,
}

impl InitParams {
    pub fn decode(data: &[u8]) -> Result<Self, OrcaStrategyError> {
        let params = Self::try_from_slice(data).map_err(|_| OrcaStrategyError::BadInitData)?;
        params.policy.validate(params.mode)?;
        Ok(params)
    }

    /// Derives the 4-seed prefix (without bump) for `OrcaMarketState`.
    /// Note: all seeds are <= 32 bytes (`b"orca-market"`, 32B pool, 1B mode, 32B policy digest).
    pub fn policy_digest(&self) -> [u8; 32] {
        self.policy.digest()
    }
}

/// Optional Borsh-encoded payload in `TradeRequest.extra`.
/// Empty `extra` means `sqrt_price_limit = 0` (no explicit limit).
#[derive(BorshSerialize, BorshDeserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OrcaSwapExtra {
    pub sqrt_price_limit: u128,
}

impl OrcaSwapExtra {
    pub fn decode(extra: &[u8]) -> Result<Self, OrcaStrategyError> {
        if extra.is_empty() {
            return Ok(Self::default());
        }
        Self::try_from_slice(extra).map_err(|_| OrcaStrategyError::BadTradeRequest)
    }
}

/// Persistent adapter state stored at `OrcaMarketState` PDA.
#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct OrcaMarketState {
    pub mode: AdapterMode,
    pub whirlpool: [u8; 32],
    pub whirlpool_program: [u8; 32],
    pub whirlpools_config: [u8; 32],
    pub mint_a: [u8; 32],
    pub mint_b: [u8; 32],
    pub orca_vault_a: [u8; 32],
    pub orca_vault_b: [u8; 32],
    pub adapter_vault_a: [u8; 32],
    pub adapter_vault_b: [u8; 32],
    pub token_program_a: [u8; 32],
    pub token_program_b: [u8; 32],
    pub tick_spacing: u16,
    pub fee_tier_index: u16,
    pub market_signer: [u8; 32],
    /// Donation/pre-deposit balances ignored by `credited_input`.
    pub dust_a: u64,
    pub dust_b: u64,
    pub policy: ConfigPolicy,
    pub policy_digest: [u8; 32],
    pub bump: u8,
}

impl OrcaMarketState {
    /// Upper-bound serialized size including 8-byte discriminator.
    pub const MAX_LEN: usize = 8 + 1024;

    pub fn serialize_with_discriminator(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + 600);
        out.extend_from_slice(&ORCA_MARKET_DISCRIMINATOR);
        self.serialize(&mut out)
            .expect("serializing OrcaMarketState to Vec cannot fail");
        out
    }

    pub fn deserialize_with_discriminator(data: &[u8]) -> Result<Self, OrcaStrategyError> {
        let rest = data
            .strip_prefix(&ORCA_MARKET_DISCRIMINATOR)
            .ok_or(OrcaStrategyError::InvalidMarketDiscriminator)?;
        let mut slice = rest;
        let state = Self::deserialize(&mut slice)
            .map_err(|_| OrcaStrategyError::InvalidMarketDiscriminator)?;
        state.policy.validate(state.mode)?;
        Ok(state)
    }

    pub fn side_for_indices(
        &self,
        input_index: u8,
        output_index: u8,
    ) -> Result<bool, OrcaStrategyError> {
        match (input_index, output_index) {
            (0, 1) => Ok(true),  // a_to_b
            (1, 0) => Ok(false), // b_to_a
            _ => Err(OrcaStrategyError::BadTradeRequest),
        }
    }

    pub fn requires_config_account(&self) -> bool {
        self.policy.pins_config(self.mode)
    }

    pub fn market_seeds<'a>(&'a self, bump: &'a [u8; 1]) -> [&'a [u8]; 5] {
        [
            MARKET_SEED,
            &self.whirlpool,
            match self.mode {
                AdapterMode::Canonical => &[0u8],
                AdapterMode::PinnedConfig => &[1u8],
            },
            &self.policy_digest,
            bump,
        ]
    }
}

/// Returns the mode seed byte slice (`&[0]` or `&[1]`).
pub const fn mode_seed_byte(mode: AdapterMode) -> u8 {
    mode as u8
}

/// Helper to build exact PDA seeds (without bump) for `OrcaMarketState`.
pub fn market_pda_seeds<'a>(
    whirlpool: &'a [u8; 32],
    mode_byte: &'a [u8; 1],
    policy_digest: &'a [u8; 32],
) -> [&'a [u8]; 4] {
    [MARKET_SEED, whirlpool, mode_byte, policy_digest]
}

/// Computes `sha256("account:OrcaMarketState")[..8]` for verification tests.
pub fn compute_market_discriminator() -> [u8; 8] {
    let hash = Sha256::digest(b"account:OrcaMarketState");
    let mut out = [0u8; 8];
    out.copy_from_slice(&hash[..8]);
    out
}
