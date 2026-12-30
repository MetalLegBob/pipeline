// Multi-tenant realm-scoped Durable Object store (RouterAuthDO) + in-memory test backend.
// Atomic single-threaded execution in DO guarantees single-use nonce replay immunity.
// License: Apache-2.0. Author: @staccoverflow (staccDOTsol).

import {
    ORCA_INVENTORY_SUMMARY,
    STACC_WHIRLPOOL_CONFIG_AUTHORITY,
    computeGeometricSplit,
    computeRouteFeeBps,
    evaluateSlotReferenceFee,
} from './math.ts';
import type {
    SessionRecord,
    SiwsChallengeRecord,
    StrategyMarketRecord,
    TraderTenantState,
    WhirlpoolConfigRecord,
} from './types.ts';

export interface KeyValueStorageLike {
    get<T>(key: string): Promise<T | undefined>;
    put<T>(key: string, value: T): Promise<void>;
    delete(key: string): Promise<boolean | void>;
}

export class MemoryKeyValueStorage implements KeyValueStorageLike {
    private readonly data = new Map<string, unknown>();

    async get<T>(key: string): Promise<T | undefined> {
        const val = this.data.get(key);
        return val === undefined ? undefined : (structuredClone(val) as T);
    }

    async put<T>(key: string, value: T): Promise<void> {
        this.data.set(key, structuredClone(value));
    }

    async delete(key: string): Promise<boolean> {
        return this.data.delete(key);
    }
}

export interface DurableObjectStateLike {
    storage: KeyValueStorageLike;
}

export interface TenantSeedOptions {
    allowFixtureData: boolean;
    configAdminWallets: string[];
    strategyCreatorWallets: string[];
}

function buildDefaultTraderState(wallet: string, allowFixtureData: boolean): TraderTenantState {
    if (!allowFixtureData) {
        return {
            wallet,
            parentReferrer: null,
            bindSeq: 0,
            bindSlot: 0,
            subtreeCount: 0,
            subtreeDepth: 0,
            claimableLamports: '0',
            pendingUpstreamLamports: '0',
            totalEarnedLamports: '0',
            totalClaimedLamports: '0',
            solBalanceLamports: '0',
            jitoSolBalanceLamports: '0',
            slowHitsMilli: '0',
            actorLastSlot: 0,
            actorSlotHits: 0,
            recentSwaps: [],
        };
    }
    return {
        wallet,
        parentReferrer: null,
        bindSeq: 0,
        bindSlot: 487_611_100,
        subtreeCount: 17,
        subtreeDepth: 5,
        claimableLamports: '148250000',
        pendingUpstreamLamports: '6250000',
        totalEarnedLamports: '412900000',
        totalClaimedLamports: '264650000',
        solBalanceLamports: '4250000000',
        jitoSolBalanceLamports: '2810000000',
        slowHitsMilli: '4000',
        actorLastSlot: 487_611_790,
        actorSlotHits: 1,
        recentSwaps: [
            {
                id: 'fix-sw-1',
                slot: 487_611_790,
                timeUtc: '2026-12-30T03:18:00Z',
                routeLabel: 'SOL -> jitoSOL -> mSOL (OncePerRoute)',
                hops: 2,
                inputSymbol: 'SOL',
                outputSymbol: 'mSOL',
                amountIn: '1000000000',
                amountOut: '892410000',
                pipelineFeeBps: 1,
                pipelineFeeAmount: '100000',
                legacyFeeBps: 50,
                savingsBps: 49,
                signature: 'FIXTURE_UNSIGNED_PREVIEW_001',
            },
            {
                id: 'fix-sw-2',
                slot: 487_611_420,
                timeUtc: '2026-12-30T02:54:00Z',
                routeLabel: 'USDC -> SOL -> JupSOL (OncePerRoute)',
                hops: 2,
                inputSymbol: 'USDC',
                outputSymbol: 'JupSOL',
                amountIn: '500000000',
                amountOut: '7981200000',
                pipelineFeeBps: 1,
                pipelineFeeAmount: '50000',
                legacyFeeBps: 50,
                savingsBps: 49,
                signature: 'FIXTURE_UNSIGNED_PREVIEW_002',
            },
        ],
    };
}

