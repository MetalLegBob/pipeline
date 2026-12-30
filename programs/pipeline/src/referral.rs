//! Infinite recursive geometric referral fee engine and tiered, route-capped fee schedule.
//!
//! Licensed under the Business Source License 1.1 in `programs/pipeline/LICENSE`.
//! Converts to GPL-2.0-or-later on 2028-11-08.
//!
//! Design properties:
//! - Pure trading-fee revenue sharing: zero buy-ins, zero entry fees, zero minting.
//! - Tiered, route-capped swap fees (0, 1, 2, 5, up to 25 bps legacy max) charged once
//!   per route by default (or cumulatively capped at `route_fee_cap_bps <= 25`), so
//!   multi-hop routes never stack `k * 25 bps` on LST/stable/aggregator flow.
//! - Permanent wallet-bound `ReferralNode` PDAs (`["referral", authority]`) with optional
//!   opt-in cooldown rebinding. Every edge enforces strict monotonic `bind_seq`
//!   (`parent.bind_seq < child.bind_seq`), non-decreasing `bind_slot`, and a bounded
//!   ancestor walk, making cycles mathematically impossible at arbitrary tree depth.
//! - Strategy-market creator `parent` pointer (`StrategyReferral` PDA) places market
//!   creators inside the exact same cycle-proof tree.
//! - Deferred accrual (`O(1)` hop credit into `pending_upstream`, permissionless
//!   `crank_distribute`, owner-signed pull `claim`) supports arbitrary infinite tree
//!   depth without exceeding Solana compute limits.
//! - Optional immediate shallow-depth split (depth cap `<= 8`) shares the exact same
//!   integer conservation math (`sum(payouts) + residual == fee`, zero stuck dust).

use anchor_lang::prelude::*;
use anchor_lang::solana_program::program::set_return_data;

use crate::token::{self, associated_token_address};
use crate::{Market, PipelineError, SwapResult};

// ---------------------------------------------------------------------------------------
// Pure mathematical & invariant engine (zero Anchor / Solana SDK dependencies)
// ---------------------------------------------------------------------------------------

pub mod engine {
    pub const BPS_DENOMINATOR: u64 = 10_000;
    pub const BPS_DENOMINATOR_U128: u128 = 10_000;

    /// Legacy flat maximum protocol fee per route (0.25%).
    pub const LEGACY_MAX_FEE_BPS: u16 = 25;
    /// Fee tier for aggregator/frontend passthrough when integrator fee is non-zero.
    pub const FEE_TIER_PASSTHROUGH_BPS: u16 = 0;
    /// Fee tier for tight LST / stable pools (0.01%).
    pub const FEE_TIER_LST_STABLE_BPS: u16 = 1;
    /// Fee tier for deeper stable / LST pools (0.02%).
    pub const FEE_TIER_TIGHT_STABLE_BPS: u16 = 2;
    /// Default fee tier for standard AMM pools (0.05%).
    pub const FEE_TIER_STANDARD_AMM_BPS: u16 = 5;
    /// Opt-in maximum legacy fee tier (0.25%).
    pub const FEE_TIER_LEGACY_MAX_BPS: u16 = 25;

    /// Default geometric split ratio: 50% (r = 1/2).
    pub const DEFAULT_RATIO_BPS: u16 = 5_000;
    /// Lower bound on geometric split ratio (10%) to keep dust threshold tiny (<= 9 units).
    pub const MIN_RATIO_BPS: u16 = 1_000;
    /// Upper bound on geometric split ratio (75%, strictly below 10,000 bps).
    pub const MAX_RATIO_BPS: u16 = 7_500;

    /// Maximum fraction of a referred swap fee allocated to the strategy-market creator
    /// tree when both trader referrer and market creator are set (default 0 = single tree).
    pub const MAX_CREATOR_SHARE_BPS: u16 = 5_000;

    /// Hard depth cap for optional inline immediate geometric splits.
    pub const MAX_INLINE_DEPTH: usize = 8;
    /// Maximum crank hops processed per `crank_referral_distribute` instruction.
    pub const MAX_CRANK_HOPS: usize = 8;
    /// Guard cap on ancestor-chain verification walk during bind/rebind.
    /// Combined with strict `parent.bind_seq < child.bind_seq`, deeper trees (> 64)
    /// remain provably cycle-free without an artificial depth limit.
    pub const MAX_ANCESTOR_WALK: usize = 64;

    /// Default cooldown when a user explicitly opts in to rebinding (~2 days at 400ms/slot).
    pub const DEFAULT_REBIND_COOLDOWN_SLOTS: u64 = 432_000;

    /// Default `SlotReferenceFee` dual-ratchet parameters.
    pub const DEFAULT_FAST_FREE_REFERENCES: u32 = 2;
    pub const DEFAULT_FAST_REPEAT_THRESHOLD: u32 = 3;
    pub const DEFAULT_FAST_FLOOR_BPS: u16 = 1;
    pub const DEFAULT_SLOW_FREE_REFERENCES: u32 = 16;
    pub const DEFAULT_SLOW_FLOOR_BPS: u16 = 1;
    pub const DEFAULT_SLOW_WINDOW_SLOTS: u64 = 150;
    /// Sub-unit precision for slow-ratchet hits so 1 swap/slot accumulates smoothly
    /// before decaying to 0 at `dt >= slow_window_slots`.
    pub const SLOW_HIT_SCALE: u64 = 1_000;
    pub const DEFAULT_MIN_REFERENCE_AMOUNT: u64 = 1_000;

    /// Sentinel indicating a root node with no parent.
    pub const NO_PARENT: [u8; 32] = [0u8; 32];

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum RouteChargeMode {
        /// Charge the resolved fee tier once per route (hop 0 only; default).
        OncePerRoute = 0,
        /// Charge each hop's tier while clamping total bps to `route_fee_cap_bps`.
        CappedCumulative = 1,
    }

