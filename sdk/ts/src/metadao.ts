// MetaDAO decision markets on Pipeline: `@pipeline-sol/sdk/metadao`.
//
// The MetaDAO strategy (`programs/strategy-metadao`) makes MetaDAO futarchy v0.6 markets
// tradable through the router. Each Pipeline market forwards trades to one of a futarchy
// DAO's pools:
//
// - a spot market trades the DAO's token against its quote token (META against USDC, say);
// - a pass or fail market trades a live proposal's conditional tokens (pass-META against
//   pass-USDC, or fail-META against fail-USDC). The pass and fail prices are the market's
//   forecast of the token's value if the proposal passes or fails; the proposal passes
//   when the pass TWAP beats the fail TWAP by the proposal's threshold.
//
// This module reads futarchy's DAO and proposal accounts, summarises a proposal's decision
// markets, creates the Pipeline markets, lists their swap accounts without simulation, and
// builds the conditional vault instructions that turn USDC into pass-USDC and fail-USDC
// (and back, or into the winning side's underlying after the decision). Quotes and swaps go
// through the generic Pipeline helpers (`quoteStrategy`, `swap`) like any other market.

import {
    AccountRole,
    address,
    getAddressDecoder,
    getAddressEncoder,
    getBase58Decoder,
    getBase64Encoder,
    getProgramDerivedAddress,
    type AccountMeta,
    type Address,
    type Base58EncodedBytes,
    type GetProgramAccountsApi,
    type ReadonlyUint8Array,
    type Rpc,
} from '@solana/kit';

import { type Market } from './codecs.js';
import { ASSOCIATED_TOKEN_PROGRAM_ADDRESS, SEEDS, TOKEN_PROGRAM_ADDRESS } from './constants.js';
import type { DecodedAccount, FetchOptions } from './discovery.js';
import { lookupTableAddresses, type PipelineInstruction } from './instructions.js';
import { createAndListMarketInstructions } from './listing.js';
import { associatedTokenAddress } from './pda.js';

/** The MetaDAO strategy program. */
export const METADAO_STRATEGY_PROGRAM_ADDRESS: Address = address('H13SHCKaCbrUUwydsgSkXPDpoVDwqN6xKKH6XJB8ugma');
/** MetaDAO's futarchy v0.6 program. */
export const FUTARCHY_PROGRAM_ADDRESS: Address = address('FUTARELBfJfQ8RDGhg1wdhddq1odMAJUePHFuBYfUxKq');
/** MetaDAO's conditional vault program, which mints and redeems conditional tokens. */
export const CONDITIONAL_VAULT_PROGRAM_ADDRESS: Address = address('VLTX1ishMBbcX3rdBWGssxawAo1Q2X2qxYFYqiGodVg');
/** `["__event_authority"]` of the futarchy program. */
export const FUTARCHY_EVENT_AUTHORITY: Address = address('DGEympSS4qLvdr9r3uGHTfACdN8snShk4iGdJtZPxuBC');
/** `["__event_authority"]` of the conditional vault program. */
export const CONDITIONAL_VAULT_EVENT_AUTHORITY: Address = address('63vUM8JABqSBRiyxzaKF2mwe1m63DuYKB8EUsbukf3Vg');

/** `pipeline_init_market` data of the MetaDAO strategy: which of a DAO's pools to trade. */
export const MetadaoMarketKind = { Spot: 0, Pass: 1, Fail: 2 } as const;
export type MetadaoMarketKind = (typeof MetadaoMarketKind)[keyof typeof MetadaoMarketKind];

/**
 * Compute limit to set on a swap through a MetaDAO market. Futarchy arbitrages its spot
 * and conditional pools after every swap while a proposal is live, which can take about
 * 400,000 units by itself.
 */
export const METADAO_SWAP_COMPUTE_UNITS = 600_000;

/** Futarchy stores prices as quote units per base unit, times 10^12. */
export const FUTARCHY_PRICE_SCALE = 1_000_000_000_000n;