function buildSeedMarkets(creator: string): StrategyMarketRecord[] {
    return [
        {
            marketId: 'LSTMktFixture00000000000000000000000000001',
            creator,
            name: 'All-LST Basket (SPL + Sanctum)',
            strategyType: 'lst_basket',
            feeTierBps: 1,
            creatorShareBps: 1_500,
            passthroughOnIntegrator: true,
            trustFlags: ['checks-passed', 'token-2022', 'transfer-fee'],
            volume24hUsd: '148200',
            trades24h: 312,
            parentMarketReferrer: null,
            health: 'passed',
        },
        {
            marketId: 'OrcaMktFixture0000000000000000000000000002',
            creator,
            name: 'Orca Pinned 1-bp LST/SOL CLMM',
            strategyType: 'orca_pinned',
            feeTierBps: 1,
            creatorShareBps: 2_000,
            passthroughOnIntegrator: false,
            trustFlags: ['checks-passed', 'frozen'],
            volume24hUsd: '294500',
            trades24h: 641,
            parentMarketReferrer: null,
            health: 'passed',
        },
    ];
}

function buildSeedConfigs(authority: string): WhirlpoolConfigRecord[] {
    return [
        {
            configAddress: 'CFGstaccPinned0000000000000000000000000001',
            feeAuthority: authority,
            collectProtocolFeesAuthority: authority,
            rewardEmissionsSuperAuthority: authority,
            protocolFeeRate: ORCA_INVENTORY_SUMMARY.targetProtocolFeeRate,
            legacyProtocolFeeRate: ORCA_INVENTORY_SUMMARY.legacyProtocolFeeRate,
            feeTiersCount: 6,
            poolsCount: ORCA_INVENTORY_SUMMARY.totalPools,
            standardPoolsCount: ORCA_INVENTORY_SUMMARY.standardPoolsManifested,
            adaptiveSkippedCount: ORCA_INVENTORY_SUMMARY.adaptiveSkippedPools,
            paused: false,
            permissionedSwapOnly: false,
            totalGrandfatheredConfigs: ORCA_INVENTORY_SUMMARY.totalConfigs,
        },
        {
            configAddress: 'CFGstaccPartial000000000000000000000000002',
            feeAuthority: authority,
            collectProtocolFeesAuthority: authority,
            rewardEmissionsSuperAuthority: null,
            protocolFeeRate: ORCA_INVENTORY_SUMMARY.targetProtocolFeeRate,
            legacyProtocolFeeRate: ORCA_INVENTORY_SUMMARY.legacyProtocolFeeRate,
            feeTiersCount: 3,
            poolsCount: 15,
            standardPoolsCount: 15,
            adaptiveSkippedCount: 0,
            paused: false,
            permissionedSwapOnly: true,
            totalGrandfatheredConfigs: ORCA_INVENTORY_SUMMARY.totalConfigs,
        },
    ];
}

interface GlobalRatchetStore {
    lastSlot: number;
    slotHits: number;
    nextBindSeq: number;
}

/**
 * Durable Object handling replay-safe nonces, sessions, and strictly tenant-scoped state.
 * Works identically in Cloudflare Workers (`new_sqlite_classes`) and Node unit tests.
 */
export class RouterAuthDO {
    private readonly storage: KeyValueStorageLike;

    constructor(state: DurableObjectStateLike) {
        this.storage = state.storage;
    }

