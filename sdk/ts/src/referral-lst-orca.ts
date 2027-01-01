// Additive TypeScript helpers for Pipeline referral tree, SlotReferenceFee dual ratchet,
// LST strategies (SPL/Sanctum Stake Pool + Multi-LST Basket), and Orca Whirlpools adapter
// (canonical + stacc grandfathered WhirlpoolsConfigs).
//
// License: Apache-2.0. Author: @staccoverflow (staccDOTsol).
// Pure functions have zero runtime dependencies; PDA helpers use `@solana/kit`.

import { getAddressEncoder, getProgramDerivedAddress, type Address } from '@solana/kit';

import { BPS_DENOMINATOR, PIPELINE_PROGRAM_ADDRESS } from './constants.js';

export const REFERRAL_SEEDS = {
    config: new TextEncoder().encode('referral-config'),
    node: new TextEncoder().encode('referral'),
    ledger: new TextEncoder().encode('referral-ledger'),
    strategyReferral: new TextEncoder().encode('strategy-referral'),
    actorRatchet: new TextEncoder().encode('actor-ratchet'),
    vault: new TextEncoder().encode('referral-vault'),
} as const;

export const LST_PROGRAM_IDS = {
    splStakePool: 'SPoo1Ku8WFXoNDMHPsrGSTSG1Y47rzgn41SLUNakuHy',
    sanctumStakePool: 'SP12tWFxD9oJsVWNavTTBZvMbA6gkAmxtVgxdqvyvhY',
    permissionlessLstEngine: '5f7YRhNMtZxAANQQV4B78keMFGiz8gTvAHA4p3Dj3kLp',
} as const;

export const ORCA_CONSTANTS = {
    canonicalWhirlpoolProgram: 'whirLbMiicVdio4qvUfM5KAg6Ct8VwpYzGff3uctyCc',
    canonicalMainnetConfig: '2LecshUwdy9xi7meFgHtFJQNSKk4KdTrcpvaB56dP2NQ',
    staccConfigAuthority: '12Nqk2jyA3XNe3rPxAaLFixytmohnMrBfCsdwrCfWNm2',
    staccTargetProtocolFeeRate: 1,
    legacyProtocolFeeRate: 2_500,
    feeRateDenominator: 1_000_000n,
    protocolFeeDenominator: 10_000n,
    grandfatheredConfigs: 384,
    grandfatheredPoolsTotal: 1_832,
    grandfatheredPoolsStandard: 1_649,
    grandfatheredPoolsAdaptiveSkipped: 183,
} as const;

export const REFERRAL_LIMITS = {
    legacyMaxFeeBps: 25,
    feeTierPassthroughBps: 0,
    feeTierLstStableBps: 1,
    feeTierTightStableBps: 2,
    feeTierStandardAmmBps: 5,
    defaultRatioBps: 5_000,
    minRatioBps: 1_000,
    maxRatioBps: 7_500,
    maxCreatorShareBps: 5_000,
    maxInlineDepth: 8,
    maxAncestorWalk: 64,
    slowHitScale: 1_000n,
    defaultFastFreeReferences: 2,
    defaultFastRepeatThreshold: 3,
    defaultFastFloorBps: 1,
    defaultSlowFreeReferences: 16,
    defaultSlowFloorBps: 1,
    defaultSlowWindowSlots: 150n,
    defaultMinReferenceAmount: 1_000n,
    maxPoolFeeBps: 500,
} as const;

export const U64_MAX = (1n << 64n) - 1n;
const U32_MAX = 0xffff_ffffn;

export type RouteChargeMode = 'once_per_route' | 'capped_cumulative';
export type DustRecipient = 'treasury' | 'strategy_claim';

export interface GeometricStep {
    level: number;
    earn: bigint;
    forward: bigint;
}

export interface GeometricSplitResult {
    feeAmount: bigint;
    ratioBps: number;
    steps: GeometricStep[];
    residualDust: bigint;
    totalAccounted: bigint;
    dustShortCircuit: boolean;
    conserved: boolean;
}

