// The bonding-curve module against vectors printed by
// `cargo run -p pipeline-client --example ts_curve_fixtures`.

import { readFileSync } from 'node:fs';

import { AccountRole, address, type Address } from '@solana/kit';
import { describe, expect, it } from 'vitest';

import {
    CURVE_ACCOUNT_DISCRIMINATOR,
    CURVE_DISCRIMINATORS,
    CURVE_GRADUATION_WINDOW_SECONDS,
    CURVE_PROGRAM_ADDRESS,
    CurveStatus,
    NATIVE_MINT_ADDRESS,
    SYSTEM_PROGRAM_ADDRESS,
    TOKEN_2022_NATIVE_MINT_ADDRESS,
    cancelLaunch,
    claimAllocation,
    claimBounty,
    claimCreatorFees,
    claimLeftover,
    createLaunch,
    curveForExistingMint,
    CURVE_GRADUATION_BOUNTY_LAMPORTS,
    curveBountyLeft,
    curveDeadline,
    curveForNewMint,
    curveGraduationClosesAt,
    curveHasEnoughVirtualQuote,
    curveLpLock,
    curveRefundRate,
    curveRefundsOpen,
    curveRentPayer,
    curveSeedAuthority,
    curveTradingClosed,
    decodeCurve,
    fundCurve,
    getCurveInitParamsCodec,
    graduate,
    feeAccountPda,
    marketPda,
    newTokenParams,
    quoteVaultTopUp,
    redeem,
    refundPayout,
    returnBounty,
    setFeeRecipient,
    solveCurveSplit,
    vaultPriceCheckAccounts,
    newMintAddress,
    type Curve,
    type CurveInitParams,
    type Launch,
    type LpPolicy,
    type PipelineInstruction,
    curvePoolTooSmallForPriceCheck,
    curveLeastPool,
    CURVE_PRICE_CHECK_OFF,
} from '../src/index.js';
import { hex, instructionJson, toJson, toMetas, unhex, type FixtureInstruction } from './helpers.js';

const fixtures = JSON.parse(readFileSync(new URL('./curve-fixtures.json', import.meta.url), 'utf8'));

function launchFrom(json: any): Launch {
    if (json.__kind === 'NewMint') {
        return {
            __kind: 'NewMint',
            decimals: json.decimals,
            name: json.name,
            symbol: json.symbol,
            uri: json.uri,
            metadataAuthority: json.metadataAuthority === null ? null : address(json.metadataAuthority),
        };
    }
    return { __kind: 'ExistingMint', leftoverRecipient: address(json.leftoverRecipient) };
}

function lpFrom(json: any): LpPolicy {
    return json.__kind === 'Creator' ? { __kind: 'Creator', owner: address(json.owner) } : { __kind: json.__kind };
}

function paramsFrom(json: any): CurveInitParams {
    return {
        launch: launchFrom(json.launch),
        totalSupply: BigInt(json.totalSupply),
        soldBps: json.soldBps,
        poolBps: json.poolBps,
        graduationThreshold: BigInt(json.graduationThreshold),
        curveFeeBps: json.curveFeeBps,
        feeRecipient: address(json.feeRecipient),
        allocationOwner: address(json.allocationOwner),
        vestSeconds: BigInt(json.vestSeconds),
        launchFeeBps: json.launchFeeBps,
        launchFeeSlots: BigInt(json.launchFeeSlots),
        tradingDelaySlots: BigInt(json.tradingDelaySlots),
        deadlineSeconds: BigInt(json.deadlineSeconds),
        targetProgram: address(json.targetProgram),
        targetSeedData: unhex(json.targetSeedData),
        lpPolicy: lpFrom(json.lpPolicy),
        graduationReward: BigInt(json.graduationReward),
        priceToleranceBps: json.priceToleranceBps,
    };
}

const curve: Curve = decodeCurve(unhex(fixtures.curveAccount.hex))!;

