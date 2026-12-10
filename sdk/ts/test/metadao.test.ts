// MetaDAO helpers against real account data: MetaDAO's own DAO on mainnet, and the DAO,
// proposal and pass market of the strategy's LiteSVM tests (crates/pipeline-tests/tests/
// metadao.rs), including the accounts the strategy's `pipeline_resolve_accounts` returned.

import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';

import {
    AccountRole,
    address,
    getBase64Encoder,
    getProgramDerivedAddress,
    type AccountMeta,
    type Address,
} from '@solana/kit';
import { describe, expect, it } from 'vitest';

import { associatedTokenAddress, decodeMarket, marketPda, TOKEN_PROGRAM_ADDRESS } from '../src/index.js';
import {
    CONDITIONAL_VAULT_PROGRAM_ADDRESS,
    createMetadaoMarketInstructions,
    decisionMarketSnapshot,
    decodeFutarchyDao,
    decodeFutarchyProposal,
    decodeMetadaoMarket,
    FUTARCHY_EVENT_AUTHORITY,
    FUTARCHY_PROGRAM_ADDRESS,
    METADAO_STRATEGY_PROGRAM_ADDRESS,
    MetadaoMarketKind,
    metadaoLookupTableAddresses,
    metadaoMarketStateAddress,
    metadaoSwapAccounts,
    mergeConditionalTokens,
    redeemConditionalTokens,
    splitConditionalTokens,
    type FutarchyDao,
    type FutarchyPool,
} from '../src/metadao.js';

type Account = { address: string; data: string };
const fixtures = JSON.parse(readFileSync(new URL('./metadao-fixtures.json', import.meta.url), 'utf8')) as {
    mainnetDao: Account;
    litesvm: {
        dao: Account;
        proposal: Account;
        market: Account;
        marketState: Account;
        buyAccounts: { address: string; writable: boolean }[];
        sellAccounts: { address: string; writable: boolean }[];
    };
};
const base64 = getBase64Encoder();
const bytes = (account: Account) => Uint8Array.from(base64.encode(account.data));
const metas = (accounts: { address: string; writable: boolean }[]): AccountMeta[] =>
    accounts.map((a) => ({
        address: address(a.address),
        role: a.writable ? AccountRole.WRITABLE : AccountRole.READONLY,
    }));

const anchorDiscriminator = (name: string) => createHash('sha256').update(`global:${name}`).digest().subarray(0, 8);

describe('futarchy accounts', () => {
    it("decodes MetaDAO's own DAO on mainnet", () => {
        const dao = decodeFutarchyDao(bytes(fixtures.mainnetDao))!;
        expect(dao.baseMint).toBe('METAwkXcqyXKy1AtsSgJ8JiUHwGCafnZL38n3vYmeta');
        expect(dao.quoteMint).toBe('EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v');
        expect(dao.ammBaseVault).toBe('JDx4m2VpQQLqCdd3URUThhAY2wJePpAn49f2BcNUU3WX');
        expect(dao.ammQuoteVault).toBe('HgtoZVvdVjrCm7jmKmiySjHmvbXRahqmRP8WSxGPC5VM');
        expect(dao.spot.baseReserves).toBeGreaterThan(0n);
        expect(dao.spot.quoteReserves).toBeGreaterThan(0n);
    });

    it('decodes a DAO with a live proposal and the proposal', () => {
        const dao = decodeFutarchyDao(bytes(fixtures.litesvm.dao))!;
        // The reserves the LiteSVM test set up (`live_proposal_pools`).
        expect([dao.spot.baseReserves, dao.spot.quoteReserves]).toEqual([100_000_000_000_000n, 250_000_000_000n]);
        expect([dao.pass?.baseReserves, dao.pass?.quoteReserves]).toEqual([40_000_000_000_000n, 120_000_000_000n]);
        expect([dao.fail?.baseReserves, dao.fail?.quoteReserves]).toEqual([40_000_000_000_000n, 80_000_000_000n]);

        const proposal = decodeFutarchyProposal(bytes(fixtures.litesvm.proposal))!;
        expect(proposal.state).toBe('pending');
        expect(proposal.dao).toBe(fixtures.litesvm.dao.address);
        const market = decodeMetadaoMarket(bytes(fixtures.litesvm.marketState))!;
        expect([proposal.passBaseMint, proposal.passQuoteMint]).toEqual(market.mints);
        expect(market.conditional.question).toBe(proposal.question);
    });

    it("reads a draft proposal's fields past its longer state", () => {
        // Draft carries an 8-byte stake after its tag, shifting every later field.
        const pending = bytes(fixtures.litesvm.proposal);
        const draft = new Uint8Array(pending.length + 8);
        draft.set(pending.subarray(0, 52));
        draft[52] = 0;
        draft.set([1, 2, 3, 4, 5, 6, 7, 8], 53);
        draft.set(pending.subarray(53), 61);
        const decoded = decodeFutarchyProposal(draft)!;
        expect(decoded.state).toBe('draft');
        expect({ ...decoded, state: 'pending' }).toEqual(decodeFutarchyProposal(pending));
    });

    it('rejects other accounts', () => {
        expect(decodeFutarchyDao(bytes(fixtures.litesvm.proposal))).toBeNull();
        expect(decodeFutarchyProposal(bytes(fixtures.litesvm.dao))).toBeNull();
        expect(decodeFutarchyDao(bytes(fixtures.litesvm.dao).subarray(0, 200))).toBeNull();
    });
});