export interface SlotReferenceFeeConfig {
    baseBps: number;
    capBps: number;
    minReferenceAmount: bigint;
    fastFreeReferences: number;
    fastRepeatThreshold: number;
    fastFloorBps: number;
    fastDecayPerSlot: number;
    slowFreeReferences: number;
    slowFloorBps: number;
    slowWindowSlots: bigint;
}

export interface FastRatchetState {
    lastSlot: bigint;
    slotHits: number;
}

export interface ActorRatchetState {
    lastSlot: bigint;
    slotHits: number;
    slowHits: bigint;
}

export interface SlotFeeEvaluation {
    feeBps: number;
    fastBps: number;
    slowBps: number;
    isDust: boolean;
    isRepeatActor: boolean;
    nextFast: FastRatchetState;
    nextActor: ActorRatchetState;
}

export interface StakePoolSnapshotInput {
    stakePoolProgram: string;
    totalLamports: bigint;
    poolTokenSupply: bigint;
    depositFeeBps: number;
    withdrawFeeBps: number;
    t22TransferFeeBps: number;
    verifiedSolBacked: boolean;
}

export interface OrcaConfigPinPolicy {
    mode: 'canonical' | 'pinned_config';
    expectedConfig: string;
    maxProtocolFeeRate: number;
    expectedFeeAuthority: string | null;
}

export const DEFAULT_SLOT_FEE_CONFIG: SlotReferenceFeeConfig = {
    baseBps: REFERRAL_LIMITS.feeTierLstStableBps,
    capBps: REFERRAL_LIMITS.legacyMaxFeeBps,
    minReferenceAmount: REFERRAL_LIMITS.defaultMinReferenceAmount,
    fastFreeReferences: REFERRAL_LIMITS.defaultFastFreeReferences,
    fastRepeatThreshold: REFERRAL_LIMITS.defaultFastRepeatThreshold,
    fastFloorBps: REFERRAL_LIMITS.defaultFastFloorBps,
    fastDecayPerSlot: 0xffff_ffff,
    slowFreeReferences: REFERRAL_LIMITS.defaultSlowFreeReferences,
    slowFloorBps: REFERRAL_LIMITS.defaultSlowFloorBps,
    slowWindowSlots: REFERRAL_LIMITS.defaultSlowWindowSlots,
};

const addrEncoder = getAddressEncoder();

function encodeAddr(addr: Address): Uint8Array {
    return addrEncoder.encode(addr) as Uint8Array;
}

async function findPda(seeds: Uint8Array[], programAddress: Address = PIPELINE_PROGRAM_ADDRESS): Promise<Address> {
    const [pda] = await getProgramDerivedAddress({ programAddress, seeds });
    return pda;
}

export function referralConfigPda(): Promise<Address> {
    return findPda([REFERRAL_SEEDS.config]);
}

export function referralNodePda(authority: Address): Promise<Address> {
    return findPda([REFERRAL_SEEDS.node, encodeAddr(authority)]);
}

export function referralLedgerPda(owner: Address, mint: Address): Promise<Address> {
    return findPda([REFERRAL_SEEDS.ledger, encodeAddr(owner), encodeAddr(mint)]);
}

export function strategyReferralPda(market: Address): Promise<Address> {
    return findPda([REFERRAL_SEEDS.strategyReferral, encodeAddr(market)]);
}

export function actorRatchetPda(trader: Address): Promise<Address> {
    return findPda([REFERRAL_SEEDS.actorRatchet, encodeAddr(trader)]);
}

export function referralVaultPda(): Promise<Address> {
    return findPda([REFERRAL_SEEDS.vault]);
}

function assertU64(label: string, value: bigint): void {
    if (value < 0n || value > U64_MAX) {
        throw new RangeError(`${label} must be u64, got ${value.toString()}`);
    }
}

