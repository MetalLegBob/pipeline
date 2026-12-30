// Exact BigInt math mirroring programs/pipeline/src/referral.rs (pipe-fee-tree),
// programs/strategy-lst/src/lib.rs, and programs/strategy-orca/src/constants.rs.
// License: Apache-2.0. Author: @staccoverflow (staccDOTsol).

import type { GeometricSplitDto } from './types.ts';

export const PIPELINE_PROGRAM_ID = 'PiPEf4fFBpYXCtgfiWgVWzZNXnq2wZ7bnXidJCTwf34';
export const SPL_STAKE_POOL_PROGRAM_ID = 'SPoo1Ku8WFXoNDMHPsrGSTSG1Y47rzgn41SLUNakuHy';
export const SANCTUM_STAKE_POOL_PROGRAM_ID = 'SP12tWFxD9oJsVWNavTTBZvMbA6gkAmxtVgxdqvyvhY';
export const PERMISSIONLESS_LST_ENGINE_ID = '5f7YRhNMtZxAANQQV4B78keMFGiz8gTvAHA4p3Dj3kLp';
export const CANONICAL_WHIRLPOOL_PROGRAM_ID = 'whirLbMiicVdio4qvUfM5KAg6Ct8VwpYzGff3uctyCc';
export const STACC_WHIRLPOOL_CONFIG_AUTHORITY = '12Nqk2jyA3XNe3rPxAaLFixytmohnMrBfCsdwrCfWNm2';

export const BPS_DENOMINATOR = 10_000n;
export const U64_MAX = (1n << 64n) - 1n;
export const LEGACY_MAX_FEE_BPS = 25;
export const DEFAULT_RATIO_BPS = 5_000;
export const MIN_RATIO_BPS = 1_000;
export const MAX_RATIO_BPS = 7_500;
export const SLOW_HIT_SCALE = 1_000n;

export const ORCA_INVENTORY_SUMMARY = {
    totalConfigs: 384,
    configsWithNoPools: 123,
    totalPools: 1_832,
    poolsWithLiquiditySnapshot: 207,
    standardPoolsManifested: 1_649,
    adaptiveSkippedPools: 183,
    targetProtocolFeeRate: 1,
    legacyProtocolFeeRate: 2_500,
} as const;

