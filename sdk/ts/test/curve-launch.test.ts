// Launch planning: the target's accounts in every launch, and the lookup table a launch
// that no longer fits a legacy transaction uses.

import { AccountRole, getAddressDecoder, type AccountMeta, type Address } from '@solana/kit';
import { describe, expect, it } from 'vitest';

import {
    ADDRESS_LOOKUP_TABLE_PROGRAM_ADDRESS,
    CURVE_PROGRAM_ADDRESS,
    NATIVE_MINT_ADDRESS,
    PIPELINE_PROGRAM_ADDRESS,
    TOKEN_2022_PROGRAM_ADDRESS,
    TOKEN_PROGRAM_ADDRESS,
    TRANSACTION_SIZE_LIMIT,
    associatedTokenAddress,
    createLaunch,
    initFeeAccount,
    marketLookupTableAddresses,
    newMintAddress,
    newTokenParams,
    planLaunch,
    strategyPda,
    transactionSize,
    type CurveInitParams,
} from '../src/index.js';

/** The address whose 32 bytes all equal `n`. */
const key = (n: number): Address => getAddressDecoder().decode(new Uint8Array(32).fill(n));

const creator = key(1);
const mintKey = key(7);
const tokenMint = await newMintAddress(mintKey);
const target = key(19);

function params(seedData: Uint8Array, uri: string): CurveInitParams {
    return newTokenParams({
        name: 'n'.repeat(32),
        symbol: 'S'.repeat(10),
        uri,
        creator,
        targetProgram: target,
        targetSeedData: seedData,
    });
}

function input(seedData: Uint8Array, uri: string, checkAccounts: AccountMeta[] = []) {
    return {
        creator,
        tokenMint,
        mintKey,
        tokenProgram: TOKEN_2022_PROGRAM_ADDRESS,
        quoteMint: NATIVE_MINT_ADDRESS,
        quoteProgram: TOKEN_PROGRAM_ADDRESS,
        params: params(seedData, uri),
        maxCreatorLamports: 1_000_000_000n,
        checkAccounts,
    };
}

/** A target with many settings: 100 bytes of seed data. */
const longSeedData = () => new Uint8Array(100).fill(1);