    impl RouteChargeMode {
        pub fn from_u8(v: u8) -> Result<Self, EngineError> {
            match v {
                0 => Ok(Self::OncePerRoute),
                1 => Ok(Self::CappedCumulative),
                _ => Err(EngineError::InvalidChargeMode),
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum DustRecipient {
        Treasury = 0,
        StrategyClaim = 1,
    }

    impl DustRecipient {
        pub fn from_u8(v: u8) -> Result<Self, EngineError> {
            match v {
                0 => Ok(Self::Treasury),
                1 => Ok(Self::StrategyClaim),
                _ => Err(EngineError::InvalidDustRecipient),
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum SpillMode {
        /// Flush any remainder after the inline prefix directly to dust/residual.
        FlushToDust = 0,
        /// Park any non-dust remainder at the boundary ancestor for deferred cranking.
        DeferAtBoundary = 1,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum EngineError {
        SelfReferral,
        InvalidAuthority,
        BindSeqNotMonotonic,
        BindSlotOrderViolation,
        CycleDetected,
        BrokenAncestorLink,
        AncestorWalkExceeded,
        RebindDisabled,
        RebindCooldownActive,
        InvalidRatioBps,
        InvalidFeeBps,
        InvalidRouteCap,
        InvalidCreatorShareBps,
        InvalidChargeMode,
        InvalidDustRecipient,
        InvalidInlineDepth,
        InlineDepthExceeded,
        WrongParent,
        MissingParent,
        WrongMint,
        WrongOwner,
        UnauthorizedClaim,
        InsufficientClaimable,
        ArithmeticOverflow,
        Paused,
        InsufficientOutput,
        SpendLimitExceeded,
        OutputWithoutInput,
        NothingSwapped,
        InvalidRatchetConfig,
    }

    /// Dual-ratchet dynamic fee configuration (`up/hit, down/time`).
    /// Inspired by slot-reference ordinal congestion pricing and quiet-side actor scoping.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct SlotReferenceFeeConfig {
        pub base_bps: u16,
        pub cap_bps: u16,
        pub min_reference_amount: u64,
        pub fast_free_references: u32,
        pub fast_repeat_threshold: u32,
        pub fast_floor_bps: u16,
        /// Hits decayed per elapsed slot (`u32::MAX` resets fast counter on any new slot).
        pub fast_decay_per_slot: u32,
        pub slow_free_references: u32,
        pub slow_floor_bps: u16,
        /// Sliding decay window for per-actor slow ratchet (must be >= 1).
        pub slow_window_slots: u64,
    }

    impl Default for SlotReferenceFeeConfig {
        fn default() -> Self {
            Self {
                base_bps: FEE_TIER_LST_STABLE_BPS,
                cap_bps: LEGACY_MAX_FEE_BPS,
                min_reference_amount: DEFAULT_MIN_REFERENCE_AMOUNT,
                fast_free_references: DEFAULT_FAST_FREE_REFERENCES,
                fast_repeat_threshold: DEFAULT_FAST_REPEAT_THRESHOLD,
                fast_floor_bps: DEFAULT_FAST_FLOOR_BPS,
                fast_decay_per_slot: u32::MAX,
                slow_free_references: DEFAULT_SLOW_FREE_REFERENCES,
                slow_floor_bps: DEFAULT_SLOW_FLOOR_BPS,
                slow_window_slots: DEFAULT_SLOW_WINDOW_SLOTS,
            }
        }
    }

    impl SlotReferenceFeeConfig {
        pub fn validate(&self) -> Result<(), EngineError> {
            if self.cap_bps > LEGACY_MAX_FEE_BPS || self.base_bps > self.cap_bps {
                return Err(EngineError::InvalidRatchetConfig);
            }
            if self.fast_repeat_threshold < 2 {
                return Err(EngineError::InvalidRatchetConfig);
            }
            if self.fast_decay_per_slot == 0 || self.slow_window_slots == 0 {
                return Err(EngineError::InvalidRatchetConfig);
            }
            if self.fast_floor_bps > LEGACY_MAX_FEE_BPS || self.slow_floor_bps > LEGACY_MAX_FEE_BPS
            {
                return Err(EngineError::InvalidRatchetConfig);
            }
            Ok(())
        }
    }

    /// Global fast per-slot ratchet state stored on market/config state.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct FastRatchetState {
        pub last_slot: u64,
        pub slot_hits: u32,
    }

    /// Quiet-side per-actor ratchet state keyed strictly by trader wallet PDA.
    /// Never stored on pool vaults so innocent traders behind a busy pool stay immune.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct ActorRatchetState {
        pub last_slot: u64,
        pub slot_hits: u32,
        /// Scaled by `SLOW_HIT_SCALE` (1_000 = 1.0 hit).
        pub slow_hits: u64,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct SlotFeeEvaluation {
        pub fee_bps: u16,
        pub fast_bps: u16,
        pub slow_bps: u16,
        pub is_dust: bool,
        pub is_repeat_actor: bool,
    }

    /// Decays fast global slot hits downward as elapsed slots `dt` grow.
    pub fn decay_fast_hits(state: &FastRatchetState, slot: u64, decay_per_slot: u32) -> u32 {
        let dt = slot.saturating_sub(state.last_slot);
        if dt == 0 {
            return state.slot_hits;
        }
        if decay_per_slot == u32::MAX {
            return 0;
        }
        let drop = (dt as u128).saturating_mul(decay_per_slot as u128);
        let drop_u32 = u32::try_from(drop).unwrap_or(u32::MAX);
        state.slot_hits.saturating_sub(drop_u32)
    }

    /// Decays per-actor scaled slow hits monotonically over `window_slots`:
    /// `floor(slow_hits * (window_slots - dt) / window_slots)` for `dt < window_slots`, else 0.
    pub fn decay_slow_hits(state: &ActorRatchetState, slot: u64, window_slots: u64) -> u64 {
        if window_slots == 0 {
            return 0;
        }
        let dt = slot.saturating_sub(state.last_slot);
        if dt == 0 {
            return state.slow_hits;
        }
        if dt >= window_slots {
            return 0;
        }
        let rem_w = (window_slots - dt) as u128;
        ((state.slow_hits as u128 * rem_w) / (window_slots as u128)) as u64
    }

    fn quadratic_ratchet_bps(
        base_bps: u16,
        cap_bps: u16,
        floor_bps: u16,
        hits: u32,
        free_refs: u32,
    ) -> u16 {
        let n = hits.saturating_sub(free_refs) as u128;
        let sq = n.saturating_mul(n);
        let raw = (base_bps as u128).saturating_add((floor_bps as u128).saturating_mul(sq));
        raw.min(cap_bps as u128).max(base_bps as u128) as u16
    }

    /// Evaluates and optionally advances the `SlotReferenceFee` dual ratchet (`up/hit, down/time`).
    ///
    /// Guarantees:
    /// - Bounded in `[base_bps, cap_bps]` (or `0` when innocent bystander uses integrator passthrough).
    /// - Bystander immunity: fast surge is charged only when `actor_slot_hits >= fast_repeat_threshold`.
    /// - Dust immunity: swaps with `amount < min_reference_amount` never mutate any counter or slot.
    /// - Anti-bypass: repeat/elevated actors (`combined > base_bps`) cannot dodge the ratchet via
    ///   `passthrough_on_integrator`.
    pub fn evaluate_and_update_slot_fee(
        cfg: &SlotReferenceFeeConfig,
        fast: &mut FastRatchetState,
        actor: &mut ActorRatchetState,
        slot: u64,
        amount: u64,
        passthrough_on_integrator: bool,
        integrator_fee_bps: u16,
    ) -> Result<SlotFeeEvaluation, EngineError> {
        cfg.validate()?;
        let is_dust = amount < cfg.min_reference_amount;
        let decayed_fast = decay_fast_hits(fast, slot, cfg.fast_decay_per_slot);
        let decayed_actor_slot = if slot > actor.last_slot {
            0
        } else {
            actor.slot_hits
        };
        let decayed_slow = decay_slow_hits(actor, slot, cfg.slow_window_slots);

        let (eff_fast_hits, eff_actor_slot_hits, eff_slow_hits) = if is_dust {
            (decayed_fast, decayed_actor_slot, decayed_slow)
        } else {
            (
                decayed_fast.saturating_add(1),
                decayed_actor_slot.saturating_add(1),
                decayed_slow.saturating_add(SLOW_HIT_SCALE),
            )
        };

        let is_repeat_actor = eff_actor_slot_hits >= cfg.fast_repeat_threshold;
        let raw_fast_bps = quadratic_ratchet_bps(
            cfg.base_bps,
            cfg.cap_bps,
            cfg.fast_floor_bps,
            eff_fast_hits,
            cfg.fast_free_references,
        );
        let fast_bps = if is_repeat_actor {
            raw_fast_bps
        } else {
            cfg.base_bps
        };
        let eff_slow_whole = u32::try_from(eff_slow_hits / SLOW_HIT_SCALE).unwrap_or(u32::MAX);
        let slow_bps = quadratic_ratchet_bps(
            cfg.base_bps,
            cfg.cap_bps,
            cfg.slow_floor_bps,
            eff_slow_whole,
            cfg.slow_free_references,
        );

        let combined = fast_bps.max(slow_bps).clamp(cfg.base_bps, cfg.cap_bps);
        let fee_bps =
            if passthrough_on_integrator && integrator_fee_bps > 0 && combined == cfg.base_bps {
                FEE_TIER_PASSTHROUGH_BPS
            } else {
                combined
            };

        // Dust swaps never advance any counter or timestamp.
        if !is_dust {
            fast.last_slot = fast.last_slot.max(slot);
            fast.slot_hits = eff_fast_hits;
            actor.last_slot = actor.last_slot.max(slot);
            actor.slot_hits = eff_actor_slot_hits;
            actor.slow_hits = eff_slow_hits;
        }

        Ok(SlotFeeEvaluation {
            fee_bps,
            fast_bps,
            slow_bps,
            is_dust,
            is_repeat_actor,
        })
    }

    /// Global fee-tier policy for tiered swaps and route-capped multi-hop routes.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct FeeTierConfig {
        pub default_fee_bps: u16,
        pub route_fee_cap_bps: u16,
        pub charge_mode: RouteChargeMode,
        pub passthrough_on_integrator: bool,
    }

    impl Default for FeeTierConfig {
        fn default() -> Self {
            Self {
                default_fee_bps: FEE_TIER_STANDARD_AMM_BPS,
                route_fee_cap_bps: LEGACY_MAX_FEE_BPS,
                charge_mode: RouteChargeMode::OncePerRoute,
                passthrough_on_integrator: true,
            }
        }
    }

    impl FeeTierConfig {
        pub fn validate(&self) -> Result<(), EngineError> {
            if self.route_fee_cap_bps > LEGACY_MAX_FEE_BPS {
                return Err(EngineError::InvalidRouteCap);
            }
            if self.default_fee_bps > LEGACY_MAX_FEE_BPS {
                return Err(EngineError::InvalidFeeBps);
            }
            if self.default_fee_bps > self.route_fee_cap_bps {
                return Err(EngineError::InvalidFeeBps);
            }
            Ok(())
        }
    }

    /// Exact `ceil(amount * bps / 10_000)` using checked `u128` arithmetic.
    pub fn ceil_bps(amount: u64, bps: u16) -> Result<u64, EngineError> {
        if amount == 0 || bps == 0 {
            return Ok(0);
        }
        let num = (amount as u128)
            .checked_mul(bps as u128)
            .ok_or(EngineError::ArithmeticOverflow)?;
        let q = num.div_ceil(BPS_DENOMINATOR_U128);
        u64::try_from(q).map_err(|_| EngineError::ArithmeticOverflow)
    }

    /// Exact `floor(amount * bps / 10_000)` using checked `u128` arithmetic.
    pub fn floor_bps(amount: u64, bps: u16) -> Result<u64, EngineError> {
        if amount == 0 || bps == 0 {
            return Ok(0);
        }
        let num = (amount as u128)
            .checked_mul(bps as u128)
            .ok_or(EngineError::ArithmeticOverflow)?;
        let q = num / BPS_DENOMINATOR_U128;
        u64::try_from(q).map_err(|_| EngineError::ArithmeticOverflow)
    }

    /// Resolves the effective protocol fee in bps for a hop or route.
    /// Returns 0 bps when `passthrough_on_integrator` is enabled and the frontend/integrator
    /// supplies its own non-zero fee.
    pub fn resolve_effective_fee_bps(
        cfg: &FeeTierConfig,
        strategy_fee_bps: Option<u16>,
        integrator_fee_bps: u16,
    ) -> Result<u16, EngineError> {
        cfg.validate()?;
        if let Some(s) = strategy_fee_bps {
            if s > LEGACY_MAX_FEE_BPS {
                return Err(EngineError::InvalidFeeBps);
            }
        }
        if cfg.passthrough_on_integrator && integrator_fee_bps > 0 {
            return Ok(FEE_TIER_PASSTHROUGH_BPS);
        }
        let chosen = strategy_fee_bps.unwrap_or(cfg.default_fee_bps);
        Ok(chosen.min(cfg.route_fee_cap_bps))
    }

    /// Tracks protocol fee consumption across a multi-hop route so cumulative fees never
    /// stack above `route_fee_cap_bps` (or once-per-route when configured).
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct RouteFeeTracker {
        pub cfg: FeeTierConfig,
        pub integrator_fee_bps: u16,
        pub bps_used: u16,
        pub hops_seen: u8,
        pub cap_token_budget: Option<u64>,
        pub total_fee_charged: u64,
    }

    impl RouteFeeTracker {
        pub fn new(
            cfg: FeeTierConfig,
            integrator_fee_bps: u16,
            route_base_amount: Option<u64>,
        ) -> Result<Self, EngineError> {
            cfg.validate()?;
            let cap_token_budget = match route_base_amount {
                Some(base) => Some(ceil_bps(base, cfg.route_fee_cap_bps)?),
                None => None,
            };
            Ok(Self {
                cfg,
                integrator_fee_bps,
                bps_used: 0,
                hops_seen: 0,
                cap_token_budget,
                total_fee_charged: 0,
            })
        }

        /// Returns the fee rate (bps) applicable to the next hop, updating `bps_used`.
        pub fn next_hop_bps(&mut self, strategy_fee_bps: Option<u16>) -> Result<u16, EngineError> {
            let resolved =
                resolve_effective_fee_bps(&self.cfg, strategy_fee_bps, self.integrator_fee_bps)?;
            let hop_bps = match self.cfg.charge_mode {
                RouteChargeMode::OncePerRoute => {
                    if self.hops_seen == 0 {
                        resolved
                    } else {
                        0
                    }
                }
                RouteChargeMode::CappedCumulative => {
                    let remaining = self.cfg.route_fee_cap_bps.saturating_sub(self.bps_used);
                    resolved.min(remaining)
                }
            };
            self.hops_seen = self.hops_seen.saturating_add(1);
            self.bps_used = self
                .bps_used
                .checked_add(hop_bps)
                .ok_or(EngineError::ArithmeticOverflow)?;
            if self.bps_used > self.cfg.route_fee_cap_bps {
                return Err(EngineError::InvalidRouteCap);
            }
            Ok(hop_bps)
        }

        /// Computes and records the exact token fee for the current hop (clamped by
        /// `cap_token_budget` when `enforce_token_cap` is true and fee mint matches base).
        pub fn record_hop_fee(
            &mut self,
            base_amount: u64,
            hop_bps: u16,
            enforce_token_cap: bool,
        ) -> Result<u64, EngineError> {
            let mut fee = ceil_bps(base_amount, hop_bps)?;
            if enforce_token_cap {
                if let Some(budget) = self.cap_token_budget {
                    let rem = budget.saturating_sub(self.total_fee_charged);
                    if fee > rem {
                        fee = rem;
                    }
                }
                self.total_fee_charged = self
                    .total_fee_charged
                    .checked_add(fee)
                    .ok_or(EngineError::ArithmeticOverflow)?;
            }
            Ok(fee)
        }
    }

    /// Settlement result for a tiered-fee swap (matches `psi::settlement` when `fee_bps == 25`).
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct TieredSettlement {
        pub trader_spent: u64,
        pub received: u64,
        pub vault_kept: u64,
        pub net_sent: u64,
        pub pipeline_fee: u64,
        pub integrator_fee: u64,
        pub kept: u64,
    }

    /// Computes exact settlement for any `pipeline_fee_bps <= LEGACY_MAX_FEE_BPS`,
    /// preserving the router's refusal order (`InsufficientOutput`, `SpendLimitExceeded`,
    /// `OutputWithoutInput`, `NothingSwapped`, `ArithmeticOverflow`).
    #[allow(clippy::too_many_arguments)]
    pub fn settle_with_fee_bps(
        input_before: u64,
        input_after: u64,
        output_before: u64,
        output_after: u64,
        vault_before: u64,
        vault_after: u64,
        amount_in: u64,
        min_amount_out: u64,
        pipeline_fee_bps: u16,
        integrator_fee_bps: u16,
        fee_on_output: bool,
        integrator_on_output: bool,
    ) -> Result<TieredSettlement, EngineError> {
        if pipeline_fee_bps > LEGACY_MAX_FEE_BPS {
            return Err(EngineError::InvalidFeeBps);
        }
        let trader_spent = input_before.saturating_sub(input_after);
        let received = output_after.saturating_sub(output_before);
        let vault_kept = vault_after.saturating_sub(vault_before);

        if trader_spent > amount_in {
            return Err(EngineError::SpendLimitExceeded);
        }
        let net_sent = trader_spent.max(vault_kept).min(amount_in);
        if net_sent == 0 {
            return Err(if received > 0 {
                EngineError::OutputWithoutInput
            } else {
                EngineError::NothingSwapped
            });
        }
        let pipeline_base = if fee_on_output { received } else { net_sent };
        let pipeline_fee = ceil_bps(pipeline_base, pipeline_fee_bps)?;
        let integrator_fee = if integrator_on_output {
            ceil_bps(received, integrator_fee_bps).map_err(|_| EngineError::InsufficientOutput)?
        } else {
            ceil_bps(net_sent, integrator_fee_bps)?
        };
        let mut kept = received;
        if fee_on_output {
            kept = kept
                .checked_sub(pipeline_fee)
                .ok_or(EngineError::InsufficientOutput)?;
        }
        if integrator_on_output {
            kept = kept
                .checked_sub(integrator_fee)
                .ok_or(EngineError::InsufficientOutput)?;
        }
        if kept < min_amount_out {
            return Err(EngineError::InsufficientOutput);
        }
        Ok(TieredSettlement {
            trader_spent,
            received,
            vault_kept,
            net_sent,
            pipeline_fee,
            integrator_fee,
            kept,
        })
    }

    /// Minimum gross arb spread (in bps) needed to clear a swap/route:
    /// `pool_fee_bps + router_fee_bps + slippage_bps + gas_bps`.
    pub fn arb_clearing_spread_bps(
        pool_fee_bps: u16,
        router_fee_bps: u16,
        slippage_bps: u16,
        gas_bps: u16,
    ) -> Result<u32, EngineError> {
        (pool_fee_bps as u32)
            .checked_add(router_fee_bps as u32)
            .and_then(|v| v.checked_add(slippage_bps as u32))
            .and_then(|v| v.checked_add(gas_bps as u32))
            .ok_or(EngineError::ArithmeticOverflow)
    }

    /// Validates geometric split ratio (`MIN_RATIO_BPS <= ratio_bps <= MAX_RATIO_BPS < 10_000`).
    pub fn validate_ratio_bps(ratio_bps: u16) -> Result<(), EngineError> {
        if !(MIN_RATIO_BPS..=MAX_RATIO_BPS).contains(&ratio_bps) {
            return Err(EngineError::InvalidRatioBps);
        }
        Ok(())
    }

    /// Validates referral config parameters.
    pub fn validate_config(
        ratio_bps: u16,
        default_fee_bps: u16,
        route_fee_cap_bps: u16,
        creator_share_bps: u16,
        inline_max_depth: u8,
        charge_mode: u8,
        dust_recipient: u8,
    ) -> Result<(), EngineError> {
        validate_ratio_bps(ratio_bps)?;
        let fee_cfg = FeeTierConfig {
            default_fee_bps,
            route_fee_cap_bps,
            charge_mode: RouteChargeMode::from_u8(charge_mode)?,
            passthrough_on_integrator: true,
        };
        fee_cfg.validate()?;
        if creator_share_bps > MAX_CREATOR_SHARE_BPS {
            return Err(EngineError::InvalidCreatorShareBps);
        }
        if inline_max_depth as usize > MAX_INLINE_DEPTH {
            return Err(EngineError::InvalidInlineDepth);
        }
        let _ = DustRecipient::from_u8(dust_recipient)?;
        Ok(())
    }

    /// Pure in-memory view of a `ReferralNode`.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct NodeState {
        pub authority: [u8; 32],
        pub parent: [u8; 32],
        pub bind_seq: u64,
        pub bind_slot: u64,
        pub depth: u32,
        pub rebind_cooldown_enabled: bool,
        pub rebind_cooldown_slots: u64,
        pub last_rebind_slot: u64,
    }

    /// Walks up to `MAX_ANCESTOR_WALK` supplied ancestors starting from `start`,
    /// rejecting self/target cycles, broken links, non-monotonic `bind_seq`, or
    /// backward `bind_slot` ordering.
    ///
    /// Note: if the tree is deeper than `MAX_ANCESTOR_WALK`, passing a valid prefix of
    /// length `MAX_ANCESTOR_WALK` is accepted because `start.bind_seq < child_seq` already
    /// mathematically guarantees no descendant of `child` can ever appear further up.
    pub fn verify_ancestor_prefix(
        child_authority: [u8; 32],
        child_seq: u64,
        start: &NodeState,
        ancestors: &[NodeState],
    ) -> Result<(), EngineError> {
        if start.authority == child_authority {
            return Err(EngineError::SelfReferral);
        }
        if start.bind_seq == 0 || start.bind_seq >= child_seq {
            return Err(EngineError::BindSeqNotMonotonic);
        }
        if ancestors.len() > MAX_ANCESTOR_WALK {
            return Err(EngineError::AncestorWalkExceeded);
        }
        let mut expected_authority = start.parent;
        let mut prev_seq = start.bind_seq;
        let mut prev_slot = start.bind_slot;
        for anc in ancestors {
            if expected_authority == NO_PARENT {
                return Err(EngineError::BrokenAncestorLink);
            }
            if anc.authority == child_authority {
                return Err(EngineError::CycleDetected);
            }
            if anc.authority != expected_authority {
                return Err(EngineError::BrokenAncestorLink);
            }
            if anc.bind_seq == 0 || anc.bind_seq >= prev_seq {
                return Err(EngineError::BindSeqNotMonotonic);
            }
            if anc.bind_slot > prev_slot {
                return Err(EngineError::BindSlotOrderViolation);
            }
            prev_seq = anc.bind_seq;
            prev_slot = anc.bind_slot;
            expected_authority = anc.parent;
        }
        Ok(())
    }

    /// Binds a brand-new `ReferralNode` and advances `next_bind_seq` monotonically.
    #[allow(clippy::too_many_arguments)]
    pub fn bind_new_node(
        next_bind_seq: &mut u64,
        authority: [u8; 32],
        parent: Option<&NodeState>,
        ancestors: &[NodeState],
        slot: u64,
        rebind_cooldown_enabled: bool,
        rebind_cooldown_slots: u64,
    ) -> Result<NodeState, EngineError> {
        if authority == NO_PARENT {
            return Err(EngineError::InvalidAuthority);
        }
        if *next_bind_seq == 0 {
            return Err(EngineError::BindSeqNotMonotonic);
        }
        let child_seq = *next_bind_seq;
        let new_next = child_seq
            .checked_add(1)
            .ok_or(EngineError::ArithmeticOverflow)?;
        let (parent_key, depth) = match parent {
            None => {
                if !ancestors.is_empty() {
                    return Err(EngineError::BrokenAncestorLink);
                }
                (NO_PARENT, 0u32)
            }
            Some(p) => {
                if p.bind_slot > slot {
                    return Err(EngineError::BindSlotOrderViolation);
                }
                verify_ancestor_prefix(authority, child_seq, p, ancestors)?;
                let d = p
                    .depth
                    .checked_add(1)
                    .ok_or(EngineError::ArithmeticOverflow)?;
                (p.authority, d)
            }
        };
        *next_bind_seq = new_next;
        Ok(NodeState {
            authority,
            parent: parent_key,
            bind_seq: child_seq,
            bind_slot: slot,
            depth,
            rebind_cooldown_enabled,
            rebind_cooldown_slots: if rebind_cooldown_enabled {
                rebind_cooldown_slots.max(1)
            } else {
                0
            },
            last_rebind_slot: slot,
        })
    }

    /// Rebinds an opt-in cooldown node while preserving `new_parent.bind_seq < node.bind_seq`.
    /// Because `node.bind_seq` never changes, all existing descendants remain strictly
    /// greater than `node.bind_seq`, so global acyclicity is preserved without rewriting
    /// any child node.
    pub fn rebind_node(
        node: &mut NodeState,
        new_parent: &NodeState,
        ancestors: &[NodeState],
        slot: u64,
    ) -> Result<(), EngineError> {
        if !node.rebind_cooldown_enabled {
            return Err(EngineError::RebindDisabled);
        }
        let ready_slot = node
            .last_rebind_slot
            .checked_add(node.rebind_cooldown_slots)
            .ok_or(EngineError::ArithmeticOverflow)?;
        if slot < ready_slot {
            return Err(EngineError::RebindCooldownActive);
        }
        verify_ancestor_prefix(node.authority, node.bind_seq, new_parent, ancestors)?;
        if new_parent.bind_slot > node.bind_slot {
            return Err(EngineError::BindSlotOrderViolation);
        }
        node.parent = new_parent.authority;
        node.last_rebind_slot = slot;
        // Cached advisory depth relative to the new parent.
        node.depth = new_parent
            .depth
            .checked_add(1)
            .ok_or(EngineError::ArithmeticOverflow)?;
        Ok(())
    }

    /// Splits a collected swap fee between the trader's referral tree, the strategy-market
    /// creator's referral tree, and direct treasury (when neither is bound).
    /// Exact conservation: `trader_slice + strategy_slice + treasury_slice == fee`.
    pub fn split_entry_fee(
        fee: u64,
        has_trader_parent: bool,
        has_strategy_creator: bool,
        creator_share_bps: u16,
    ) -> Result<(u64, u64, u64), EngineError> {
        if creator_share_bps > MAX_CREATOR_SHARE_BPS {
            return Err(EngineError::InvalidCreatorShareBps);
        }
        if fee == 0 {
            return Ok((0, 0, 0));
        }
        match (has_trader_parent, has_strategy_creator) {
            (true, true) => {
                let strategy_slice = floor_bps(fee, creator_share_bps)?;
                let trader_slice = fee - strategy_slice;
                Ok((trader_slice, strategy_slice, 0))
            }
            (true, false) => Ok((fee, 0, 0)),
            (false, true) => Ok((0, fee, 0)),
            (false, false) => Ok((0, 0, fee)),
        }
    }

    /// Result of an inline shallow-depth geometric split (`depth_count <= MAX_INLINE_DEPTH`).
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct GeometricResult {
        pub payouts: [u64; MAX_INLINE_DEPTH],
        pub levels_paid: u8,
        pub residual: u64,
        pub deferred_remaining: u64,
    }

    impl GeometricResult {
        pub fn total_accounted(&self) -> Result<u64, EngineError> {
            let mut sum = 0u64;
            for p in &self.payouts {
                sum = sum.checked_add(*p).ok_or(EngineError::ArithmeticOverflow)?;
            }
            sum.checked_add(self.residual)
                .and_then(|v| v.checked_add(self.deferred_remaining))
                .ok_or(EngineError::ArithmeticOverflow)
        }
    }

    /// Splits `fee` geometrically across up to `MAX_INLINE_DEPTH` levels:
    /// `payout[k] = floor(remaining * ratio_bps / 10_000)`.
    /// At default `ratio_bps = 5_000`, this is exact `floor(remaining / 2)`.
    /// If `earn == 0`, dust short-circuits immediately into `residual` (zero stuck dust).
    pub fn split_geometric_inline(
        fee: u64,
        depth_count: usize,
        ratio_bps: u16,
        spill_mode: SpillMode,
    ) -> Result<GeometricResult, EngineError> {
        validate_ratio_bps(ratio_bps)?;
        if depth_count > MAX_INLINE_DEPTH {
            return Err(EngineError::InlineDepthExceeded);
        }
        let mut payouts = [0u64; MAX_INLINE_DEPTH];
        let mut remaining = fee;
        let mut levels_paid = 0u8;
        let mut hit_dust = false;

        for slot in payouts.iter_mut().take(depth_count) {
            if remaining == 0 {
                break;
            }
            let earn = floor_bps(remaining, ratio_bps)?;
            if earn == 0 {
                hit_dust = true;
                break;
            }
            *slot = earn;
            remaining -= earn;
            levels_paid += 1;
        }

        let (residual, deferred_remaining) =
            if remaining == 0 || hit_dust || spill_mode == SpillMode::FlushToDust {
                (remaining, 0)
            } else {
                (0, remaining)
            };

        Ok(GeometricResult {
            payouts,
            levels_paid,
            residual,
            deferred_remaining,
        })
    }

    /// Pure in-memory view of a per-owner, per-mint `ReferralLedger`.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct LedgerState {
        pub owner: [u8; 32],
        pub mint: [u8; 32],
        pub claimable: u64,
        pub pending_upstream: u64,
        pub total_earned: u64,
        pub total_claimed: u64,
        pub total_forwarded: u64,
    }

    /// O(1) swap-time credit into `ledger.pending_upstream`.
    pub fn credit_pending(ledger: &mut LedgerState, amount: u64) -> Result<(), EngineError> {
        if amount == 0 {
            return Ok(());
        }
        ledger.pending_upstream = ledger
            .pending_upstream
            .checked_add(amount)
            .ok_or(EngineError::ArithmeticOverflow)?;
        Ok(())
    }

    /// O(1) direct credit into `ledger.claimable` (used for treasury/strategy dust sweeps).
    pub fn credit_claimable(ledger: &mut LedgerState, amount: u64) -> Result<(), EngineError> {
        if amount == 0 {
            return Ok(());
        }
        ledger.claimable = ledger
            .claimable
            .checked_add(amount)
            .ok_or(EngineError::ArithmeticOverflow)?;
        ledger.total_earned = ledger
            .total_earned
            .checked_add(amount)
            .ok_or(EngineError::ArithmeticOverflow)?;
        Ok(())
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct CrankStepOutcome {
        pub earned: u64,
        pub forwarded: u64,
        pub dust_swept: u64,
    }

    /// Executes one O(1) deferred geometric distribution step at `child_node`.
    /// Conservation: `earned + forwarded + dust_swept == initial pending_upstream`.
    pub fn crank_step(
        child_node: &NodeState,
        child_ledger: &mut LedgerState,
        parent: Option<(&NodeState, &mut LedgerState)>,
        dust_ledger: &mut LedgerState,
        ratio_bps: u16,
    ) -> Result<CrankStepOutcome, EngineError> {
        validate_ratio_bps(ratio_bps)?;
        if child_ledger.owner != child_node.authority {
            return Err(EngineError::WrongOwner);
        }
        if child_ledger.mint != dust_ledger.mint {
            return Err(EngineError::WrongMint);
        }
        let pending = child_ledger.pending_upstream;
        if pending == 0 {
            return Ok(CrankStepOutcome {
                earned: 0,
                forwarded: 0,
                dust_swept: 0,
            });
        }

        let earn = floor_bps(pending, ratio_bps)?;
        if earn == 0 {
            // Dust short-circuit: never propagate indivisible dust up an infinite chain.
            child_ledger.pending_upstream = 0;
            child_ledger.total_forwarded = child_ledger
                .total_forwarded
                .checked_add(pending)
                .ok_or(EngineError::ArithmeticOverflow)?;
            credit_claimable(dust_ledger, pending)?;
            return Ok(CrankStepOutcome {
                earned: 0,
                forwarded: 0,
                dust_swept: pending,
            });
        }

        let rem = pending - earn;
        child_ledger.pending_upstream = 0;
        credit_claimable(child_ledger, earn)?;

        if child_node.parent == NO_PARENT {
            child_ledger.total_forwarded = child_ledger
                .total_forwarded
                .checked_add(rem)
                .ok_or(EngineError::ArithmeticOverflow)?;
            credit_claimable(dust_ledger, rem)?;
            Ok(CrankStepOutcome {
                earned: earn,
                forwarded: 0,
                dust_swept: rem,
            })
        } else {
            let (parent_node, parent_ledger) = parent.ok_or(EngineError::MissingParent)?;
            if parent_node.authority != child_node.parent {
                return Err(EngineError::WrongParent);
            }
            if parent_node.bind_seq == 0 || parent_node.bind_seq >= child_node.bind_seq {
                return Err(EngineError::BindSeqNotMonotonic);
            }
            if parent_ledger.owner != parent_node.authority {
                return Err(EngineError::WrongOwner);
            }
            if parent_ledger.mint != child_ledger.mint {
                return Err(EngineError::WrongMint);
            }
            credit_pending(parent_ledger, rem)?;
            child_ledger.total_forwarded = child_ledger
                .total_forwarded
                .checked_add(rem)
                .ok_or(EngineError::ArithmeticOverflow)?;
            Ok(CrankStepOutcome {
                earned: earn,
                forwarded: rem,
                dust_swept: 0,
            })
        }
    }

    /// Checks-effects-interactions pull debit from `ledger.claimable`.
    /// Passing `amount == 0` claims the full available balance.
    pub fn claim_accrued(
        ledger: &mut LedgerState,
        signer: [u8; 32],
        amount: u64,
    ) -> Result<u64, EngineError> {
        if ledger.owner != signer {
            return Err(EngineError::UnauthorizedClaim);
        }
        let claim_amt = if amount == 0 {
            ledger.claimable
        } else {
            amount
        };
        if claim_amt > ledger.claimable {
            return Err(EngineError::InsufficientClaimable);
        }
        ledger.claimable -= claim_amt;
        ledger.total_claimed = ledger
            .total_claimed
            .checked_add(claim_amt)
            .ok_or(EngineError::ArithmeticOverflow)?;
        Ok(claim_amt)
    }
}

// ---------------------------------------------------------------------------------------
// Anchor PDA seeds, accounts, contexts, events, and handlers
// ---------------------------------------------------------------------------------------

pub mod ref_seeds {
    pub const REFERRAL_CONFIG: &[u8] = b"referral-config";
    /// `["referral", authority]`.
    pub const REFERRAL: &[u8] = b"referral";
    /// `["referral-ledger", owner, mint]`.
    pub const REFERRAL_LEDGER: &[u8] = b"referral-ledger";
    /// `["strategy-referral", market]`.
    pub const STRATEGY_REFERRAL: &[u8] = b"strategy-referral";
    /// `["actor-ratchet", trader]`. Quiet-side per-actor `SlotReferenceFee` state.
    pub const ACTOR_RATCHET: &[u8] = b"actor-ratchet";
    /// `["referral-vault"]`. Owns custody ATAs holding accrued referral fees.
    pub const REFERRAL_VAULT: &[u8] = b"referral-vault";
}

#[error_code(offset = 100)]
pub enum ReferralError {
    #[msg("Self-referral is forbidden")]
    SelfReferral,
    #[msg("Invalid referral authority")]
    InvalidAuthority,
    #[msg("Parent bind sequence must be strictly less than child bind sequence")]
    BindSeqNotMonotonic,
    #[msg("Parent bind slot must not exceed child bind slot")]
    BindSlotOrderViolation,
    #[msg("Referral cycle detected")]
    CycleDetected,
    #[msg("Broken or out-of-order ancestor link")]
    BrokenAncestorLink,
    #[msg("Ancestor verification list exceeded guard cap")]
    AncestorWalkExceeded,
    #[msg("Rebinding is disabled on this immutable referral node")]
    RebindDisabled,
    #[msg("Rebind cooldown has not elapsed yet")]
    RebindCooldownActive,
    #[msg("Geometric split ratio bps outside [1000, 7500]")]
    InvalidRatioBps,
    #[msg("Fee tier bps exceeds allowed maximum or route cap")]
    InvalidFeeBps,
    #[msg("Route fee cap bps exceeds legacy maximum of 25 bps")]
    InvalidRouteCap,
    #[msg("Strategy creator share bps exceeds 5000 bps")]
    InvalidCreatorShareBps,
    #[msg("Invalid route charge mode")]
    InvalidChargeMode,
    #[msg("Invalid dust recipient")]
    InvalidDustRecipient,
    #[msg("Inline depth exceeds maximum of 8")]
    InvalidInlineDepth,
    #[msg("Wrong parent referral node")]
    WrongParent,
    #[msg("Missing parent referral node and ledger")]
    MissingParent,
    #[msg("Ledger mint mismatch")]
    WrongMint,
    #[msg("Ledger owner mismatch")]
    WrongOwner,
    #[msg("Signer does not own this referral ledger")]
    UnauthorizedClaim,
    #[msg("Claim amount exceeds claimable balance")]
    InsufficientClaimable,
    #[msg("Referral arithmetic overflow")]
    ArithmeticOverflow,
    #[msg("Referral binds are paused")]
    Paused,
    #[msg("Invalid referral PDA or account owner")]
    InvalidReferralAccount,
    #[msg("Signer is not authorized to set strategy referral")]
    NotStrategyReferralAuthority,
    #[msg("Referral custody ATA does not match derived referral vault ATA")]
    WrongReferralVaultAccount,
    #[msg("Strategy referral account required for StrategyClaim dust recipient")]
    MissingDustLedger,
    #[msg("Invalid SlotReferenceFee dual-ratchet configuration")]
    InvalidRatchetConfig,
}

fn map_engine_err(e: engine::EngineError) -> Error {
    match e {
        engine::EngineError::SelfReferral => ReferralError::SelfReferral.into(),
        engine::EngineError::InvalidAuthority => ReferralError::InvalidAuthority.into(),
        engine::EngineError::BindSeqNotMonotonic => ReferralError::BindSeqNotMonotonic.into(),
        engine::EngineError::BindSlotOrderViolation => ReferralError::BindSlotOrderViolation.into(),
        engine::EngineError::CycleDetected => ReferralError::CycleDetected.into(),
        engine::EngineError::BrokenAncestorLink => ReferralError::BrokenAncestorLink.into(),
        engine::EngineError::AncestorWalkExceeded => ReferralError::AncestorWalkExceeded.into(),
        engine::EngineError::RebindDisabled => ReferralError::RebindDisabled.into(),
        engine::EngineError::RebindCooldownActive => ReferralError::RebindCooldownActive.into(),
        engine::EngineError::InvalidRatioBps => ReferralError::InvalidRatioBps.into(),
        engine::EngineError::InvalidFeeBps => ReferralError::InvalidFeeBps.into(),
        engine::EngineError::InvalidRouteCap => ReferralError::InvalidRouteCap.into(),
        engine::EngineError::InvalidCreatorShareBps => ReferralError::InvalidCreatorShareBps.into(),
        engine::EngineError::InvalidChargeMode => ReferralError::InvalidChargeMode.into(),
        engine::EngineError::InvalidDustRecipient => ReferralError::InvalidDustRecipient.into(),
        engine::EngineError::InvalidInlineDepth | engine::EngineError::InlineDepthExceeded => {
            ReferralError::InvalidInlineDepth.into()
        }
        engine::EngineError::WrongParent => ReferralError::WrongParent.into(),
        engine::EngineError::MissingParent => ReferralError::MissingParent.into(),
        engine::EngineError::WrongMint => ReferralError::WrongMint.into(),
        engine::EngineError::WrongOwner => ReferralError::WrongOwner.into(),
        engine::EngineError::UnauthorizedClaim => ReferralError::UnauthorizedClaim.into(),
        engine::EngineError::InsufficientClaimable => ReferralError::InsufficientClaimable.into(),
        engine::EngineError::ArithmeticOverflow => ReferralError::ArithmeticOverflow.into(),
        engine::EngineError::Paused => ReferralError::Paused.into(),
        engine::EngineError::InsufficientOutput => PipelineError::InsufficientOutput.into(),
        engine::EngineError::SpendLimitExceeded => PipelineError::SpendLimitExceeded.into(),
        engine::EngineError::OutputWithoutInput => PipelineError::OutputWithoutInput.into(),
        engine::EngineError::NothingSwapped => PipelineError::NothingSwapped.into(),
        engine::EngineError::InvalidRatchetConfig => ReferralError::InvalidRatchetConfig.into(),
    }
}

// ---------------------------------------------------------------------------------------
// Anchor state accounts
// ---------------------------------------------------------------------------------------

#[account]
#[derive(InitSpace)]
pub struct ReferralConfig {
    pub admin: Pubkey,
    pub treasury_owner: Pubkey,
    /// Monotonic global bind sequence; starts at 1 (0 is reserved).
    pub next_bind_seq: u64,
    pub ratio_bps: u16,
    pub default_fee_bps: u16,
    pub route_fee_cap_bps: u16,
    pub creator_share_bps: u16,
    pub charge_mode: u8,
    pub dust_recipient: u8,
    pub inline_max_depth: u8,
    pub passthrough_on_integrator: bool,
    pub paused: bool,
    pub fast_last_slot: u64,
    pub fast_slot_hits: u32,
    pub min_reference_amount: u64,
    pub fast_free_references: u32,
    pub fast_repeat_threshold: u32,
    pub fast_floor_bps: u16,
    pub slow_free_references: u32,
    pub slow_floor_bps: u16,
    pub slow_window_slots: u64,
    pub vault_bump: u8,
    pub bump: u8,
}

#[account]
#[derive(InitSpace)]
pub struct ActorRatchet {
    pub trader: Pubkey,
    pub last_slot: u64,
    pub slot_hits: u32,
    pub slow_hits: u64,
    pub bump: u8,
}

#[account]
#[derive(InitSpace)]
pub struct ReferralNode {
    pub authority: Pubkey,
    pub parent: Pubkey,
    pub bind_seq: u64,
    pub bind_slot: u64,
    pub depth: u32,
    pub rebind_cooldown_enabled: bool,
    pub rebind_cooldown_slots: u64,
    pub last_rebind_slot: u64,
    pub bump: u8,
}

impl ReferralNode {
    pub fn to_state(&self) -> engine::NodeState {
        engine::NodeState {
            authority: self.authority.to_bytes(),
            parent: self.parent.to_bytes(),
            bind_seq: self.bind_seq,
            bind_slot: self.bind_slot,
            depth: self.depth,
            rebind_cooldown_enabled: self.rebind_cooldown_enabled,
            rebind_cooldown_slots: self.rebind_cooldown_slots,
            last_rebind_slot: self.last_rebind_slot,
        }
    }

    pub fn apply_state(&mut self, s: &engine::NodeState) {
        self.authority = Pubkey::new_from_array(s.authority);
        self.parent = Pubkey::new_from_array(s.parent);
        self.bind_seq = s.bind_seq;
        self.bind_slot = s.bind_slot;
        self.depth = s.depth;
        self.rebind_cooldown_enabled = s.rebind_cooldown_enabled;
        self.rebind_cooldown_slots = s.rebind_cooldown_slots;
        self.last_rebind_slot = s.last_rebind_slot;
    }
}

#[account]
#[derive(InitSpace)]
pub struct ReferralLedger {
    pub owner: Pubkey,
    pub mint: Pubkey,
    pub claimable: u64,
    pub pending_upstream: u64,
    pub total_earned: u64,
    pub total_claimed: u64,
    pub total_forwarded: u64,
    pub bump: u8,
}

impl ReferralLedger {
    pub fn ensure_identity(&mut self, owner: Pubkey, mint: Pubkey, bump: u8) -> Result<()> {
        if self.owner == Pubkey::default() && self.mint == Pubkey::default() {
            self.owner = owner;
            self.mint = mint;
            self.bump = bump;
            Ok(())
        } else {
            require_keys_eq!(self.owner, owner, ReferralError::WrongOwner);
            require_keys_eq!(self.mint, mint, ReferralError::WrongMint);
            Ok(())
        }
    }

    pub fn to_state(&self) -> engine::LedgerState {
        engine::LedgerState {
            owner: self.owner.to_bytes(),
            mint: self.mint.to_bytes(),
            claimable: self.claimable,
            pending_upstream: self.pending_upstream,
            total_earned: self.total_earned,
            total_claimed: self.total_claimed,
            total_forwarded: self.total_forwarded,
        }
    }

    pub fn apply_state(&mut self, s: &engine::LedgerState) {
        self.claimable = s.claimable;
        self.pending_upstream = s.pending_upstream;
        self.total_earned = s.total_earned;
        self.total_claimed = s.total_claimed;
        self.total_forwarded = s.total_forwarded;
    }
}

#[account]
#[derive(InitSpace)]
pub struct StrategyReferral {
    pub market: Pubkey,
    pub creator: Pubkey,
    pub parent: Pubkey,
    pub fee_bps_override: Option<u16>,
    pub passthrough_on_integrator: Option<bool>,
    pub bump: u8,
}

// ---------------------------------------------------------------------------------------
// Instruction args
// ---------------------------------------------------------------------------------------

#[derive(AnchorSerialize, AnchorDeserialize, Clone)]
pub struct ReferralConfigArgs {
    pub treasury_owner: Pubkey,
    pub ratio_bps: u16,
    pub default_fee_bps: u16,
    pub route_fee_cap_bps: u16,
    pub creator_share_bps: u16,
    pub charge_mode: u8,
    pub dust_recipient: u8,
    pub inline_max_depth: u8,
    pub passthrough_on_integrator: bool,
}

#[derive(AnchorSerialize, AnchorDeserialize, Clone, Default)]
pub struct UpdateReferralConfigArgs {
    pub treasury_owner: Option<Pubkey>,
    pub ratio_bps: Option<u16>,
    pub default_fee_bps: Option<u16>,
    pub route_fee_cap_bps: Option<u16>,
    pub creator_share_bps: Option<u16>,
    pub charge_mode: Option<u8>,
    pub dust_recipient: Option<u8>,
    pub inline_max_depth: Option<u8>,
    pub passthrough_on_integrator: Option<bool>,
    pub paused: Option<bool>,
}

#[derive(AnchorSerialize, AnchorDeserialize, Clone)]
pub struct BindReferralArgs {
    pub rebind_cooldown_enabled: bool,
    pub rebind_cooldown_slots: u64,
}

#[derive(AnchorSerialize, AnchorDeserialize, Clone)]
pub struct StrategyReferralArgs {
    pub fee_bps_override: Option<u16>,
    pub passthrough_on_integrator: Option<bool>,
}

// ---------------------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------------------

#[event]
pub struct ReferralBound {
    pub authority: Pubkey,
    pub parent: Pubkey,
    pub bind_seq: u64,
    pub bind_slot: u64,
    pub depth: u32,
    pub rebind_cooldown_enabled: bool,
}

#[event]
pub struct ReferralAccrued {
    pub owner: Pubkey,
    pub mint: Pubkey,
    pub amount: u64,
    pub fee_bps: u16,
}

#[event]
pub struct ReferralCranked {
    pub node: Pubkey,
    pub mint: Pubkey,
    pub earned: u64,
    pub forwarded: u64,
    pub dust_swept: u64,
}

#[event]
pub struct ReferralClaimed {
    pub owner: Pubkey,
    pub mint: Pubkey,
    pub amount: u64,
}

// ---------------------------------------------------------------------------------------
// Account contexts
// ---------------------------------------------------------------------------------------

#[derive(Accounts)]
pub struct InitReferralConfig<'info> {
    #[account(mut)]
    pub admin: Signer<'info>,
    #[account(
        seeds = [pipeline_strategy_interface::seeds::CONFIG],
        bump = pipeline_config.bump,
        has_one = admin @ PipelineError::NotAdmin,
    )]
    pub pipeline_config: Account<'info, crate::Config>,
    #[account(
        init,
        payer = admin,
        space = 8 + ReferralConfig::INIT_SPACE,
        seeds = [ref_seeds::REFERRAL_CONFIG],
        bump,
    )]
    pub referral_config: Account<'info, ReferralConfig>,
    /// CHECK: PDA that will own custody ATAs for accrued referral fees.
    #[account(seeds = [ref_seeds::REFERRAL_VAULT], bump)]
    pub referral_vault: UncheckedAccount<'info>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct UpdateReferralConfig<'info> {
    pub admin: Signer<'info>,
    #[account(
        mut,
        seeds = [ref_seeds::REFERRAL_CONFIG],
        bump = referral_config.bump,
        has_one = admin @ PipelineError::NotAdmin,
    )]
    pub referral_config: Account<'info, ReferralConfig>,
}

