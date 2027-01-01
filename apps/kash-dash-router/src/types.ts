// Shared strict types for kash-dash-router (Cloudflare Worker + local test harness).
// License: Apache-2.0. Author: @staccoverflow (staccDOTsol).

export type Realm = 'trader' | 'strategy_creator' | 'config_admin';

export interface Env {
    /** Durable Object namespace holding replay-safe SIWS nonces, sessions, and tenant state. */
    AUTH_STATE: DurableObjectNamespaceLike;
    /** Secret key (>= 32 bytes UTF-8) set via `wrangler secret put SESSION_SECRET`. Never hardcoded. */
    SESSION_SECRET?: string;
    /** `"solana:mainnet"` or `"solana:devnet"`. */
    CLUSTER?: string;
    /** Comma-separated allowed origins (exact scheme+host+port) for SIWS domain + CSRF checks. */
    ALLOWED_ORIGINS?: string;
    /** Set `"false"` to disable clearly labeled fixture preview records. */
    ALLOW_FIXTURE_DATA?: string;
    /** Comma-separated pubkeys authorized for `config_admin` realm (stacc WhirlpoolsConfig authority). */
    CONFIG_ADMIN_WALLETS?: string;
    /** Comma-separated pubkeys additionally authorized for `strategy_creator` realm. */
    STRATEGY_CREATOR_WALLETS?: string;
}

export interface DurableObjectNamespaceLike {
    idFromName(name: string): unknown;
    get(id: unknown): DurableObjectStubLike;
}

export interface DurableObjectStubLike {
    fetch(input: RequestInfo | URL, init?: RequestInit): Promise<Response>;
}

export interface SiwsChallengeRecord {
    nonce: string;
    domain: string;
    uri: string;
    chainId: string;
    statement: string;
    requestedRealm: Realm;
    issuedAt: string;
    expirationTime: string;
    expiresAtMs: number;
    used: boolean;
}

export interface SessionRecord {
    sessionId: string;
    wallet: string;
    realm: Realm;
    authorizedRealms: Realm[];
    csrfToken: string;
    createdAtMs: number;
    expiresAtMs: number;
    revoked: boolean;
}

export interface GeometricStepDto {
    level: number;
    earn: string;
    forward: string;
}

export interface GeometricSplitDto {
    feeAmount: string;
    ratioBps: number;
    steps: GeometricStepDto[];
    residualDust: string;
    totalAccounted: string;
    dustShortCircuit: boolean;
    conserved: boolean;
}

export interface TraderSwapRecord {
    id: string;
    slot: number;
    timeUtc: string;
    routeLabel: string;
    hops: number;
    inputSymbol: string;
    outputSymbol: string;
    amountIn: string;
    amountOut: string;
    pipelineFeeBps: number;
    pipelineFeeAmount: string;
    legacyFeeBps: number;
    savingsBps: number;
    signature: string;
}

export interface TraderTenantState {
    wallet: string;
    parentReferrer: string | null;
    bindSeq: number;
    bindSlot: number;
    subtreeCount: number;
    subtreeDepth: number;
    claimableLamports: string;
    pendingUpstreamLamports: string;
    totalEarnedLamports: string;
    totalClaimedLamports: string;
    solBalanceLamports: string;
    jitoSolBalanceLamports: string;
    slowHitsMilli: string;
    actorLastSlot: number;
    actorSlotHits: number;
    recentSwaps: TraderSwapRecord[];
}

export interface StrategyMarketRecord {
    marketId: string;
    creator: string;
    name: string;
    strategyType: 'lst_stake_pool' | 'lst_basket' | 'orca_canonical' | 'orca_pinned' | 'custom';
    feeTierBps: number;
    creatorShareBps: number;
    passthroughOnIntegrator: boolean;
    trustFlags: string[];
    volume24hUsd: string;
    trades24h: number;
    parentMarketReferrer: string | null;
    health: 'passed' | 'pending' | 'warn';
}

export interface WhirlpoolConfigRecord {
    configAddress: string;
    feeAuthority: string;
    collectProtocolFeesAuthority: string;
    rewardEmissionsSuperAuthority: string | null;
    protocolFeeRate: number;
    legacyProtocolFeeRate: number;
    feeTiersCount: number;
    poolsCount: number;
    standardPoolsCount: number;
    adaptiveSkippedCount: number;
    paused: boolean;
    permissionedSwapOnly: boolean;
    totalGrandfatheredConfigs: number;
}

export interface UnsignedTxIntent {
    kind: 'swap_with_referral' | 'claim_referral_fees' | 'bind_referral_node' | 'update_strategy_config' | 'update_whirlpool_config';
    cluster: string;
    programId: string;
    signerRequired: string;
    custodyHeld: false;
    disclosures: {
        realm: Realm;
        feeBps: number;
        slippageBps: number;
        authority: string;
        signerTruth: string;
        dataMode: 'fixture_preview';
    };
    summary: string;
    instructionsPreview: string[];
}
