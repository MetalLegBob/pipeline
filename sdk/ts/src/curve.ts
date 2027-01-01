// Pipeline UBC, the bonding curve that launches tokens and graduates them into any registered
// AMM (https://github.com/MetalLegBob/pipeline-ubc): setup data, the curve account,
// addresses and custom-action builders. Mirrors `pipeline_client::curve` in Rust; the
// cross-language fixtures in `test/curve-fixtures.json` pin every byte.

import {
    AccountRole,
    address,
    appendTransactionMessageInstructions,
    compileTransaction,
    compressTransactionMessageUsingAddressLookupTables,
    createTransactionMessage,
    fixCodecSize,
    getAddressCodec,
    getAddressEncoder,
    getBytesCodec,
    getDiscriminatedUnionCodec,
    getI64Codec,
    getProgramDerivedAddress,
    getStructCodec,
    getU16Codec,
    getU64Codec,
    getTransactionEncoder,
    getU8Codec,
    getUnitCodec,
    isSolanaError,
    pipe,
    setTransactionMessageFeePayer,
    setTransactionMessageLifetimeUsingBlockhash,
    SOLANA_ERROR__TRANSACTION__TOO_MANY_ACCOUNT_ADDRESSES,
    type AccountMeta,
    type Address,
    type Blockhash,
    type Codec,
    type ReadonlyUint8Array,
} from '@solana/kit';

import {
    getBorshBoolCodec,
    getBorshBytesCodec,
    getBorshOptionCodec,
    getBorshStringCodec,
    startsWith,
} from './codecs.js';
import {
    ASSOCIATED_TOKEN_PROGRAM_ADDRESS,
    COMPUTE_BUDGET_PROGRAM_ADDRESS,
    NATIVE_MINT_ADDRESS,
    SYSTEM_PROGRAM_ADDRESS,
    TOKEN_2022_NATIVE_MINT_ADDRESS,
    TOKEN_2022_PROGRAM_ADDRESS,
} from './constants.js';
import {
    createMarket,
    initFeeAccount,
    lookupTableTransactions,
    marketLookupTableAddresses,
    recordLookupTable,
    registerExistingMarket,
    type PipelineInstruction,
} from './instructions.js';
import { EXTENSION_TYPES, type MintInspection } from './inspect.js';
import { associatedTokenAddress, feeAccountPda, feeAuthorityPda, marketPda, strategyPda } from './pda.js';

export const CURVE_PROGRAM_ADDRESS: Address = address('ETrmUegraeyB7B6fXBfANmV7w9aEwM3wUEUzFHqo5zAb');
/** New-mint launches create a Token-2022 mint. */
export const CURVE_NEW_MINT_TOKEN_PROGRAM: Address = TOKEN_2022_PROGRAM_ADDRESS;
/** Mint order in a curve market: the launched token, then the quote token. */
export const CURVE_TOKEN_INDEX = 0;
export const CURVE_QUOTE_INDEX = 1;
/** A complete curve may graduate until this long after completion; then it refunds. */
export const CURVE_GRADUATION_WINDOW_SECONDS = 3n * 24n * 60n * 60n;
/**
 * 0.015 SOL that every launch's creator puts up, on top of the launch's rent and within
 * `maxCreatorLamports`. {@link claimBounty} pays it to whoever graduates the curve and sets
 * its market up on Pipeline.
 */
export const CURVE_GRADUATION_BOUNTY_LAMPORTS = 15_000_000n;
/** The default price tolerance at graduation: within 1% of the price the curve offered. */
export const CURVE_DEFAULT_PRICE_TOLERANCE_BPS = 100;
/** A price tolerance of 100% turns graduation's price check off. */
export const CURVE_PRICE_CHECK_OFF = 10_000;

/** `sha256("global:<name>")[..8]` of the curve's custom actions. */
export const CURVE_DISCRIMINATORS = {
    graduate: new Uint8Array([45, 235, 225, 181, 17, 218, 64, 130]),
    fundCurve: new Uint8Array([107, 84, 250, 5, 251, 214, 240, 30]),
    claimCreatorFees: new Uint8Array([0, 23, 125, 234, 156, 118, 134, 89]),
    setFeeRecipient: new Uint8Array([227, 18, 215, 42, 237, 246, 151, 66]),
    claimAllocation: new Uint8Array([19, 148, 128, 46, 220, 171, 177, 43]),
    claimLeftover: new Uint8Array([190, 204, 42, 80, 135, 145, 76, 104]),
    redeem: new Uint8Array([184, 12, 86, 149, 70, 196, 97, 225]),
    cancelLaunch: new Uint8Array([120, 69, 17, 7, 41, 48, 40, 37]),
    claimBounty: new Uint8Array([225, 157, 163, 238, 239, 169, 75, 226]),
    returnBounty: new Uint8Array([159, 85, 98, 5, 185, 184, 197, 32]),
} as const;

/**
 * `sha256("account:CurveV1_5")[..8]`. Curves from before the account had a version byte
 * (`Curve`, `CurveV1_1`, `CurveV1_2`) don't decode.
 */
export const CURVE_ACCOUNT_DISCRIMINATOR = new Uint8Array([109, 184, 105, 146, 226, 212, 84, 187]);
/** The account layout {@link Curve} describes: the first byte after the discriminator. */
export const CURVE_LAYOUT_VERSION = 1;

const u8 = getU8Codec;
const u16 = getU16Codec;
const u64 = getU64Codec;
const i64 = getI64Codec;
const bool = getBorshBoolCodec;
const pubkey = getAddressCodec;
const bytes = getBorshBytesCodec;
const string = getBorshStringCodec;

// ---------------------------------------------------------------------------------------
// Setup data
// ---------------------------------------------------------------------------------------

export type Launch =
    | {
          __kind: 'NewMint';
          decimals: number;
          name: string;
          symbol: string;
          uri: string;
          /** May update the metadata later; `null` freezes it. */
          metadataAuthority: Address | null;
      }
    | { __kind: 'ExistingMint'; leftoverRecipient: Address };

export function getLaunchCodec(): Codec<Launch> {
    return getDiscriminatedUnionCodec([
        [
            'NewMint',
            getStructCodec([
                ['decimals', u8()],
                ['name', string()],
                ['symbol', string()],
                ['uri', string()],
                ['metadataAuthority', getBorshOptionCodec(pubkey())],
            ]),
        ],
        ['ExistingMint', getStructCodec([['leftoverRecipient', pubkey()]])],
    ]) as unknown as Codec<Launch>;
}

/** What happens to LP tokens or positions the graduation target issues. */
export type LpPolicy = { __kind: 'Locked' } | { __kind: 'Burn' } | { __kind: 'Creator'; owner: Address };

export function getLpPolicyCodec(): Codec<LpPolicy> {
    return getDiscriminatedUnionCodec([
        ['Locked', getUnitCodec()],
        ['Burn', getUnitCodec()],
        ['Creator', getStructCodec([['owner', pubkey()]])],
    ]) as unknown as Codec<LpPolicy>;
}

/** The curve's `create_market` setup data. */
export type CurveInitParams = {
    launch: Launch;
    totalSupply: bigint;
    /** Share of `totalSupply` sold on the curve, in basis points. */
    soldBps: number;
    /**
     * Share seeded into the graduated pool; below `soldBps`. The rest of the supply is the
     * creator allocation, locked until graduation.
     */
    poolBps: number;
    graduationThreshold: bigint;
    curveFeeBps: number;
    feeRecipient: Address;
    allocationOwner: Address;
    vestSeconds: bigint;
    launchFeeBps: number;
    launchFeeSlots: bigint;
    tradingDelaySlots: bigint;
    /** 0 for none; otherwise the curve refunds if it hasn't completed this many seconds after opening. */
    deadlineSeconds: bigint;
    targetProgram: Address;
    targetSeedData: ReadonlyUint8Array;
    lpPolicy: LpPolicy;
    graduationReward: bigint;
    /** How far the graduated pool's mid price may be from the curve's offer. 10,000 turns the check off. */
    priceToleranceBps: number;
};

export function getCurveInitParamsCodec(): Codec<CurveInitParams> {
    return getStructCodec([
        ['launch', getLaunchCodec()],
        ['totalSupply', u64()],
        ['soldBps', u16()],
        ['poolBps', u16()],
        ['graduationThreshold', u64()],
        ['curveFeeBps', u16()],
        ['feeRecipient', pubkey()],
        ['allocationOwner', pubkey()],
        ['vestSeconds', i64()],
        ['launchFeeBps', u16()],
        ['launchFeeSlots', u64()],
        ['tradingDelaySlots', u64()],
        ['deadlineSeconds', i64()],
        ['targetProgram', pubkey()],
        ['targetSeedData', bytes()],
        ['lpPolicy', getLpPolicyCodec()],
        ['graduationReward', u64()],
        ['priceToleranceBps', u16()],
    ]) as unknown as Codec<CurveInitParams>;
}

/**
 * A pump.fun-style launch of a new 6-decimal token against SOL: 1 billion supply, 79.31%
 * sold on the curve and 20.69% seeded into the pool (about 30 SOL of virtual quote),
 * graduating after raising 85 SOL, with a 0.5% creator fee to `creator`, no allocation,
 * launch fee or deadline and a 1% price tolerance. Mirrors `InitParams::new_token` in Rust.
 */