export function ceilBpsChecked(amount: bigint, bps: number): bigint {
    assertU64('amount', amount);
    if (!Number.isInteger(bps) || bps < 0 || bps > 10_000) {
        throw new RangeError(`bps must be integer in [0, 10000], got ${bps}`);
    }
    if (amount === 0n || bps === 0) return 0n;
    const q = (amount * BigInt(bps) + BPS_DENOMINATOR - 1n) / BPS_DENOMINATOR;
    if (q > U64_MAX) throw new RangeError('ceilBps overflow');
    return q;
}

export function mulDivFloor(a: bigint, b: bigint, den: bigint): bigint {
    assertU64('a', a);
    assertU64('b', b);
    assertU64('den', den);
    if (den === 0n) throw new RangeError('division by zero');
    const q = (a * b) / den;
    if (q > U64_MAX) throw new RangeError('mulDivFloor overflow');
    return q;
}

/**
 * Exact geometric referral split matching `programs/pipeline/src/referral.rs`:
 *   earn = floor(remaining * ratioBps / 10_000)
 *   forward = remaining - earn
 *   if earn == 0 -> flush remaining to residualDust (zero stuck dust)
 */
export function computeGeometricSplit(
    feeAmount: bigint,
    ratioBps: number = REFERRAL_LIMITS.defaultRatioBps,
    maxLevels: number = REFERRAL_LIMITS.maxAncestorWalk,
): GeometricSplitResult {
    assertU64('feeAmount', feeAmount);
    if (
        !Number.isInteger(ratioBps) ||
        ratioBps < REFERRAL_LIMITS.minRatioBps ||
        ratioBps > REFERRAL_LIMITS.maxRatioBps
    ) {
        throw new RangeError(`ratioBps must be in [1000, 7500], got ${ratioBps}`);
    }
    if (!Number.isInteger(maxLevels) || maxLevels < 0 || maxLevels > 256) {
        throw new RangeError(`maxLevels must be in [0, 256], got ${maxLevels}`);
    }

    const ratio = BigInt(ratioBps);
    const steps: GeometricStep[] = [];
    let remaining = feeAmount;
    let sumEarned = 0n;
    let dustShortCircuit = false;

    for (let level = 0; level < maxLevels && remaining > 0n; level += 1) {
        const earn = (remaining * ratio) / BPS_DENOMINATOR;
        if (earn === 0n) {
            dustShortCircuit = true;
            break;
        }
        const forward = remaining - earn;
        steps.push({ level, earn, forward });
        sumEarned += earn;
        remaining = forward;
    }

    const residualDust = remaining;
    const totalAccounted = sumEarned + residualDust;
    return {
        feeAmount,
        ratioBps,
        steps,
        residualDust,
        totalAccounted,
        dustShortCircuit,
        conserved: totalAccounted === feeAmount,
    };
}

/** Dual-root entry split matching `split_entry_fee` in `referral.rs`. */
export function splitDualRootEntry(
    feeAmount: bigint,
    creatorShareBps: number,
): { traderTree: bigint; strategyTree: bigint } {
    assertU64('feeAmount', feeAmount);
    if (!Number.isInteger(creatorShareBps) || creatorShareBps < 0 || creatorShareBps > REFERRAL_LIMITS.maxCreatorShareBps) {
        throw new RangeError(`creatorShareBps must be in [0, 5000], got ${creatorShareBps}`);
    }
    const strategyTree = (feeAmount * BigInt(creatorShareBps)) / BPS_DENOMINATOR;
    return { traderTree: feeAmount - strategyTree, strategyTree };
}