const DISCRIMINATORS = {
    /** `sha256("account:Dao")[..8]` */
    dao: new Uint8Array([163, 9, 47, 31, 52, 85, 197, 49]),
    /** `sha256("account:Proposal")[..8]` */
    proposal: new Uint8Array([26, 94, 189, 187, 116, 136, 53, 33]),
    /** `sha256("account:MetadaoMarket")[..8]` */
    metadaoMarket: new Uint8Array([180, 27, 148, 107, 108, 247, 136, 174]),
    /** `sha256("global:split_tokens")[..8]` */
    splitTokens: new Uint8Array([79, 195, 116, 0, 140, 176, 73, 179]),
    /** `sha256("global:merge_tokens")[..8]` */
    mergeTokens: new Uint8Array([226, 89, 251, 121, 225, 130, 180, 14]),
    /** `sha256("global:redeem_tokens")[..8]` */
    redeemTokens: new Uint8Array([246, 98, 134, 41, 152, 33, 120, 69]),
} as const;

// ---------------------------------------------------------------------------------------
// Futarchy accounts
// ---------------------------------------------------------------------------------------

/** A pool's manipulation-resistant TWAP oracle. */
export type TwapOracle = {
    /** Running sum of observation × seconds. */
    aggregator: bigint;
    lastUpdatedTimestamp: bigint;
    createdAtTimestamp: bigint;
    /** The pool's price at the last update ({@link FUTARCHY_PRICE_SCALE}). */
    lastPrice: bigint;
    /** The last observation: the price, moved at most `maxObservationChangePerUpdate` per update. */
    lastObservation: bigint;
    maxObservationChangePerUpdate: bigint;
    initialObservation: bigint;
    /** Seconds after creation before the TWAP starts accumulating. */
    startDelaySeconds: number;
};

export type FutarchyPool = {
    oracle: TwapOracle;
    quoteReserves: bigint;
    baseReserves: bigint;
    quoteProtocolFeeBalance: bigint;
    baseProtocolFeeBalance: bigint;
};

/** The AMM embedded in a futarchy DAO account. `pass` and `fail` are set while a proposal is live. */
export type FutarchyDao = {
    spot: FutarchyPool;
    pass: FutarchyPool | null;
    fail: FutarchyPool | null;
    baseMint: Address;
    quoteMint: Address;
    ammBaseVault: Address;
    ammQuoteVault: Address;
};

export type FutarchyProposalState = 'draft' | 'pending' | 'passed' | 'failed' | 'removed';

/** The leading fields of a futarchy proposal: its state, vaults and conditional mints. */
export type FutarchyProposal = {
    number: number;
    proposer: Address;
    timestampEnqueued: bigint;
    /** `pending` while its pass and fail markets trade. */
    state: FutarchyProposalState;
    /** Conditional vault for the DAO's base token. */
    baseVault: Address;
    /** Conditional vault for the DAO's quote token. */
    quoteVault: Address;
    dao: Address;
    question: Address;
    durationInSeconds: number;
    passBaseMint: Address;
    passQuoteMint: Address;
    failBaseMint: Address;
    failQuoteMint: Address;
};

const PROPOSAL_STATES: readonly FutarchyProposalState[] = ['draft', 'pending', 'passed', 'failed', 'removed'];

const addressDecoder = getAddressDecoder();
const addressEncoder = getAddressEncoder();

/** Reads Borsh fields in order; every read returns `null` past the end. */
class Reader {
    private offset: number;
    private readonly view: DataView;

    constructor(private readonly data: ReadonlyUint8Array) {
        this.offset = 0;
        this.view = new DataView(data.buffer, data.byteOffset, data.byteLength);
    }

    static of(data: ReadonlyUint8Array, discriminator: Uint8Array): Reader | null {
        if (data.length < 8 || discriminator.some((byte, i) => data[i] !== byte)) {
            return null;
        }
        const reader = new Reader(data);
        reader.offset = 8;
        return reader;
    }

    private take(length: number): number {
        if (this.offset + length > this.data.length) {
            throw new RangeError('account data too short');
        }
        const start = this.offset;
        this.offset += length;
        return start;
    }