describe('curve launches', () => {
    it('pass the target, its registration and any check accounts after the curve accounts', async () => {
        const extra: AccountMeta = { address: key(41), role: AccountRole.READONLY };
        const ix = await createLaunch(input(new Uint8Array([30, 0]), 'https://example.com/t.json', [extra]));
        const tail = ix.accounts!.slice(-4);
        expect(tail).toEqual([
            { address: target, role: AccountRole.READONLY },
            { address: await strategyPda(target), role: AccountRole.READONLY },
            { address: mintKey, role: AccountRole.READONLY_SIGNER },
            extra,
        ]);
        expect(ix.accounts!.find((a) => a.address === tokenMint)!.role).toBe(AccountRole.WRITABLE);
    });

    it("refuse a new mint without its mint key, or with another key's address", async () => {
        const launch = input(new Uint8Array([30, 0]), '');
        await expect(createLaunch({ ...launch, mintKey: undefined })).rejects.toThrow(/needs a mintKey/);
        await expect(createLaunch({ ...launch, tokenMint: mintKey })).rejects.toThrow(/newMintAddress/);
        const existing = { ...launch.params, launch: { __kind: 'ExistingMint', leftoverRecipient: creator } as const };
        await expect(createLaunch({ ...launch, params: existing })).rejects.toThrow(/only for a launch that creates/);
    });

    it('fit a legacy transaction with short seed data and the longest metadata, if it is frozen', async () => {
        const plan = await planLaunch({ ...input(new Uint8Array([30, 0]), 'u'.repeat(128)), recentSlot: 1_000n });
        expect(plan.setup).toEqual([]);
        expect(plan.lookupTable).toBeNull();
        expect(transactionSize(creator, plan.launch)).toBeLessThanOrEqual(TRANSACTION_SIZE_LIMIT);
        expect(plan.followUp).toHaveLength(1);
        expect(plan.followUp[0]).toEqual([
            await initFeeAccount({
                payer: creator,
                market: plan.market,
                mint: tokenMint,
                tokenProgram: TOKEN_2022_PROGRAM_ADDRESS,
            }),
            await initFeeAccount({
                payer: creator,
                market: plan.market,
                mint: NATIVE_MINT_ADDRESS,
                tokenProgram: TOKEN_PROGRAM_ADDRESS,
            }),
        ]);
    });

    it('need the lookup table with the longest metadata and a metadata authority', async () => {
        const launchInput = input(new Uint8Array([30, 0]), 'u'.repeat(128));
        const launch = launchInput.params.launch;
        if (launch.__kind !== 'NewMint') throw new Error('a new-mint launch');
        launchInput.params = { ...launchInput.params, launch: { ...launch, metadataAuthority: creator } };
        const plan = await planLaunch({ ...launchInput, recentSlot: 1_000n });
        expect(transactionSize(creator, plan.launch)).toBe(1_243);
        expect(transactionSize(creator, plan.launch, plan.lookupTable!)).toBeLessThanOrEqual(TRANSACTION_SIZE_LIMIT);
    });

    it("use the new market's lookup table when a legacy transaction is too large", async () => {
        // Long seed data and the longest metadata no longer fit a legacy transaction.
        const launchInput = input(longSeedData(), 'u'.repeat(128));
        const plan = await planLaunch({ ...launchInput, recentSlot: 1_000n });
        expect(transactionSize(creator, plan.launch)).toBeGreaterThan(TRANSACTION_SIZE_LIMIT);
        const table = plan.lookupTable!;
        expect(table).not.toBeNull();
        expect(transactionSize(creator, plan.launch, table)).toBeLessThanOrEqual(TRANSACTION_SIZE_LIMIT);

        // The table holds what the router requires of the market's own table (including the
        // new mint), and never the creator or the mint key, which sign.
        const required = await marketLookupTableAddresses({
            strategyProgram: CURVE_PROGRAM_ADDRESS,
            marketState: plan.curve,
            mints: [
                {
                    mint: tokenMint,
                    tokenProgram: TOKEN_2022_PROGRAM_ADDRESS,
                    vault: await associatedTokenAddress(plan.curve, tokenMint, TOKEN_2022_PROGRAM_ADDRESS),
                },
                {
                    mint: NATIVE_MINT_ADDRESS,
                    tokenProgram: TOKEN_PROGRAM_ADDRESS,
                    vault: await associatedTokenAddress(plan.curve, NATIVE_MINT_ADDRESS, TOKEN_PROGRAM_ADDRESS),
                },
            ],
        });
        expect(table.addresses).toEqual(expect.arrayContaining(required));
        expect(table.addresses).toContain(target);
        expect(table.addresses).not.toContain(creator);
        expect(table.addresses).not.toContain(mintKey);

        // Setup creates, fills and freezes it; the follow-up records it after the fee accounts.
        for (const transaction of plan.setup) {
            expect(transactionSize(creator, transaction)).toBeLessThanOrEqual(TRANSACTION_SIZE_LIMIT);
            for (const ix of transaction) expect(ix.programAddress).toBe(ADDRESS_LOOKUP_TABLE_PROGRAM_ADDRESS);
        }
        expect(Array.from(plan.setup.at(-1)!.at(-1)!.data!)).toEqual([1, 0, 0, 0]);
        // On its own, so that someone else recording a table first can't stop the fee accounts.
        expect(plan.followUp.map((transaction) => transaction.length)).toEqual([2, 1]);
        const record = plan.followUp[1]![0]!;
        expect(record.programAddress).toBe(PIPELINE_PROGRAM_ADDRESS);
        expect(record.accounts![2]!.address).toBe(table.address);
        for (const transaction of plan.followUp) {
            expect(transactionSize(creator, transaction)).toBeLessThanOrEqual(TRANSACTION_SIZE_LIMIT);
        }
    });

    it('refuse a launch too large even with a lookup table', async () => {
        const huge = new Uint8Array(256);
        const signers = Array.from({ length: 8 }, (_, i) => ({
            address: key(60 + i),
            role: AccountRole.READONLY_SIGNER,
        }));
        await expect(planLaunch({ ...input(huge, 'u'.repeat(128), signers), recentSlot: 1n })).rejects.toThrow(
            /even with a lookup table/,
        );
    });
});