export interface SlotFeeConfig {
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

export const DEFAULT_SLOT_FEE_CONFIG: SlotFeeConfig = {
    baseBps: 1,
    capBps: 25,
    minReferenceAmount: 1_000n,
    fastFreeReferences: 2,
    fastRepeatThreshold: 3,
    fastFloorBps: 1,
    fastDecayPerSlot: 0xffff_ffff,
    slowFreeReferences: 16,
    slowFloorBps: 1,
    slowWindowSlots: 150n,
};

export function ceilBps(amount: bigint, bps: number): bigint {
    if (amount < 0n || amount > U64_MAX) throw new RangeError('amount out of u64 range');
    if (!Number.isInteger(bps) || bps < 0 || bps > 10_000) throw new RangeError('invalid bps');
    if (amount === 0n || bps === 0) return 0n;
    const q = (amount * BigInt(bps) + BPS_DENOMINATOR - 1n) / BPS_DENOMINATOR;
    if (q > U64_MAX) throw new RangeError('ceilBps overflow');
    return q;
}

export function computeGeometricSplit(
    feeAmount: bigint,
    ratioBps = DEFAULT_RATIO_BPS,
    maxLevels = 64,
): GeometricSplitDto {
    if (feeAmount < 0n || feeAmount > U64_MAX) throw new RangeError('feeAmount out of u64 range');
    if (!Number.isInteger(ratioBps) || ratioBps < MIN_RATIO_BPS || ratioBps > MAX_RATIO_BPS) {
        throw new RangeError('ratioBps must be in [1000, 7500]');
    }
    if (!Number.isInteger(maxLevels) || maxLevels < 0 || maxLevels > 256) {
        throw new RangeError('maxLevels must be in [0, 256]');
    }
    const r = BigInt(ratioBps);
    const steps: { level: number; earn: string; forward: string }[] = [];
    let remaining = feeAmount;
    let sumEarned = 0n;
    let dustShortCircuit = false;

    for (let level = 0; level < maxLevels && remaining > 0n; level += 1) {
        const earn = (remaining * r) / BPS_DENOMINATOR;
        if (earn === 0n) {
            dustShortCircuit = true;
            break;
        }
        const forward = remaining - earn;
        steps.push({ level, earn: earn.toString(), forward: forward.toString() });
        sumEarned += earn;
        remaining = forward;
    }

    const totalAccounted = sumEarned + remaining;
    return {
        feeAmount: feeAmount.toString(),
        ratioBps,
        steps,
        residualDust: remaining.toString(),
        totalAccounted: totalAccounted.toString(),
        dustShortCircuit,
        conserved: totalAccounted === feeAmount,
    };
}

export function computeRouteFeeBps(
    hopTiersBps: readonly number[],
    mode: 'once_per_route' | 'capped_cumulative' = 'once_per_route',
    routeFeeCapBps = LEGACY_MAX_FEE_BPS,
    passthroughOnIntegrator = false,
    integratorFeeBps = 0,
): { hopFeesBps: number[]; totalBps: number; legacyFlatBps: number; savingsBps: number } {
    if (!Number.isInteger(routeFeeCapBps) || routeFeeCapBps < 0 || routeFeeCapBps > LEGACY_MAX_FEE_BPS) {
        throw new RangeError('invalid routeFeeCapBps');
    }
    let used = 0;
    const hopFeesBps: number[] = [];
    for (let i = 0; i < hopTiersBps.length; i += 1) {
        const tier = hopTiersBps[i] ?? 0;
        if (!Number.isInteger(tier) || tier < 0 || tier > LEGACY_MAX_FEE_BPS) {
            throw new RangeError('invalid hop tier');
        }
        const resolved = passthroughOnIntegrator && integratorFeeBps > 0 ? 0 : Math.min(tier, routeFeeCapBps);
        const applied =
            mode === 'once_per_route' ? (i === 0 ? resolved : 0) : Math.min(resolved, Math.max(0, routeFeeCapBps - used));
        used += applied;
        hopFeesBps.push(applied);
    }
    const legacyFlatBps = hopTiersBps.length * LEGACY_MAX_FEE_BPS;
    return { hopFeesBps, totalBps: used, legacyFlatBps, savingsBps: Math.max(0, legacyFlatBps - used) };
}

export function decayFastHits(lastSlot: bigint, slotHits: number, slot: bigint, decayPerSlot: number): number {
    if (slot <= lastSlot) return slotHits;
    if (decayPerSlot === 0xffff_ffff) return 0;
    const drop = (slot - lastSlot) * BigInt(decayPerSlot);
    if (drop >= BigInt(slotHits)) return 0;
    return slotHits - Number(drop);
}

export function decaySlowHits(lastSlot: bigint, slowHits: bigint, slot: bigint, windowSlots: bigint): bigint {
    if (windowSlots <= 0n) return 0n;
    if (slot <= lastSlot) return slowHits;
    const dt = slot - lastSlot;
    if (dt >= windowSlots) return 0n;
    return (slowHits * (windowSlots - dt)) / windowSlots;
}

function quadBps(baseBps: number, capBps: number, floorBps: number, hits: bigint, freeRefs: number): number {
    const free = BigInt(freeRefs);
    const n = hits > free ? hits - free : 0n;
    const raw = BigInt(baseBps) + BigInt(floorBps) * n * n;
    const clamped = raw > BigInt(capBps) ? BigInt(capBps) : raw;
    return Number(clamped < BigInt(baseBps) ? BigInt(baseBps) : clamped);
}

export function evaluateSlotReferenceFee(params: {
    cfg?: SlotFeeConfig;
    fastLastSlot: bigint;
    fastSlotHits: number;
    actorLastSlot: bigint;
    actorSlotHits: number;
    actorSlowHits: bigint;
    slot: bigint;
    amount: bigint;
    passthroughOnIntegrator?: boolean;
    integratorFeeBps?: number;
}): {
    feeBps: number;
    fastBps: number;
    slowBps: number;
    isDust: boolean;
    isRepeatActor: boolean;
    nextFastLastSlot: bigint;
    nextFastSlotHits: number;
    nextActorLastSlot: bigint;
    nextActorSlotHits: number;
    nextActorSlowHits: bigint;
} {
    const cfg = params.cfg ?? DEFAULT_SLOT_FEE_CONFIG;
    if (cfg.capBps > LEGACY_MAX_FEE_BPS || cfg.baseBps > cfg.capBps) {
        throw new RangeError('invalid ratchet bounds');
    }
    const isDust = params.amount < cfg.minReferenceAmount;
    const dFast = decayFastHits(params.fastLastSlot, params.fastSlotHits, params.slot, cfg.fastDecayPerSlot);
    const dActorSlot = params.slot > params.actorLastSlot ? 0 : params.actorSlotHits;
    const dSlow = decaySlowHits(params.actorLastSlot, params.actorSlowHits, params.slot, cfg.slowWindowSlots);

    const effFast = isDust ? dFast : Math.min(0xffff_ffff, dFast + 1);
    const effActorSlot = isDust ? dActorSlot : Math.min(0xffff_ffff, dActorSlot + 1);
    const effSlow = isDust ? dSlow : dSlow + SLOW_HIT_SCALE;

    const isRepeatActor = effActorSlot >= cfg.fastRepeatThreshold;
    const rawFastBps = quadBps(cfg.baseBps, cfg.capBps, cfg.fastFloorBps, BigInt(effFast), cfg.fastFreeReferences);
    const fastBps = isRepeatActor ? rawFastBps : cfg.baseBps;
    const slowBps = quadBps(cfg.baseBps, cfg.capBps, cfg.slowFloorBps, effSlow / SLOW_HIT_SCALE, cfg.slowFreeReferences);
    const combined = Math.min(cfg.capBps, Math.max(cfg.baseBps, Math.max(fastBps, slowBps)));
    const feeBps =
        (params.passthroughOnIntegrator ?? false) && (params.integratorFeeBps ?? 0) > 0 && combined === cfg.baseBps
            ? 0
            : combined;

    return {
        feeBps,
        fastBps,
        slowBps,
        isDust,
        isRepeatActor,
        nextFastLastSlot: isDust ? params.fastLastSlot : params.slot > params.fastLastSlot ? params.slot : params.fastLastSlot,
        nextFastSlotHits: isDust ? params.fastSlotHits : effFast,
        nextActorLastSlot: isDust
            ? params.actorLastSlot
            : params.slot > params.actorLastSlot
              ? params.slot
              : params.actorLastSlot,
        nextActorSlotHits: isDust ? params.actorSlotHits : effActorSlot,
        nextActorSlowHits: isDust ? params.actorSlowHits : effSlow,
    };
}

export function quoteLstSwapPreview(params: {
    totalLamports: bigint;
    poolTokenSupply: bigint;
    depositFeeBps: number;
    withdrawFeeBps: number;
    t22TransferFeeBps: number;
    amountIn: bigint;
    direction: 'sol_to_lst' | 'lst_to_sol';
}): bigint {
    if (params.totalLamports <= 0n || params.poolTokenSupply <= 0n) {
        throw new RangeError('zero stake pool supply');
    }
    if (params.direction === 'sol_to_lst') {
        const fee = ceilBps(params.amountIn, params.depositFeeBps);
        const net = params.amountIn > fee ? params.amountIn - fee : 0n;
        return (net * params.poolTokenSupply) / params.totalLamports;
    }
    const t22 = ceilBps(params.amountIn, params.t22TransferFeeBps);
    const netLst = params.amountIn > t22 ? params.amountIn - t22 : 0n;
    const raw = (netLst * params.totalLamports) / params.poolTokenSupply;
    const wfee = ceilBps(raw, params.withdrawFeeBps);
    return raw > wfee ? raw - wfee : 0n;
}