    u8(): number {
        return this.view.getUint8(this.take(1));
    }
    u32(): number {
        return this.view.getUint32(this.take(4), true);
    }
    u64(): bigint {
        return this.view.getBigUint64(this.take(8), true);
    }
    i64(): bigint {
        return this.view.getBigInt64(this.take(8), true);
    }
    u128(): bigint {
        const low = this.u64();
        return (this.u64() << 64n) | low;
    }
    address(): Address {
        const start = this.take(32);
        return addressDecoder.decode(this.data.slice(start, start + 32));
    }
    skip(length: number): void {
        this.take(length);
    }
}

function readPool(reader: Reader): FutarchyPool {
    const oracle: TwapOracle = {
        aggregator: reader.u128(),
        lastUpdatedTimestamp: reader.i64(),
        createdAtTimestamp: reader.i64(),
        lastPrice: reader.u128(),
        lastObservation: reader.u128(),
        maxObservationChangePerUpdate: reader.u128(),
        initialObservation: reader.u128(),
        startDelaySeconds: reader.u32(),
    };
    return {
        oracle,
        quoteReserves: reader.u64(),
        baseReserves: reader.u64(),
        quoteProtocolFeeBalance: reader.u64(),
        baseProtocolFeeBalance: reader.u64(),
    };
}

/**
 * Decodes the AMM at the start of a futarchy `Dao` account, or `null` if `data` isn't one.
 * Only the leading fields are read, so this works on every v0.6 layout.
 */
export function decodeFutarchyDao(data: ReadonlyUint8Array): FutarchyDao | null {
    const reader = Reader.of(data, DISCRIMINATORS.dao);
    if (reader === null) {
        return null;
    }
    try {
        const tag = reader.u8();
        if (tag > 1) {
            return null;
        }
        const spot = readPool(reader);
        const pass = tag === 1 ? readPool(reader) : null;
        const fail = tag === 1 ? readPool(reader) : null;
        reader.skip(16); // total_liquidity
        return {
            spot,
            pass,
            fail,
            baseMint: reader.address(),
            quoteMint: reader.address(),
            ammBaseVault: reader.address(),
            ammQuoteVault: reader.address(),
        };
    } catch {
        return null;
    }
}

/** Decodes the leading fields of a futarchy `Proposal` account, or `null` if `data` isn't one. */
export function decodeFutarchyProposal(data: ReadonlyUint8Array): FutarchyProposal | null {
    const reader = Reader.of(data, DISCRIMINATORS.proposal);
    if (reader === null) {
        return null;
    }
    try {
        const number = reader.u32();
        const proposer = reader.address();
        const timestampEnqueued = reader.i64();
        const state = PROPOSAL_STATES[reader.u8()];
        if (state === undefined) {
            return null;
        }
        if (state === 'draft') {
            reader.skip(8); // Draft { amount_staked }
        }
        const baseVault = reader.address();
        const quoteVault = reader.address();
        const dao = reader.address();
        reader.skip(1); // pda_bump
        const question = reader.address();
        const durationInSeconds = reader.u32();
        reader.skip(32); // squads_proposal
        return {
            number,
            proposer,
            timestampEnqueued,
            state,
            baseVault,
            quoteVault,
            dao,
            question,
            durationInSeconds,
            passBaseMint: reader.address(),
            passQuoteMint: reader.address(),
            failBaseMint: reader.address(),
            failQuoteMint: reader.address(),
        };
    } catch {
        return null;
    }
}

const base58 = getBase58Decoder();
const base64 = getBase64Encoder();

/**
 * A DAO's live (pending) proposals, whose pass and fail markets are trading. A pending
 * proposal's state tag is at byte 52 and its DAO at byte 117.
 */