export function newTokenParams(input: {
    name: string;
    symbol: string;
    uri: string;
    creator: Address;
    targetProgram: Address;
    targetSeedData: ReadonlyUint8Array;
}): CurveInitParams {
    return {
        launch: {
            __kind: 'NewMint',
            decimals: 6,
            name: input.name,
            symbol: input.symbol,
            uri: input.uri,
            metadataAuthority: null,
        },
        totalSupply: 1_000_000_000_000_000n,
        soldBps: 7_931,
        poolBps: 2_069,
        graduationThreshold: 85_000_000_000n,
        curveFeeBps: 50,
        feeRecipient: input.creator,
        allocationOwner: input.creator,
        vestSeconds: 0n,
        launchFeeBps: 0,
        launchFeeSlots: 0n,
        tradingDelaySlots: 0n,
        deadlineSeconds: 0n,
        targetProgram: input.targetProgram,
        targetSeedData: input.targetSeedData,
        lpPolicy: { __kind: 'Locked' },
        graduationReward: 0n,
        priceToleranceBps: CURVE_DEFAULT_PRICE_TOLERANCE_BPS,
    };
}

/** A launch's curve, derived from its split. Mirrors `pipeline_curve_math::Shape`. */
export type CurveShape = {
    virtualQuote: bigint;
    virtualTokens: bigint;
    /** Tokens sold along the curve. */
    curveTokens: bigint;
    /** Tokens reserved for the graduated pool. */
    graduationTokens: bigint;
    /** The creator allocation. */
    allocation: bigint;
    /** Rounding dust; it joins the pool's reserve at graduation. */
    leftover: bigint;
};

/** Why a split is refused. Mirrors `pipeline_curve_math::SplitError`. */
export type CurveSplitError = 'SharesAbove100Percent' | 'PoolNotBelowSold' | 'Zero' | 'Overflow';

const U64_MAX = (1n << 64n) - 1n;
const U128_MAX = (1n << 128n) - 1n;

/**
 * The smallest exact virtual quote, `P·T / (S − P)`, the program accepts
 * (`pipeline_curve_math::MIN_VIRTUAL_QUOTE`). Below it, the curve's rounding would hand
 * whoever completes the curve more than about 0.1% of the raise.
 */
export const CURVE_MIN_VIRTUAL_QUOTE = 1_000n;

/**
 * Whether a solved split's exact virtual quote `P·T / (S − P)` is at least
 * {@link CURVE_MIN_VIRTUAL_QUOTE}; the program refuses the launch with `BadSplit` otherwise.
 * Mirrors `Shape::has_enough_virtual_quote`.
 */
export function curveHasEnoughVirtualQuote(shape: CurveShape, threshold: bigint): boolean {
    return shape.graduationTokens * threshold >= CURVE_MIN_VIRTUAL_QUOTE * (shape.curveTokens - shape.graduationTokens);
}

/**
 * With graduation's price check on, each side of the least pool must be at least this
 * divided by the tolerance in basis points, in raw units (200,000 at the default 1%), and
 * at least {@link CURVE_PRICE_CHECK_LEAST_SIDE};
 * otherwise the program refuses the launch with `PoolTooSmallForPriceCheck`, because the
 * probes' rounding alone could fail every graduation. Mirrors `PRICE_CHECK_SIDE_FACTOR`.
 */
export const CURVE_PRICE_CHECK_SIDE_FACTOR = 20_000_000n;
/** The least each side of that pool may be at any tolerance below 100%. */
export const CURVE_PRICE_CHECK_LEAST_SIDE = 20_000n;

/**
 * The least pool graduation can offer a completed curve: the threshold less the reward in
 * quote, and the tokens worth that at the final price (at most the pool and leftover
 * shares). `null` if either is 0. Mirrors the least seed `pipeline_init_market` computes.
 */
export function curveLeastPool(
    shape: CurveShape,
    threshold: bigint,
    reward: bigint,
): { quote: bigint; tokens: bigint } | null {
    const quote = threshold - reward;
    const vq = shape.virtualQuote + threshold;
    const vt = shape.virtualTokens - shape.curveTokens;
    const cap = shape.graduationTokens + shape.leftover;
    const worth = (quote * vt) / vq;
    const tokens = worth < cap ? worth : cap;
    return quote > 0n && tokens > 0n ? { quote, tokens } : null;
}

/**
 * Whether the program would refuse the launch because its least pool is too small for
 * graduation's price check (see {@link CURVE_PRICE_CHECK_SIDE_FACTOR}). Always `false`
 * with the check off (tolerance 10,000). The program measures each side after two of its
 * mint's transfer fees; this ignores them, so a launch with a transfer fee needs more.
 */
export function curvePoolTooSmallForPriceCheck(
    shape: CurveShape,
    threshold: bigint,
    reward: bigint,
    priceToleranceBps: number,
): boolean {
    if (priceToleranceBps >= CURVE_PRICE_CHECK_OFF || priceToleranceBps <= 0) {
        return false;
    }
    const tolerance = BigInt(priceToleranceBps);
    const byTolerance = (CURVE_PRICE_CHECK_SIDE_FACTOR + tolerance - 1n) / tolerance;
    const least = byTolerance > CURVE_PRICE_CHECK_LEAST_SIDE ? byTolerance : CURVE_PRICE_CHECK_LEAST_SIDE;
    const pool = curveLeastPool(shape, threshold, reward);
    return pool === null || pool.quote < least || pool.tokens < least;
}

/**
 * The curve a split implies, exactly as the program derives it (`solve_split` in
 * `pipeline-curve-math`), or why the program would refuse it with `BadSplit`. With `S`
 * sold, `P` pooled and `T` the threshold: `V = ceil(P·T / (S − P))` and
 * `virtualTokens = S + floor(P·(V + T) / T)`, so the pool opens at the final price.
 * The program also refuses a split whose completed curve couldn't graduate (with the
 * graduation reward taken out); that check isn't repeated here.
 */
export function solveCurveSplit(
    totalSupply: bigint,
    soldBps: number,
    poolBps: number,
    threshold: bigint,
): CurveShape | CurveSplitError {
    const shares = BigInt(soldBps) + BigInt(poolBps);
    if (shares > 10_000n) {
        return 'SharesAbove100Percent';
    }
    const share = (bps: bigint) => (totalSupply * bps) / 10_000n;
    const s = share(BigInt(soldBps));
    const p = share(BigInt(poolBps));
    const allocation = share(10_000n - shares);
    // Each share rounds down by less than one unit, so the dust is at most 2.
    const leftover = totalSupply - s - p - allocation;
    if (s <= p) {
        return 'PoolNotBelowSold';
    }
    if (p === 0n || threshold === 0n) {
        return 'Zero';
    }
    const gap = s - p;
    const virtualQuote = (p * threshold + gap - 1n) / gap;
    if (virtualQuote > U64_MAX) {
        return 'Overflow';
    }
    // The program computes P·(V + T) in 128 bits and refuses it if it overflows.
    const product = p * (virtualQuote + threshold);
    if (product > U128_MAX) {
        return 'Overflow';
    }
    const virtualTokens = s + product / threshold;
    if (virtualTokens > U64_MAX) {
        return 'Overflow';
    }
    return {
        virtualQuote,
        virtualTokens,
        curveTokens: s,
        graduationTokens: p,
        allocation,
        leftover,
    };
}

// ---------------------------------------------------------------------------------------
// The curve account
// ---------------------------------------------------------------------------------------

/**
 * `Refunding` is set by the first `redeem`; refunds open earlier (see {@link curveRefundsOpen}).
 * `Cancelled` is an existing-mint launch closed by {@link cancelLaunch}.
 */
export const CurveStatus = {
    AwaitingFunds: 0,
    Trading: 1,
    Complete: 2,
    Graduated: 3,
    Refunding: 4,
    Cancelled: 5,
} as const;
export type CurveStatus = (typeof CurveStatus)[keyof typeof CurveStatus];

export type Curve = {
    /** {@link CURVE_LAYOUT_VERSION}. */
    version: number;
    status: CurveStatus;
    newMint: boolean;
    paramsHash: ReadonlyUint8Array;
    tokenMint: Address;
    quoteMint: Address;
    tokenVault: Address;
    quoteVault: Address;
    tokenProgram: Address;
    quoteProgram: Address;
    marketSigner: Address;
    virtualQuote: bigint;
    virtualTokens: bigint;
    curveTokens: bigint;
    graduationTokens: bigint;
    threshold: bigint;
    sold: bigint;
    raised: bigint;
    totalSupply: bigint;
    creatorFees: bigint;
    launchFees: bigint;
    tokenReserve: bigint;
    quoteReserve: bigint;
    curveFeeBps: number;
    feeRecipient: Address;
    allocationOwner: Address;
    allocationTotal: bigint;
    allocationClaimed: bigint;
    vestSeconds: bigint;
    launchFeeBps: number;
    launchFeeSlots: bigint;
    tradingDelaySlots: bigint;
    startSlot: bigint;
    tradingOpensSlot: bigint;
    /** When the curve opened, as a Unix timestamp (0 until an existing-mint curve is funded). */
    openedAt: bigint;
    deadlineSeconds: bigint;
    targetProgram: Address;
    targetSeedData: ReadonlyUint8Array;
    lpRecipient: Address;
    leftoverRecipient: Address;
    leftoverOwed: bigint;
    graduationReward: bigint;
    priceToleranceBps: number;
    completedAt: bigint;
    graduatedAt: bigint;
    graduatedProgram: Address;
    graduatedMarketState: Address;
    /** Refunds: the quote shared out and the tokens it is shared between, fixed by the first `redeem`. */
    refundQuote: bigint;
    refundTokens: bigint;
    /** Tokens redeemed so far. */
    redeemed: bigint;
    bump: number;
};

