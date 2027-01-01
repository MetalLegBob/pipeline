// One-transaction graduation (graduate, register, fee accounts, lookup table) and the
// existing-mint preflight.

import { readFileSync } from 'node:fs';

import { AccountRole, getAddressDecoder, type AccountMeta, type Address } from '@solana/kit';
import { describe, expect, it } from 'vitest';

import {
    ADDRESS_LOOKUP_TABLE_PROGRAM_ADDRESS,
    EXTENSION_TYPES,
    PIPELINE_PROGRAM_ADDRESS,
    TOKEN_2022_PROGRAM_ADDRESS,
    TOKEN_PROGRAM_ADDRESS,
    TRANSACTION_SIZE_LIMIT,
    associatedTokenAddress,
    claimBounty,
    curveSeedAuthority,
    decodeCurve,
    existingMintFundingProblem,
    existingMintProblems,
    feeAccountPda,
    graduate,
    graduationInstructions,
    initFeeAccount,
    marketLookupTableAddresses,
    marketPda,
    planGraduation,
    registerExistingMarket,
    transactionSize,
    vaultPriceCheckAccounts,
    type Curve,
    type GraduationInput,
    type MintInspection,
} from '../src/index.js';
import { unhex } from './helpers.js';

const fixtures = JSON.parse(readFileSync(new URL('./curve-fixtures.json', import.meta.url), 'utf8'));
// The fixture's token programs are placeholders; fee account addresses depend on them.
const curve: Curve = {
    ...decodeCurve(unhex(fixtures.curveAccount.hex))!,
    tokenProgram: TOKEN_2022_PROGRAM_ADDRESS,
    quoteProgram: TOKEN_PROGRAM_ADDRESS,
};

/** The address whose 32 bytes all equal `n`. */
const key = (n: number): Address => getAddressDecoder().decode(new Uint8Array(32).fill(n));
const ro = (address: Address): AccountMeta => ({ address, role: AccountRole.READONLY });
const rw = (address: Address): AccountMeta => ({ address, role: AccountRole.WRITABLE });

const caller = key(31);
const target = key(19);
const marketState = key(32);
const tokenVault = key(34);
const quoteVault = key(39);

/** A two-mint target with two seed accounts and no price check. */
function simpleInput(): GraduationInput {
    return {
        curve,
        curveAddress: key(30),
        caller,
        targetProgram: target,
        newMarketState: marketState,
        rewardAccount: key(33),
        maxRentLamports: 50_000_000n,
        targetAccounts: [rw(tokenVault), rw(quoteVault)],
        hookAccounts: 0,
        marketMints: [
            { mint: curve.tokenMint, tokenProgram: TOKEN_2022_PROGRAM_ADDRESS, vault: tokenVault },
            { mint: curve.quoteMint, tokenProgram: TOKEN_PROGRAM_ADDRESS, vault: quoteVault },
        ],
    };
}

/** A three-mint target (a mint of its own), with the price check, hooks and market-info accounts. */
async function largeInput(): Promise<GraduationInput> {
    const quotes = await vaultPriceCheckAccounts({
        curve,
        targetProgram: target,
        newMarketState: marketState,
        placeholder: caller,
        vaults: [tokenVault, quoteVault],
    });
    const ownMint = key(50);
    const ownVault = key(51);
    return {
        ...simpleInput(),
        targetAccounts: [
            rw(tokenVault),
            rw(quoteVault),
            rw(ownMint),
            rw(ownVault),
            ro(key(52)),
            ro(key(53)),
            ro(key(54)),
            ro(key(55)),
        ],
        hookAccounts: 2,
        buyQuoteAccounts: quotes.buy,
        sellQuoteAccounts: quotes.sell,
        marketInfoAccounts: [ro(key(56))],
        marketMints: [
            { mint: curve.tokenMint, tokenProgram: TOKEN_2022_PROGRAM_ADDRESS, vault: tokenVault },
            { mint: curve.quoteMint, tokenProgram: TOKEN_PROGRAM_ADDRESS, vault: quoteVault },
            { mint: ownMint, tokenProgram: TOKEN_2022_PROGRAM_ADDRESS, vault: ownVault },
        ],
    };
}