    async fetch(request: Request): Promise<Response> {
        const url = new URL(request.url);
        const path = url.pathname;
        try {
            if (request.method === 'POST' && path === '/nonce/create') {
                const body = (await request.json()) as SiwsChallengeRecord;
                await this.storage.put(`nonce:${body.nonce}`, body);
                return Response.json({ ok: true });
            }
            if (request.method === 'POST' && path === '/nonce/consume') {
                const body = (await request.json()) as { nonce: string };
                const key = `nonce:${body.nonce}`;
                const record = await this.storage.get<SiwsChallengeRecord>(key);
                if (!record) {
                    return Response.json({ ok: false, error: 'nonce_not_found' }, { status: 404 });
                }
                if (record.used) {
                    return Response.json({ ok: false, error: 'nonce_already_used' }, { status: 409 });
                }
                const preConsume = { ...record };
                record.used = true;
                await this.storage.put(key, record);
                return Response.json({ ok: true, challenge: preConsume });
            }
            if (request.method === 'POST' && path === '/session/create') {
                const body = (await request.json()) as SessionRecord;
                await this.storage.put(`sess:${body.sessionId}`, body);
                return Response.json({ ok: true });
            }
            if (request.method === 'GET' && path === '/session/get') {
                const sessionId = url.searchParams.get('id') ?? '';
                if (!sessionId) return Response.json({ ok: false }, { status: 400 });
                const record = await this.storage.get<SessionRecord>(`sess:${sessionId}`);
                if (!record) return Response.json({ ok: false }, { status: 404 });
                return Response.json({ ok: true, session: record });
            }
            if (request.method === 'POST' && path === '/session/revoke') {
                const body = (await request.json()) as { sessionId: string };
                const key = `sess:${body.sessionId}`;
                const record = await this.storage.get<SessionRecord>(key);
                if (record) {
                    record.revoked = true;
                    await this.storage.put(key, record);
                }
                return Response.json({ ok: true });
            }
            if (request.method === 'POST' && path === '/tenant/seed') {
                const opts = (await request.json()) as TenantSeedOptions;
                const seeded = await this.storage.get<boolean>('meta:seeded');
                if (!seeded && opts.allowFixtureData) {
                    for (const creator of opts.strategyCreatorWallets) {
                        await this.storage.put(`markets:${creator}`, buildSeedMarkets(creator));
                    }
                    for (const admin of opts.configAdminWallets) {
                        await this.storage.put(`configs:${admin}`, buildSeedConfigs(admin));
                        const existingMarkets = await this.storage.get<StrategyMarketRecord[]>(`markets:${admin}`);
                        if (!existingMarkets) {
                            await this.storage.put(`markets:${admin}`, buildSeedMarkets(admin));
                        }
                    }
                    await this.storage.put('meta:seeded', true);
                }
                return Response.json({ ok: true });
            }
            if (request.method === 'GET' && path === '/tenant/has-markets') {
                const wallet = url.searchParams.get('wallet') ?? '';
                const markets = (await this.storage.get<StrategyMarketRecord[]>(`markets:${wallet}`)) ?? [];
                return Response.json({ ok: true, hasMarkets: markets.length > 0 });
            }
            if (request.method === 'GET' && path === '/tenant/trader') {
                const wallet = url.searchParams.get('wallet') ?? '';
                const allowFixture = url.searchParams.get('fixture') === 'true';
                if (!wallet) return Response.json({ ok: false }, { status: 400 });
                let state = await this.storage.get<TraderTenantState>(`trader:${wallet}`);
                if (!state) {
                    state = buildDefaultTraderState(wallet, allowFixture);
                    await this.storage.put(`trader:${wallet}`, state);
                }
                const global = (await this.storage.get<GlobalRatchetStore>('ratchet:global')) ?? {
                    lastSlot: 487_611_790,
                    slotHits: 1,
                    nextBindSeq: 100,
                };
                const feeEval = evaluateSlotReferenceFee({
                    fastLastSlot: BigInt(global.lastSlot),
                    fastSlotHits: global.slotHits,
                    actorLastSlot: BigInt(state.actorLastSlot),
                    actorSlotHits: state.actorSlotHits,
                    actorSlowHits: BigInt(state.slowHitsMilli),
                    slot: BigInt(Math.max(global.lastSlot + 1, state.actorLastSlot + 1)),
                    amount: 100_000_000n,
                });
                const claimable = BigInt(state.claimableLamports);
                const splitPreview = computeGeometricSplit(claimable > 0n ? claimable : 100n, 5_000, 8);
                return Response.json({
                    ok: true,
                    trader: state,
                    ratchet: {
                        currentFeeBps: feeEval.feeBps,
                        fastBps: feeEval.fastBps,
                        slowBps: feeEval.slowBps,
                        bystanderImmune: !feeEval.isRepeatActor,
                        dustThresholdLamports: '1000',
                        legacyFeeBps: 25,
                    },
                    geometricPreview: splitPreview,
                });
            }
            if (request.method === 'POST' && path === '/tenant/trader/bind') {
                const body = (await request.json()) as {
                    wallet: string;
                    parentReferrer: string;
                    allowFixture: boolean;
                    slot: number;
                };
                if (body.wallet === body.parentReferrer) {
                    return Response.json({ ok: false, error: 'self_referral_rejected' }, { status: 400 });
                }
                let state = await this.storage.get<TraderTenantState>(`trader:${body.wallet}`);
                if (!state) state = buildDefaultTraderState(body.wallet, body.allowFixture);
                if (state.parentReferrer !== null) {
                    return Response.json({ ok: false, error: 'referrer_already_bound' }, { status: 409 });
                }
                let parentState = await this.storage.get<TraderTenantState>(`trader:${body.parentReferrer}`);
                const global = (await this.storage.get<GlobalRatchetStore>('ratchet:global')) ?? {
                    lastSlot: 487_611_790,
                    slotHits: 1,
                    nextBindSeq: 100,
                };
                const parentBindSeq = parentState && parentState.bindSeq > 0 ? parentState.bindSeq : global.nextBindSeq;
                if (!parentState) {
                    parentState = buildDefaultTraderState(body.parentReferrer, false);
                    parentState.bindSeq = global.nextBindSeq;
                    global.nextBindSeq += 1;
                    parentState.bindSlot = body.slot - 10;
                    await this.storage.put(`trader:${body.parentReferrer}`, parentState);
                } else if (parentState.bindSeq === 0) {
                    parentState.bindSeq = global.nextBindSeq;
                    global.nextBindSeq += 1;
                    await this.storage.put(`trader:${body.parentReferrer}`, parentState);
                }
                const effectiveParentSeq = parentState.bindSeq;
                // Cycle-proof monotonic bind_seq invariant check.
                if (state.bindSeq > 0 && effectiveParentSeq >= state.bindSeq) {
                    return Response.json({ ok: false, error: 'cycle_invariant_violated' }, { status: 400 });
                }
                // Walk ancestor pointers up to 64 hops to double-check zero cycle.
                let cursor: string | null = body.parentReferrer;
                for (let step = 0; step < 64 && cursor; step += 1) {
                    if (cursor === body.wallet) {
                        return Response.json({ ok: false, error: 'cycle_detected' }, { status: 400 });
                    }
                    const anc = await this.storage.get<TraderTenantState>(`trader:${cursor}`);
                    cursor = anc?.parentReferrer ?? null;
                }
                state.parentReferrer = body.parentReferrer;
                if (state.bindSeq === 0) {
                    state.bindSeq = global.nextBindSeq;
                    global.nextBindSeq += 1;
                }
                state.bindSlot = Math.max(body.slot, parentState.bindSlot);
                await this.storage.put(`trader:${body.wallet}`, state);
                await this.storage.put('ratchet:global', global);
                return Response.json({ ok: true, trader: state });
            }
            if (request.method === 'POST' && path === '/tenant/trader/claim') {
                const body = (await request.json()) as { wallet: string; allowFixture: boolean };
                let state = await this.storage.get<TraderTenantState>(`trader:${body.wallet}`);
                if (!state) state = buildDefaultTraderState(body.wallet, body.allowFixture);
                const claimable = BigInt(state.claimableLamports);
                if (claimable <= 0n) {
                    return Response.json({ ok: false, error: 'nothing_to_claim' }, { status: 400 });
                }
                // Preview intent only; never destroys balance without on-chain sig, records preview nonce.
                return Response.json({
                    ok: true,
                    claimableLamports: claimable.toString(),
                    splitExample: computeGeometricSplit(claimable, 5_000, 8),
                });
            }
            if (request.method === 'POST' && path === '/tenant/trader/swap') {
                const body = (await request.json()) as {
                    wallet: string;
                    allowFixture: boolean;
                    amountIn: string;
                    hops: number;
                    slot: number;
                    routeLabel: string;
                    slippageBps: number;
                };
                let state = await this.storage.get<TraderTenantState>(`trader:${body.wallet}`);
                if (!state) state = buildDefaultTraderState(body.wallet, body.allowFixture);
                const global = (await this.storage.get<GlobalRatchetStore>('ratchet:global')) ?? {
                    lastSlot: 487_611_790,
                    slotHits: 1,
                    nextBindSeq: 100,
                };
                const amt = BigInt(body.amountIn);
                const feeEval = evaluateSlotReferenceFee({
                    fastLastSlot: BigInt(global.lastSlot),
                    fastSlotHits: global.slotHits,
                    actorLastSlot: BigInt(state.actorLastSlot),
                    actorSlotHits: state.actorSlotHits,
                    actorSlowHits: BigInt(state.slowHitsMilli),
                    slot: BigInt(body.slot),
                    amount: amt,
                });
                const routeFees = computeRouteFeeBps(
                    Array.from({ length: body.hops }, () => feeEval.feeBps),
                    'once_per_route',
                    25,
                );
                const feeAmt = (amt * BigInt(routeFees.totalBps) + 9_999n) / 10_000n;
                return Response.json({
                    ok: true,
                    feeBps: routeFees.totalBps,
                    legacyFeeBps: routeFees.legacyFlatBps,
                    savingsBps: routeFees.savingsBps,
                    feeAmount: feeAmt.toString(),
                    isDust: feeEval.isDust,
                    isRepeatActor: feeEval.isRepeatActor,
                    geometricSplit: computeGeometricSplit(feeAmt, 5_000, 8),
                });
            }
            if (request.method === 'GET' && path === '/tenant/creator/markets') {
                const wallet = url.searchParams.get('wallet') ?? '';
                // Strict tenant isolation: returns ONLY markets owned by `wallet`.
                const markets = (await this.storage.get<StrategyMarketRecord[]>(`markets:${wallet}`)) ?? [];
                return Response.json({ ok: true, markets });
            }
            if (request.method === 'POST' && path === '/tenant/creator/update') {
                const body = (await request.json()) as {
                    wallet: string;
                    marketId: string;
                    feeTierBps: number;
                    creatorShareBps: number;
                    passthroughOnIntegrator: boolean;
                };
                const markets = (await this.storage.get<StrategyMarketRecord[]>(`markets:${body.wallet}`)) ?? [];
                const target = markets.find((m) => m.marketId === body.marketId && m.creator === body.wallet);
                if (!target) {
                    return Response.json({ ok: false, error: 'market_not_owned' }, { status: 403 });
                }
                target.feeTierBps = body.feeTierBps;
                target.creatorShareBps = body.creatorShareBps;
                target.passthroughOnIntegrator = body.passthroughOnIntegrator;
                await this.storage.put(`markets:${body.wallet}`, markets);
                return Response.json({ ok: true, market: target });
            }
            if (request.method === 'GET' && path === '/tenant/admin/configs') {
                const wallet = url.searchParams.get('wallet') ?? '';
                // Strict tenant isolation: returns ONLY configs where feeAuthority === wallet.
                const configs = (await this.storage.get<WhirlpoolConfigRecord[]>(`configs:${wallet}`)) ?? [];
                return Response.json({
                    ok: true,
                    authority: wallet,
                    summary: {
                        ...ORCA_INVENTORY_SUMMARY,
                        expectedAuthority: STACC_WHIRLPOOL_CONFIG_AUTHORITY,
                    },
                    configs,
                });
            }
            if (request.method === 'POST' && path === '/tenant/admin/update') {
                const body = (await request.json()) as {
                    wallet: string;
                    configAddress: string;
                    protocolFeeRate: number;
                    paused: boolean;
                    permissionedSwapOnly: boolean;
                };
                const configs = (await this.storage.get<WhirlpoolConfigRecord[]>(`configs:${body.wallet}`)) ?? [];
                const target = configs.find(
                    (c) => c.configAddress === body.configAddress && c.feeAuthority === body.wallet,
                );
                if (!target) {
                    return Response.json({ ok: false, error: 'config_not_owned' }, { status: 403 });
                }
                target.protocolFeeRate = body.protocolFeeRate;
                target.paused = body.paused;
                target.permissionedSwapOnly = body.permissionedSwapOnly;
                await this.storage.put(`configs:${body.wallet}`, configs);
                return Response.json({ ok: true, config: target });
            }
            return Response.json({ ok: false, error: 'not_found' }, { status: 404 });
        } catch {
            return Response.json({ ok: false, error: 'store_error' }, { status: 500 });
        }
    }
}

export function createMemoryAuthNamespace(): {
    idFromName(name: string): string;
    get(id: unknown): { fetch(input: RequestInfo | URL, init?: RequestInit): Promise<Response> };
} {
    const instances = new Map<string, RouterAuthDO>();
    return {
        idFromName(name: string): string {
            return name;
        },
        get(id: unknown) {
            const key = String(id);
            let instance = instances.get(key);
            if (!instance) {
                instance = new RouterAuthDO({ storage: new MemoryKeyValueStorage() });
                instances.set(key, instance);
            }
            return {
                fetch(input: RequestInfo | URL, init?: RequestInit): Promise<Response> {
                    const req = input instanceof Request && !init ? input : new Request(input, init);
                    return instance!.fetch(req);
                },
            };
        },
    };
}