export function getCurveCodec(): Codec<Curve> {
    return getStructCodec([
        ['version', u8()],
        ['status', u8()],
        ['newMint', bool()],
        ['paramsHash', fixCodecSize(getBytesCodec(), 32)],
        ['tokenMint', pubkey()],
        ['quoteMint', pubkey()],
        ['tokenVault', pubkey()],
        ['quoteVault', pubkey()],
        ['tokenProgram', pubkey()],
        ['quoteProgram', pubkey()],
        ['marketSigner', pubkey()],
        ['virtualQuote', u64()],
        ['virtualTokens', u64()],
        ['curveTokens', u64()],
        ['graduationTokens', u64()],
        ['threshold', u64()],
        ['sold', u64()],
        ['raised', u64()],
        ['totalSupply', u64()],
        ['creatorFees', u64()],
        ['launchFees', u64()],
        ['tokenReserve', u64()],
        ['quoteReserve', u64()],
        ['curveFeeBps', u16()],
        ['feeRecipient', pubkey()],
        ['allocationOwner', pubkey()],
        ['allocationTotal', u64()],
        ['allocationClaimed', u64()],
        ['vestSeconds', i64()],
        ['launchFeeBps', u16()],
        ['launchFeeSlots', u64()],
        ['tradingDelaySlots', u64()],
        ['startSlot', u64()],
        ['tradingOpensSlot', u64()],
        ['openedAt', i64()],
        ['deadlineSeconds', i64()],
        ['targetProgram', pubkey()],
        ['targetSeedData', bytes()],
        ['lpRecipient', pubkey()],
        ['leftoverRecipient', pubkey()],
        ['leftoverOwed', u64()],
        ['graduationReward', u64()],
        ['priceToleranceBps', u16()],
        ['completedAt', i64()],
        ['graduatedAt', i64()],
        ['graduatedProgram', pubkey()],
        ['graduatedMarketState', pubkey()],
        ['refundQuote', u64()],
        ['refundTokens', u64()],
        ['redeemed', u64()],
        ['bump', u8()],
    ]) as unknown as Codec<Curve>;
}

/**
 * Decodes a curve account (checking its discriminator and layout version). Anchor accounts
 * are allocated at their maximum size, so bytes after the encoded value are ignored. `null`
 * if it isn't one.
 */
export function decodeCurve(data: ReadonlyUint8Array): Curve | null {
    if (
        !startsWith(data, CURVE_ACCOUNT_DISCRIMINATOR) ||
        data[CURVE_ACCOUNT_DISCRIMINATOR.length] !== CURVE_LAYOUT_VERSION
    ) {
        return null;
    }
    try {
        return getCurveCodec().decode(data.subarray(CURVE_ACCOUNT_DISCRIMINATOR.length));
    } catch {
        return null;
    }
}

// ---------------------------------------------------------------------------------------
// Graduation window, deadline and refunds
// ---------------------------------------------------------------------------------------

/**
 * When trading stops if the curve hasn't completed, as a Unix timestamp, or `null` if it
 * has no deadline or is still waiting for its supply. Mirrors `Curve::deadline`.
 */
export function curveDeadline(curve: Curve): bigint | null {
    return curve.deadlineSeconds > 0n && curve.status !== CurveStatus.AwaitingFunds
        ? curve.openedAt + curve.deadlineSeconds
        : null;
}

/**
 * When a complete curve can no longer graduate and refunds open, as a Unix timestamp, or
 * `null` unless the curve is complete. Mirrors `Curve::graduation_closes_at`.
 */
export function curveGraduationClosesAt(curve: Curve): bigint | null {
    return curve.status === CurveStatus.Complete ? curve.completedAt + CURVE_GRADUATION_WINDOW_SECONDS : null;
}

/**
 * Whether holders may `redeem` at Unix time `now`, as the program decides it: the curve
 * already refunds, a complete curve's graduation window has closed, or a trading curve's
 * deadline has passed. Mirrors `Curve::refunds_open`.
 */
export function curveRefundsOpen(curve: Curve, now: bigint): boolean {
    switch (curve.status) {
        case CurveStatus.Refunding:
            return true;
        case CurveStatus.Complete: {
            const closesAt = curveGraduationClosesAt(curve);
            return closesAt !== null && now >= closesAt;
        }
        case CurveStatus.Trading: {
            const deadline = curveDeadline(curve);
            return deadline !== null && now >= deadline;
        }
        default:
            return false;
    }
}

/**
 * Whether a trading curve's deadline has passed at Unix time `now`, so the program refuses
 * to quote or trade it (`TradingClosed`).
 */
export function curveTradingClosed(curve: Curve, now: bigint): boolean {
    const deadline = curveDeadline(curve);
    return curve.status === CurveStatus.Trading && deadline !== null && now >= deadline;
}

/**
 * The refund rate `{ quote, tokens }`: `quote` shared between `tokens`. Fixed once the
 * curve is `Refunding`; before that, what the first `redeem` would fix given the quote
 * vault's balance. After the graduation window that is the vault less the creator's
 * unclaimed curve fees; at a deadline, only the quote raised (donations go to the fee
 * recipient, and launch fees stay in the curve for good). Over `sold` either way. Mirrors `Curve::refund_rate`.
 */
export function curveRefundRate(curve: Curve, quoteVaultBalance: bigint): { quote: bigint; tokens: bigint } {
    if (curve.status === CurveStatus.Refunding) {
        return { quote: curve.refundQuote, tokens: curve.refundTokens };
    }
    const held = quoteVaultBalance > curve.creatorFees ? quoteVaultBalance - curve.creatorFees : 0n;
    const quote = curve.status === CurveStatus.Trading && curve.raised < held ? curve.raised : held;
    return { quote, tokens: curve.sold };
}

/**
 * What a refund pays for `tokens` returned to a curve whose refund pool is `pool` quote
 * for `sold` tokens: `floor(tokens × pool / sold)`. `null` if `tokens` is more than `sold`
 * or nothing was sold. Mirrors `pipeline_curve_math::refund_payout`.
 */
export function refundPayout(tokens: bigint, pool: bigint, sold: bigint): bigint | null {
    if (sold === 0n || tokens > sold) {
        return null;
    }
    return (tokens * pool) / sold;
}

// ---------------------------------------------------------------------------------------
// Addresses
// ---------------------------------------------------------------------------------------

const addressBytes = getAddressEncoder();

function keyBytes(key: Address): Uint8Array {
    return addressBytes.encode(key) as Uint8Array;
}

async function find(seeds: Uint8Array[]): Promise<Address> {
    const [pda] = await getProgramDerivedAddress({ programAddress: CURVE_PROGRAM_ADDRESS, seeds });
    return pda;
}

const utf8 = new TextEncoder();

/**
 * The address of the mint a new-mint launch creates: `["mint", mint key]`. `mintKey` is a
 * fresh keypair's address; the keypair signs the launch and is never needed again.
 */
export function newMintAddress(mintKey: Address): Promise<Address> {
    return find([utf8.encode('mint'), keyBytes(mintKey)]);
}

/**
 * The curve of a new-mint launch: `["curve", mint]`. `mint` is the mint's own address
 * ({@link newMintAddress}), not its mint key.
 */
export function curveForNewMint(mint: Address): Promise<Address> {
    return find([utf8.encode('curve'), keyBytes(mint)]);
}

/** The curve of an existing-mint launch: `["curve", mint, quote_mint, sha256(init data)]`. */
export async function curveForExistingMint(
    mint: Address,
    quoteMint: Address,
    initData: ReadonlyUint8Array,
): Promise<Address> {
    const hash = new Uint8Array(await crypto.subtle.digest('SHA-256', Uint8Array.from(initData)));
    return find([utf8.encode('curve'), keyBytes(mint), keyBytes(quoteMint), hash]);
}

/** Owns the graduation escrows and signs for the target: `["seed", curve]`. */
export function curveSeedAuthority(curve: Address): Promise<Address> {
    return find([utf8.encode('seed'), keyBytes(curve)]);
}

/** Lends the caller's bounded SOL to the target during graduation: `["rent", curve]`. */
export function curveRentPayer(curve: Address): Promise<Address> {
    return find([utf8.encode('rent'), keyBytes(curve)]);
}

/** Holds LP for curves with `LpPolicy::Locked`: `["lp", curve]`. */
export function curveLpLock(curve: Address): Promise<Address> {
    return find([utf8.encode('lp'), keyBytes(curve)]);
}

// ---------------------------------------------------------------------------------------
// Instructions
// ---------------------------------------------------------------------------------------