#[derive(Accounts)]
pub struct BindReferralNode<'info> {
    #[account(mut)]
    pub payer: Signer<'info>,
    pub authority: Signer<'info>,
    #[account(
        mut,
        seeds = [ref_seeds::REFERRAL_CONFIG],
        bump = referral_config.bump,
    )]
    pub referral_config: Account<'info, ReferralConfig>,
    #[account(
        init,
        payer = payer,
        space = 8 + ReferralNode::INIT_SPACE,
        seeds = [ref_seeds::REFERRAL, authority.key().as_ref()],
        bump,
    )]
    pub node: Account<'info, ReferralNode>,
    /// Optional parent node; must already exist if provided.
    #[account(
        seeds = [ref_seeds::REFERRAL, parent_node.authority.as_ref()],
        bump = parent_node.bump,
    )]
    pub parent_node: Option<Account<'info, ReferralNode>>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct RebindReferralNode<'info> {
    pub authority: Signer<'info>,
    #[account(
        seeds = [ref_seeds::REFERRAL_CONFIG],
        bump = referral_config.bump,
    )]
    pub referral_config: Account<'info, ReferralConfig>,
    #[account(
        mut,
        seeds = [ref_seeds::REFERRAL, authority.key().as_ref()],
        bump = node.bump,
        has_one = authority @ ReferralError::InvalidAuthority,
    )]
    pub node: Account<'info, ReferralNode>,
    #[account(
        seeds = [ref_seeds::REFERRAL, new_parent_node.authority.as_ref()],
        bump = new_parent_node.bump,
    )]
    pub new_parent_node: Account<'info, ReferralNode>,
}