describe('graduating in one transaction', () => {
    it('graduates, registers and creates every fee account, in that order', async () => {
        const input = await largeInput();
        const { market, instructions } = await graduationInstructions(input);
        expect(market).toBe(await marketPda(target, marketState));
        expect(instructions).toHaveLength(3 + input.marketMints.length);
        // A compute limit first.
        expect(Array.from(instructions[0]!.data!)).toEqual([2, 0xc0, 0x27, 0x09, 0x00]);
        expect(instructions[1]).toEqual(await graduate(input));
        // The router reads the same market-info accounts as the curve did.
        expect(instructions[2]).toEqual(
            await registerExistingMarket({
                payer: caller,
                strategyProgram: target,
                marketState,
                infoAccounts: [ro(key(56))],
            }),
        );
        for (const [i, { mint, tokenProgram }] of input.marketMints.entries()) {
            expect(instructions[3 + i]).toEqual(await initFeeAccount({ payer: caller, market, mint, tokenProgram }));
        }
    });

    it('claims the bounty for the caller after everything it pays for, and only when asked', async () => {
        const input = { ...(await largeInput()), claimBounty: true };
        const { instructions } = await graduationInstructions(input);
        const without = (await graduationInstructions(await largeInput())).instructions;
        expect(instructions.slice(0, -1)).toEqual(without);
        const claim = await claimBounty({
            curve,
            curveAddress: key(30),
            recipient: caller,
            graduatedProgram: target,
            graduatedMarketState: marketState,
        });
        expect(instructions.at(-1)).toEqual(claim);

        // In smaller steps, it comes after every fee account.
        const plan = await planGraduation({ ...input, recentSlot: 1_000n });
        const steps = plan.separately.followUp.flat();
        expect(steps[1 + input.marketMints.length]).toEqual(claim);
        expect(plan.separately.graduation).not.toContainEqual(claim);
    });

    it('sends a graduation that fits as one legacy transaction, with no lookup table', async () => {
        const plan = await planGraduation({ ...simpleInput(), recentSlot: 1_000n });
        expect(plan.setup).toEqual([]);
        expect(plan.followUp).toEqual([]);
        expect(plan.lookupTable).toBeNull();
        expect(plan.graduation).toEqual((await graduationInstructions(simpleInput())).instructions);
        expect(transactionSize(caller, plan.graduation)).toBeLessThanOrEqual(TRANSACTION_SIZE_LIMIT);
    });

    it("uses the new market's lookup table when a legacy transaction is too large", async () => {
        const input = await largeInput();
        const { instructions } = await graduationInstructions(input);
        expect(transactionSize(caller, instructions)).toBeGreaterThan(TRANSACTION_SIZE_LIMIT);

        const plan = await planGraduation({ ...input, recentSlot: 1_000n });
        const table = plan.lookupTable!;
        expect(table).not.toBeNull();
        // The table holds what the router requires of the market's own table, and never
        // the signer.
        const required = await marketLookupTableAddresses({
            strategyProgram: target,
            marketState,
            mints: input.marketMints,
        });
        expect(table.addresses).toEqual(expect.arrayContaining(required));
        expect(table.addresses).not.toContain(caller);
        expect(new Set(table.addresses).size).toBe(table.addresses.length);

        // Setup: legacy transactions that create, fill and finally freeze the table.
        expect(plan.setup.length).toBeGreaterThan(0);
        let added = 0;
        for (const transaction of plan.setup) {
            expect(transactionSize(caller, transaction)).toBeLessThanOrEqual(TRANSACTION_SIZE_LIMIT);
            for (const ix of transaction) {
                expect(ix.programAddress).toBe(ADDRESS_LOOKUP_TABLE_PROGRAM_ADDRESS);
                expect(ix.accounts![0]!.address).toBe(table.address);
            }
        }
        for (const ix of plan.setup.flat()) {
            if (ix.data![0] === 2) {
                const count = Number(new DataView(ix.data!.buffer, ix.data!.byteOffset).getBigUint64(4, true));
                expect(ix.data!.length).toBe(12 + 32 * count);
                added += count;
            }
        }
        expect(added).toBe(table.addresses.length);
        expect(Array.from(plan.setup[0]![0]!.data!.slice(0, 4))).toEqual([0, 0, 0, 0]);
        const last = plan.setup.at(-1)!.at(-1)!;
        expect(Array.from(last.data!)).toEqual([1, 0, 0, 0]);

        // The graduation is one v0 transaction. Recording the table follows, so that it can't
        // be what takes the graduation over Solana's limit of 64 instructions.
        expect(plan.graduation).toEqual(instructions);
        expect(plan.followUp).toHaveLength(1);
        const [record] = plan.followUp[0]!;
        expect(record!.programAddress).toBe(PIPELINE_PROGRAM_ADDRESS);
        expect(record!.accounts![2]!.address).toBe(table.address);
        expect(transactionSize(caller, plan.graduation, table)).toBeLessThanOrEqual(TRANSACTION_SIZE_LIMIT);
    });

    it('can graduate alone first, then register and create the fee accounts', async () => {
        const memo = { programAddress: key(60), accounts: [], data: new Uint8Array(1) };
        for (const input of [
            { ...simpleInput(), preInstructions: [memo] },
            { ...(await largeInput()), preInstructions: [memo] },
        ]) {
            const plan = await planGraduation({ ...input, recentSlot: 1_000n });
            const { graduation, followUp } = plan.separately;
            // The limit, the caller's instruction and `graduate`.
            expect(graduation).toEqual(plan.graduation.slice(0, 3));
            expect(graduation[2]).toEqual(await graduate(input));
            // Registration goes alone, so that someone else doing it first stops nothing.
            expect(followUp[0]).toHaveLength(1);
            expect([...graduation, ...followUp.flat()]).toEqual([...plan.graduation, ...plan.followUp.flat()]);
            for (const transaction of followUp) {
                expect(transactionSize(caller, transaction)).toBeLessThanOrEqual(TRANSACTION_SIZE_LIMIT);
            }
        }
    });

    it('can create the token accounts first and still graduate, register and claim at once', async () => {
        for (const input of [simpleInput(), await largeInput()]) {
            const plan = await planGraduation({ ...input, claimBounty: true, recentSlot: 1_000n });
            const { setup, graduation, followUp } = plan.prepared!;
            const { market, instructions } = await graduationInstructions({ ...input, claimBounty: true });
            // Everything but the fee accounts, which the setup makes, with the two escrows.
            expect(graduation).toEqual([...instructions.slice(0, 3), instructions.at(-1)]);
            expect(followUp).toEqual(plan.followUp);
            const seeder = await curveSeedAuthority(key(30));
            const expected = [
                await associatedTokenAddress(seeder, curve.tokenMint, curve.tokenProgram),
                await associatedTokenAddress(seeder, curve.quoteMint, curve.quoteProgram),
            ];
            for (const { mint, tokenProgram } of input.marketMints) {
                expected.push(await feeAccountPda(market, mint, tokenProgram));
            }
            expect(setup.flat().map((ix) => ix.accounts![1]!.address)).toEqual(expected);
            for (const transaction of setup) {
                expect(transactionSize(caller, transaction)).toBeLessThanOrEqual(TRANSACTION_SIZE_LIMIT);
            }
        }
    });

    it('uses a lookup table made earlier, and records it only if it is complete', async () => {
        const input = await largeInput();
        const { lookupTable } = await planGraduation({ ...input, recentSlot: 1_000n });
        const again = await planGraduation({ ...input, recentSlot: 2_000n, lookupTable: lookupTable! });
        expect(again.setup).toEqual([]);
        expect(again.lookupTable).toEqual(lookupTable);
        expect(again.followUp[0]![0]!.accounts![2]!.address).toBe(lookupTable!.address);

        const vault = input.marketMints[0]!.vault;
        const partial = { ...lookupTable!, addresses: lookupTable!.addresses.filter((a) => a !== vault) };
        const without = await planGraduation({ ...input, recentSlot: 2_000n, lookupTable: partial });
        expect(without.graduation).toEqual((await graduationInstructions(input)).instructions);
        expect(without.followUp).toEqual([]);
    });

    it('does less at once when everything together uses too many accounts', async () => {
        const input = await largeInput();
        const base = new Set(
            [caller].concat(
                (await graduationInstructions(input)).instructions.flatMap((i) => [
                    i.programAddress,
                    ...(i.accounts ?? []).map((a) => a.address),
                ]),
            ),
        ).size;
        const crowd = (count: number) => {
            const extra = Array.from({ length: count - base }, (_, i) => ({
                address: key(100 + i),
                role: AccountRole.READONLY,
            }));
            return { ...input, targetAccounts: [...input.targetAccounts, ...extra] };
        };
        // A transaction can load 64. Making the token accounts first saves two: the fee
        // authority, and the third mint's fee account. So 66 still graduate and register at once.
        const over = await planGraduation({ ...crowd(66), claimBounty: true, recentSlot: 1_000n });
        expect(over.graduation).toEqual(over.prepared!.graduation);
        expect(over.followUp).toEqual(over.prepared!.followUp);
        expect(over.setup.slice(-over.prepared!.setup.length)).toEqual(over.prepared!.setup);
        expect(transactionSize(caller, over.graduation, over.lookupTable!)).toBeLessThanOrEqual(TRANSACTION_SIZE_LIMIT);

        const crowded = crowd(67);
        const plan = await planGraduation({ ...crowded, recentSlot: 1_000n });
        expect(plan.prepared).toBeNull();
        expect(plan.graduation).toEqual(plan.separately.graduation);
        expect(plan.graduation.at(-1)).toEqual(await graduate(crowded));
        expect(plan.followUp).toEqual(plan.separately.followUp);
        expect(plan.followUp.at(-1)![0]!.accounts!.some((a) => a.address === plan.lookupTable!.address)).toBe(true);
        expect(transactionSize(caller, plan.graduation, plan.lookupTable!)).toBeLessThanOrEqual(TRANSACTION_SIZE_LIMIT);
    });

    it('refuses a graduation too large even with a lookup table', async () => {
        const memo = {
            programAddress: key(60),
            accounts: [],
            data: new Uint8Array(1_100),
        };
        await expect(
            planGraduation({ ...(await largeInput()), preInstructions: [memo], recentSlot: 1_000n }),
        ).rejects.toThrow('even with a lookup table');
    });
});