export async function fetchLiveProposals(
    rpc: Rpc<GetProgramAccountsApi>,
    dao: Address,
    options: FetchOptions = {},
): Promise<DecodedAccount<FutarchyProposal>[]> {
    const memcmp = (offset: bigint, bytes: string) => ({
        memcmp: { offset, bytes: bytes as Base58EncodedBytes, encoding: 'base58' as const },
    });
    const accounts = await rpc
        .getProgramAccounts(FUTARCHY_PROGRAM_ADDRESS, {
            commitment: options.commitment,
            encoding: 'base64',
            filters: [
                memcmp(0n, base58.decode(DISCRIMINATORS.proposal)),
                memcmp(52n, base58.decode(new Uint8Array([1]))),
                memcmp(117n, dao),
            ],
        })
        .send();
    const decoded: DecodedAccount<FutarchyProposal>[] = [];
    for (const { pubkey, account } of accounts) {
        const proposal = decodeFutarchyProposal(base64.encode(account.data[0]));
        if (proposal !== null && proposal.state === 'pending' && proposal.dao === dao) {
            decoded.push({ address: pubkey, account: proposal });
        }
    }
    return decoded;
}

// ---------------------------------------------------------------------------------------
// Decision markets
// ---------------------------------------------------------------------------------------

/** A pool's price: quote units per base unit × {@link FUTARCHY_PRICE_SCALE}, or `null` if a side is empty. */
export function futarchyPoolPrice(pool: FutarchyPool): bigint | null {
    if (pool.baseReserves === 0n || pool.quoteReserves === 0n) {
        return null;
    }
    return (pool.quoteReserves * FUTARCHY_PRICE_SCALE) / pool.baseReserves;
}

/**
 * A pool's TWAP at unix time `now` (seconds), as futarchy computes it when it decides a
 * proposal: the oracle's aggregator plus the time since its last update at the last
 * observation, over the seconds since the TWAP started. `null` before it has started.
 */
export function futarchyPoolTwap(pool: FutarchyPool, now: bigint): bigint | null {
    const oracle = pool.oracle;
    const start = oracle.createdAtTimestamp + BigInt(oracle.startDelaySeconds);
    if (oracle.lastUpdatedTimestamp <= start || now <= start || oracle.aggregator === 0n) {
        return null;
    }
    const sinceUpdate = now - oracle.lastUpdatedTimestamp;
    const total = (oracle.aggregator + oracle.lastObservation * (sinceUpdate > 0n ? sinceUpdate : 0n)) % 2n ** 128n;
    return total / (now - start);
}

/** What a live proposal's decision markets say at one moment. */
export type DecisionMarketSnapshot = {
    /** Current prices ({@link FUTARCHY_PRICE_SCALE}), `null` for an empty pool. */
    spotPrice: bigint | null;
    passPrice: bigint | null;
    failPrice: bigint | null;
    /** TWAPs futarchy will compare when it decides the proposal, `null` until they start. */
    passTwap: bigint | null;
    failTwap: bigint | null;
    /**
     * How far the pass TWAP is above the fail TWAP, in basis points of the fail TWAP
     * (negative when below), or `null` without both. The proposal passes if this beats its
     * threshold when it is finalized.
     */
    passLeadBps: number | null;
};

/**
 * The decision markets of the DAO's live proposal at unix time `now`, or `null` if no
 * proposal is live.
 */
export function decisionMarketSnapshot(dao: FutarchyDao, now: bigint): DecisionMarketSnapshot | null {
    if (dao.pass === null || dao.fail === null) {
        return null;
    }
    const passTwap = futarchyPoolTwap(dao.pass, now);
    const failTwap = futarchyPoolTwap(dao.fail, now);
    return {
        spotPrice: futarchyPoolPrice(dao.spot),
        passPrice: futarchyPoolPrice(dao.pass),
        failPrice: futarchyPoolPrice(dao.fail),
        passTwap,
        failTwap,
        passLeadBps:
            passTwap === null || failTwap === null || failTwap === 0n
                ? null
                : Number(((passTwap - failTwap) * 10_000n) / failTwap),
    };
}

// ---------------------------------------------------------------------------------------
// Pipeline markets on the MetaDAO strategy
// ---------------------------------------------------------------------------------------

/**
 * The market state of the MetaDAO market of `kind` on `source`: the DAO for a spot market,
 * the proposal for a pass or fail market. One market exists per source and kind.
 */