#[derive(Accounts)]
pub struct SetStrategyReferral<'info> {
    #[account(mut)]
    pub payer: Signer<'info>,
    pub authority: Signer<'info>,
    #[account(
        seeds = [ref_seeds::REFERRAL_CONFIG],
        bump = referral_config.bump,
    )]
    pub referral_config: Account<'info, ReferralConfig>,
    pub market: Account<'info, Market>,
    #[account(
        seeds = [ref_seeds::REFERRAL, creator_node.authority.as_ref()],
        bump = creator_node.bump,
    )]
    pub creator_node: Account<'info, ReferralNode>,
    #[account(
        init_if_needed,
        payer = payer,
        space = 8 + StrategyReferral::INIT_SPACE,
        seeds = [ref_seeds::STRATEGY_REFERRAL, market.key().as_ref()],
        bump,
    )]
    pub strategy_referral: Account<'info, StrategyReferral>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct CrankReferralDistribute<'info> {
    #[account(
        seeds = [ref_seeds::REFERRAL_CONFIG],
        bump = referral_config.bump,
    )]
    pub referral_config: Account<'info, ReferralConfig>,
    #[account(
        seeds = [ref_seeds::REFERRAL, child_node.authority.as_ref()],
        bump = child_node.bump,
    )]
    pub child_node: Account<'info, ReferralNode>,
    #[account(
        mut,
        seeds = [ref_seeds::REFERRAL_LEDGER, child_node.authority.as_ref(), mint.key().as_ref()],
        bump = child_ledger.bump,
    )]
    pub child_ledger: Account<'info, ReferralLedger>,
    /// CHECK: mint key pinning the ledger accounts.
    pub mint: UncheckedAccount<'info>,
    #[account(
        mut,
        seeds = [ref_seeds::REFERRAL_LEDGER, dust_ledger.owner.as_ref(), mint.key().as_ref()],
        bump = dust_ledger.bump,
    )]
    pub dust_ledger: Account<'info, ReferralLedger>,
    /// Optional parent node and parent ledger when `child_node.parent != default`.
    #[account(
        seeds = [ref_seeds::REFERRAL, parent_node.authority.as_ref()],
        bump = parent_node.bump,
    )]
    pub parent_node: Option<Account<'info, ReferralNode>>,
    #[account(
        mut,
        seeds = [ref_seeds::REFERRAL_LEDGER, parent_ledger.owner.as_ref(), mint.key().as_ref()],
        bump = parent_ledger.bump,
    )]
    pub parent_ledger: Option<Account<'info, ReferralLedger>>,
}