/** Computes multi-hop route fee bps under OncePerRoute or CappedCumulative mode. */
export function computeRouteFeeBps(
    hopTiersBps: readonly number[],
    mode: RouteChargeMode = 'once_per_route',
    routeFeeCapBps: number = REFERRAL_LIMITS.legacyMaxFeeBps,
    passthroughOnIntegrator = true,
    integratorFeeBps = 0,
): { hopFeesBps: number[]; totalBps: number; legacyFlatBps: number; savingsBps: number } {
    if (!Number.isInteger(routeFeeCapBps) || routeFeeCapBps < 0 || routeFeeCapBps > REFERRAL_LIMITS.legacyMaxFeeBps) {
        throw new RangeError(`routeFeeCapBps must be in [0, 25], got ${routeFeeCapBps}`);
    }
    let used = 0;
    const hopFeesBps: number[] = [];
    for (let i = 0; i < hopTiersBps.length; i += 1) {
        const tier = hopTiersBps[i] ?? 0;
        if (!Number.isInteger(tier) || tier < 0 || tier > REFERRAL_LIMITS.legacyMaxFeeBps) {
            throw new RangeError(`hop tier must be in [0, 25], got ${tier}`);
        }
        const resolved =
            passthroughOnIntegrator && integratorFeeBps > 0 ? 0 : Math.min(tier, routeFeeCapBps);
        let applied = 0;
        if (mode === 'once_per_route') {
            applied = i === 0 ? resolved : 0;
        } else {
            const rem = Math.max(0, routeFeeCapBps - used);
            applied = Math.min(resolved, rem);
        }
        used += applied;
        hopFeesBps.push(applied);
    }
    const legacyFlatBps = hopTiersBps.length * REFERRAL_LIMITS.legacyMaxFeeBps;
    return {
        hopFeesBps,
        totalBps: used,
        legacyFlatBps,
        savingsBps: Math.max(0, legacyFlatBps - used),
    };
}

export function decayFastHits(state: FastRatchetState, slot: bigint, decayPerSlot: number): number {
    if (slot <= state.lastSlot) return state.slotHits;
    if (decayPerSlot === 0xffff_ffff) return 0;
    const dt = slot - state.lastSlot;
    const drop = dt * BigInt(decayPerSlot);
    if (drop >= BigInt(state.slotHits)) return 0;
    return state.slotHits - Number(drop);
}

export function decaySlowHits(state: ActorRatchetState, slot: bigint, windowSlots: bigint): bigint {
    if (windowSlots <= 0n) return 0n;
    if (slot <= state.lastSlot) return state.slowHits;
    const dt = slot - state.lastSlot;
    if (dt >= windowSlots) return 0n;
    return (state.slowHits * (windowSlots - dt)) / windowSlots;
}

function quadraticRatchetBps(
    baseBps: number,
    capBps: number,
    floorBps: number,
    hits: bigint,
    freeRefs: number,
): number {
    const free = BigInt(freeRefs);
    const n = hits > free ? hits - free : 0n;
    const raw = BigInt(baseBps) + BigInt(floorBps) * n * n;
    const bounded = raw > BigInt(capBps) ? BigInt(capBps) : raw;
    return Number(bounded < BigInt(baseBps) ? BigInt(baseBps) : bounded);
}

/**
 * Pure mirror of `engine::evaluate_and_update_slot_fee` from `programs/pipeline/src/referral.rs`.
 * Guarantees bystander immunity, quiet-side slow scoping, dust immunity, and anti-bypass.
 */