export async function metadaoMarketStateAddress(source: Address, kind: MetadaoMarketKind): Promise<Address> {
    const [pda] = await getProgramDerivedAddress({
        programAddress: METADAO_STRATEGY_PROGRAM_ADDRESS,
        seeds: [SEEDS.market, addressEncoder.encode(source), new Uint8Array([kind])],
    });
    return pda;
}

/** The `[base, quote]` mints a MetaDAO market of `kind` trades. */
export function metadaoMarketMints(
    dao: FutarchyDao,
    kind: MetadaoMarketKind,
    proposal?: FutarchyProposal,
): [Address, Address] {
    if (kind === MetadaoMarketKind.Spot) {
        return [dao.baseMint, dao.quoteMint];
    }
    if (proposal === undefined) {
        throw new Error('a pass or fail market needs its proposal');
    }
    return kind === MetadaoMarketKind.Pass
        ? [proposal.passBaseMint, proposal.passQuoteMint]
        : [proposal.failBaseMint, proposal.failQuoteMint];
}

/**
 * `[create_market, init_fee_account × 2]` for the MetaDAO market of `kind`: the DAO's spot
 * pool, or the pass or fail pool of `proposal`, which must be live. Anyone can create a
 * market; it has no owner. Its swaps need its lookup table
 * ({@link metadaoLookupTableAddresses}) once it is a pass or fail market.
 */
export async function createMetadaoMarketInstructions(input: {
    creator: Address;
    dao: DecodedAccount<FutarchyDao>;
    kind: MetadaoMarketKind;
    proposal?: DecodedAccount<FutarchyProposal>;
    /** SOL the market's setup may take for rent. Default: 0.01 SOL, about twice what it uses. */
    maxCreatorLamports?: bigint;
}): Promise<PipelineInstruction[]> {
    const { dao, kind, proposal } = input;
    const source = kind === MetadaoMarketKind.Spot ? dao.address : proposal?.address;
    if (source === undefined) {
        throw new Error('a pass or fail market needs its proposal');
    }
    const [baseMint, quoteMint] = metadaoMarketMints(dao.account, kind, proposal?.account);
    const marketState = await metadaoMarketStateAddress(source, kind);
    const meta = (address: Address, role = AccountRole.READONLY): AccountMeta => ({ address, role });
    return createAndListMarketInstructions({
        creator: input.creator,
        strategyProgram: METADAO_STRATEGY_PROGRAM_ADDRESS,
        marketState,
        initData: new Uint8Array([kind]),
        maxCreatorLamports: input.maxCreatorLamports ?? 10_000_000n,
        strategyAccounts: [
            meta(source),
            meta(dao.address),
            meta(baseMint),
            meta(quoteMint),
            meta(await associatedTokenAddress(marketState, baseMint, TOKEN_PROGRAM_ADDRESS), AccountRole.WRITABLE),
            meta(await associatedTokenAddress(marketState, quoteMint, TOKEN_PROGRAM_ADDRESS), AccountRole.WRITABLE),
            meta(TOKEN_PROGRAM_ADDRESS),
            meta(ASSOCIATED_TOKEN_PROGRAM_ADDRESS),
        ],
        mints: [
            { mint: baseMint, tokenProgram: TOKEN_PROGRAM_ADDRESS },
            { mint: quoteMint, tokenProgram: TOKEN_PROGRAM_ADDRESS },
        ],
    });
}

/** Futarchy accounts a pass or fail market's swaps use. All default for a spot market. */
export type MetadaoConditionalAccounts = {
    question: Address;
    baseVault: Address;
    baseVaultUnderlying: Address;
    quoteVault: Address;
    quoteVaultUnderlying: Address;
    passBaseMint: Address;
    passQuoteMint: Address;
    failBaseMint: Address;
    failQuoteMint: Address;
    ammPassBaseVault: Address;
    ammPassQuoteVault: Address;
    ammFailBaseVault: Address;
    ammFailQuoteVault: Address;
};

/** A MetaDAO strategy market state (`MetadaoMarket`). */
export type MetadaoMarket = {
    kind: MetadaoMarketKind;
    /** The DAO for a spot market, the proposal for pass and fail. */
    source: Address;
    dao: Address;
    /** The proposal, or the all-zero address for a spot market. */
    proposal: Address;
    /** `[base, quote]` as the market trades them. */
    mints: [Address, Address];
    vaults: [Address, Address];
    marketSigner: Address;
    bump: number;
    ammBaseVault: Address;
    ammQuoteVault: Address;
    conditional: MetadaoConditionalAccounts;
};