#[derive(Accounts)]
pub struct ClaimReferralFees<'info> {
    pub owner: Signer<'info>,
    #[account(
        seeds = [ref_seeds::REFERRAL_CONFIG],
        bump = referral_config.bump,
    )]
    pub referral_config: Account<'info, ReferralConfig>,
    #[account(
        mut,
        seeds = [ref_seeds::REFERRAL_LEDGER, owner.key().as_ref(), mint.key().as_ref()],
        bump = ledger.bump,
        has_one = owner @ ReferralError::UnauthorizedClaim,
    )]
    pub ledger: Account<'info, ReferralLedger>,
    /// CHECK: mint owner verified against `token_program`.
    pub mint: UncheckedAccount<'info>,
    /// CHECK: PDA owning referral custody ATAs.
    #[account(seeds = [ref_seeds::REFERRAL_VAULT], bump = referral_config.vault_bump)]
    pub referral_vault: UncheckedAccount<'info>,
    /// CHECK: must equal referral_vault's ATA for `mint` and `token_program`.
    #[account(mut)]
    pub vault_token_account: UncheckedAccount<'info>,
    /// CHECK: owner's destination token account; checked by token program `transfer_checked`.
    #[account(mut)]
    pub owner_token_account: UncheckedAccount<'info>,
    /// CHECK: SPL Token or Token-2022.
    #[account(constraint = token::is_token_program(token_program.key) @ PipelineError::WrongTokenProgram)]
    pub token_program: UncheckedAccount<'info>,
}

#[derive(Accounts)]
pub struct SweepFeeToReferralPool<'info> {
    #[account(mut)]
    pub payer: Signer<'info>,
    #[account(
        seeds = [ref_seeds::REFERRAL_CONFIG],
        bump = referral_config.bump,
    )]
    pub referral_config: Account<'info, ReferralConfig>,
    pub market: Account<'info, Market>,
    /// CHECK: market's fee authority PDA.
    #[account(
        seeds = [pipeline_strategy_interface::seeds::FEE_AUTHORITY, market.key().as_ref()],
        bump = market.fee_authority_bump,
    )]
    pub fee_authority: UncheckedAccount<'info>,
    /// CHECK: mint owned by `token_program`.
    pub mint: UncheckedAccount<'info>,
    /// CHECK: verified as market's derived fee ATA.
    #[account(mut)]
    pub fee_account: UncheckedAccount<'info>,
    /// CHECK: PDA owning referral custody ATAs.
    #[account(seeds = [ref_seeds::REFERRAL_VAULT], bump = referral_config.vault_bump)]
    pub referral_vault: UncheckedAccount<'info>,
    /// CHECK: verified as referral_vault's derived ATA.
    #[account(mut)]
    pub vault_token_account: UncheckedAccount<'info>,
    /// Optional market referral config; if present, fees credit `strategy_referral.creator`
    /// only (never a caller-supplied wallet). Otherwise credited directly to treasury.
    #[account(
        seeds = [ref_seeds::STRATEGY_REFERRAL, market.key().as_ref()],
        bump = strategy_referral.bump,
    )]
    pub strategy_referral: Option<Account<'info, StrategyReferral>>,
    #[account(
        init_if_needed,
        payer = payer,
        space = 8 + ReferralLedger::INIT_SPACE,
        seeds = [ref_seeds::REFERRAL_LEDGER, target_owner.key().as_ref(), mint.key().as_ref()],
        bump,
    )]
    pub target_ledger: Account<'info, ReferralLedger>,
    /// CHECK: pinned in handler to `strategy_referral.creator` (if present) else `treasury_owner`.
    pub target_owner: UncheckedAccount<'info>,
    /// CHECK: SPL Token or Token-2022.
    #[account(constraint = token::is_token_program(token_program.key) @ PipelineError::WrongTokenProgram)]
    pub token_program: UncheckedAccount<'info>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct InitReferralLedger<'info> {
    #[account(mut)]
    pub payer: Signer<'info>,
    /// CHECK: wallet or treasury owning this ledger; zero-initialized safely by anyone.
    pub owner: UncheckedAccount<'info>,
    /// CHECK: fee mint key for this ledger.
    pub mint: UncheckedAccount<'info>,
    #[account(
        init_if_needed,
        payer = payer,
        space = 8 + ReferralLedger::INIT_SPACE,
        seeds = [ref_seeds::REFERRAL_LEDGER, owner.key().as_ref(), mint.key().as_ref()],
        bump,
    )]
    pub ledger: Account<'info, ReferralLedger>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct InitActorRatchet<'info> {
    #[account(mut)]
    pub payer: Signer<'info>,
    /// CHECK: trader wallet tracked by this quiet-side ratchet PDA.
    pub trader: UncheckedAccount<'info>,
    #[account(
        init_if_needed,
        payer = payer,
        space = 8 + ActorRatchet::INIT_SPACE,
        seeds = [ref_seeds::ACTOR_RATCHET, trader.key().as_ref()],
        bump,
    )]
    pub actor_ratchet: Account<'info, ActorRatchet>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct SwapWithReferral<'info> {
    pub trader: Signer<'info>,
    #[account(
        mut,
        seeds = [ref_seeds::REFERRAL_CONFIG],
        bump = referral_config.bump,
    )]
    pub referral_config: Account<'info, ReferralConfig>,
    /// Quiet-side per-actor dual-ratchet state keyed strictly by trader wallet.
    #[account(
        mut,
        seeds = [ref_seeds::ACTOR_RATCHET, trader.key().as_ref()],
        bump = actor_ratchet.bump,
    )]
    pub actor_ratchet: Account<'info, ActorRatchet>,
    /// CHECK: strategy program pinned by market PDA seeds.
    #[account(executable)]
    pub strategy_program: UncheckedAccount<'info>,
    #[account(
        seeds = [
            pipeline_strategy_interface::seeds::MARKET,
            strategy_program.key().as_ref(),
            market_state.key().as_ref(),
        ],
        bump = market.bump,
    )]
    pub market: Account<'info, Market>,
    /// CHECK: market state account owned by strategy program.
    #[account(mut)]
    pub market_state: UncheckedAccount<'info>,
    /// CHECK: trader input token account.
    #[account(mut)]
    pub trader_input: UncheckedAccount<'info>,
    /// CHECK: trader output token account.
    #[account(mut)]
    pub trader_output: UncheckedAccount<'info>,
    /// CHECK: input vault pinned by market.
    #[account(mut)]
    pub input_vault: UncheckedAccount<'info>,
    /// CHECK: input mint.
    pub input_mint: UncheckedAccount<'info>,
    /// CHECK: output mint.
    pub output_mint: UncheckedAccount<'info>,
    /// CHECK: SPL Token or Token-2022.
    #[account(constraint = token::is_token_program(input_token_program.key) @ PipelineError::WrongTokenProgram)]
    pub input_token_program: UncheckedAccount<'info>,
    /// CHECK: SPL Token or Token-2022.
    #[account(constraint = token::is_token_program(output_token_program.key) @ PipelineError::WrongTokenProgram)]
    pub output_token_program: UncheckedAccount<'info>,
    /// CHECK: PDA owning referral custody ATAs.
    #[account(seeds = [ref_seeds::REFERRAL_VAULT], bump = referral_config.vault_bump)]
    pub referral_vault: UncheckedAccount<'info>,
    /// CHECK: referral_vault ATA for fee mint.
    #[account(mut)]
    pub referral_fee_account: UncheckedAccount<'info>,
    /// Optional trader referral node (`["referral", trader]`).
    #[account(
        seeds = [ref_seeds::REFERRAL, trader.key().as_ref()],
        bump = trader_referral_node.bump,
    )]
    pub trader_referral_node: Option<Account<'info, ReferralNode>>,
    /// Optional strategy referral (`["strategy-referral", market]`).
    #[account(
        seeds = [ref_seeds::STRATEGY_REFERRAL, market.key().as_ref()],
        bump = strategy_referral.bump,
    )]
    pub strategy_referral: Option<Account<'info, StrategyReferral>>,
    /// Optional primary referral ledger receiving the trader-tree (or creator-tree) slice.
    #[account(mut)]
    pub primary_ledger: Account<'info, ReferralLedger>,
    /// Optional integrator fee account.
    #[account(mut)]
    pub integrator_fee_account: Option<UncheckedAccount<'info>>,
}

// ---------------------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------------------