const ro = (a: Address): AccountMeta => ({ address: a, role: AccountRole.READONLY });
const rw = (a: Address): AccountMeta => ({ address: a, role: AccountRole.WRITABLE });
const roSigner = (a: Address): AccountMeta => ({ address: a, role: AccountRole.READONLY_SIGNER });
const rwSigner = (a: Address): AccountMeta => ({ address: a, role: AccountRole.WRITABLE_SIGNER });

function curveInstruction(accounts: AccountMeta[], data: Uint8Array): PipelineInstruction {
    return { programAddress: CURVE_PROGRAM_ADDRESS, accounts, data };
}

function withArgs(discriminator: Uint8Array, args: Uint8Array = new Uint8Array()): Uint8Array {
    const data = new Uint8Array(discriminator.length + args.length);
    data.set(discriminator);
    data.set(args, discriminator.length);
    return data;
}

/**
 * `create_market` for a curve. For a new mint, pass a fresh keypair's address as `mintKey`
 * and its {@link newMintAddress} as `tokenMint`; the keypair signs the transaction. Leave
 * `mintKey` out for an existing mint. Send the market's fee accounts in a separate
 * transaction: a launch fills a transaction by itself.
 *
 * The launch passes the target (`params.targetProgram`) and its router registration, and
 * fails unless the target's `pipeline_check_seed` accepts the seed the launch would offer
 * it at graduation. `checkAccounts` are passed after them for a target whose check reads
 * more; the curve hands them to it read-only and not signing.
 */
export async function createLaunch(input: {
    creator: Address;
    tokenMint: Address;
    mintKey?: Address;
    tokenProgram: Address;
    quoteMint: Address;
    quoteProgram: Address;
    params: CurveInitParams;
    maxCreatorLamports: bigint;
    checkAccounts?: readonly AccountMeta[];
}): Promise<PipelineInstruction> {
    const initData = getCurveInitParamsCodec().encode(input.params);
    const mintKey = await launchMintKey(input);
    const curve = mintKey
        ? await curveForNewMint(input.tokenMint)
        : await curveForExistingMint(input.tokenMint, input.quoteMint, initData);
    return createMarket({
        creator: input.creator,
        strategyProgram: CURVE_PROGRAM_ADDRESS,
        marketState: curve,
        marketStateSigns: false,
        initData,
        maxCreatorLamports: input.maxCreatorLamports,
        strategyAccounts: [
            rw(input.tokenMint),
            ro(input.quoteMint),
            rw(await associatedTokenAddress(curve, input.tokenMint, input.tokenProgram)),
            rw(await associatedTokenAddress(curve, input.quoteMint, input.quoteProgram)),
            ro(input.tokenProgram),
            ro(input.quoteProgram),
            ro(ASSOCIATED_TOKEN_PROGRAM_ADDRESS),
            ro(input.params.targetProgram),
            ro(await strategyPda(input.params.targetProgram)),
            ...(mintKey ? [roSigner(mintKey)] : []),
            ...(input.checkAccounts ?? []),
        ],
    });
}

/**
 * The mint key of a new-mint launch, or `null` for an existing mint. Throws if the launch's
 * `mintKey` and `tokenMint` don't belong together.
 */
async function launchMintKey(input: {
    tokenMint: Address;
    mintKey?: Address;
    params: CurveInitParams;
}): Promise<Address | null> {
    if (input.params.launch.__kind === 'ExistingMint') {
        if (input.mintKey) throw new Error('mintKey is only for a launch that creates its mint');
        return null;
    }
    if (!input.mintKey) throw new Error('a new mint needs a mintKey: the address of a fresh keypair that signs');
    if (input.tokenMint !== (await newMintAddress(input.mintKey))) {
        throw new Error("a new mint's tokenMint must be newMintAddress(mintKey)");
    }
    return input.mintKey;
}

/**
 * Token-2022 extensions an existing mint may have: none of them can create, seize or
 * freeze units. A transfer hook is allowed with any program and authority (it can refuse
 * transfers, which `inspectMint` flags as `transfer-hook` and `transfer-hook-authority`
 * rather than the curve refusing it), and a transfer fee only without authorities (see
 * {@link existingMintProblems}).
 */
export const CURVE_EXISTING_MINT_EXTENSIONS: readonly number[] = [
    EXTENSION_TYPES.MetadataPointer,
    EXTENSION_TYPES.TokenMetadata,
    EXTENSION_TYPES.GroupPointer,
    EXTENSION_TYPES.TokenGroup,
    EXTENSION_TYPES.GroupMemberPointer,
    EXTENSION_TYPES.TokenGroupMember,
    EXTENSION_TYPES.InterestBearingConfig,
    EXTENSION_TYPES.ScaledUiAmount,
    EXTENSION_TYPES.MintCloseAuthority,
    EXTENSION_TYPES.TransferHook,
    EXTENSION_TYPES.TransferFeeConfig,
];

const EXTENSION_NAMES = new Map<number, string>(Object.entries(EXTENSION_TYPES).map(([name, type]) => [type, name]));

/**
 * Why the curve would refuse to launch an existing mint (`UnsafeExistingMint`), as
 * readable problems; empty if it may launch. The program refuses a mint with a mint or
 * freeze authority, or with any Token-2022 extension that could create, seize or freeze
 * units: only {@link CURVE_EXISTING_MINT_EXTENSIONS} are allowed. A transfer hook is never a
 * problem, whatever its program and authority: a hook program can refuse holders'
 * transfers, even after graduation, but that is flagged to buyers (the mint's `flags`
 * include `transfer-hook` and `transfer-hook-authority`) rather than refused. A transfer
 * fee is allowed only without a configuration or withdrawal authority, and with no change
 * still to come: its newer fee must already be in force at `epoch` (the current epoch) or
 * charge the same rate and cap as the older one. Pass `mint` from `inspectMint` or
 * `decodeMint`. The program checks this at setup and again when the curve opens; the curve also opens only holding exactly its supply
 * (see {@link existingMintFundingProblem}). Mirrors the program's `existing_mint_supply`.
 */
export function existingMintProblems(mint: MintInspection, epoch: bigint): string[] {
    const problems: string[] = [];
    if (mint.mintAuthority !== null) {
        problems.push('The mint still has a mint authority, so more tokens could be minted. Revoke it first.');
    }
    if (mint.freezeAuthority !== null) {
        problems.push('The mint has a freeze authority, so token accounts could be frozen. Revoke it first.');
    }
    for (const type of mint.extensionTypes) {
        const name = EXTENSION_NAMES.get(type) ?? `extension ${type}`;
        if (!CURVE_EXISTING_MINT_EXTENSIONS.includes(type)) {
            problems.push(`The mint has the ${name} extension, which the curve refuses.`);
        } else if (
            type === EXTENSION_TYPES.TransferFeeConfig &&
            (mint.extensions.transferFee?.authority !== null ||
                mint.extensions.transferFee?.withdrawWithheldAuthority !== null)
        ) {
            problems.push(
                'The transfer fee has a configuration or withdrawal authority, so its rate could change or withheld fees be withdrawn. Remove both first.',
            );
        } else if (type === EXTENSION_TYPES.TransferFeeConfig && mint.extensions.transferFee) {
            const { older, newer } = mint.extensions.transferFee;
            // The rate and cap are what a transfer pays; the epoch a same fee is scheduled at
            // changes nothing.
            const same = older.basisPoints === newer.basisPoints && older.maximumFee === newer.maximumFee;
            if (newer.epoch > epoch && !same) {
                problems.push(
                    `The transfer fee changes at epoch ${newer.epoch}, after the current one. Launch once the new fee is in force.`,
                );
            }
        }
    }
    return problems;
}

/**
 * Why a deposit of `amount` into an existing-mint curve would fail or is unsafe, or `null`
 * if it opens the curve or safely leaves it waiting. A part deposit of a transfer-fee token
 * is flagged: each deposit's fee rounds up, so the vault may never reach `totalSupply`
 * (the launch could then only be cancelled). A deposit that brings the vault to the curve's
 * `totalSupply` or beyond must bring it to exactly `totalSupply` and leave the curve
 * holding every unit of the mint: its vault balance plus transfer fees withheld in its
 * vault or the mint must equal the supply. So for a transfer-fee token, `totalSupply` is
 * exactly what lands in the vault. `received` is what reaches the vault (`amount` less
 * any transfer fee), `vaultBalance` and `withheld` (in the vault and the mint together)
 * what they hold before the deposit. Mirrors the program's `fund_curve`.
 */
export function existingMintFundingProblem(input: {
    totalSupply: bigint;
    supply: bigint;
    vaultBalance: bigint;
    withheld: bigint;
    amount: bigint;
    received: bigint;
}): string | null {
    const balance = input.vaultBalance + input.received;
    if (balance < input.totalSupply) {
        if (input.received !== input.amount) {
            return "This token charges a transfer fee, and each deposit's fee is rounded up, so funding the curve in parts can leave it short of its total supply for good (it could then only be cancelled). Deposit the whole supply in one transfer.";
        }
        return null;
    }
    if (balance !== input.totalSupply) {
        return `The curve opens only with exactly its total supply in its vault: this deposit would bring it ${balance} for a total supply of ${input.totalSupply}. Set the total supply to exactly what lands in the vault.`;
    }
    const held = balance + input.withheld + (input.amount - input.received);
    if (held === input.supply) {
        return null;
    }
    return `The curve opens only holding the whole supply: this deposit would leave it ${held} of ${input.supply}. Deposit every unit, including any held elsewhere.`;
}