async function build(fixture: FixtureInstruction): Promise<PipelineInstruction> {
    const i = fixture.inputs;
    switch (fixture.name) {
        case 'createLaunchNewMint':
        case 'createLaunchExistingMint':
        case 'createLaunchWithCheckAccounts':
            return createLaunch({
                creator: address(i.creator),
                tokenMint: address(i.tokenMint),
                mintKey: i.mintKey && address(i.mintKey),
                tokenProgram: address(i.tokenProgram),
                quoteMint: address(i.quoteMint),
                quoteProgram: address(i.quoteProgram),
                params: paramsFrom(i.params),
                maxCreatorLamports: BigInt(i.maxCreatorLamports),
                checkAccounts: i.checkAccounts && toMetas(i.checkAccounts),
            });
        case 'fundCurve':
            return fundCurve({
                funder: address(i.funder),
                curve,
                curveAddress: address(i.curveAddress),
                funderToken: address(i.funderToken),
                amount: BigInt(i.amount),
                hookAccounts: toMetas(i.hookAccounts),
            });
        case 'claimCreatorFees':
        case 'claimCreatorFeesWithHooks':
            return claimCreatorFees({
                curve,
                curveAddress: address(i.curveAddress),
                destination: address(i.destination),
                hookAccounts: toMetas(i.hookAccounts ?? []),
            });
        case 'cancelLaunch':
        case 'cancelLaunchWithHooks':
            return cancelLaunch({
                curve,
                curveAddress: address(i.curveAddress),
                destination: address(i.destination),
                hookAccounts: toMetas(i.hookAccounts ?? []),
            });
        case 'setFeeRecipient':
            return setFeeRecipient({
                feeRecipient: address(i.feeRecipient),
                curveAddress: address(i.curveAddress),
                newRecipient: address(i.newRecipient),
            });
        case 'claimAllocation':
        case 'claimAllocationWithHooks':
            return claimAllocation({
                curve,
                curveAddress: address(i.curveAddress),
                destination: address(i.destination),
                hookAccounts: toMetas(i.hookAccounts ?? []),
            });
        case 'claimLeftover':
        case 'claimLeftoverWithHooks':
            return claimLeftover({
                curve,
                curveAddress: address(i.curveAddress),
                destination: address(i.destination),
                hookAccounts: toMetas(i.hookAccounts ?? []),
            });
        case 'graduate':
        case 'graduateWithMarketInfo': {
            const quotes = await vaultPriceCheckAccounts({
                curve,
                targetProgram: address(i.targetProgram),
                newMarketState: address(i.newMarketState),
                placeholder: address(i.caller),
                vaults: [address(i.vaults[0]), address(i.vaults[1])],
            });
            expect(quotes.buy).toEqual(toMetas(i.buyQuoteAccounts));
            expect(quotes.sell).toEqual(toMetas(i.sellQuoteAccounts));
            return graduate({
                curve,
                curveAddress: address(i.curveAddress),
                caller: address(i.caller),
                targetProgram: address(i.targetProgram),
                newMarketState: address(i.newMarketState),
                rewardAccount: address(i.rewardAccount),
                maxRentLamports: BigInt(i.maxRentLamports),
                targetAccounts: toMetas(i.targetAccounts),
                hookAccounts: i.hookAccounts,
                buyQuoteAccounts: quotes.buy,
                sellQuoteAccounts: quotes.sell,
                marketInfoAccounts: i.marketInfoAccounts && toMetas(i.marketInfoAccounts),
            });
        }
        case 'claimBounty':
            return claimBounty({
                curve,
                curveAddress: address(i.curveAddress),
                recipient: address(i.recipient),
                graduatedProgram: address(i.graduatedProgram),
                graduatedMarketState: address(i.graduatedMarketState),
            });
        case 'returnBounty':
            return returnBounty({ curve, curveAddress: address(i.curveAddress) });
        case 'redeem':
            return redeem({
                holder: address(i.holder),
                curve,
                curveAddress: address(i.curveAddress),
                holderToken: address(i.holderToken),
                destination: address(i.destination),
                amount: BigInt(i.amount),
                hookAccounts: toMetas(i.hookAccounts),
            });
        default:
            throw new Error(`no builder for ${fixture.name}`);
    }
}