fn deserialize_ancestors(accounts: &[AccountInfo]) -> Result<Vec<engine::NodeState>> {
    require!(
        accounts.len() <= engine::MAX_ANCESTOR_WALK,
        ReferralError::AncestorWalkExceeded
    );
    let mut out = Vec::with_capacity(accounts.len());
    for acc in accounts {
        require_keys_eq!(*acc.owner, crate::ID, ReferralError::InvalidReferralAccount);
        let data = acc.try_borrow_data()?;
        let node = ReferralNode::try_deserialize(&mut &data[..])?;
        let expected = Pubkey::create_program_address(
            &[ref_seeds::REFERRAL, node.authority.as_ref(), &[node.bump]],
            &crate::ID,
        )
        .map_err(|_| ReferralError::InvalidReferralAccount)?;
        require_keys_eq!(acc.key(), expected, ReferralError::InvalidReferralAccount);
        out.push(node.to_state());
    }
    Ok(out)
}

fn verify_dust_ledger_owner(
    cfg: &ReferralConfig,
    dust_ledger: &ReferralLedger,
    strategy_referral: Option<&StrategyReferral>,
) -> Result<()> {
    match engine::DustRecipient::from_u8(cfg.dust_recipient).map_err(map_engine_err)? {
        engine::DustRecipient::Treasury => {
            require_keys_eq!(
                dust_ledger.owner,
                cfg.treasury_owner,
                ReferralError::WrongOwner
            );
            Ok(())
        }
        engine::DustRecipient::StrategyClaim => {
            let sr = strategy_referral.ok_or(ReferralError::MissingDustLedger)?;
            require_keys_eq!(dust_ledger.owner, sr.creator, ReferralError::WrongOwner);
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------------------
// Instruction handlers
// ---------------------------------------------------------------------------------------

pub fn handle_init_referral_config(
    ctx: Context<InitReferralConfig>,
    args: ReferralConfigArgs,
) -> Result<()> {
    engine::validate_config(
        args.ratio_bps,
        args.default_fee_bps,
        args.route_fee_cap_bps,
        args.creator_share_bps,
        args.inline_max_depth,
        args.charge_mode,
        args.dust_recipient,
    )
    .map_err(map_engine_err)?;
    let cfg = &mut ctx.accounts.referral_config;
    cfg.admin = ctx.accounts.admin.key();
    cfg.treasury_owner = args.treasury_owner;
    cfg.next_bind_seq = 1;
    cfg.ratio_bps = args.ratio_bps;
    cfg.default_fee_bps = args.default_fee_bps;
    cfg.route_fee_cap_bps = args.route_fee_cap_bps;
    cfg.creator_share_bps = args.creator_share_bps;
    cfg.charge_mode = args.charge_mode;
    cfg.dust_recipient = args.dust_recipient;
    cfg.inline_max_depth = args.inline_max_depth;
    cfg.passthrough_on_integrator = args.passthrough_on_integrator;
    cfg.paused = false;
    cfg.fast_last_slot = 0;
    cfg.fast_slot_hits = 0;
    cfg.min_reference_amount = engine::DEFAULT_MIN_REFERENCE_AMOUNT;
    cfg.fast_free_references = engine::DEFAULT_FAST_FREE_REFERENCES;
    cfg.fast_repeat_threshold = engine::DEFAULT_FAST_REPEAT_THRESHOLD;
    cfg.fast_floor_bps = engine::DEFAULT_FAST_FLOOR_BPS;
    cfg.slow_free_references = engine::DEFAULT_SLOW_FREE_REFERENCES;
    cfg.slow_floor_bps = engine::DEFAULT_SLOW_FLOOR_BPS;
    cfg.slow_window_slots = engine::DEFAULT_SLOW_WINDOW_SLOTS;
    cfg.vault_bump = ctx.bumps.referral_vault;
    cfg.bump = ctx.bumps.referral_config;
    Ok(())
}

pub fn handle_init_referral_ledger(ctx: Context<InitReferralLedger>) -> Result<()> {
    ctx.accounts.ledger.ensure_identity(
        ctx.accounts.owner.key(),
        ctx.accounts.mint.key(),
        ctx.bumps.ledger,
    )
}

pub fn handle_init_actor_ratchet(ctx: Context<InitActorRatchet>) -> Result<()> {
    let ar = &mut ctx.accounts.actor_ratchet;
    if ar.trader == Pubkey::default() {
        ar.trader = ctx.accounts.trader.key();
        ar.bump = ctx.bumps.actor_ratchet;
    } else {
        require_keys_eq!(
            ar.trader,
            ctx.accounts.trader.key(),
            ReferralError::WrongOwner
        );
    }
    Ok(())
}

pub fn handle_update_referral_config(
    ctx: Context<UpdateReferralConfig>,
    args: UpdateReferralConfigArgs,
) -> Result<()> {
    let cfg = &mut ctx.accounts.referral_config;
    let ratio_bps = args.ratio_bps.unwrap_or(cfg.ratio_bps);
    let default_fee_bps = args.default_fee_bps.unwrap_or(cfg.default_fee_bps);
    let route_fee_cap_bps = args.route_fee_cap_bps.unwrap_or(cfg.route_fee_cap_bps);
    let creator_share_bps = args.creator_share_bps.unwrap_or(cfg.creator_share_bps);
    let inline_max_depth = args.inline_max_depth.unwrap_or(cfg.inline_max_depth);
    let charge_mode = args.charge_mode.unwrap_or(cfg.charge_mode);
    let dust_recipient = args.dust_recipient.unwrap_or(cfg.dust_recipient);
    engine::validate_config(
        ratio_bps,
        default_fee_bps,
        route_fee_cap_bps,
        creator_share_bps,
        inline_max_depth,
        charge_mode,
        dust_recipient,
    )
    .map_err(map_engine_err)?;
    if let Some(treasury) = args.treasury_owner {
        cfg.treasury_owner = treasury;
    }
    cfg.ratio_bps = ratio_bps;
    cfg.default_fee_bps = default_fee_bps;
    cfg.route_fee_cap_bps = route_fee_cap_bps;
    cfg.creator_share_bps = creator_share_bps;
    cfg.inline_max_depth = inline_max_depth;
    cfg.charge_mode = charge_mode;
    cfg.dust_recipient = dust_recipient;
    if let Some(p) = args.passthrough_on_integrator {
        cfg.passthrough_on_integrator = p;
    }
    if let Some(paused) = args.paused {
        cfg.paused = paused;
    }
    Ok(())
}

pub fn handle_bind_referral_node(
    ctx: Context<BindReferralNode>,
    args: BindReferralArgs,
) -> Result<()> {
    let cfg = &mut ctx.accounts.referral_config;
    require!(!cfg.paused, ReferralError::Paused);
    let clock = Clock::get()?;
    let ancestors = deserialize_ancestors(ctx.remaining_accounts)?;
    let parent_state = ctx.accounts.parent_node.as_ref().map(|p| p.to_state());
    let bound = engine::bind_new_node(
        &mut cfg.next_bind_seq,
        ctx.accounts.authority.key().to_bytes(),
        parent_state.as_ref(),
        &ancestors,
        clock.slot,
        args.rebind_cooldown_enabled,
        args.rebind_cooldown_slots,
    )
    .map_err(map_engine_err)?;
    let node = &mut ctx.accounts.node;
    node.apply_state(&bound);
    node.bump = ctx.bumps.node;
    emit!(ReferralBound {
        authority: node.authority,
        parent: node.parent,
        bind_seq: node.bind_seq,
        bind_slot: node.bind_slot,
        depth: node.depth,
        rebind_cooldown_enabled: node.rebind_cooldown_enabled,
    });
    Ok(())
}

pub fn handle_rebind_referral_node(ctx: Context<RebindReferralNode>) -> Result<()> {
    require!(!ctx.accounts.referral_config.paused, ReferralError::Paused);
    let clock = Clock::get()?;
    let ancestors = deserialize_ancestors(ctx.remaining_accounts)?;
    let new_parent = ctx.accounts.new_parent_node.to_state();
    let mut state = ctx.accounts.node.to_state();
    engine::rebind_node(&mut state, &new_parent, &ancestors, clock.slot).map_err(map_engine_err)?;
    ctx.accounts.node.apply_state(&state);
    emit!(ReferralBound {
        authority: ctx.accounts.node.authority,
        parent: ctx.accounts.node.parent,
        bind_seq: ctx.accounts.node.bind_seq,
        bind_slot: ctx.accounts.node.bind_slot,
        depth: ctx.accounts.node.depth,
        rebind_cooldown_enabled: ctx.accounts.node.rebind_cooldown_enabled,
    });
    Ok(())
}

pub fn handle_set_strategy_referral(
    ctx: Context<SetStrategyReferral>,
    args: StrategyReferralArgs,
) -> Result<()> {
    let authority = ctx.accounts.authority.key();
    let market = &ctx.accounts.market;
    let cfg = &ctx.accounts.referral_config;
    require!(
        authority == market.created_by || authority == cfg.admin,
        ReferralError::NotStrategyReferralAuthority
    );
    if let Some(bps) = args.fee_bps_override {
        require!(
            bps <= engine::LEGACY_MAX_FEE_BPS,
            ReferralError::InvalidFeeBps
        );
    }
    let creator_node = &ctx.accounts.creator_node;
    let sr = &mut ctx.accounts.strategy_referral;
    sr.market = market.key();
    sr.creator = creator_node.authority;
    sr.parent = creator_node.parent;
    sr.fee_bps_override = args.fee_bps_override;
    sr.passthrough_on_integrator = args.passthrough_on_integrator;
    sr.bump = ctx.bumps.strategy_referral;
    Ok(())
}

pub fn handle_crank_referral_distribute(ctx: Context<CrankReferralDistribute>) -> Result<()> {
    let cfg = &ctx.accounts.referral_config;
    let mint = ctx.accounts.mint.key();
    let child_node_state = ctx.accounts.child_node.to_state();
    let mut child_ledger_state = ctx.accounts.child_ledger.to_state();
    let mut dust_ledger_state = ctx.accounts.dust_ledger.to_state();
    let maybe_sr = if ctx.remaining_accounts.is_empty() {
        None
    } else {
        let info = &ctx.remaining_accounts[0];
        require_keys_eq!(
            *info.owner,
            crate::ID,
            ReferralError::InvalidReferralAccount
        );
        let data = info.try_borrow_data()?;
        let sr = StrategyReferral::try_deserialize(&mut &data[..])?;
        let expected_sr = Pubkey::create_program_address(
            &[ref_seeds::STRATEGY_REFERRAL, sr.market.as_ref(), &[sr.bump]],
            &crate::ID,
        )
        .map_err(|_| ReferralError::InvalidReferralAccount)?;
        require_keys_eq!(
            info.key(),
            expected_sr,
            ReferralError::InvalidReferralAccount
        );
        Some(sr)
    };
    verify_dust_ledger_owner(cfg, &ctx.accounts.dust_ledger, maybe_sr.as_ref())?;

    let outcome = match (
        ctx.accounts.parent_node.as_ref(),
        ctx.accounts.parent_ledger.as_mut(),
    ) {
        (Some(pn), Some(pl)) => {
            let p_node_state = pn.to_state();
            let mut p_ledger_state = pl.to_state();
            let out = engine::crank_step(
                &child_node_state,
                &mut child_ledger_state,
                Some((&p_node_state, &mut p_ledger_state)),
                &mut dust_ledger_state,
                cfg.ratio_bps,
            )
            .map_err(map_engine_err)?;
            pl.apply_state(&p_ledger_state);
            out
        }
        _ => engine::crank_step(
            &child_node_state,
            &mut child_ledger_state,
            None,
            &mut dust_ledger_state,
            cfg.ratio_bps,
        )
        .map_err(map_engine_err)?,
    };

    ctx.accounts.child_ledger.apply_state(&child_ledger_state);
    ctx.accounts.dust_ledger.apply_state(&dust_ledger_state);
    emit!(ReferralCranked {
        node: ctx.accounts.child_node.authority,
        mint,
        earned: outcome.earned,
        forwarded: outcome.forwarded,
        dust_swept: outcome.dust_swept,
    });
    Ok(())
}

pub fn handle_claim_referral_fees<'info>(
    ctx: Context<'info, ClaimReferralFees<'info>>,
    amount: u64,
) -> Result<()> {
    let mint = ctx.accounts.mint.key();
    let token_program = ctx.accounts.token_program.key();
    require_keys_eq!(
        *ctx.accounts.mint.owner,
        token_program,
        PipelineError::WrongTokenProgram
    );
    require_keys_eq!(
        ctx.accounts.vault_token_account.key(),
        associated_token_address(&ctx.accounts.referral_vault.key(), &mint, &token_program),
        ReferralError::WrongReferralVaultAccount
    );

    // Checks-effects-interactions: debit claimable before external CPI transfer.
    let mut ledger_state = ctx.accounts.ledger.to_state();
    let claim_amt = engine::claim_accrued(
        &mut ledger_state,
        ctx.accounts.owner.key().to_bytes(),
        amount,
    )
    .map_err(map_engine_err)?;
    ctx.accounts.ledger.apply_state(&ledger_state);

    if claim_amt == 0 {
        return Ok(());
    }
    let vault_seeds: &[&[u8]] = &[
        ref_seeds::REFERRAL_VAULT,
        &[ctx.accounts.referral_config.vault_bump],
    ];
    token::transfer_checked(
        &ctx.accounts.token_program.to_account_info(),
        &ctx.accounts.vault_token_account.to_account_info(),
        &ctx.accounts.mint.to_account_info(),
        &ctx.accounts.owner_token_account.to_account_info(),
        &ctx.accounts.referral_vault.to_account_info(),
        ctx.remaining_accounts,
        claim_amt,
        token::decimals(&ctx.accounts.mint.to_account_info())?,
        &[vault_seeds],
    )?;
    emit!(ReferralClaimed {
        owner: ctx.accounts.owner.key(),
        mint,
        amount: claim_amt,
    });
    Ok(())
}

pub fn handle_sweep_fee_to_referral_pool<'info>(
    ctx: Context<'info, SweepFeeToReferralPool<'info>>,
) -> Result<()> {
    let mint = ctx.accounts.mint.key();
    let token_program = ctx.accounts.token_program.key();
    crate::mint_index(&ctx.accounts.market, &mint)?;
    require_keys_eq!(
        *ctx.accounts.mint.owner,
        token_program,
        PipelineError::WrongTokenProgram
    );
    require_keys_eq!(
        ctx.accounts.fee_account.key(),
        associated_token_address(&ctx.accounts.fee_authority.key(), &mint, &token_program),
        PipelineError::WrongFeeAccount
    );
    require_keys_eq!(
        ctx.accounts.vault_token_account.key(),
        associated_token_address(&ctx.accounts.referral_vault.key(), &mint, &token_program),
        ReferralError::WrongReferralVaultAccount
    );
    // Attribute strictly to the market's strategy creator if configured, else treasury.
    let expected_owner = match &ctx.accounts.strategy_referral {
        Some(sr) => sr.creator,
        None => ctx.accounts.referral_config.treasury_owner,
    };
    require_keys_eq!(
        ctx.accounts.target_owner.key(),
        expected_owner,
        ReferralError::WrongOwner
    );

    let amount = token::balance(&ctx.accounts.fee_account.to_account_info())?;
    if amount == 0 {
        return Ok(());
    }
    let vault_before = token::checked_balance(
        &ctx.accounts.vault_token_account.to_account_info(),
        &mint,
        &token_program,
    )?;
    let market_key = ctx.accounts.market.key();
    let fee_seeds: &[&[u8]] = &[
        pipeline_strategy_interface::seeds::FEE_AUTHORITY,
        market_key.as_ref(),
        &[ctx.accounts.market.fee_authority_bump],
    ];
    token::transfer_checked(
        &ctx.accounts.token_program.to_account_info(),
        &ctx.accounts.fee_account.to_account_info(),
        &ctx.accounts.mint.to_account_info(),
        &ctx.accounts.vault_token_account.to_account_info(),
        &ctx.accounts.fee_authority.to_account_info(),
        ctx.remaining_accounts,
        amount,
        token::decimals(&ctx.accounts.mint.to_account_info())?,
        &[fee_seeds],
    )?;
    // Credit strictly the net vault balance delta so Token-2022 transfer-fee mints
    // never over-credit the referral ledger beyond tokens held in custody.
    let vault_after = token::checked_balance(
        &ctx.accounts.vault_token_account.to_account_info(),
        &mint,
        &token_program,
    )?;
    let net_received = vault_after.saturating_sub(vault_before);
    let ledger = &mut ctx.accounts.target_ledger;
    ledger.ensure_identity(expected_owner, mint, ctx.bumps.target_ledger)?;
    if net_received > 0 {
        let mut ls = ledger.to_state();
        if ctx.accounts.strategy_referral.is_some() {
            engine::credit_pending(&mut ls, net_received).map_err(map_engine_err)?;
        } else {
            engine::credit_claimable(&mut ls, net_received).map_err(map_engine_err)?;
        }
        ledger.apply_state(&ls);
        emit!(ReferralAccrued {
            owner: expected_owner,
            mint,
            amount: net_received,
            fee_bps: ctx.accounts.referral_config.default_fee_bps,
        });
    }
    Ok(())
}

/// Executes a single-hop swap with tiered protocol fee (`0..=25 bps`, passthrough-capable)
/// and O(1) atomic credit into `primary_ledger` inside the referral custody vault.
pub fn handle_swap_with_referral<'info>(
    ctx: Context<'info, SwapWithReferral<'info>>,
    args: crate::SwapArgs,
) -> Result<()> {
    let a = &ctx.accounts;
    let cfg = &a.referral_config;
    let input_mint = a.input_mint.key();
    let output_mint = a.output_mint.key();
    require_keys_neq!(input_mint, output_mint, PipelineError::SameMint);
    let input_index = crate::mint_index(&a.market, &input_mint)?;
    let output_index = crate::mint_index(&a.market, &output_mint)?;
    require_keys_eq!(
        a.input_vault.key(),
        a.market.vaults[input_index],
        PipelineError::WrongVault
    );
    require_keys_eq!(
        *a.input_mint.owner,
        a.input_token_program.key(),
        PipelineError::WrongTokenProgram
    );
    require_keys_eq!(
        *a.output_mint.owner,
        a.output_token_program.key(),
        PipelineError::WrongTokenProgram
    );

    let fee_on_output = a.market.fee_mint_index as usize == output_index;
    let (fee_mint, fee_tp, fee_mint_info, fee_from, fee_payer) = if fee_on_output {
        (
            output_mint,
            a.output_token_program.as_ref(),
            a.output_mint.as_ref(),
            a.trader_output.as_ref(),
            a.trader_output.key(),
        )
    } else {
        (
            input_mint,
            a.input_token_program.as_ref(),
            a.input_mint.as_ref(),
            a.trader_input.as_ref(),
            a.trader_input.key(),
        )
    };
    require_keys_eq!(
        a.referral_fee_account.key(),
        associated_token_address(&a.referral_vault.key(), &fee_mint, fee_tp.key),
        ReferralError::WrongReferralVaultAccount
    );
    require_keys_neq!(
        a.referral_fee_account.key(),
        fee_payer,
        PipelineError::FeeToTraderInput
    );

    // Derive expected primary ledger owner strictly from bound state (never caller-chosen).
    let trader_parent = a
        .trader_referral_node
        .as_ref()
        .filter(|n| n.parent != Pubkey::default())
        .map(|n| n.parent);
    let strategy_creator = a.strategy_referral.as_ref().map(|sr| sr.creator);
    let expected_entry_owner = trader_parent
        .or(strategy_creator)
        .unwrap_or(cfg.treasury_owner);
    require_keys_eq!(
        a.primary_ledger.owner,
        expected_entry_owner,
        ReferralError::WrongOwner
    );
    require_keys_eq!(a.primary_ledger.mint, fee_mint, ReferralError::WrongMint);
    let expected_ledger_pda = Pubkey::create_program_address(
        &[
            ref_seeds::REFERRAL_LEDGER,
            expected_entry_owner.as_ref(),
            fee_mint.as_ref(),
            &[a.primary_ledger.bump],
        ],
        &crate::ID,
    )
    .map_err(|_| ReferralError::InvalidReferralAccount)?;
    require_keys_eq!(
        a.primary_ledger.key(),
        expected_ledger_pda,
        ReferralError::InvalidReferralAccount
    );

    let base_fee_cfg = engine::FeeTierConfig {
        default_fee_bps: cfg.default_fee_bps,
        route_fee_cap_bps: cfg.route_fee_cap_bps,
        charge_mode: engine::RouteChargeMode::from_u8(cfg.charge_mode).map_err(map_engine_err)?,
        passthrough_on_integrator: a
            .strategy_referral
            .as_ref()
            .and_then(|sr| sr.passthrough_on_integrator)
            .unwrap_or(cfg.passthrough_on_integrator),
    };
    let strategy_base_bps = a
        .strategy_referral
        .as_ref()
        .and_then(|sr| sr.fee_bps_override)
        .unwrap_or(base_fee_cfg.default_fee_bps)
        .min(base_fee_cfg.route_fee_cap_bps);
    let ratchet_cfg = engine::SlotReferenceFeeConfig {
        base_bps: strategy_base_bps,
        cap_bps: base_fee_cfg.route_fee_cap_bps,
        min_reference_amount: cfg.min_reference_amount,
        fast_free_references: cfg.fast_free_references,
        fast_repeat_threshold: cfg.fast_repeat_threshold,
        fast_floor_bps: cfg.fast_floor_bps,
        fast_decay_per_slot: u32::MAX,
        slow_free_references: cfg.slow_free_references,
        slow_floor_bps: cfg.slow_floor_bps,
        slow_window_slots: cfg.slow_window_slots,
    };
    let mut fast_state = engine::FastRatchetState {
        last_slot: cfg.fast_last_slot,
        slot_hits: cfg.fast_slot_hits,
    };
    let mut actor_state = engine::ActorRatchetState {
        last_slot: a.actor_ratchet.last_slot,
        slot_hits: a.actor_ratchet.slot_hits,
        slow_hits: a.actor_ratchet.slow_hits,
    };
    let clock = Clock::get()?;
    let eval = engine::evaluate_and_update_slot_fee(
        &ratchet_cfg,
        &mut fast_state,
        &mut actor_state,
        clock.slot,
        args.amount_in,
        base_fee_cfg.passthrough_on_integrator,
        args.integrator_fee_bps,
    )
    .map_err(map_engine_err)?;
    let effective_fee_bps = eval.fee_bps;

    let integrator = a.integrator_fee_account.as_ref().map(|x| x.as_ref());
    let int_mint = crate::integrator_mint(integrator, args.integrator_fee_bps)?;
    let integrator_on_output = int_mint == Some(output_mint);
    require!(
        integrator_on_output || int_mint.is_none_or(|m| m == input_mint),
        PipelineError::BadTokenAccount
    );
    require!(
        args.integrator_fee_bps == 0 || integrator.is_some(),
        PipelineError::MissingIntegratorFeeAccount
    );
    if args.mode == pipeline_strategy_interface::TradeMode::ExactOut {
        require!(
            a.market.supports_exact_out,
            PipelineError::ExactOutUnsupported
        );
    }

    let hook_start = pipeline_strategy_interface::settlement::hook_split(
        ctx.remaining_accounts.len(),
        args.input_hook_accounts,
    )
    .ok_or(PipelineError::BadHookAccounts)?;
    let hook_accounts = &ctx.remaining_accounts[hook_start..];

    let in_tp_key = a.input_token_program.key();
    let out_tp_key = a.output_token_program.key();
    let input_before = token::checked_balance(a.trader_input.as_ref(), &input_mint, &in_tp_key)?;
    let output_before =
        token::OutputAccount::read(a.trader_output.as_ref(), &output_mint, &out_tp_key)?;
    let vault_before = token::checked_balance(a.input_vault.as_ref(), &input_mint, &in_tp_key)?;
    let input_decimals = token::decimals(a.input_mint.as_ref())?;

    token::transfer_checked(
        a.input_token_program.as_ref(),
        a.trader_input.as_ref(),
        a.input_mint.as_ref(),
        a.input_vault.as_ref(),
        a.trader.as_ref(),
        hook_accounts,
        args.amount_in,
        input_decimals,
        &[],
    )?;

    let hop = crate::HopAccounts {
        trader: a.trader.as_ref(),
        strategy_program: a.strategy_program.as_ref(),
        market: a.market.as_ref(),
        market_state: a.market_state.as_ref(),
        trader_input: a.trader_input.as_ref(),
        trader_output: a.trader_output.as_ref(),
        input_vault: a.input_vault.as_ref(),
        input_mint: a.input_mint.as_ref(),
        output_mint: a.output_mint.as_ref(),
        input_token_program: a.input_token_program.as_ref(),
        output_token_program: a.output_token_program.as_ref(),
        fee_account: a.referral_fee_account.as_ref(),
        remaining: ctx.remaining_accounts,
        input_hook_accounts: args.input_hook_accounts,
    };
    let request = pipeline_strategy_interface::SwapRequest {
        trade: pipeline_strategy_interface::TradeRequest {
            mode: args.mode,
            input_index: input_index as u8,
            output_index: output_index as u8,
            amount: match args.mode {
                pipeline_strategy_interface::TradeMode::ExactIn => args.amount_in,
                pipeline_strategy_interface::TradeMode::ExactOut => args.amount_out,
            },
            trader: Some(a.trader.key().to_bytes()),
            extra: args.extra,
        },
        amount_sent: args.amount_in,
        min_amount_out: args.min_amount_out,
    };
    crate::call_strategy_swap(&hop, &a.market, &request)?;

    let received = token::OutputAccount::read(a.trader_output.as_ref(), &output_mint, &out_tp_key)?
        .received_since(&output_before)?;
    let input_after = token::checked_balance(a.trader_input.as_ref(), &input_mint, &in_tp_key)?;
    let vault_after = token::checked_balance(a.input_vault.as_ref(), &input_mint, &in_tp_key)?;
    let s = engine::settle_with_fee_bps(
        input_before,
        input_after,
        output_before.amount,
        output_before.amount + received,
        vault_before,
        vault_after,
        args.amount_in,
        args.min_amount_out,
        effective_fee_bps,
        args.integrator_fee_bps,
        fee_on_output,
        integrator_on_output,
    )
    .map_err(map_engine_err)?;

    let mut pending_ledger_update: Option<engine::LedgerState> = None;
    if s.pipeline_fee > 0 {
        let vault_fee_before =
            token::checked_balance(a.referral_fee_account.as_ref(), &fee_mint, fee_tp.key)?;
        let fee_hooks = if fee_on_output {
            ctx.remaining_accounts
        } else {
            hook_accounts
        };
        token::transfer_checked(
            fee_tp,
            fee_from,
            fee_mint_info,
            a.referral_fee_account.as_ref(),
            a.trader.as_ref(),
            fee_hooks,
            s.pipeline_fee,
            token::decimals(fee_mint_info)?,
            &[],
        )?;
        // Credit strictly the net vault balance delta so Token-2022 transfer-fee mints
        // never under-collateralize the referral ledger.
        let vault_fee_after =
            token::checked_balance(a.referral_fee_account.as_ref(), &fee_mint, fee_tp.key)?;
        let net_fee_received = vault_fee_after.saturating_sub(vault_fee_before);
        if net_fee_received > 0 {
            let mut ls = a.primary_ledger.to_state();
            if trader_parent.is_some() || strategy_creator.is_some() {
                engine::credit_pending(&mut ls, net_fee_received).map_err(map_engine_err)?;
            } else {
                engine::credit_claimable(&mut ls, net_fee_received).map_err(map_engine_err)?;
            }
            pending_ledger_update = Some(ls);
            emit!(ReferralAccrued {
                owner: expected_entry_owner,
                mint: fee_mint,
                amount: net_fee_received,
                fee_bps: effective_fee_bps,
            });
        }
    }
    if s.integrator_fee > 0 {
        let int_acc = integrator.ok_or(PipelineError::MissingIntegratorFeeAccount)?;
        crate::charge_fee(
            &hop,
            integrator_on_output,
            int_acc,
            s.integrator_fee,
            hook_accounts,
        )?;
    }

    let output_end = token::checked_balance(a.trader_output.as_ref(), &output_mint, &out_tp_key)?;
    require!(
        output_end >= output_before.amount + s.kept,
        PipelineError::OutputDecreased
    );

    // Persist updated ledger and dual-ratchet state only after swap settlement succeeds.
    // Enforce dust immunity on actual `s.net_sent` (guards ExactOut where `args.amount_in`
    // is a maximum cap rather than the realized swap size).
    let persist_ratchet = s.net_sent >= cfg.min_reference_amount;
    if let Some(ls) = pending_ledger_update {
        ctx.accounts.primary_ledger.apply_state(&ls);
    }
    if persist_ratchet {
        ctx.accounts.referral_config.fast_last_slot = fast_state.last_slot;
        ctx.accounts.referral_config.fast_slot_hits = fast_state.slot_hits;
        ctx.accounts.actor_ratchet.last_slot = actor_state.last_slot;
        ctx.accounts.actor_ratchet.slot_hits = actor_state.slot_hits;
        ctx.accounts.actor_ratchet.slow_hits = actor_state.slow_hits;
    }

    let result = SwapResult {
        net_sent: s.net_sent,
        received: s.received,
        pipeline_fee: s.pipeline_fee,
        integrator_fee: s.integrator_fee,
        fee_mint,
    };
    let mut encoded = Vec::with_capacity(64);
    result.serialize(&mut encoded)?;
    set_return_data(&encoded);
    Ok(())
}