export function decodeMetadaoMarket(data: ReadonlyUint8Array): MetadaoMarket | null {
    const reader = Reader.of(data, DISCRIMINATORS.metadaoMarket);
    if (reader === null) {
        return null;
    }
    try {
        const kind = reader.u8();
        if (kind > 2) {
            return null;
        }
        return {
            kind: kind as MetadaoMarketKind,
            source: reader.address(),
            dao: reader.address(),
            proposal: reader.address(),
            mints: [reader.address(), reader.address()],
            vaults: [reader.address(), reader.address()],
            marketSigner: reader.address(),
            bump: reader.u8(),
            ammBaseVault: reader.address(),
            ammQuoteVault: reader.address(),
            conditional: {
                question: reader.address(),
                baseVault: reader.address(),
                baseVaultUnderlying: reader.address(),
                quoteVault: reader.address(),
                quoteVaultUnderlying: reader.address(),
                passBaseMint: reader.address(),
                passQuoteMint: reader.address(),
                failBaseMint: reader.address(),
                failQuoteMint: reader.address(),
                ammPassBaseVault: reader.address(),
                ammPassQuoteVault: reader.address(),
                ammFailBaseVault: reader.address(),
                ammFailQuoteVault: reader.address(),
            },
        };
    } catch {
        return null;
    }
}

/**
 * The strategy accounts of a swap into `outputMint`: what the strategy's
 * `pipeline_resolve_accounts` returns, computed from the market state without a simulation.
 * Pass them as `strategyAccounts` to `swap`.
 */
export function metadaoSwapAccounts(market: MetadaoMarket, outputMint: Address): AccountMeta[] {
    const outputIndex = market.mints.indexOf(outputMint);
    if (outputIndex < 0) {
        throw new Error(`${outputMint} is not one of this market's mints`);
    }
    const r = (address: Address): AccountMeta => ({ address, role: AccountRole.READONLY });
    const w = (address: Address): AccountMeta => ({ address, role: AccountRole.WRITABLE });
    const accounts = [
        r(FUTARCHY_PROGRAM_ADDRESS),
        w(market.dao),
        w(market.ammBaseVault),
        w(market.ammQuoteVault),
        r(FUTARCHY_EVENT_AUTHORITY),
        w(market.vaults[outputIndex]!),
    ];
    if (market.kind !== MetadaoMarketKind.Spot) {
        const c = market.conditional;
        accounts.push(
            r(market.proposal),
            w(c.ammPassBaseVault),
            w(c.ammPassQuoteVault),
            w(c.ammFailBaseVault),
            w(c.ammFailQuoteVault),
            w(c.baseVault),
            w(c.baseVaultUnderlying),
            w(c.quoteVault),
            w(c.quoteVaultUnderlying),
            w(c.passBaseMint),
            w(c.failBaseMint),
            w(c.passQuoteMint),
            w(c.failQuoteMint),
            r(CONDITIONAL_VAULT_PROGRAM_ADDRESS),
            r(CONDITIONAL_VAULT_EVENT_AUTHORITY),
            r(c.question),
            r(TOKEN_PROGRAM_ADDRESS),
        );
    }
    return accounts;
}

/**
 * What a MetaDAO market's lookup table should hold: the router's addresses for the market
 * ({@link lookupTableAddresses}), then the strategy's swap accounts for both directions. A
 * pass or fail swap names about 40 accounts and only fits in a transaction that loads them
 * from this table; create it with `createMarketLookupTable`.
 */
export async function metadaoLookupTableAddresses(
    marketAddress: Address,
    market: Market,
    metadao: MetadaoMarket,
): Promise<Address[]> {
    const addresses = await lookupTableAddresses(marketAddress, market, [TOKEN_PROGRAM_ADDRESS, TOKEN_PROGRAM_ADDRESS]);
    const strategyAccounts = metadao.mints.flatMap((mint) => metadaoSwapAccounts(metadao, mint));
    return [...new Set([...addresses, ...strategyAccounts.map(({ address }) => address)])];
}