/**
 * Existing-mint launches: deposits tokens; the curve opens once it holds its supply.
 * `hookAccounts` are the token's transfer-hook accounts ({@link resolveHookAccounts}), or `[]`
 * if it has no hook. Without them the deposit fails.
 */
export function fundCurve(input: {
    funder: Address;
    curve: Curve;
    curveAddress: Address;
    funderToken: Address;
    amount: bigint;
    hookAccounts: readonly AccountMeta[];
}): PipelineInstruction {
    return curveInstruction(
        [
            roSigner(input.funder),
            rw(input.curveAddress),
            ro(input.curve.tokenMint),
            rw(input.funderToken),
            rw(input.curve.tokenVault),
            ro(input.curve.tokenProgram),
            ...input.hookAccounts,
        ],
        withArgs(CURVE_DISCRIMINATORS.fundCurve, u64().encode(input.amount) as Uint8Array),
    );
}

/**
 * Existing-mint launches that haven't opened, or that reached their deadline with nothing
 * sold: the leftover recipient cancels the launch and takes back every token in the curve,
 * into `destination` (a token account of the token mint). Launch fees stay in the curve.
 * The curve is closed for good. `hookAccounts` are the token's transfer-hook accounts, `[]` if
 * it has no hook. Mirrors `curve::cancel_launch` and `cancel_launch_with_hooks`.
 */
export function cancelLaunch(input: {
    curve: Curve;
    curveAddress: Address;
    destination: Address;
    hookAccounts: readonly AccountMeta[];
}): PipelineInstruction {
    return curveInstruction(
        [
            roSigner(input.curve.leftoverRecipient),
            rw(input.curveAddress),
            ro(input.curve.tokenMint),
            rw(input.curve.tokenVault),
            rw(input.destination),
            ro(input.curve.tokenProgram),
            ...input.hookAccounts,
        ],
        withArgs(CURVE_DISCRIMINATORS.cancelLaunch),
    );
}

/** The least a curve's quote vault should hold for everything its records still owe. */
function quoteVaultRecords(curve: Curve): bigint {
    switch (curve.status) {
        case CurveStatus.Trading:
        case CurveStatus.Complete:
            return curve.raised + curve.launchFees + curve.creatorFees;
        case CurveStatus.Refunding: {
            const paid = refundPayout(curve.redeemed, curve.refundQuote, curve.refundTokens) ?? 0n;
            return curve.creatorFees + curve.refundQuote - paid;
        }
        default:
            return curve.creatorFees;
    }
}

/**
 * Instructions that make a curve's wrapped-SOL quote vault hold what the curve's records owe,
 * with any gifts on top, above today's rent-exempt minimum: a system transfer from `payer`
 * and a `SyncNative`, each only if needed. Empty for any other quote mint.
 *
 * A wrapped-SOL account's rent reserve is fixed when it is created. If the cluster's rent has
 * risen since, draining the vault fails; and anyone can call `SyncNative` on it, which lowers
 * its balance by the difference. The first {@link redeem} fixes the refund rate from that
 * balance, so top up before it. Put these before {@link claimCreatorFees} or {@link redeem};
 * `graduate` does the same itself. `vaultLamports` and `vaultAmount` are the vault account's
 * lamports and token balance, and `rentExemptMinimum` is the cluster's minimum for its size
 * (`getMinimumBalanceForRentExemption`).
 */
export function quoteVaultTopUp(input: {
    curve: Curve;
    payer: Address;
    vaultLamports: bigint;
    vaultAmount: bigint;
    rentExemptMinimum: bigint;
}): PipelineInstruction[] {
    const { curve } = input;
    if (curve.quoteMint !== NATIVE_MINT_ADDRESS && curve.quoteMint !== TOKEN_2022_NATIVE_MINT_ADDRESS) {
        return [];
    }
    const instructions: PipelineInstruction[] = [];
    // `quoteReserve` is the balance after the curve's last operation, which can already be
    // short if someone synced the vault before it.
    const records = [curve.quoteReserve, quoteVaultRecords(curve)].reduce((a, b) => (a > b ? a : b));
    const tokens = input.vaultAmount > records ? input.vaultAmount : records;
    const needed = input.rentExemptMinimum + tokens;
    if (needed > input.vaultLamports) {
        instructions.push({
            programAddress: SYSTEM_PROGRAM_ADDRESS,
            accounts: [rwSigner(input.payer), rw(curve.quoteVault)],
            // The system program's `Transfer`.
            data: withArgs(new Uint8Array([2, 0, 0, 0]), u64().encode(needed - input.vaultLamports) as Uint8Array),
        });
    }
    if (instructions.length > 0 || input.vaultAmount < records) {
        instructions.push({
            programAddress: curve.quoteProgram,
            accounts: [rw(curve.quoteVault)],
            // The token program's `SyncNative`.
            data: new Uint8Array([17]),
        });
    }
    return instructions;
}

/**
 * The fee recipient withdraws the curve fees collected so far. `hookAccounts` are the
 * quote mint's transfer-hook accounts, `[]` if it has no hook. Mirrors `curve::claim_creator_fees`
 * and `claim_creator_fees_with_hooks`.
 */
export function claimCreatorFees(input: {
    curve: Curve;
    curveAddress: Address;
    destination: Address;
    hookAccounts: readonly AccountMeta[];
}): PipelineInstruction {
    return curveInstruction(
        [
            roSigner(input.curve.feeRecipient),
            rw(input.curveAddress),
            ro(input.curve.quoteMint),
            rw(input.curve.quoteVault),
            rw(input.destination),
            ro(input.curve.quoteProgram),
            ...input.hookAccounts,
        ],
        withArgs(CURVE_DISCRIMINATORS.claimCreatorFees),
    );
}

/** The fee recipient names a new fee recipient. */
export function setFeeRecipient(input: {
    feeRecipient: Address;
    curveAddress: Address;
    newRecipient: Address;
}): PipelineInstruction {
    return curveInstruction(
        [roSigner(input.feeRecipient), rw(input.curveAddress)],
        withArgs(CURVE_DISCRIMINATORS.setFeeRecipient, keyBytes(input.newRecipient)),
    );
}

/**
 * The allocation owner claims the creator allocation unlocked so far. Nothing unlocks
 * before graduation; with no vesting, all of it unlocks at graduation. `hookAccounts` are
 * the token's transfer-hook accounts, `[]` if it has no hook. Mirrors `curve::claim_allocation`
 * and `claim_allocation_with_hooks`.
 */
export function claimAllocation(input: {
    curve: Curve;
    curveAddress: Address;
    destination: Address;
    hookAccounts: readonly AccountMeta[];
}): PipelineInstruction {
    return curveInstruction(
        [
            roSigner(input.curve.allocationOwner),
            rw(input.curveAddress),
            ro(input.curve.tokenMint),
            rw(input.curve.tokenVault),
            rw(input.destination),
            ro(input.curve.tokenProgram),
            ...input.hookAccounts,
        ],
        withArgs(CURVE_DISCRIMINATORS.claimAllocation),
    );
}

/**
 * Existing-mint launches: the leftover recipient claims tokens left over at graduation.
 * `hookAccounts` are the token's transfer-hook accounts, `[]` if it has no hook. Mirrors
 * `curve::claim_leftover` and `claim_leftover_with_hooks`.
 */
export function claimLeftover(input: {
    curve: Curve;
    curveAddress: Address;
    destination: Address;
    hookAccounts: readonly AccountMeta[];
}): PipelineInstruction {
    return curveInstruction(
        [
            roSigner(input.curve.leftoverRecipient),
            rw(input.curveAddress),
            ro(input.curve.tokenMint),
            rw(input.curve.tokenVault),
            rw(input.destination),
            ro(input.curve.tokenProgram),
            ...input.hookAccounts,
        ],
        withArgs(CURVE_DISCRIMINATORS.claimLeftover),
    );
}

/**
 * What {@link claimBounty} or {@link returnBounty} would pay: the SOL the curve's account
 * holds above its rent, up to {@link CURVE_GRADUATION_BOUNTY_LAMPORTS}. Curves from before
 * version 1.7, and ones whose bounty was paid, hold none.
 */
export function curveBountyLeft(curveLamports: bigint, rentExemptMinimum: bigint): bigint {
    const above = curveLamports - rentExemptMinimum;
    if (above <= 0n) return 0n;
    return above < CURVE_GRADUATION_BOUNTY_LAMPORTS ? above : CURVE_GRADUATION_BOUNTY_LAMPORTS;
}

/**
 * Pays a graduated curve's bounty to `recipient`. Anyone can send it once the new market is
 * registered with Pipeline and has fee accounts for the token and the quote, so put it after
 * those in the same transaction, as {@link planGraduation} does with `claimBounty`.
 * `graduatedProgram` and `graduatedMarketState` name the new market: the curve's own fields
 * once it has graduated, or what it is about to graduate into. Mirrors `curve::claim_bounty`.
 */