// ---------------------------------------------------------------------------------------
// Unit tests directly exercising `referral::engine`
// ---------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::engine::*;

    fn key(n: u8) -> [u8; 32] {
        let mut k = [0u8; 32];
        k[0] = n;
        k
    }

    fn ledger(owner: u8, mint: u8) -> LedgerState {
        LedgerState {
            owner: key(owner),
            mint: key(mint),
            claimable: 0,
            pending_upstream: 0,
            total_earned: 0,
            total_claimed: 0,
            total_forwarded: 0,
        }
    }

    #[test]
    fn route_fee_tiers_do_not_stack_above_cap() {
        let once = FeeTierConfig {
            default_fee_bps: FEE_TIER_LST_STABLE_BPS,
            route_fee_cap_bps: FEE_TIER_STANDARD_AMM_BPS,
            charge_mode: RouteChargeMode::OncePerRoute,
            passthrough_on_integrator: true,
        };
        let mut tr = RouteFeeTracker::new(once, 0, Some(1_000_000)).unwrap();
        assert_eq!(tr.next_hop_bps(Some(1)).unwrap(), 1);
        assert_eq!(tr.next_hop_bps(Some(25)).unwrap(), 0);
        assert_eq!(tr.next_hop_bps(Some(5)).unwrap(), 0);
        assert_eq!(tr.bps_used, 1);

        // Integrator passthrough drops protocol fee to 0 bps.
        let mut pt = RouteFeeTracker::new(once, 10, Some(1_000_000)).unwrap();
        assert_eq!(pt.next_hop_bps(Some(25)).unwrap(), 0);

        // CappedCumulative clamps at route_fee_cap_bps = 5 across 4 hops.
        let cum = FeeTierConfig {
            charge_mode: RouteChargeMode::CappedCumulative,
            ..once
        };
        let mut ct = RouteFeeTracker::new(cum, 0, Some(1_000_000)).unwrap();
        assert_eq!(ct.next_hop_bps(Some(2)).unwrap(), 2);
        assert_eq!(ct.next_hop_bps(Some(2)).unwrap(), 2);
        assert_eq!(ct.next_hop_bps(Some(5)).unwrap(), 1);
        assert_eq!(ct.next_hop_bps(Some(25)).unwrap(), 0);
        assert_eq!(ct.bps_used, 5);
    }

    #[test]
    fn cycle_proof_bind_and_opt_in_rebind() {
        let mut seq = 1u64;
        let root = bind_new_node(&mut seq, key(1), None, &[], 10, false, 0).unwrap();
        let a = bind_new_node(&mut seq, key(2), Some(&root), &[], 11, true, 100).unwrap();
        let b = bind_new_node(&mut seq, key(3), Some(&a), &[root], 12, false, 0).unwrap();
        assert_eq!((root.bind_seq, a.bind_seq, b.bind_seq), (1, 2, 3));

        // Self-referral rejected.
        assert_eq!(
            bind_new_node(&mut seq, key(2), Some(&a), &[], 13, false, 0),
            Err(EngineError::SelfReferral)
        );
        // Immutable node cannot rebind.
        let mut b_mut = b;
        assert_eq!(
            rebind_node(&mut b_mut, &root, &[], 500),
            Err(EngineError::RebindDisabled)
        );
        // Cooldown enforced on opt-in node.
        let mut a_mut = a;
        assert_eq!(
            rebind_node(&mut a_mut, &root, &[], 50),
            Err(EngineError::RebindCooldownActive)
        );
        // Cycle / descendant rebind rejected by strict bind_seq monotonicity.
        assert_eq!(
            rebind_node(&mut a_mut, &b, &[a, root], 200),
            Err(EngineError::BindSeqNotMonotonic)
        );
        // Rebinding to an earlier ancestor succeeds and preserves bind_seq.
        rebind_node(&mut a_mut, &root, &[], 200).unwrap();
        assert_eq!(a_mut.bind_seq, 2);
        assert_eq!(a_mut.parent, root.authority);
    }

    #[test]
    fn geometric_inline_and_deferred_conserve_exact_fee() {
        let fee = 100u64;
        let r = split_geometric_inline(fee, 8, DEFAULT_RATIO_BPS, SpillMode::FlushToDust).unwrap();
        assert_eq!(r.payouts, [50, 25, 12, 6, 3, 2, 1, 0]);
        assert_eq!(r.residual, 1);
        assert_eq!(r.deferred_remaining, 0);
        assert_eq!(r.total_accounted().unwrap(), fee);

        // Inline rejects depth > 8.
        assert_eq!(
            split_geometric_inline(fee, 9, DEFAULT_RATIO_BPS, SpillMode::FlushToDust),
            Err(EngineError::InlineDepthExceeded)
        );

        // Deferred matches inline on 100 units across 8 nodes and works at depth 100.
        let mut seq = 1u64;
        let mut nodes = Vec::new();
        let mut ledgers = Vec::new();
        for i in 0..100u8 {
            let parent = if i == 0 { None } else { nodes.last() };
            let n = bind_new_node(&mut seq, key(i + 1), parent, &[], i as u64, false, 0).unwrap();
            nodes.push(n);
            ledgers.push(ledger(i + 1, 99));
        }
        let mut dust = ledger(250, 99);
        let leaf_idx = nodes.len() - 1;
        credit_pending(&mut ledgers[leaf_idx], 1_000_000).unwrap();
        for i in (0..=leaf_idx).rev() {
            if ledgers[i].pending_upstream == 0 {
                continue;
            }
            if i == 0 {
                let (left, _) = ledgers.split_at_mut(1);
                crank_step(&nodes[0], &mut left[0], None, &mut dust, DEFAULT_RATIO_BPS).unwrap();
            } else {
                let (head, tail) = ledgers.split_at_mut(i);
                crank_step(
                    &nodes[i],
                    &mut tail[0],
                    Some((&nodes[i - 1], &mut head[i - 1])),
                    &mut dust,
                    DEFAULT_RATIO_BPS,
                )
                .unwrap();
            }
        }
        let sum_claimable: u64 = ledgers.iter().map(|l| l.claimable).sum();
        let sum_pending: u64 = ledgers.iter().map(|l| l.pending_upstream).sum();
        assert_eq!(sum_pending, 0);
        assert_eq!(sum_claimable + dust.claimable, 1_000_000);
        // Dust is strictly 0 or 1 at r = 1/2 when halted by earn == 0.
        assert!(dust.claimable <= 1);
    }

    #[test]
    fn unauthorized_claim_and_overclaim_rejected() {
        let mut l = ledger(1, 99);
        credit_claimable(&mut l, 500).unwrap();
        assert_eq!(
            claim_accrued(&mut l, key(2), 100),
            Err(EngineError::UnauthorizedClaim)
        );
        assert_eq!(
            claim_accrued(&mut l, key(1), 501),
            Err(EngineError::InsufficientClaimable)
        );
        assert_eq!(claim_accrued(&mut l, key(1), 200), Ok(200));
        assert_eq!(claim_accrued(&mut l, key(1), 0), Ok(300));
        assert_eq!((l.claimable, l.total_claimed), (0, 500));
    }

    #[test]
    fn dual_root_entry_split_conserves() {
        assert_eq!(
            split_entry_fee(100, true, true, 2_000).unwrap(),
            (80, 20, 0)
        );
        assert_eq!(
            split_entry_fee(100, true, false, 2_000).unwrap(),
            (100, 0, 0)
        );
        assert_eq!(
            split_entry_fee(100, false, true, 2_000).unwrap(),
            (0, 100, 0)
        );
        assert_eq!(
            split_entry_fee(100, false, false, 2_000).unwrap(),
            (0, 0, 100)
        );
        assert_eq!(
            split_entry_fee(100, true, true, 5_001),
            Err(EngineError::InvalidCreatorShareBps)
        );
    }

    #[test]
    fn slot_reference_fee_dual_ratchet_bystander_dust_and_decay() {
        let cfg = SlotReferenceFeeConfig::default();
        let mut fast = FastRatchetState::default();
        let mut bot = ActorRatchetState::default();
        let mut bystander = ActorRatchetState::default();

        // Bot spams 6 non-dust swaps in slot 100: escalates up/hit to cap_bps = 25.
        let mut bot_fees = Vec::new();
        for _ in 0..6 {
            let ev = evaluate_and_update_slot_fee(&cfg, &mut fast, &mut bot, 100, 50_000, false, 0)
                .unwrap();
            bot_fees.push(ev.fee_bps);
        }
        assert_eq!(bot_fees, vec![1, 1, 2, 5, 10, 17]);

        // Bystander arrives in the SAME busy slot 100: pays base_bps = 1 (immune to bot ordinal).
        let b_ev =
            evaluate_and_update_slot_fee(&cfg, &mut fast, &mut bystander, 100, 50_000, false, 0)
                .unwrap();
        assert_eq!(b_ev.fee_bps, 1);
        assert!(!b_ev.is_repeat_actor);

        // Bystander with integrator passthrough pays 0 bps even in busy slot 100.
        let bp_ev =
            evaluate_and_update_slot_fee(&cfg, &mut fast, &mut bystander, 100, 50_000, true, 5)
                .unwrap();
        assert_eq!(bp_ev.fee_bps, 0);

        // Dust swap (< 1_000) never advances fast or actor counters.
        let fast_before = fast;
        let by_before = bystander;
        let dust_ev =
            evaluate_and_update_slot_fee(&cfg, &mut fast, &mut bystander, 100, 999, false, 0)
                .unwrap();
        assert!(dust_ev.is_dust);
        assert_eq!(fast, fast_before);
        assert_eq!(bystander, by_before);

        // Repeat bot cannot dodge elevated fee using integrator passthrough.
        let dodge =
            evaluate_and_update_slot_fee(&cfg, &mut fast, &mut bot, 100, 50_000, true, 1).unwrap();
        assert_eq!(dodge.fee_bps, 25);

        // Quiet-side slow ratchet triggers on bot after 16 non-dust hits across slots.
        let mut slow_bot = ActorRatchetState::default();
        let mut slot = 200u64;
        for _ in 0..20 {
            slot += 1;
            let _ = evaluate_and_update_slot_fee(
                &cfg,
                &mut fast,
                &mut slow_bot,
                slot,
                50_000,
                false,
                0,
            )
            .unwrap();
        }
        let s_hot =
            evaluate_and_update_slot_fee(&cfg, &mut fast, &mut slow_bot, slot, 50_000, false, 0)
                .unwrap();
        assert!(s_hot.slow_bps > cfg.base_bps);

        // After full slow window elapsed, slow ratchet decays back to base_bps = 1.
        let s_cool = evaluate_and_update_slot_fee(
            &cfg,
            &mut fast,
            &mut slow_bot,
            slot + cfg.slow_window_slots,
            50_000,
            false,
            0,
        )
        .unwrap();
        assert_eq!(s_cool.fee_bps, cfg.base_bps);
    }
}