function mint(overrides: Partial<MintInspection> = {}): MintInspection {
    return {
        mint: key(70),
        tokenProgram: TOKEN_2022_PROGRAM_ADDRESS,
        decimals: 6,
        supply: 1_000n,
        mintAuthority: null,
        freezeAuthority: null,
        extensions: {},
        extensionTypes: [],
        unknownExtensions: [],
        flags: [],
        ...overrides,
    };
}

const fee = { epoch: 0n, maximumFee: 0n, basisPoints: 100 };

describe('existing-mint preflight', () => {
    it('accepts a mint nothing can create, seize, freeze or block', () => {
        expect(existingMintProblems(mint(), 0n)).toEqual([]);
        const display = mint({
            extensionTypes: [
                EXTENSION_TYPES.MetadataPointer,
                EXTENSION_TYPES.TokenMetadata,
                EXTENSION_TYPES.InterestBearingConfig,
                EXTENSION_TYPES.MintCloseAuthority,
                EXTENSION_TYPES.TransferHook,
                EXTENSION_TYPES.TransferFeeConfig,
            ],
            extensions: {
                // An empty hook extension: no program, so it can't refuse transfers.
                transferHook: { authority: null, programId: null },
                transferFee: {
                    authority: null,
                    withdrawWithheldAuthority: null,
                    withheldAmount: 0n,
                    older: fee,
                    newer: fee,
                    current: fee,
                },
            },
        });
        expect(existingMintProblems(display, 0n)).toEqual([]);
    });

    it('accepts any transfer hook, which is flagged to buyers rather than refused', () => {
        // The program allows a hook whatever its program and authority.
        for (const programId of [key(71), null]) {
            for (const authority of [key(1), null]) {
                const hooked = mint({
                    extensionTypes: [EXTENSION_TYPES.TransferHook],
                    extensions: { transferHook: { authority, programId } },
                });
                expect(existingMintProblems(hooked, 0n), `${programId} ${authority}`).toEqual([]);
            }
        }
        // A hook next to something the curve does refuse still reports only that.
        const hookedWithAuthority = mint({
            mintAuthority: key(2),
            extensionTypes: [EXTENSION_TYPES.TransferHook],
            extensions: { transferHook: { authority: key(1), programId: key(71) } },
        });
        expect(existingMintProblems(hookedWithAuthority, 0n)).toEqual([expect.stringContaining('mint authority')]);
    });

    it('refuses authorities and extensions the program refuses', () => {
        expect(existingMintProblems(mint({ mintAuthority: key(1) }), 0n)).toEqual([
            expect.stringContaining('mint authority'),
        ]);
        expect(existingMintProblems(mint({ freezeAuthority: key(1) }), 0n)).toEqual([
            expect.stringContaining('freeze authority'),
        ]);
        for (const authorities of [
            { authority: key(1), withdrawWithheldAuthority: null },
            { authority: null, withdrawWithheldAuthority: key(1) },
        ]) {
            const problems = existingMintProblems(
                mint({
                    extensionTypes: [EXTENSION_TYPES.TransferFeeConfig],
                    extensions: {
                        transferFee: { ...authorities, withheldAmount: 0n, older: fee, newer: fee, current: fee },
                    },
                }),
                0n,
            );
            expect(problems).toEqual([expect.stringContaining('transfer fee has a configuration or withdrawal')]);
        }
        for (const type of [
            EXTENSION_TYPES.PermanentDelegate,
            EXTENSION_TYPES.Pausable,
            EXTENSION_TYPES.NonTransferable,
            EXTENSION_TYPES.DefaultAccountState,
            EXTENSION_TYPES.ConfidentialTransferMint,
            EXTENSION_TYPES.PermissionedBurn,
            99,
        ]) {
            expect(existingMintProblems(mint({ extensionTypes: [type] }), 0n), String(type)).toHaveLength(1);
        }
    });

    it('refuses a transfer fee with a change still to come', () => {
        const older = { epoch: 0n, maximumFee: 1_000n, basisPoints: 100 };
        const newer = { epoch: 10n, maximumFee: 1_000n, basisPoints: 500 };
        const scheduled = (n: typeof newer) =>
            mint({
                extensionTypes: [EXTENSION_TYPES.TransferFeeConfig],
                extensions: {
                    transferFee: {
                        authority: null,
                        withdrawWithheldAuthority: null,
                        withheldAmount: 0n,
                        older,
                        newer: n,
                        current: older,
                    },
                },
            });
        expect(existingMintProblems(scheduled(newer), 9n)).toEqual([expect.stringContaining('changes at epoch 10')]);
        // In force from its epoch on.
        expect(existingMintProblems(scheduled(newer), 10n)).toEqual([]);
        // A newer fee with the older one's rate and cap changes nothing, whatever its epoch.
        expect(existingMintProblems(scheduled({ ...older }), 0n)).toEqual([]);
        expect(existingMintProblems(scheduled({ ...older, epoch: 10n }), 9n)).toEqual([]);
        // A different cap is a change.
        expect(existingMintProblems(scheduled({ ...older, epoch: 10n, maximumFee: 5n }), 9n)).toHaveLength(1);
    });

    it('requires the deposit that opens the curve to leave it holding the whole supply', () => {
        const base = { totalSupply: 990n, supply: 1_000n, vaultBalance: 0n, withheld: 0n };
        // Below the curve's total supply: the curve keeps waiting.
        expect(existingMintFundingProblem({ ...base, amount: 500n, received: 500n })).toBeNull();
        // The whole supply, a 1% fee withheld in the vault on the way in.
        expect(existingMintFundingProblem({ ...base, amount: 1_000n, received: 990n })).toBeNull();
        // Reaching the total supply with units left elsewhere fails.
        expect(existingMintFundingProblem({ ...base, amount: 990n, received: 990n })).toContain('990 of 1000');
        // Overshooting the total supply fails too, even holding every unit.
        expect(existingMintFundingProblem({ ...base, totalSupply: 980n, amount: 1_000n, received: 990n })).toContain(
            'exactly its total supply',
        );
        // Part of the supply from a transfer-fee token: warned, since rounded-up fees on
        // several deposits can leave the curve short for good.
        expect(existingMintFundingProblem({ ...base, amount: 500n, received: 495n })).toContain('in one transfer');
        expect(existingMintFundingProblem({ ...base, vaultBalance: 300n, amount: 500n, received: 495n })).toContain(
            'cancelled',
        );
        // Fees already withheld count as held.
        expect(
            existingMintFundingProblem({ ...base, vaultBalance: 495n, withheld: 5n, amount: 500n, received: 495n }),
        ).toBeNull();
    });
});