describe('decision market snapshot', () => {
    const pool = (base: bigint, quote: bigint, aggregator: bigint, lastObservation: bigint): FutarchyPool => ({
        oracle: {
            aggregator,
            lastUpdatedTimestamp: 1_600n,
            createdAtTimestamp: 1_000n,
            lastPrice: 0n,
            lastObservation,
            maxObservationChangePerUpdate: 0n,
            initialObservation: 0n,
            startDelaySeconds: 100,
        },
        quoteReserves: quote,
        baseReserves: base,
        quoteProtocolFeeBalance: 0n,
        baseProtocolFeeBalance: 0n,
    });
    // Both TWAPs started at 1,100 and accumulated 500 s at 2.0 by 1,600; since then pass
    // has observed 3.0 and fail 2.0.
    const dao: FutarchyDao = {
        spot: pool(1_000n, 2_500n, 0n, 0n),
        pass: pool(1_000n, 3_000n, 500n * 2_000_000_000_000n, 3_000_000_000_000n),
        fail: pool(1_000n, 2_000n, 500n * 2_000_000_000_000n, 2_000_000_000_000n),
        baseMint: TOKEN_PROGRAM_ADDRESS,
        quoteMint: TOKEN_PROGRAM_ADDRESS,
        ammBaseVault: TOKEN_PROGRAM_ADDRESS,
        ammQuoteVault: TOKEN_PROGRAM_ADDRESS,
    };

    it('prices pools and computes the TWAPs futarchy decides on', () => {
        // At 2,000: pass (500 × 2.0 + 400 × 3.0) / 900 = 2.444…; fail 2.0; pass leads by 22.2%.
        expect(decisionMarketSnapshot(dao, 2_000n)).toEqual({
            spotPrice: 2_500_000_000_000n,
            passPrice: 3_000_000_000_000n,
            failPrice: 2_000_000_000_000n,
            passTwap: 2_444_444_444_444n,
            failTwap: 2_000_000_000_000n,
            passLeadBps: 2_222,
        });
    });

    it('has no TWAP before it starts, and no snapshot without a live proposal', () => {
        expect(decisionMarketSnapshot(dao, 1_100n)?.passTwap).toBeNull();
        expect(decisionMarketSnapshot({ ...dao, pass: null, fail: null }, 2_000n)).toBeNull();
    });
});