describe('bonding curve', () => {
    it('counts as bounty what a curve holds above its rent, up to one bounty', () => {
        const rent = 4_000_000n;
        expect(curveBountyLeft(rent, rent)).toBe(0n);
        expect(curveBountyLeft(rent - 1n, rent)).toBe(0n);
        expect(curveBountyLeft(rent + 7n, rent)).toBe(7n);
        expect(curveBountyLeft(rent + CURVE_GRADUATION_BOUNTY_LAMPORTS, rent)).toBe(15_000_000n);
        expect(curveBountyLeft(rent + 10n ** 9n, rent)).toBe(CURVE_GRADUATION_BOUNTY_LAMPORTS);
    });

    it('uses the program id and discriminators the Rust crate does', () => {
        expect(CURVE_PROGRAM_ADDRESS).toBe(fixtures.programId);
        expect(hex(CURVE_ACCOUNT_DISCRIMINATOR)).toBe(fixtures.discriminators.curveAccount);
        for (const [name, value] of Object.entries(fixtures.discriminators.instructions)) {
            expect(hex(CURVE_DISCRIMINATORS[name as keyof typeof CURVE_DISCRIMINATORS]), name).toBe(value);
        }
    });

    it('derives the same addresses', async () => {
        const p = fixtures.pdas;
        expect(await newMintAddress(address(p.newMintAddress.mintKey))).toBe(p.newMintAddress.address);
        expect(await curveForNewMint(address(p.curveForNewMint.mint))).toBe(p.curveForNewMint.address);
        expect(
            await curveForExistingMint(
                address(p.curveForExistingMint.mint),
                address(p.curveForExistingMint.quoteMint),
                unhex(p.curveForExistingMint.initData),
            ),
        ).toBe(p.curveForExistingMint.address);
        const c: Address = address(p.seedAuthority.curve);
        expect(await curveSeedAuthority(c)).toBe(p.seedAuthority.address);
        expect(await curveRentPayer(c)).toBe(p.rentPayer.address);
        expect(await curveLpLock(c)).toBe(p.lpLock.address);
    });

    it('encodes and decodes setup data byte for byte', () => {
        const codec = getCurveInitParamsCodec();
        for (const { value, hex: expectedHex } of fixtures.initParams) {
            const params = paramsFrom(value);
            expect(hex(codec.encode(params))).toBe(expectedHex);
            expect(toJson(codec.decode(unhex(expectedHex)))).toEqual(toJson(params));
        }
    });

    it('builds the default launch parameters the Rust SDK does', () => {
        const expectedParams = paramsFrom(fixtures.initParams[0].value);
        const built = newTokenParams({
            name: 'Pipeline Test',
            symbol: 'PIPE',
            uri: 'https://example.com/pipe.json',
            creator: expectedParams.feeRecipient,
            targetProgram: expectedParams.targetProgram,
            targetSeedData: expectedParams.targetSeedData,
        });
        expect(hex(getCurveInitParamsCodec().encode(built))).toBe(fixtures.initParams[0].hex);
    });

    it('solves and refuses splits exactly as the program does', () => {
        for (const vector of fixtures.splits) {
            const result = solveCurveSplit(
                BigInt(vector.totalSupply),
                vector.soldBps,
                vector.poolBps,
                BigInt(vector.threshold),
            );
            const label = `${vector.totalSupply} ${vector.soldBps}/${vector.poolBps} ${vector.threshold}`;
            expect(typeof result === 'string' ? result : toJson(result), label).toEqual(vector.result);
            const enough =
                typeof result === 'string' ? null : curveHasEnoughVirtualQuote(result, BigInt(vector.threshold));
            expect(enough, label).toEqual(vector.enoughVirtualQuote);
        }
    });

    it('decodes the curve account, ignoring Anchor padding', () => {
        expect(toJson(curve)).toEqual(fixtures.curveAccount.value);
        expect(curve.status).toBe(CurveStatus.Refunding);
        expect(decodeCurve(unhex('00'.repeat(16)))).toBeNull();
    });

    it('refuses curve accounts of earlier versions', () => {
        const body = unhex(fixtures.curveAccount.hex).subarray(8);
        const curveV1_1 = new Uint8Array([110, 95, 50, 237, 17, 202, 154, 100]);
        expect(decodeCurve(new Uint8Array([...curveV1_1, ...body]))).toBeNull();
    });

    it('pays refunds exactly as the program does', () => {
        expect(fixtures.refunds.length).toBeGreaterThan(0);
        for (const vector of fixtures.refunds) {
            const payout = refundPayout(BigInt(vector.tokens), BigInt(vector.pool), BigInt(vector.sold));
            const label = `${vector.tokens} of ${vector.sold} for ${vector.pool}`;
            expect(payout === null ? null : payout.toString(), label).toEqual(vector.payout);
        }
    });

    it('reports the deadline, the graduation window and when refunds open', () => {
        const deadline = curve.openedAt + curve.deadlineSeconds;
        const closesAt = curve.completedAt + CURVE_GRADUATION_WINDOW_SECONDS;
        expect(CURVE_GRADUATION_WINDOW_SECONDS).toBe(259_200n);
        expect(curveDeadline(curve)).toBe(deadline);
        expect(curveDeadline({ ...curve, deadlineSeconds: 0n })).toBeNull();
        expect(curveDeadline({ ...curve, status: CurveStatus.AwaitingFunds })).toBeNull();
        // Timestamps of 0 count, as they do on chain (test clocks start at 0).
        expect(curveDeadline({ ...curve, openedAt: 0n })).toBe(curve.deadlineSeconds);
        // The graduation window is only reported for a complete curve.
        expect(curveGraduationClosesAt(curve)).toBeNull();
        const complete = { ...curve, status: CurveStatus.Complete };
        expect(curveGraduationClosesAt(complete)).toBe(closesAt);
        expect(curveGraduationClosesAt({ ...complete, completedAt: 0n })).toBe(CURVE_GRADUATION_WINDOW_SECONDS);

        // Once refunding, always open.
        expect(curveRefundsOpen(curve, 0n)).toBe(true);
        // A trading curve opens refunds at its deadline, and stops trading then.
        const trading = { ...curve, status: CurveStatus.Trading, completedAt: 0n };
        expect(curveRefundsOpen(trading, deadline - 1n)).toBe(false);
        expect(curveTradingClosed(trading, deadline - 1n)).toBe(false);
        expect(curveRefundsOpen(trading, deadline)).toBe(true);
        expect(curveTradingClosed(trading, deadline)).toBe(true);
        expect(curveRefundsOpen({ ...trading, deadlineSeconds: 0n }, deadline * 2n)).toBe(false);
        // A complete curve follows its graduation window, whatever its deadline.
        expect(curveRefundsOpen(complete, closesAt - 1n)).toBe(false);
        expect(curveRefundsOpen(complete, closesAt)).toBe(true);
        expect(curveTradingClosed(complete, closesAt)).toBe(false);
        // Never before funding, after graduation or once cancelled.
        for (const status of [CurveStatus.AwaitingFunds, CurveStatus.Graduated, CurveStatus.Cancelled]) {
            expect(curveRefundsOpen({ ...curve, status }, closesAt * 2n)).toBe(false);
        }
    });

    it('fixes the refund rate at the first redeem', () => {
        expect(curveRefundRate(curve, 1n)).toEqual({ quote: curve.refundQuote, tokens: curve.refundTokens });
        const complete = { ...curve, status: CurveStatus.Complete };
        const vault = curve.creatorFees + 85_000_000_007n;
        expect(curveRefundRate(complete, vault)).toEqual({ quote: 85_000_000_007n, tokens: curve.sold });
        expect(curveRefundRate(complete, curve.creatorFees - 1n)).toEqual({ quote: 0n, tokens: curve.sold });
    });

    it('refunds only the quote raised at a deadline, and the whole vault after the graduation window', () => {
        // The vault holds the creator's fees, the raise, launch fees and a donation.
        const extra = 1_234_567n;
        const vault = curve.creatorFees + curve.raised + extra;
        // Still trading past its deadline: the raise only; the rest goes to the fee recipient.
        const trading = { ...curve, status: CurveStatus.Trading };
        expect(curveRefundsOpen(trading, curve.openedAt + curve.deadlineSeconds)).toBe(true);
        expect(curveRefundRate(trading, vault)).toEqual({ quote: curve.raised, tokens: curve.sold });
        // A vault holding less than the raise (a transfer-fee quote) refunds what it holds.
        expect(curveRefundRate(trading, curve.creatorFees + curve.raised - 5n)).toEqual({
            quote: curve.raised - 5n,
            tokens: curve.sold,
        });
        expect(curveRefundRate(trading, curve.creatorFees - 1n)).toEqual({ quote: 0n, tokens: curve.sold });
        // A complete curve whose window closed: everything but the creator's fees.
        const complete = { ...curve, status: CurveStatus.Complete };
        expect(curveRefundRate(complete, vault)).toEqual({ quote: curve.raised + extra, tokens: curve.sold });
    });

    it('builds cancelLaunch for the leftover recipient in the Rust order', async () => {
        // The account order is also checked byte for byte against the Rust client by the
        // `cancelLaunch` fixtures; this spells it out.
        const i = fixtures.instructions.find((f: FixtureInstruction) => f.name === 'cancelLaunch').inputs;
        const curveAddress = address(i.curveAddress);
        const destination = address(i.destination);
        const hook = { address: curve.feeRecipient, role: AccountRole.READONLY };
        const ix = cancelLaunch({ curve, curveAddress, destination, hookAccounts: [hook] });
        expect(ix.programAddress).toBe(CURVE_PROGRAM_ADDRESS);
        expect(ix.accounts).toEqual([
            { address: curve.leftoverRecipient, role: AccountRole.READONLY_SIGNER },
            { address: curveAddress, role: AccountRole.WRITABLE },
            { address: curve.tokenMint, role: AccountRole.READONLY },
            { address: curve.tokenVault, role: AccountRole.WRITABLE },
            { address: destination, role: AccountRole.WRITABLE },
            { address: curve.tokenProgram, role: AccountRole.READONLY },
            hook,
        ]);
        expect(hex(ix.data!)).toBe(hex(CURVE_DISCRIMINATORS.cancelLaunch));
    });

    it('passes the router record of the new market and its fee accounts to graduate, after the system program', async () => {
        const i = fixtures.instructions.find((f: FixtureInstruction) => f.name === 'graduate').inputs;
        const ix = await graduate({
            curve,
            curveAddress: address(i.curveAddress),
            caller: address(i.caller),
            targetProgram: address(i.targetProgram),
            newMarketState: address(i.newMarketState),
            rewardAccount: address(i.rewardAccount),
            maxRentLamports: BigInt(i.maxRentLamports),
            targetAccounts: toMetas(i.targetAccounts),
            hookAccounts: i.hookAccounts,
        });
        const accounts = ix.accounts!;
        expect(accounts[18]).toEqual({ address: SYSTEM_PROGRAM_ADDRESS, role: AccountRole.READONLY });
        expect(accounts[19]).toEqual({
            address: await marketPda(address(i.targetProgram), address(i.newMarketState)),
            role: AccountRole.READONLY,
        });
        const market = accounts[19]!.address;
        expect(accounts.slice(20, 22)).toEqual([
            { address: await feeAccountPda(market, curve.tokenMint, curve.tokenProgram), role: AccountRole.READONLY },
            { address: await feeAccountPda(market, curve.quoteMint, curve.quoteProgram), role: AccountRole.READONLY },
        ]);
        expect(accounts.slice(22)).toEqual(toMetas(i.targetAccounts));
    });

    it("tops up a wrapped-SOL quote vault to what the curve recorded above today's rent", () => {
        const rentExemptMinimum = 2_039_280n;
        const oldReserve = 1_488_440n;
        const gap = rentExemptMinimum - oldReserve;
        const quoteReserve = 5_000_000n;
        const payer = curve.feeRecipient;
        const transfer = (lamports: bigint) => {
            const data = new Uint8Array(12);
            data[0] = 2;
            new DataView(data.buffer).setBigUint64(4, lamports, true);
            return {
                programAddress: '11111111111111111111111111111111',
                accounts: [
                    { address: payer, role: AccountRole.WRITABLE_SIGNER },
                    { address: curve.quoteVault, role: AccountRole.WRITABLE },
                ],
                data,
            };
        };
        const owes = (raised: bigint) => ({
            status: CurveStatus.Trading,
            raised,
            launchFees: 0n,
            creatorFees: 0n,
        });
        for (const quoteMint of [NATIVE_MINT_ADDRESS, TOKEN_2022_NATIVE_MINT_ADDRESS]) {
            const solCurve = { ...curve, ...owes(quoteReserve), quoteMint, quoteReserve };
            const sync = {
                programAddress: curve.quoteProgram,
                accounts: [{ address: curve.quoteVault, role: AccountRole.WRITABLE }],
                data: new Uint8Array([17]),
            };
            const topUp = (vaultLamports: bigint, vaultAmount: bigint) =>
                quoteVaultTopUp({ curve: solCurve, payer, vaultLamports, vaultAmount, rentExemptMinimum });
            // Created at a lower rent, and the same after someone synced it at today's.
            expect(topUp(oldReserve + quoteReserve, quoteReserve)).toEqual([transfer(gap), sync]);
            expect(topUp(oldReserve + quoteReserve, quoteReserve - gap)).toEqual([transfer(gap), sync]);
            // Synced, and the lamports sent back without a sync.
            expect(topUp(rentExemptMinimum + quoteReserve, quoteReserve - gap)).toEqual([sync]);
            // Created at today's rent, or holding a gift: nothing.
            expect(topUp(rentExemptMinimum + quoteReserve, quoteReserve)).toEqual([]);
            expect(topUp(rentExemptMinimum + quoteReserve + 7n, quoteReserve + 7n)).toEqual([]);
            // Holding a gift when rent rose: the gift's lamports aren't rent.
            expect(topUp(oldReserve + quoteReserve + 7n, quoteReserve + 7n)).toEqual([transfer(gap), sync]);
        }
        // A trade or a redeem after a sync records the short balance: the records still count.
        const short = { ...curve, quoteMint: NATIVE_MINT_ADDRESS, quoteReserve: quoteReserve - gap };
        const vault = {
            payer,
            vaultLamports: rentExemptMinimum + quoteReserve - gap,
            vaultAmount: quoteReserve - gap,
            rentExemptMinimum,
        };
        const refunding = {
            status: CurveStatus.Refunding,
            creatorFees: 1_000_000n,
            refundQuote: 6_000_000n,
            refundTokens: 300n,
            redeemed: 100n,
        };
        const graduated = { status: CurveStatus.Graduated, creatorFees: quoteReserve };
        for (const records of [
            { ...owes(3_000_000n), launchFees: 1_500_000n, creatorFees: 500_000n },
            { ...owes(quoteReserve), status: CurveStatus.Complete },
            refunding,
            graduated,
        ]) {
            expect(quoteVaultTopUp({ curve: { ...short, ...records }, ...vault })[0]).toEqual(transfer(gap));
        }
        // Any other quote mint holds its rent apart from its balance.
        expect(quoteVaultTopUp({ curve, payer, vaultLamports: 1n, vaultAmount: 0n, rentExemptMinimum })).toEqual([]);
    });

    for (const fixture of fixtures.instructions as FixtureInstruction[]) {
        it(`builds ${fixture.name} exactly`, async () => {
            const ix = await build(fixture);
            expect(instructionJson(ix)).toEqual({
                programAddress: fixture.programAddress,
                accounts: fixture.accounts,
                data: fixture.data,
            });
        });
    }
});