export function evaluateSlotReferenceFee(
    cfg: SlotReferenceFeeConfig,
    fast: FastRatchetState,
    actor: ActorRatchetState,
    slot: bigint,
    amount: bigint,
    passthroughOnIntegrator: boolean,
    integratorFeeBps: number,
): SlotFeeEvaluation {
    if (cfg.capBps > REFERRAL_LIMITS.legacyMaxFeeBps || cfg.baseBps > cfg.capBps) {
        throw new RangeError('invalid ratchet base/cap bps');
    }
    if (cfg.fastRepeatThreshold < 2 || cfg.fastDecayPerSlot === 0 || cfg.slowWindowSlots <= 0n) {
        throw new RangeError('invalid ratchet config');
    }
    assertU64('amount', amount);

    const isDust = amount < cfg.minReferenceAmount;
    const decayedFast = decayFastHits(fast, slot, cfg.fastDecayPerSlot);
    const decayedActorSlot = slot > actor.lastSlot ? 0 : actor.slotHits;
    const decayedSlow = decaySlowHits(actor, slot, cfg.slowWindowSlots);

    const effFastBig = isDust
        ? BigInt(decayedFast)
        : BigInt(decayedFast) + 1n > U32_MAX
          ? U32_MAX
          : BigInt(decayedFast) + 1n;
    const effActorBig = isDust
        ? BigInt(decayedActorSlot)
        : BigInt(decayedActorSlot) + 1n > U32_MAX
          ? U32_MAX
          : BigInt(decayedActorSlot) + 1n;
    const effSlow = isDust ? decayedSlow : decayedSlow + REFERRAL_LIMITS.slowHitScale;

    const isRepeatActor = effActorBig >= BigInt(cfg.fastRepeatThreshold);
    const rawFastBps = quadraticRatchetBps(cfg.baseBps, cfg.capBps, cfg.fastFloorBps, effFastBig, cfg.fastFreeReferences);
    const fastBps = isRepeatActor ? rawFastBps : cfg.baseBps;
    const slowWhole = effSlow / REFERRAL_LIMITS.slowHitScale;
    const slowBps = quadraticRatchetBps(cfg.baseBps, cfg.capBps, cfg.slowFloorBps, slowWhole, cfg.slowFreeReferences);

    const combined = Math.min(cfg.capBps, Math.max(cfg.baseBps, Math.max(fastBps, slowBps)));
    const feeBps =
        passthroughOnIntegrator && integratorFeeBps > 0 && combined === cfg.baseBps
            ? REFERRAL_LIMITS.feeTierPassthroughBps
            : combined;

    const nextFast: FastRatchetState = isDust
        ? { ...fast }
        : {
              lastSlot: slot > fast.lastSlot ? slot : fast.lastSlot,
              slotHits: Number(effFastBig),
          };
    const nextActor: ActorRatchetState = isDust
        ? { ...actor }
        : {
              lastSlot: slot > actor.lastSlot ? slot : actor.lastSlot,
              slotHits: Number(effActorBig),
              slowHits: effSlow,
          };

    return { feeBps, fastBps, slowBps, isDust, isRepeatActor, nextFast, nextActor };
}

/** Exact floor-rounded LST->lamports quote matching `programs/strategy-lst/src/lib.rs`. */
export function quoteLstToLamports(snapshot: StakePoolSnapshotInput, lstAmount: bigint): bigint {
    assertU64('lstAmount', lstAmount);
    validateStakePoolSnapshot(snapshot);
    const t22Fee = ceilBpsChecked(lstAmount, snapshot.t22TransferFeeBps);
    const netLst = lstAmount > t22Fee ? lstAmount - t22Fee : 0n;
    const rawLamports = mulDivFloor(netLst, snapshot.totalLamports, snapshot.poolTokenSupply);
    const withdrawFee = ceilBpsChecked(rawLamports, snapshot.withdrawFeeBps);
    return rawLamports > withdrawFee ? rawLamports - withdrawFee : 0n;
}

/** Exact floor-rounded lamports->LST quote matching `programs/strategy-lst/src/lib.rs`. */
export function quoteLamportsToLst(snapshot: StakePoolSnapshotInput, lamportsIn: bigint): bigint {
    assertU64('lamportsIn', lamportsIn);
    validateStakePoolSnapshot(snapshot);
    const depositFee = ceilBpsChecked(lamportsIn, snapshot.depositFeeBps);
    const netLamports = lamportsIn > depositFee ? lamportsIn - depositFee : 0n;
    return mulDivFloor(netLamports, snapshot.poolTokenSupply, snapshot.totalLamports);
}