export async function claimBounty(input: {
    curve: Curve;
    curveAddress: Address;
    recipient: Address;
    graduatedProgram: Address;
    graduatedMarketState: Address;
}): Promise<PipelineInstruction> {
    const c = input.curve;
    const market = await marketPda(input.graduatedProgram, input.graduatedMarketState);
    return curveInstruction(
        [
            rw(input.curveAddress),
            rw(input.recipient),
            ro(market),
            ro(await feeAccountPda(market, c.tokenMint, c.tokenProgram)),
            ro(await feeAccountPda(market, c.quoteMint, c.quoteProgram)),
        ],
        withArgs(CURVE_DISCRIMINATORS.claimBounty),
    );
}

/**
 * Sends the bounty of a curve that can never graduate (it refunds or was cancelled) to its
 * fee recipient. Anyone can send it. Mirrors `curve::return_bounty`.
 */
export function returnBounty(input: { curve: Curve; curveAddress: Address }): PipelineInstruction {
    return curveInstruction(
        [rw(input.curveAddress), rw(input.curve.feeRecipient)],
        withArgs(CURVE_DISCRIMINATORS.returnBounty),
    );
}

/**
 * Once refunds are open, `holder` returns `amount` tokens from `holderToken` and receives
 * the same share of the refund pool per token as every other holder, in `destination` (a
 * token account of the quote mint). Direct to the curve, so no Pipeline fee. `hookAccounts`
 * are both mints' transfer-hook accounts ({@link resolveHookAccounts}), `[]` if neither has a
 * hook. Without them the refund fails. The transfers are the holder's tokens to the curve's
 * token vault, and the refund from its quote vault, signed by the curve. Mirrors `curve::redeem`.
 */
export function redeem(input: {
    holder: Address;
    curve: Curve;
    curveAddress: Address;
    holderToken: Address;
    destination: Address;
    amount: bigint;
    hookAccounts: readonly AccountMeta[];
}): PipelineInstruction {
    const c = input.curve;
    return curveInstruction(
        [
            roSigner(input.holder),
            rw(input.curveAddress),
            ro(c.tokenMint),
            ro(c.quoteMint),
            rw(c.tokenVault),
            rw(c.quoteVault),
            rw(input.holderToken),
            rw(input.destination),
            ro(c.tokenProgram),
            ro(c.quoteProgram),
            ...input.hookAccounts,
        ],
        withArgs(CURVE_DISCRIMINATORS.redeem, u64().encode(input.amount) as Uint8Array),
    );
}

/**
 * The accounts for the target's `pipeline_quote` of a small buy (`buying`) or sell on
 * the new market, which graduation's price check passes: the fixed trade accounts for
 * the new market, then `resolved` (what the target's `pipeline_resolve_accounts` lists
 * for that trade). `inputVault` is the new market's vault for the input mint, as its
 * `pipeline_market_info` declares it; the curve checks it. Quotes don't read the trader accounts, so `placeholder` (any account already in the
 * transaction, such as the caller) fills them. Mirrors `curve::price_check_accounts`.
 */
export async function priceCheckAccounts(input: {
    curve: Curve;
    targetProgram: Address;
    newMarketState: Address;
    buying: boolean;
    inputVault: Address;
    placeholder: Address;
    resolved: readonly AccountMeta[];
}): Promise<AccountMeta[]> {
    const c = input.curve;
    const token = { mint: c.tokenMint, program: c.tokenProgram };
    const quote = { mint: c.quoteMint, program: c.quoteProgram };
    const [inputSide, outputSide] = input.buying ? [quote, token] : [token, quote];
    return [
        ro(await marketPda(input.targetProgram, input.newMarketState)),
        ro(input.newMarketState),
        ro(input.placeholder),
        ro(input.placeholder),
        ro(input.placeholder),
        ro(input.inputVault),
        ro(inputSide.mint),
        ro(outputSide.mint),
        ro(inputSide.program),
        ro(outputSide.program),
        ...input.resolved,
    ];
}

/**
 * Both price-check account lists for a target whose `pipeline_resolve_accounts` lists
 * only the output vault, as the example constant-product pool does. `vaults` are the new
 * market's token and quote vaults. Mirrors `curve::vault_price_check_accounts`.
 */
export async function vaultPriceCheckAccounts(input: {
    curve: Curve;
    targetProgram: Address;
    newMarketState: Address;
    placeholder: Address;
    vaults: readonly [Address, Address];
}): Promise<{ buy: AccountMeta[]; sell: AccountMeta[] }> {
    const [tokenVault, quoteVault] = input.vaults;
    const list = (buying: boolean) =>
        priceCheckAccounts({
            curve: input.curve,
            targetProgram: input.targetProgram,
            newMarketState: input.newMarketState,
            buying,
            inputVault: buying ? quoteVault : tokenVault,
            placeholder: input.placeholder,
            resolved: [ro(buying ? tokenVault : quoteVault)],
        });
    return { buy: await list(true), sell: await list(false) };
}

/**
 * `graduate`: permissionless once the curve is complete, until
 * {@link CURVE_GRADUATION_WINDOW_SECONDS} after completion (then it refunds instead).
 * `targetAccounts` are the target's own seed accounts after the per-mint ones, ending with
 * `hookAccounts` transfer-hook accounts; they must include the new market's vaults, which
 * the curve reads from the target's `pipeline_market_info` and checks received the seed.
 * Unless the curve's price check is off, pass the quote accounts from
 * {@link priceCheckAccounts} too. `marketInfoAccounts` are what the target's
 * `pipeline_market_info` reads besides the new market state, in its order; they are passed
 * read-only. Register the new market in the same transaction: {@link planGraduation}
 * builds the whole graduation, with a lookup table when it doesn't fit a legacy
 * transaction. Set a compute limit: graduation into the example pool uses about
 * 200,000 units, and other targets and transfer hooks add their own work on top (600,000
 * covers a hook on both mints). Mirrors `curve::graduate` and `graduate_with_market_info`.
 */
export async function graduate(input: GraduateInput): Promise<PipelineInstruction> {
    const c = input.curve;
    const seeder = await curveSeedAuthority(input.curveAddress);
    const newMarket = await marketPda(input.targetProgram, input.newMarketState);
    const buyQuoteAccounts = input.buyQuoteAccounts ?? [];
    const sellQuoteAccounts = input.sellQuoteAccounts ?? [];
    const marketInfoAccounts = input.marketInfoAccounts ?? [];
    if (buyQuoteAccounts.length > 255 || sellQuoteAccounts.length > 255 || marketInfoAccounts.length > 255) {
        throw new Error('at most 255 quote or market-info accounts');
    }
    const args = new Uint8Array(8 + 1 + 1 + 1 + 1);
    args.set(u64().encode(input.maxRentLamports) as Uint8Array, 0);
    args[8] = input.hookAccounts;
    args[9] = buyQuoteAccounts.length;
    args[10] = sellQuoteAccounts.length;
    args[11] = marketInfoAccounts.length;
    return curveInstruction(
        [
            rwSigner(input.caller),
            rw(input.curveAddress),
            rw(c.tokenMint),
            ro(c.quoteMint),
            rw(c.tokenVault),
            rw(c.quoteVault),
            ro(c.tokenProgram),
            ro(c.quoteProgram),
            ro(seeder),
            rw(await associatedTokenAddress(seeder, c.tokenMint, c.tokenProgram)),
            rw(await associatedTokenAddress(seeder, c.quoteMint, c.quoteProgram)),
            rw(await curveRentPayer(input.curveAddress)),
            ro(c.lpRecipient),
            rw(input.rewardAccount),
            ro(input.targetProgram),
            ro(await strategyPda(input.targetProgram)),
            rw(input.newMarketState),
            ro(ASSOCIATED_TOKEN_PROGRAM_ADDRESS),
            ro(SYSTEM_PROGRAM_ADDRESS),
            ro(newMarket),
            ro(await feeAccountPda(newMarket, c.tokenMint, c.tokenProgram)),
            ro(await feeAccountPda(newMarket, c.quoteMint, c.quoteProgram)),
            ...input.targetAccounts,
            ...buyQuoteAccounts,
            ...sellQuoteAccounts,
            ...marketInfoAccounts.map((account) => ro(account.address)),
        ],
        withArgs(CURVE_DISCRIMINATORS.graduate, args),
    );
}

/** What {@link graduate} needs. */
export type GraduateInput = {
    curve: Curve;
    curveAddress: Address;
    caller: Address;
    targetProgram: Address;
    newMarketState: Address;
    /** The caller's quote token account, for the graduation reward. */
    rewardAccount: Address;
    maxRentLamports: bigint;
    targetAccounts: readonly AccountMeta[];
    hookAccounts: number;
    buyQuoteAccounts?: readonly AccountMeta[];
    sellQuoteAccounts?: readonly AccountMeta[];
    /** Accounts the target's `pipeline_market_info` reads after the new market state. */
    marketInfoAccounts?: readonly AccountMeta[];
};

// ---------------------------------------------------------------------------------------
// Graduating in one transaction
// ---------------------------------------------------------------------------------------

/** Solana's transaction size limit, signatures included. */
export const TRANSACTION_SIZE_LIMIT = 1_232;
/** The compute limit {@link graduationInstructions} sets unless told otherwise. */
export const CURVE_GRADUATION_COMPUTE_UNITS = 600_000;