describe('curvePoolTooSmallForPriceCheck', () => {
    const DEFAULT_SUPPLY = 1_000_000_000_000_000n;
    const shapeFor = (threshold: bigint, supply = DEFAULT_SUPPLY) => {
        const shape = solveCurveSplit(supply, 7_931, 2_069, threshold);
        if (typeof shape === 'string') throw new Error(shape);
        return shape;
    };

    it('accepts the default 85 SOL launch with the default tolerance', () => {
        expect(curvePoolTooSmallForPriceCheck(shapeFor(85_000_000_000n), 85_000_000_000n, 0n, 100)).toBe(false);
    });

    it('refuses a pool whose quote side is under 20,000,000 / tolerance', () => {
        // 200,000 lamports of quote at 1%: just enough; one lamport less is refused.
        expect(curvePoolTooSmallForPriceCheck(shapeFor(200_000n), 200_000n, 0n, 100)).toBe(false);
        expect(curvePoolTooSmallForPriceCheck(shapeFor(199_999n), 199_999n, 0n, 100)).toBe(true);
        // A wider tolerance allows a smaller pool; the check off allows any.
        expect(curvePoolTooSmallForPriceCheck(shapeFor(20_000n), 20_000n, 0n, 1_000)).toBe(false);
        // Never less than 20,000 units, unless the check is off.
        expect(curvePoolTooSmallForPriceCheck(shapeFor(20_000n), 20_000n, 0n, 9_999)).toBe(false);
        expect(curvePoolTooSmallForPriceCheck(shapeFor(19_999n), 19_999n, 0n, 9_999)).toBe(true);
        expect(curvePoolTooSmallForPriceCheck(shapeFor(2_834n), 2_834n, 0n, CURVE_PRICE_CHECK_OFF)).toBe(false);
    });

    it('refuses a pool whose token side is too small (0-decimal supply)', () => {
        const supply = 100_000n;
        expect(curvePoolTooSmallForPriceCheck(shapeFor(85_000_000_000n, supply), 85_000_000_000n, 0n, 100)).toBe(true);
    });

    it('counts the graduation reward out of the quote side', () => {
        const least = curveLeastPool(shapeFor(85_000_000_000n), 85_000_000_000n, 850_000_000n);
        expect(least?.quote).toBe(84_150_000_000n);
    });
});
