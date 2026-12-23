// Fee maths, identical to `pipeline_strategy_interface::fees`. All fees round up, so a
// non-zero amount always pays at least one unit. Amounts are u64 values held in `bigint`.

import { BPS_DENOMINATOR, PIPELINE_FEE_BPS } from './constants.js';
import type { FeeSide } from './instructions.js';

export const U64_MAX = (1n << 64n) - 1n;
const U16_MAX = 0xffff;

function assertU64(name: string, value: bigint): void {
    if (value < 0n || value > U64_MAX) {
        throw new RangeError(`${name} must be a u64, got ${value}`);
    }
}

function assertU16(name: string, value: number): void {
    if (!Number.isInteger(value) || value < 0 || value > U16_MAX) {
        throw new RangeError(`${name} must be a u16, got ${value}`);
    }
}

/** `ceil(amount × bps / 10,000)`, or `null` if the result does not fit in a u64. */
export function ceilBps(amount: bigint, bps: bigint): bigint | null {
    assertU64('amount', amount);
    assertU64('bps', bps);
    const fee = (amount * bps + BPS_DENOMINATOR - 1n) / BPS_DENOMINATOR;
    return fee > U64_MAX ? null : fee;
}

/**
 * Pipeline's fee on what it is measured on: the input the trader parted with, or, when
 * the fee is taken in the output, what arrived in the trader's output account.
 */
export function pipelineFee(netSent: bigint): bigint {
    // 25 bps of any u64 fits in a u64.
    return ceilBps(netSent, PIPELINE_FEE_BPS)!;
}

/**
 * The side each fee of a trade is taken on: Pipeline's from `feeSideOf` (or
 * `feeSideByDefault`), the integrator's from `integratorFeeSide`.
 */
export type FeeSides = { pipeline: FeeSide; integrator: FeeSide };

const BOTH_ON_INPUT: FeeSides = { pipeline: 'input', integrator: 'input' };

/** The fees taken on `side` of `amount`, added up. */
function feesOn(side: FeeSide, amount: bigint, integratorFeeBps: number, sides: FeeSides): bigint {
    // Plain arithmetic, because an amount being searched for may pass the largest u64.
    const fee = (bps: bigint) => (amount * bps + BPS_DENOMINATOR - 1n) / BPS_DENOMINATOR;
    return (
        (sides.pipeline === side ? fee(PIPELINE_FEE_BPS) : 0n) +
        (sides.integrator === side ? fee(BigInt(integratorFeeBps)) : 0n)
    );
}

/** The combined rate, in basis points, of the fees taken on `side`. */
function rateOn(side: FeeSide, integratorFeeBps: number, sides: FeeSides): bigint {
    return (
        (sides.pipeline === side ? PIPELINE_FEE_BPS : 0n) + (sides.integrator === side ? BigInt(integratorFeeBps) : 0n)
    );
}

/**
 * The most a swap that sends `amountSent` to the strategy can take from the trader's input
 * account: the amount plus the fees taken in the input. `null` on u64 overflow.
 */
export function maxInputSpend(amountSent: bigint, integratorFeeBps: number, sides: FeeSides): bigint | null {
    assertU64('amountSent', amountSent);
    assertU16('integratorFeeBps', integratorFeeBps);
    const total = amountSent + feesOn('input', amountSent, integratorFeeBps, sides);
    return total > U64_MAX ? null : total;
}

/**
 * The largest amount to send to the strategy so that {@link maxInputSpend} stays within
 * `budget`. To sell a whole balance, pass it as the budget: with both fees in the output this
 * is all of it, and otherwise what leaves room for the fees on the input (at most two units
 * may be left over from rounding).
 */
export function amountForInputBudget(budget: bigint, integratorFeeBps: number, sides: FeeSides): bigint {
    assertU64('budget', budget);
    assertU16('integratorFeeBps', integratorFeeBps);
    // Start from the exact-rate estimate, then step down past rounding.
    let amount = (budget * BPS_DENOMINATOR) / (BPS_DENOMINATOR + rateOn('input', integratorFeeBps, sides));
    while (amount + feesOn('input', amount, integratorFeeBps, sides) > budget) {
        amount -= 1n;
    }
    return amount;
}

/**
 * The most a trader can spend on a swap when both fees are on its input:
 * {@link maxInputSpend} with both sides `'input'`. `null` on u64 overflow.
 */
export function maxTotalSpend(amountSent: bigint, integratorFeeBps: number): bigint | null {
    return maxInputSpend(amountSent, integratorFeeBps, BOTH_ON_INPUT);
}

/**
 * The largest amount to send to the strategy so that the total spend, including both fees on
 * the input, stays within `budget`. When a fee is taken in the output (selling for SOL, for
 * example) this leaves part of the budget unspent; use {@link amountForInputBudget}.
 */
export function amountForBudget(budget: bigint, integratorFeeBps: number): bigint {
    return amountForInputBudget(budget, integratorFeeBps, BOTH_ON_INPUT);
}

/**
 * The smallest amount arriving in the trader's output account that leaves them at least
 * `kept` after the fees taken there. This is what an exact-out quote asks the strategy for.
 * By default only Pipeline's fee is taken in the output. `null` if no u64 amount does (fees
 * of 100% or more leave nothing).
 */
export function receivedForKept(
    kept: bigint,
    integratorFeeBps = 0,
    sides: FeeSides = { pipeline: 'output', integrator: 'input' },
): bigint | null {
    assertU64('kept', kept);
    assertU16('integratorFeeBps', integratorFeeBps);
    if (kept === 0n) {
        return 0n;
    }
    const left = BPS_DENOMINATOR - rateOn('output', integratorFeeBps, sides);
    if (left <= 0n) {
        return null;
    }
    // The exact-rate estimate ignores that fees round up, so nothing smaller can do; step up
    // past the rounding.
    let received = (kept * BPS_DENOMINATOR + left - 1n) / left;
    while (received - feesOn('output', received, integratorFeeBps, sides) < kept) {
        received += 1n;
    }
    return received > U64_MAX ? null : received;
}

/**
 * What the trader keeps of `received` after the fees taken in the output; by default only
 * Pipeline's. Negative when the fees are more than what arrived, which the router refuses.
 */
export function keptAfterOutputFee(
    received: bigint,
    integratorFeeBps = 0,
    sides: FeeSides = { pipeline: 'output', integrator: 'input' },
): bigint {
    assertU64('received', received);
    assertU16('integratorFeeBps', integratorFeeBps);
    return received - feesOn('output', received, integratorFeeBps, sides);
}