/** One of the new market's mints, as the target's `pipeline_market_info` lists it. */
export type GraduationMint = { mint: Address; tokenProgram: Address; vault: Address };

/** What {@link graduationInstructions} and {@link planGraduation} need. */
export type GraduationInput = GraduateInput & {
    /**
     * Every mint of the new market in the order its market info lists them, with its token
     * program and the vault the market declares. Fee accounts are created for each, and the
     * router's `record_lookup_table` reads them in this order.
     */
    marketMints: readonly GraduationMint[];
    /**
     * Ends with {@link claimBounty}, paying the caller. Set it when the curve holds a bounty
     * ({@link curveBountyLeft}): curves from before version 1.7 have none, and a program from
     * before then doesn't know the instruction.
     */
    claimBounty?: boolean;
    /** Instructions to run before `graduate`, such as creating the reward account. */
    preInstructions?: readonly PipelineInstruction[];
    /** Defaults to {@link CURVE_GRADUATION_COMPUTE_UNITS}. */
    computeUnits?: number;
};

function computeUnitLimit(units: number): PipelineInstruction {
    // Compute budget `SetComputeUnitLimit`: tag 2, then the limit as a little-endian u32.
    const data = new Uint8Array(5);
    data[0] = 2;
    new DataView(data.buffer).setUint32(1, units, true);
    return { programAddress: COMPUTE_BUDGET_PROGRAM_ADDRESS, accounts: [], data };
}

/**
 * A complete graduation, in order: a compute limit, `preInstructions`, `graduate`, the
 * router's `register_existing_market` for the new market (with the same market-info
 * accounts) and `init_fee_account` for each of its mints, all paid by the caller, then
 * `claim_bounty` if asked for. Sent together, the market is registered and tradable through
 * Pipeline from the block it is created in, and nobody else can take the bounty.
 * {@link planGraduation} fits them into one transaction.
 */
export async function graduationInstructions(
    input: GraduationInput,
): Promise<{ market: Address; instructions: PipelineInstruction[] }> {
    const market = await marketPda(input.targetProgram, input.newMarketState);
    const instructions: PipelineInstruction[] = [
        computeUnitLimit(input.computeUnits ?? CURVE_GRADUATION_COMPUTE_UNITS),
        ...(input.preInstructions ?? []),
        await graduate(input),
        await registerExistingMarket({
            payer: input.caller,
            strategyProgram: input.targetProgram,
            marketState: input.newMarketState,
            infoAccounts: (input.marketInfoAccounts ?? []).map((account) => ro(account.address)),
        }),
    ];
    for (const { mint, tokenProgram } of input.marketMints) {
        instructions.push(await initFeeAccount({ payer: input.caller, market, mint, tokenProgram }));
    }
    if (input.claimBounty) {
        instructions.push(
            await claimBounty({
                curve: input.curve,
                curveAddress: input.curveAddress,
                recipient: input.caller,
                graduatedProgram: input.targetProgram,
                graduatedMarketState: input.newMarketState,
            }),
        );
    }
    return { market, instructions };
}

/** A graduation planned by {@link planGraduation}. */
export type GraduationPlan = {
    /** The new market's router account. */
    market: Address;
    /**
     * Legacy transactions to send first, in order: they create, fill and freeze the new
     * market's lookup table, and create its token accounts if the graduation is too large to.
     * Empty when the graduation fits a legacy transaction. Wait until
     * a slot after the last one lands before sending `graduation`: a table's new addresses
     * can be used only from the next slot.
     */
    setup: PipelineInstruction[][];
    /**
     * The graduation as one transaction: v0 using `lookupTable` when there is one, legacy
     * otherwise.
     */
    graduation: PipelineInstruction[];
    /** The table the graduation's v0 transaction uses, and what it holds. */
    lookupTable: { address: Address; addresses: Address[] } | null;
    /**
     * Sent after the graduation, in order: whatever of the registration, the fee accounts and
     * the bounty's claim didn't fit in it, then the router's `record_lookup_table`, which makes
     * the table the market's own.
     */
    followUp: PipelineInstruction[][];
    /**
     * The same graduation with less to do at once, for when `graduation` fails in simulation
     * with `MaxInstructionTraceLengthExceeded`. Solana allows 64 instructions in a
     * transaction, counting the calls programs make, and a graduation that does everything is
     * close to that. Anyone can add to it by sending a little SOL to the new market's
     * addresses, since creating an account that already holds SOL takes three calls instead
     * of one. Send `setup`, which creates the escrows and the market's fee accounts, then this
     * `graduation` (with `lookupTable`, if there is one), then `followUp`. Graduating and
     * claiming the bounty stay in one transaction, so nobody else can take it. `null` if the
     * graduation is too large even so.
     */
    prepared: {
        setup: PipelineInstruction[][];
        graduation: PipelineInstruction[];
        followUp: PipelineInstruction[][];
    } | null;
    /**
     * The same graduation in the smallest steps, for when `prepared` doesn't work either. Send
     * this `graduation` (with `lookupTable`, if there is one), then each `followUp`: the market
     * can't be traded through Pipeline until those land. Anyone may send them, so one that
     * fails because its work is already done is fine. That goes for the bounty too: somebody
     * else can finish the job and claim it, which leaves you with the cost of graduating. A
     * stranger may be trying to make you do that, so this is the last resort.
     */
    separately: { graduation: PipelineInstruction[]; followUp: PipelineInstruction[][] };
};

const SIZING_BLOCKHASH = {
    blockhash: '11111111111111111111111111111111' as Blockhash,
    lastValidBlockHeight: 0n,
};

/**
 * The size of a transaction of `instructions` paid by `payer` on the wire, signatures
 * included: legacy, or v0 using `lookupTable` when given.
 */
export function transactionSize(
    payer: Address,
    instructions: readonly PipelineInstruction[],
    lookupTable?: { address: Address; addresses: readonly Address[] },
): number {
    const encoder = getTransactionEncoder();
    if (!lookupTable) {
        const message = pipe(
            createTransactionMessage({ version: 'legacy' }),
            (m) => setTransactionMessageFeePayer(payer, m),
            (m) => setTransactionMessageLifetimeUsingBlockhash(SIZING_BLOCKHASH, m),
            (m) => appendTransactionMessageInstructions(instructions, m),
        );
        return encoder.encode(compileTransaction(message)).length;
    }
    const message = pipe(
        createTransactionMessage({ version: 0 }),
        (m) => setTransactionMessageFeePayer(payer, m),
        (m) => setTransactionMessageLifetimeUsingBlockhash(SIZING_BLOCKHASH, m),
        (m) => appendTransactionMessageInstructions(instructions, m),
        (m) =>
            compressTransactionMessageUsingAddressLookupTables(m, {
                [lookupTable.address]: [...lookupTable.addresses],
            }),
    );
    return encoder.encode(compileTransaction(message)).length;
}

/** Whether a transaction of `instructions` is small enough to send, in bytes and in accounts. */
function fits(...transaction: Parameters<typeof transactionSize>): boolean {
    try {
        return transactionSize(...transaction) <= TRANSACTION_SIZE_LIMIT;
    } catch (error) {
        // More accounts than a transaction can load, even through a table.
        if (isSolanaError(error, SOLANA_ERROR__TRANSACTION__TOO_MANY_ACCOUNT_ADDRESSES)) {
            return false;
        }
        throw error;
    }
}

/**
 * Creates the seed escrows and the new market's fee accounts, all associated token accounts
 * that anyone may create beforehand.
 */
async function createGraduationAccounts(input: GraduationInput, market: Address): Promise<PipelineInstruction[]> {
    const { curve: c } = input;
    const seeder = await curveSeedAuthority(input.curveAddress);
    const feeAuthority = await feeAuthorityPda(market);
    const accounts = [
        { owner: seeder, mint: c.tokenMint, tokenProgram: c.tokenProgram },
        { owner: seeder, mint: c.quoteMint, tokenProgram: c.quoteProgram },
        ...input.marketMints.map(({ mint, tokenProgram }) => ({ owner: feeAuthority, mint, tokenProgram })),
    ];
    return Promise.all(
        accounts.map(async ({ owner, mint, tokenProgram }) => ({
            programAddress: ASSOCIATED_TOKEN_PROGRAM_ADDRESS,
            accounts: [
                rwSigner(input.caller),
                rw(await associatedTokenAddress(owner, mint, tokenProgram)),
                ro(owner),
                ro(mint),
                ro(SYSTEM_PROGRAM_ADDRESS),
                ro(tokenProgram),
            ],
            // `CreateIdempotent`: nothing happens if somebody made it first.
            data: new Uint8Array([1]),
        })),
    );
}

/** Splits independent `instructions` into as few legacy transactions as they fit in, in order. */
function inTransactions(payer: Address, instructions: readonly PipelineInstruction[]): PipelineInstruction[][] {
    const transactions: PipelineInstruction[][] = [];
    for (const instruction of instructions) {
        const last = transactions.at(-1);
        if (last && fits(payer, [...last, instruction])) {
            last.push(instruction);
        } else {
            transactions.push([instruction]);
        }
    }
    return transactions;
}