export function validateStakePoolSnapshot(snapshot: StakePoolSnapshotInput): void {
    const allowed = new Set<string>([
        LST_PROGRAM_IDS.splStakePool,
        LST_PROGRAM_IDS.sanctumStakePool,
        LST_PROGRAM_IDS.permissionlessLstEngine,
    ]);
    if (!allowed.has(snapshot.stakePoolProgram)) {
        throw new Error(`Invalid stake pool program pin: ${snapshot.stakePoolProgram}`);
    }
    if (!snapshot.verifiedSolBacked) {
        throw new Error('Unbacked LST rejected');
    }
    if (snapshot.poolTokenSupply <= 0n || snapshot.totalLamports <= 0n) {
        throw new Error('Zero stake pool supply or lamports');
    }
    if (
        snapshot.depositFeeBps < 0 ||
        snapshot.depositFeeBps > REFERRAL_LIMITS.maxPoolFeeBps ||
        snapshot.withdrawFeeBps < 0 ||
        snapshot.withdrawFeeBps > REFERRAL_LIMITS.maxPoolFeeBps ||
        snapshot.t22TransferFeeBps < 0 ||
        snapshot.t22TransferFeeBps >= 10_000
    ) {
        throw new Error('Invalid LST pool or Token-2022 fee bps');
    }
}

/** Validates an Orca pool against a `strategy-orca` pinning policy (including 1-bp stacc configs). */
export function verifyOrcaConfigPin(
    policy: OrcaConfigPinPolicy,
    pool: {
        whirlpoolsConfig: string;
        feeAuthority: string;
        protocolFeeRate: number;
        feeTierIndexSeed: number;
        tickSpacing: number;
    },
): { ok: true; protocolFeeRate: number } | { ok: false; reason: string } {
    if (pool.feeTierIndexSeed !== pool.tickSpacing) {
        return { ok: false, reason: 'adaptive_fee_pool_unsupported' };
    }
    if (pool.protocolFeeRate < 0 || pool.protocolFeeRate > policy.maxProtocolFeeRate) {
        return { ok: false, reason: `protocol_fee_rate_${pool.protocolFeeRate}_exceeds_${policy.maxProtocolFeeRate}` };
    }
    if (policy.mode === 'pinned_config') {
        if (pool.whirlpoolsConfig !== policy.expectedConfig) {
            return { ok: false, reason: 'whirlpools_config_mismatch' };
        }
        if (policy.expectedFeeAuthority && pool.feeAuthority !== policy.expectedFeeAuthority) {
            return { ok: false, reason: 'fee_authority_mismatch' };
        }
    }
    return { ok: true, protocolFeeRate: pool.protocolFeeRate };
}

/** Q64.64 spot price helper for Orca Whirlpool exact-in preview (floor rounded). */
export function quoteOrcaSpotExactIn(
    sqrtPriceX64: bigint,
    amountIn: bigint,
    aToB: boolean,
    lpFeeRate: number,
): { lpFee: bigint; netIn: bigint; amountOut: bigint } {
    assertU64('amountIn', amountIn);
    if (sqrtPriceX64 <= 0n) throw new RangeError('sqrtPriceX64 must be positive');
    if (!Number.isInteger(lpFeeRate) || lpFeeRate < 0 || lpFeeRate > 60_000) {
        throw new RangeError('lpFeeRate must be in [0, 60000]');
    }
    const lpFee = (amountIn * BigInt(lpFeeRate) + ORCA_CONSTANTS.feeRateDenominator - 1n) / ORCA_CONSTANTS.feeRateDenominator;
    const netIn = amountIn > lpFee ? amountIn - lpFee : 0n;
    const q128 = 1n << 128n;
    const priceNum = sqrtPriceX64 * sqrtPriceX64;
    const amountOut = aToB ? (netIn * priceNum) / q128 : (netIn * q128) / priceNum;
    return { lpFee, netIn, amountOut: amountOut > U64_MAX ? U64_MAX : amountOut };
}