describe('Pipeline markets on the MetaDAO strategy', () => {
    const { litesvm } = fixtures;
    const market = decodeMetadaoMarket(bytes(litesvm.marketState))!;

    it("lists the strategy's swap accounts without simulating it", () => {
        expect(market.kind).toBe(MetadaoMarketKind.Pass);
        const [base, quote] = market.mints;
        expect(metadaoSwapAccounts(market, base)).toEqual(metas(litesvm.buyAccounts));
        expect(metadaoSwapAccounts(market, quote)).toEqual(metas(litesvm.sellAccounts));
    });

    it('derives the market state and router market', async () => {
        expect(await metadaoMarketStateAddress(address(market.source), MetadaoMarketKind.Pass)).toBe(
            litesvm.marketState.address,
        );
        expect(await marketPda(METADAO_STRATEGY_PROGRAM_ADDRESS, address(litesvm.marketState.address))).toBe(
            litesvm.market.address,
        );
    });

    it("puts every account of a swap in the market's lookup table", async () => {
        const router = decodeMarket(bytes(litesvm.market))!;
        const table = await metadaoLookupTableAddresses(address(litesvm.market.address), router, market);
        for (const { address } of [...litesvm.buyAccounts, ...litesvm.sellAccounts]) {
            expect(table).toContain(address);
        }
        expect(new Set(table).size).toBe(table.length);
    });

    it('creates a spot market through the router with fee accounts for both mints', async () => {
        const dao = decodeFutarchyDao(bytes(fixtures.mainnetDao))!;
        const daoAddress = address(fixtures.mainnetDao.address);
        const instructions = await createMetadaoMarketInstructions({
            creator: TOKEN_PROGRAM_ADDRESS,
            dao: { address: daoAddress, account: dao },
            kind: MetadaoMarketKind.Spot,
        });
        expect(instructions).toHaveLength(3);
        const create = instructions[0]!;
        const state = await metadaoMarketStateAddress(daoAddress, MetadaoMarketKind.Spot);
        // create_market's fixed accounts, then the strategy's: source and DAO, mints, vaults.
        const strategy = create.accounts.slice(9).map((a) => a.address);
        expect(strategy).toEqual([
            daoAddress,
            daoAddress,
            dao.baseMint,
            dao.quoteMint,
            await associatedTokenAddress(state, dao.baseMint, TOKEN_PROGRAM_ADDRESS),
            await associatedTokenAddress(state, dao.quoteMint, TOKEN_PROGRAM_ADDRESS),
            TOKEN_PROGRAM_ADDRESS,
            'ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL',
        ]);
        // init_data is the kind: Borsh bytes with a u32 length prefix.
        expect([...create.data.subarray(8, 13)]).toEqual([1, 0, 0, 0, MetadaoMarketKind.Spot]);
    });

    it('needs the proposal for a pass or fail market', async () => {
        const dao = decodeFutarchyDao(bytes(litesvm.dao))!;
        await expect(
            createMetadaoMarketInstructions({
                creator: TOKEN_PROGRAM_ADDRESS,
                dao: { address: address(litesvm.dao.address), account: dao },
                kind: MetadaoMarketKind.Fail,
            }),
        ).rejects.toThrow('proposal');
    });
});

describe('conditional tokens', () => {
    const dao = decodeFutarchyDao(bytes(fixtures.litesvm.dao))!;
    const proposal = decodeFutarchyProposal(bytes(fixtures.litesvm.proposal))!;
    const owner = address('11111111111111111111111111111112');

    async function expectedAccounts(vault: Address, underlying: Address, fail: Address, pass: Address) {
        const ata = (wallet: Address, mint: Address) => associatedTokenAddress(wallet, mint, TOKEN_PROGRAM_ADDRESS);
        const [eventAuthority] = await getProgramDerivedAddress({
            programAddress: CONDITIONAL_VAULT_PROGRAM_ADDRESS,
            seeds: [new TextEncoder().encode('__event_authority')],
        });
        return [
            proposal.question,
            vault,
            await ata(vault, underlying),
            owner,
            await ata(owner, underlying),
            TOKEN_PROGRAM_ADDRESS,
            eventAuthority,
            CONDITIONAL_VAULT_PROGRAM_ADDRESS,
            fail,
            pass,
            await ata(owner, fail),
            await ata(owner, pass),
        ];
    }

    it('splits, merges and redeems through the proposal’s conditional vaults', async () => {
        const quote = await expectedAccounts(
            proposal.quoteVault,
            dao.quoteMint,
            proposal.failQuoteMint,
            proposal.passQuoteMint,
        );
        const base = await expectedAccounts(
            proposal.baseVault,
            dao.baseMint,
            proposal.failBaseMint,
            proposal.passBaseMint,
        );
        const amount = Uint8Array.from([0x40, 0x42, 0x0f, 0, 0, 0, 0, 0]);
        for (const [build, name, args, side, accounts] of [
            [splitConditionalTokens, 'split_tokens', amount, 'quote', quote],
            [mergeConditionalTokens, 'merge_tokens', amount, 'base', base],
            [redeemConditionalTokens, 'redeem_tokens', new Uint8Array(), 'quote', quote],
        ] as const) {
            const ix = await build({ owner, dao, proposal, side, amount: 1_000_000n });
            expect(ix.programAddress).toBe(CONDITIONAL_VAULT_PROGRAM_ADDRESS);
            expect(ix.accounts.map((a) => a.address)).toEqual(accounts);
            expect(ix.accounts[3]!.role).toBe(AccountRole.READONLY_SIGNER);
            expect(ix.data).toEqual(Uint8Array.from([...anchorDiscriminator(name), ...args]));
        }
    });

    it("uses futarchy's event authority", async () => {
        const [eventAuthority] = await getProgramDerivedAddress({
            programAddress: FUTARCHY_PROGRAM_ADDRESS,
            seeds: [new TextEncoder().encode('__event_authority')],
        });
        expect(eventAuthority).toBe(FUTARCHY_EVENT_AUTHORITY);
    });
});