// ---------------------------------------------------------------------------------------
// Conditional tokens
// ---------------------------------------------------------------------------------------

/** Which of the DAO's tokens a conditional vault holds. */
export type ConditionalSide = 'base' | 'quote';

/** Accounts shared by `split_tokens`, `merge_tokens` and `redeem_tokens`. */
async function vaultInteraction(
    discriminator: Uint8Array,
    args: Uint8Array,
    input: { owner: Address; dao: FutarchyDao; proposal: FutarchyProposal; side: ConditionalSide },
): Promise<PipelineInstruction> {
    const { owner, dao, proposal, side } = input;
    const [vault, underlying, failMint, passMint] =
        side === 'base'
            ? [proposal.baseVault, dao.baseMint, proposal.failBaseMint, proposal.passBaseMint]
            : [proposal.quoteVault, dao.quoteMint, proposal.failQuoteMint, proposal.passQuoteMint];
    const ata = (wallet: Address, mint: Address) => associatedTokenAddress(wallet, mint, TOKEN_PROGRAM_ADDRESS);
    const r = (address: Address): AccountMeta => ({ address, role: AccountRole.READONLY });
    const w = (address: Address): AccountMeta => ({ address, role: AccountRole.WRITABLE });
    const data = new Uint8Array(8 + args.length);
    data.set(discriminator);
    data.set(args, 8);
    return {
        programAddress: CONDITIONAL_VAULT_PROGRAM_ADDRESS,
        accounts: [
            r(proposal.question),
            w(vault),
            w(await ata(vault, underlying)),
            { address: owner, role: AccountRole.READONLY_SIGNER },
            w(await ata(owner, underlying)),
            r(TOKEN_PROGRAM_ADDRESS),
            r(CONDITIONAL_VAULT_EVENT_AUTHORITY),
            r(CONDITIONAL_VAULT_PROGRAM_ADDRESS),
            // The vault's conditional mints, then the owner's accounts for them: fail, pass.
            w(failMint),
            w(passMint),
            w(await ata(owner, failMint)),
            w(await ata(owner, passMint)),
        ],
        data,
    };
}

function u64(amount: bigint): Uint8Array {
    const bytes = new Uint8Array(8);
    new DataView(bytes.buffer).setBigUint64(0, amount, true);
    return bytes;
}

/**
 * Turns `amount` of the DAO's base or quote token into `amount` each of its pass and fail
 * tokens for `proposal`, from and to `owner`'s associated token accounts (create the
 * conditional ones first, for example with an idempotent associated-token-account
 * instruction). This is how a trader enters a decision market: split USDC, then trade
 * pass-USDC or fail-USDC through the pass or fail market.
 */
export function splitConditionalTokens(input: {
    owner: Address;
    dao: FutarchyDao;
    proposal: FutarchyProposal;
    side: ConditionalSide;
    amount: bigint;
}): Promise<PipelineInstruction> {
    return vaultInteraction(DISCRIMINATORS.splitTokens, u64(input.amount), input);
}

/** Turns `amount` each of pass and fail tokens back into `amount` of the underlying token. */
export function mergeConditionalTokens(input: {
    owner: Address;
    dao: FutarchyDao;
    proposal: FutarchyProposal;
    side: ConditionalSide;
    amount: bigint;
}): Promise<PipelineInstruction> {
    return vaultInteraction(DISCRIMINATORS.mergeTokens, u64(input.amount), input);
}

/**
 * After the proposal is decided, redeems all of `owner`'s pass and fail tokens for the
 * underlying token: the winning side's pay out one for one, the losing side's nothing.
 */
export function redeemConditionalTokens(input: {
    owner: Address;
    dao: FutarchyDao;
    proposal: FutarchyProposal;
    side: ConditionalSide;
}): Promise<PipelineInstruction> {
    return vaultInteraction(DISCRIMINATORS.redeemTokens, new Uint8Array(), input);
}