/**
 * Plans a graduation that registers the new market and creates every fee account in the
 * same transaction ({@link graduationInstructions}), so the market is complete from the
 * first hosted check. If that doesn't fit a legacy transaction, the plan first creates the
 * new market's lookup table, holding what `record_lookup_table` requires plus every other
 * account the graduation uses, and freezes it; the graduation is then one v0 transaction,
 * and the follow-up records the table as the market's own (a market keeps the first valid
 * table recorded for it). `recentSlot` is a slot from the last 150 or so, which
 * picks the table's address; the caller pays for and is the authority of the table until
 * it is frozen. Pass a `lookupTable` made earlier, such as by a plan that wasn't carried
 * out, to use that one instead of paying for another. It may also be one that many
 * graduations share, holding only addresses they have in common: that one isn't recorded. If even the v0 transaction can't hold
 * everything, the plan is the one in `prepared`, or else the one in `separately`. Throws if `graduate` alone is too large.
 */
export async function planGraduation(
    input: GraduationInput & {
        recentSlot: bigint;
        lookupTable?: { address: Address; addresses: readonly Address[] };
    },
): Promise<GraduationPlan> {
    const { market, instructions } = await graduationInstructions(input);
    // The compute limit, `preInstructions` and `graduate`; then registration, and the fee
    // accounts and the bounty's claim, which needs them.
    const alone = 2 + (input.preInstructions?.length ?? 0);
    const [register, ...rest] = instructions.slice(alone);
    const separately = {
        graduation: instructions.slice(0, alone),
        followUp: [[register!], ...inTransactions(input.caller, rest)],
    };
    const claim = rest.slice(input.marketMints.length);
    const prepared = {
        setup: inTransactions(input.caller, await createGraduationAccounts(input, market)),
        graduation: [...separately.graduation, register!, ...claim],
        followUp: [] as PipelineInstruction[][],
    };
    if (fits(input.caller, instructions)) {
        return { market, setup: [], graduation: instructions, lookupTable: null, followUp: [], prepared, separately };
    }
    const required = await marketLookupTableAddresses({
        strategyProgram: input.targetProgram,
        marketState: input.newMarketState,
        mints: input.marketMints,
    });
    // Signers must stay in the message itself, and invoked programs are kept there too.
    const signers = new Set<Address>([input.caller]);
    const others: Address[] = [];
    for (const instruction of instructions) {
        for (const account of instruction.accounts ?? []) {
            const signs = account.role === AccountRole.READONLY_SIGNER || account.role === AccountRole.WRITABLE_SIGNER;
            if (signs) {
                signers.add(account.address);
            } else {
                others.push(account.address);
            }
        }
    }
    const addresses = [...new Set([...required, ...others])].filter((a) => !signers.has(a));
    let setup: PipelineInstruction[][] = [];
    let lookupTable: { address: Address; addresses: Address[] };
    if (input.lookupTable) {
        lookupTable = { address: input.lookupTable.address, addresses: [...input.lookupTable.addresses] };
    } else {
        const made = await lookupTableTransactions({
            payer: input.caller,
            addresses,
            recentSlot: input.recentSlot,
        });
        setup = made.transactions;
        lookupTable = { address: made.table, addresses };
    }
    // The router records only a table that holds everything the market needs.
    const complete = required.every((address) => lookupTable.addresses.includes(address));
    const records: PipelineInstruction[][] = [];
    if (complete) {
        const mints = input.marketMints.map((m) => m.mint);
        records.push([await recordLookupTable({ payer: input.caller, market, table: lookupTable.address, mints })]);
    }
    separately.followUp.push(...records);
    prepared.followUp.push(...records);
    const size = transactionSize(input.caller, separately.graduation, lookupTable);
    if (size > TRANSACTION_SIZE_LIMIT) {
        throw new Error(`the graduation is ${size} bytes even with a lookup table (limit ${TRANSACTION_SIZE_LIMIT})`);
    }
    if (fits(input.caller, instructions, lookupTable)) {
        return { market, setup, graduation: instructions, lookupTable, followUp: records, prepared, separately };
    }
    if (fits(input.caller, prepared.graduation, lookupTable)) {
        return { market, lookupTable, ...prepared, setup: [...setup, ...prepared.setup], prepared, separately };
    }
    return { market, setup, lookupTable, ...separately, prepared: null, separately };
}

// ---------------------------------------------------------------------------------------
// Launching
// ---------------------------------------------------------------------------------------

/** The compute limit {@link planLaunch} sets unless told otherwise. */
export const CURVE_LAUNCH_COMPUTE_UNITS = 400_000;

/** What {@link createLaunch} needs. */
export type LaunchInput = Parameters<typeof createLaunch>[0];

/** A launch planned by {@link planLaunch}. */
export type LaunchPlan = {
    /** The curve (the market state) and its router market. */
    curve: Address;
    market: Address;
    /**
     * Legacy transactions to send first, in order: they create, fill and freeze the new
     * market's lookup table. Empty when the launch fits a legacy transaction. Wait until a
     * slot after the last one lands before sending `launch`: a table's new addresses can
     * be used only from the next slot.
     */
    setup: PipelineInstruction[][];
    /** The launch as one transaction: v0 using `lookupTable` when there is one, legacy otherwise. */
    launch: PipelineInstruction[];
    /** The table the launch's v0 transaction uses, and what it holds. */
    lookupTable: { address: Address; addresses: Address[] } | null;
    /**
     * Legacy transactions sent after the launch, in order: `init_fee_account` for both mints,
     * which the market needs before it can be traded, and, with a lookup table, the router's
     * `record_lookup_table`, which makes the table the market's own. The second may fail
     * harmlessly: anyone can record a table, and a market keeps the first.
     */
    followUp: PipelineInstruction[][];
};

/**
 * Plans a launch: a compute limit and {@link createLaunch} as one transaction, then the
 * market's fee accounts. A new-token launch nearly fills a legacy transaction by itself,
 * and the target's accounts, long seed data, long metadata or `checkAccounts` can push it
 * over. Then the plan first creates, fills and freezes the new market's lookup table (the
 * addresses `record_lookup_table` requires plus every other account the launch uses, but
 * its signers), the launch becomes a v0 transaction using it, and the follow-up records it
 * as the market's own. `recentSlot` is a slot from the last 150 or so, which picks the
 * table's address; the creator pays for the table and is its authority until it is frozen.
 * Throws if even the v0 transaction is too large.
 */
export async function planLaunch(
    input: LaunchInput & { recentSlot: bigint; computeUnits?: number },
): Promise<LaunchPlan> {
    const initData = getCurveInitParamsCodec().encode(input.params);
    const curve =
        input.params.launch.__kind === 'NewMint'
            ? await curveForNewMint(input.tokenMint)
            : await curveForExistingMint(input.tokenMint, input.quoteMint, initData);
    const market = await marketPda(CURVE_PROGRAM_ADDRESS, curve);
    const launch = [computeUnitLimit(input.computeUnits ?? CURVE_LAUNCH_COMPUTE_UNITS), await createLaunch(input)];
    const sides = [
        { mint: input.tokenMint, tokenProgram: input.tokenProgram },
        { mint: input.quoteMint, tokenProgram: input.quoteProgram },
    ];
    const feeAccounts: PipelineInstruction[] = [];
    for (const { mint, tokenProgram } of sides) {
        feeAccounts.push(await initFeeAccount({ payer: input.creator, market, mint, tokenProgram }));
    }
    if (transactionSize(input.creator, launch) <= TRANSACTION_SIZE_LIMIT) {
        return { curve, market, setup: [], launch, lookupTable: null, followUp: [feeAccounts] };
    }
    const mints = [];
    for (const { mint, tokenProgram } of sides) {
        mints.push({ mint, tokenProgram, vault: await associatedTokenAddress(curve, mint, tokenProgram) });
    }
    const required = await marketLookupTableAddresses({
        strategyProgram: CURVE_PROGRAM_ADDRESS,
        marketState: curve,
        mints,
    });
    // Signers must stay in the message itself, so the table leaves them out.
    const signers = new Set<Address>([input.creator]);
    const others: Address[] = [];
    for (const instruction of launch) {
        for (const account of instruction.accounts ?? []) {
            const signs = account.role === AccountRole.READONLY_SIGNER || account.role === AccountRole.WRITABLE_SIGNER;
            if (signs) {
                signers.add(account.address);
            } else {
                others.push(account.address);
            }
        }
    }
    const addresses = [...new Set([...required, ...others.filter((a) => !signers.has(a))])];
    const { table, transactions } = await lookupTableTransactions({
        payer: input.creator,
        addresses,
        recentSlot: input.recentSlot,
    });
    const lookupTable = { address: table, addresses };
    const size = transactionSize(input.creator, launch, lookupTable);
    if (size > TRANSACTION_SIZE_LIMIT) {
        throw new Error(`the launch is ${size} bytes even with a lookup table (limit ${TRANSACTION_SIZE_LIMIT})`);
    }
    const record = await recordLookupTable({
        payer: input.creator,
        market,
        table,
        mints: sides.map((side) => side.mint),
    });
    return { curve, market, setup: transactions, launch, lookupTable, followUp: [feeAccounts, [record]] };
}
