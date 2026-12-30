// Auth-scoped, realm-of-control Pipeline router dashboard Cloudflare Worker.
// Enforces SIWS Ed25519 challenge-nonce verification, HMAC-SHA256 HttpOnly SameSite=Strict
// Secure cookies, CSRF + Origin checks, atomic DO nonce consumption, and strict realm RBAC.
// License: Apache-2.0. Author: @staccoverflow (staccDOTsol).

import {
    SIWS_STATEMENT,
    SIWS_VERSION,
    buildClearSessionCookie,
    buildSessionCookie,
    buildSiwsMessage,
    checkCsrfAndOrigin,
    computeAuthorizedRealms,
    createChallengeRecord,
    extractSessionToken,
    importSessionHmacKey,
    newSessionRecord,
    parseSiwsMessage,
    signSessionToken,
    verifyChallengeBinding,
    verifyEd25519Signature,
    verifySessionToken,
} from './auth.ts';
import { isValidSolanaPubkey } from './base58.ts';
import { CANONICAL_WHIRLPOOL_PROGRAM_ID, PIPELINE_PROGRAM_ID, U64_MAX } from './math.ts';
import {
    htmlResponse,
    jsonResponse,
    parseCsvList,
    randomCspNonce,
    resolveAllowedOrigin,
    sanitizeLogMeta,
    sanitizeRefParam,
} from './security.ts';
import { RouterAuthDO } from './store.ts';
import type { Env, Realm, SessionRecord, SiwsChallengeRecord, UnsignedTxIntent } from './types.ts';
import { renderDashboardHtml } from './ui.ts';

export { RouterAuthDO };

const MAX_BODY_BYTES = 16_384;
const DEFAULT_CLUSTER = 'solana:devnet';
const DO_SHARD_KEY = 'pipeline-router-primary';

function isRealm(value: unknown): value is Realm {
    return value === 'trader' || value === 'strategy_creator' || value === 'config_admin';
}

function logEvent(level: 'info' | 'warn' | 'error', event: string, meta: Record<string, unknown> = {}): void {
    const line = JSON.stringify({
        ts: new Date().toISOString(),
        level,
        event,
        ...sanitizeLogMeta(meta),
    });
    if (level === 'error') console.error(line);
    else if (level === 'warn') console.warn(line);
    else console.log(line);
}

async function readJsonLimited<T>(request: Request): Promise<T | null> {
    const contentLength = Number(request.headers.get('content-length') ?? '0');
    if (Number.isFinite(contentLength) && contentLength > MAX_BODY_BYTES) return null;
    const raw = await request.text();
    if (raw.length > MAX_BODY_BYTES) return null;
    try {
        return JSON.parse(raw) as T;
    } catch {
        return null;
    }
}

function getStore(env: Env) {
    return env.AUTH_STATE.get(env.AUTH_STATE.idFromName(DO_SHARD_KEY));
}

function allowFixtures(env: Env): boolean {
    return env.ALLOW_FIXTURE_DATA !== 'false';
}

async function ensureSeeded(env: Env): Promise<void> {
    const store = getStore(env);
    await store.fetch('https://do.internal/tenant/seed', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
            allowFixtureData: allowFixtures(env),
            configAdminWallets: parseCsvList(env.CONFIG_ADMIN_WALLETS),
            strategyCreatorWallets: parseCsvList(env.STRATEGY_CREATOR_WALLETS),
        }),
    });
}

async function loadAuthenticatedSession(
    request: Request,
    env: Env,
): Promise<{ ok: true; session: SessionRecord } | { ok: false; status: number; error: string }> {
    const key = await importSessionHmacKey(env.SESSION_SECRET);
    if (!key) {
        return { ok: false, status: 503, error: 'server_secret_unconfigured' };
    }
    const token = extractSessionToken(request);
    if (!token) {
        return { ok: false, status: 401, error: 'auth_required' };
    }
    const sessionId = await verifySessionToken(token, key);
    if (!sessionId) {
        return { ok: false, status: 401, error: 'invalid_session_signature' };
    }
    const res = await getStore(env).fetch(`https://do.internal/session/get?id=${encodeURIComponent(sessionId)}`);
    if (!res.ok) {
        return { ok: false, status: 401, error: 'session_not_found' };
    }
    const data = (await res.json()) as { ok: boolean; session?: SessionRecord };
    const session = data.session;
    if (!data.ok || !session || session.revoked || Date.now() > session.expiresAtMs) {
        return { ok: false, status: 401, error: 'session_expired_or_revoked' };
    }
    return { ok: true, session };
}

function assertNoCrossTenantWalletParam(
    url: URL,
    bodyWallet: unknown,
    sessionWallet: string,
): { ok: true } | { ok: false; error: string } {
    const queryWallet = url.searchParams.get('wallet');
    if (queryWallet !== null && queryWallet !== '' && queryWallet !== sessionWallet) {
        return { ok: false, error: 'cross_tenant_wallet_forbidden' };
    }
    if (typeof bodyWallet === 'string' && bodyWallet !== '' && bodyWallet !== sessionWallet) {
        return { ok: false, error: 'cross_tenant_wallet_forbidden' };
    }
    return { ok: true };
}

function requireRealm(session: SessionRecord, realm: Realm): boolean {
    return session.authorizedRealms.includes(realm);
}

export async function handleRequest(request: Request, env: Env): Promise<Response> {
    const url = new URL(request.url);
    const path = url.pathname;
    const method = request.method.toUpperCase();
    const cluster = env.CLUSTER ?? DEFAULT_CLUSTER;
    const fixtureMode = allowFixtures(env);

    // Health endpoint: public non-sensitive status only (never leaks secrets or tenant records).
    if (method === 'GET' && path === '/health') {
        return jsonResponse({
            ok: true,
            service: 'kash-dash-router',
            cluster,
            authConfigured: Boolean(env.SESSION_SECRET && new TextEncoder().encode(env.SESSION_SECRET).length >= 32),
            fixtureMode,
            author: '@staccoverflow',
            custodyHeld: false,
        });
    }

    // Dashboard HTML (renders strictly unauthenticated gate when no valid session cookie).
    if (method === 'GET' && (path === '/' || path === '/index.html')) {
        const nonce = randomCspNonce();
        const prefillRef = sanitizeRefParam(url.searchParams.get('ref'));
        const sessCheck = await loadAuthenticatedSession(request, env);
        const html = renderDashboardHtml({
            nonce,
            cluster,
            prefillRef,
            authenticated: sessCheck.ok,
            wallet: sessCheck.ok ? sessCheck.session.wallet : null,
            realm: sessCheck.ok ? sessCheck.session.realm : null,
            authorizedRealms: sessCheck.ok ? sessCheck.session.authorizedRealms : [],
            fixtureMode,
        });
        return htmlResponse(html, nonce, 200);
    }

    // Public auth challenge issuance (POST /api/auth/challenge).
    if (method === 'POST' && path === '/api/auth/challenge') {
        const hmacKey = await importSessionHmacKey(env.SESSION_SECRET);
        if (!hmacKey) {
            return jsonResponse({ ok: false, error: 'server_secret_unconfigured' }, 503);
        }
        const allowedOrigin = resolveAllowedOrigin(request, env.ALLOWED_ORIGINS);
        if (!allowedOrigin) {
            return jsonResponse({ ok: false, error: 'origin_forbidden' }, 403);
        }
        const body = await readJsonLimited<{ wallet?: unknown; realm?: unknown }>(request);
        if (!body || typeof body.wallet !== 'string' || !isValidSolanaPubkey(body.wallet)) {
            return jsonResponse({ ok: false, error: 'invalid_wallet' }, 400);
        }
        const requestedRealm: Realm = body.realm === undefined ? 'trader' : isRealm(body.realm) ? body.realm : 'trader';
        if (body.realm !== undefined && !isRealm(body.realm)) {
            return jsonResponse({ ok: false, error: 'invalid_realm' }, 400);
        }
        const domain = new URL(allowedOrigin).host;
        const challenge = createChallengeRecord({
            domain,
            uri: allowedOrigin,
            chainId: cluster,
            requestedRealm,
            nowMs: Date.now(),
        });
        await ensureSeeded(env);
        await getStore(env).fetch('https://do.internal/nonce/create', {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify(challenge),
        });
        const message = buildSiwsMessage({
            domain: challenge.domain,
            address: body.wallet,
            statement: challenge.statement,
            uri: challenge.uri,
            version: SIWS_VERSION,
            chainId: challenge.chainId,
            nonce: challenge.nonce,
            issuedAt: challenge.issuedAt,
            expirationTime: challenge.expirationTime,
            realm: challenge.requestedRealm,
        });
        logEvent('info', 'siws_challenge_issued', { realm: requestedRealm, cluster });
        return jsonResponse({
            ok: true,
            nonce: challenge.nonce,
            message,
            expiresAt: challenge.expirationTime,
            statement: SIWS_STATEMENT,
            domain: challenge.domain,
            chainId: challenge.chainId,
        });
    }

    // Verify SIWS signature and mint opaque HttpOnly; SameSite=Strict; Secure session cookie.
    if (method === 'POST' && path === '/api/auth/verify') {
        const hmacKey = await importSessionHmacKey(env.SESSION_SECRET);
        if (!hmacKey) {
            return jsonResponse({ ok: false, error: 'server_secret_unconfigured' }, 503);
        }
        const allowedOrigin = resolveAllowedOrigin(request, env.ALLOWED_ORIGINS);
        if (!allowedOrigin) {
            return jsonResponse({ ok: false, error: 'origin_forbidden' }, 403);
        }
        const body = await readJsonLimited<{
            wallet?: unknown;
            message?: unknown;
            signature?: unknown;
            nonce?: unknown;
        }>(request);
        if (
            !body ||
            typeof body.wallet !== 'string' ||
            typeof body.message !== 'string' ||
            typeof body.signature !== 'string' ||
            typeof body.nonce !== 'string'
        ) {
            return jsonResponse({ ok: false, error: 'invalid_verify_payload' }, 400);
        }
        if (!isValidSolanaPubkey(body.wallet)) {
            return jsonResponse({ ok: false, error: 'invalid_wallet' }, 400);
        }
        const parsed = parseSiwsMessage(body.message);
        if (!parsed || parsed.address !== body.wallet || parsed.nonce !== body.nonce) {
            return jsonResponse({ ok: false, error: 'siws_parse_mismatch' }, 401);
        }

        // Atomic single-use nonce consumption in DO before issuing any session.
        const store = getStore(env);
        const consumeRes = await store.fetch('https://do.internal/nonce/consume', {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({ nonce: body.nonce }),
        });
        const consumeData = (await consumeRes.json()) as {
            ok: boolean;
            error?: string;
            challenge?: SiwsChallengeRecord;
        };
        if (!consumeRes.ok || !consumeData.ok || !consumeData.challenge) {
            logEvent('warn', 'siws_nonce_rejected', { error: consumeData.error ?? 'unknown' });
            return jsonResponse({ ok: false, error: consumeData.error ?? 'nonce_invalid' }, 401);
        }

        const expectedDomain = new URL(allowedOrigin).host;
        const binding = verifyChallengeBinding({
            parsed,
            challenge: consumeData.challenge,
            expectedDomain,
            expectedOrigin: allowedOrigin,
            expectedChainId: cluster,
            nowMs: Date.now(),
        });
        if (!binding.ok) {
            logEvent('warn', 'siws_binding_failed', { error: binding.error });
            return jsonResponse({ ok: false, error: binding.error }, 401);
        }

        const sigOk = await verifyEd25519Signature(body.wallet, body.message, body.signature);
        if (!sigOk) {
            logEvent('warn', 'siws_signature_invalid', { realm: parsed.realm });
            return jsonResponse({ ok: false, error: 'invalid_signature' }, 401);
        }

        await ensureSeeded(env);
        const ownsRes = await store.fetch(
            `https://do.internal/tenant/has-markets?wallet=${encodeURIComponent(body.wallet)}`,
        );
        const ownsData = (await ownsRes.json()) as { hasMarkets?: boolean };
        const authorizedRealms = computeAuthorizedRealms(body.wallet, env, Boolean(ownsData.hasMarkets));
        if (!authorizedRealms.includes(parsed.realm)) {
            logEvent('warn', 'siws_realm_forbidden', { requestedRealm: parsed.realm });
            return jsonResponse({ ok: false, error: 'realm_forbidden' }, 403);
        }

        const session = newSessionRecord({
            wallet: body.wallet,
            realm: parsed.realm,
            authorizedRealms,
            nowMs: Date.now(),
        });
        await store.fetch('https://do.internal/session/create', {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify(session),
        });
        const signedToken = await signSessionToken(session.sessionId, hmacKey);
        logEvent('info', 'siws_login_ok', { realm: session.realm });
        return jsonResponse(
            {
                ok: true,
                session: {
                    wallet: session.wallet,
                    realm: session.realm,
                    authorizedRealms: session.authorizedRealms,
                    csrfToken: session.csrfToken,
                    expiresAt: new Date(session.expiresAtMs).toISOString(),
                },
            },
            200,
            { 'Set-Cookie': buildSessionCookie(request, signedToken, 3_600) },
        );
    }

    // All remaining /api/* endpoints fail closed without a valid authenticated session.
    if (path.startsWith('/api/')) {
        const auth = await loadAuthenticatedSession(request, env);
        if (!auth.ok) {
            return jsonResponse({ ok: false, error: auth.error }, auth.status);
        }
        const { session } = auth;
        const store = getStore(env);

        if (method === 'GET' && path === '/api/auth/session') {
            return jsonResponse({
                ok: true,
                session: {
                    wallet: session.wallet,
                    realm: session.realm,
                    authorizedRealms: session.authorizedRealms,
                    csrfToken: session.csrfToken,
                    expiresAt: new Date(session.expiresAtMs).toISOString(),
                },
            });
        }

        if (method === 'POST' && path === '/api/auth/logout') {
            const csrf = checkCsrfAndOrigin(request, session, resolveAllowedOrigin(request, env.ALLOWED_ORIGINS));
            if (!csrf.ok) return jsonResponse({ ok: false, error: csrf.error }, 403);
            await store.fetch('https://do.internal/session/revoke', {
                method: 'POST',
                headers: { 'Content-Type': 'application/json' },
                body: JSON.stringify({ sessionId: session.sessionId }),
            });
            return jsonResponse({ ok: true }, 200, { 'Set-Cookie': buildClearSessionCookie(request) });
        }

        // ---------------- TRADER REALM (strictly own wallet only) ----------------
        if (path.startsWith('/api/trader/')) {
            if (!requireRealm(session, 'trader')) {
                return jsonResponse({ ok: false, error: 'realm_forbidden' }, 403);
            }
            if (method === 'GET' && path === '/api/trader/dashboard') {
                const tenantCheck = assertNoCrossTenantWalletParam(url, undefined, session.wallet);
                if (!tenantCheck.ok) return jsonResponse({ ok: false, error: tenantCheck.error }, 403);
                const r = await store.fetch(
                    `https://do.internal/tenant/trader?wallet=${encodeURIComponent(session.wallet)}&fixture=${fixtureMode}`,
                );
                const data = (await r.json()) as Record<string, unknown>;
                return jsonResponse({ ...data, realm: 'trader', dataMode: 'fixture_preview' }, r.status);
            }
            if (method === 'POST') {
                const csrf = checkCsrfAndOrigin(request, session, resolveAllowedOrigin(request, env.ALLOWED_ORIGINS));
                if (!csrf.ok) return jsonResponse({ ok: false, error: csrf.error }, 403);
            }
            if (method === 'POST' && path === '/api/trader/bind-referrer') {
                const body = await readJsonLimited<{ wallet?: unknown; parentReferrer?: unknown }>(request);
                if (!body || typeof body.parentReferrer !== 'string' || !isValidSolanaPubkey(body.parentReferrer)) {
                    return jsonResponse({ ok: false, error: 'invalid_parent_referrer' }, 400);
                }
                const tenantCheck = assertNoCrossTenantWalletParam(url, body.wallet, session.wallet);
                if (!tenantCheck.ok) return jsonResponse({ ok: false, error: tenantCheck.error }, 403);
                const r = await store.fetch('https://do.internal/tenant/trader/bind', {
                    method: 'POST',
                    headers: { 'Content-Type': 'application/json' },
                    body: JSON.stringify({
                        wallet: session.wallet,
                        parentReferrer: body.parentReferrer,
                        allowFixture: fixtureMode,
                        slot: 487_611_800,
                    }),
                });
                const data = (await r.json()) as { ok: boolean; error?: string; trader?: unknown };
                if (!r.ok || !data.ok) return jsonResponse({ ok: false, error: data.error ?? 'bind_failed' }, r.status);
                const intent: UnsignedTxIntent = {
                    kind: 'bind_referral_node',
                    cluster,
                    programId: PIPELINE_PROGRAM_ID,
                    signerRequired: session.wallet,
                    custodyHeld: false,
                    disclosures: {
                        realm: 'trader',
                        feeBps: 0,
                        slippageBps: 0,
                        authority: session.wallet,
                        signerTruth: 'Wallet signs bind_referral_node PDA; immutable once bound by default.',
                        dataMode: 'fixture_preview',
                    },
                    summary: `Bind parent ${body.parentReferrer.slice(0, 6)}.. (cycle-proof monotonic bind_seq)`,
                    instructionsPreview: ['pipeline::bind_referral_node'],
                };
                return jsonResponse({ ok: true, trader: data.trader, intent });
            }
            if (method === 'POST' && path === '/api/trader/claim-fees') {
                const body = await readJsonLimited<{ wallet?: unknown }>(request);
                if (!body) return jsonResponse({ ok: false, error: 'invalid_body' }, 400);
                const tenantCheck = assertNoCrossTenantWalletParam(url, body.wallet, session.wallet);
                if (!tenantCheck.ok) return jsonResponse({ ok: false, error: tenantCheck.error }, 403);
                const r = await store.fetch('https://do.internal/tenant/trader/claim', {
                    method: 'POST',
                    headers: { 'Content-Type': 'application/json' },
                    body: JSON.stringify({ wallet: session.wallet, allowFixture: fixtureMode }),
                });
                const data = (await r.json()) as { ok: boolean; error?: string; claimableLamports?: string };
                if (!r.ok || !data.ok) return jsonResponse({ ok: false, error: data.error ?? 'claim_failed' }, r.status);
                const intent: UnsignedTxIntent = {
                    kind: 'claim_referral_fees',
                    cluster,
                    programId: PIPELINE_PROGRAM_ID,
                    signerRequired: session.wallet,
                    custodyHeld: false,
                    disclosures: {
                        realm: 'trader',
                        feeBps: 0,
                        slippageBps: 0,
                        authority: session.wallet,
                        signerTruth: 'CEI owner-signed pull claim; zero custody held by Worker.',
                        dataMode: 'fixture_preview',
                    },
                    summary: `Claim ${data.claimableLamports ?? '0'} lamports accrued geometric fees`,
                    instructionsPreview: ['pipeline::claim_referral_fees'],
                };
                return jsonResponse({ ok: true, claimableLamports: data.claimableLamports, intent });
            }
            if (method === 'POST' && path === '/api/trader/swap') {
                const body = await readJsonLimited<{
                    wallet?: unknown;
                    amountIn?: unknown;
                    hops?: unknown;
                    slippageBps?: unknown;
                }>(request);
                if (!body || typeof body.amountIn !== 'string' || !/^[1-9][0-9]{0,19}$/.test(body.amountIn)) {
                    return jsonResponse({ ok: false, error: 'invalid_amount_in' }, 400);
                }
                if (BigInt(body.amountIn) > U64_MAX) {
                    return jsonResponse({ ok: false, error: 'amount_exceeds_u64' }, 400);
                }
                const tenantCheck = assertNoCrossTenantWalletParam(url, body.wallet, session.wallet);
                if (!tenantCheck.ok) return jsonResponse({ ok: false, error: tenantCheck.error }, 403);
                const hops = Number(body.hops ?? 2);
                const slippageBps = Number(body.slippageBps ?? 50);
                if (!Number.isInteger(hops) || hops < 1 || hops > 4) {
                    return jsonResponse({ ok: false, error: 'invalid_hops' }, 400);
                }
                if (!Number.isInteger(slippageBps) || slippageBps < 1 || slippageBps > 500) {
                    return jsonResponse({ ok: false, error: 'invalid_slippage_bps' }, 400);
                }
                const r = await store.fetch('https://do.internal/tenant/trader/swap', {
                    method: 'POST',
                    headers: { 'Content-Type': 'application/json' },
                    body: JSON.stringify({
                        wallet: session.wallet,
                        allowFixture: fixtureMode,
                        amountIn: body.amountIn,
                        hops,
                        slippageBps,
                        slot: 487_611_801,
                        routeLabel: `${hops}-hop OncePerRoute`,
                    }),
                });
                const quote = (await r.json()) as {
                    ok: boolean;
                    feeBps: number;
                    legacyFeeBps: number;
                    savingsBps: number;
                    feeAmount: string;
                };
                const intent: UnsignedTxIntent = {
                    kind: 'swap_with_referral',
                    cluster,
                    programId: PIPELINE_PROGRAM_ID,
                    signerRequired: session.wallet,
                    custodyHeld: false,
                    disclosures: {
                        realm: 'trader',
                        feeBps: quote.feeBps,
                        slippageBps,
                        authority: session.wallet,
                        signerTruth: 'Unsigned route preview only; wallet signs and submits.',
                        dataMode: 'fixture_preview',
                    },
                    summary: `${hops}-hop swap (${quote.feeBps} bp OncePerRoute vs ${quote.legacyFeeBps} bp legacy)`,
                    instructionsPreview: ['ComputeBudget::set_compute_unit_limit', 'pipeline::swap_with_referral'],
                };
                return jsonResponse({ ok: true, quote, intent });
            }
        }

        // ---------------- STRATEGY CREATOR REALM ----------------
        if (path.startsWith('/api/creator/')) {
            if (!requireRealm(session, 'strategy_creator')) {
                return jsonResponse({ ok: false, error: 'realm_forbidden' }, 403);
            }
            if (method === 'GET' && path === '/api/creator/markets') {
                const tenantCheck = assertNoCrossTenantWalletParam(url, undefined, session.wallet);
                if (!tenantCheck.ok) return jsonResponse({ ok: false, error: tenantCheck.error }, 403);
                const r = await store.fetch(
                    `https://do.internal/tenant/creator/markets?wallet=${encodeURIComponent(session.wallet)}`,
                );
                const data = (await r.json()) as Record<string, unknown>;
                return jsonResponse({ ...data, realm: 'strategy_creator', dataMode: 'fixture_preview' }, r.status);
            }
            if (method === 'POST' && path === '/api/creator/config') {
                const csrf = checkCsrfAndOrigin(request, session, resolveAllowedOrigin(request, env.ALLOWED_ORIGINS));
                if (!csrf.ok) return jsonResponse({ ok: false, error: csrf.error }, 403);
                const body = await readJsonLimited<{
                    wallet?: unknown;
                    marketId?: unknown;
                    feeTierBps?: unknown;
                    creatorShareBps?: unknown;
                    passthroughOnIntegrator?: unknown;
                }>(request);
                if (!body || typeof body.marketId !== 'string' || body.marketId.length < 10 || body.marketId.length > 64) {
                    return jsonResponse({ ok: false, error: 'invalid_market_id' }, 400);
                }
                const tenantCheck = assertNoCrossTenantWalletParam(url, body.wallet, session.wallet);
                if (!tenantCheck.ok) return jsonResponse({ ok: false, error: tenantCheck.error }, 403);
                const feeTierBps = Number(body.feeTierBps);
                const creatorShareBps = Number(body.creatorShareBps);
                if (!Number.isInteger(feeTierBps) || feeTierBps < 0 || feeTierBps > 25) {
                    return jsonResponse({ ok: false, error: 'invalid_fee_tier_bps' }, 400);
                }
                if (!Number.isInteger(creatorShareBps) || creatorShareBps < 0 || creatorShareBps > 5_000) {
                    return jsonResponse({ ok: false, error: 'invalid_creator_share_bps' }, 400);
                }
                const r = await store.fetch('https://do.internal/tenant/creator/update', {
                    method: 'POST',
                    headers: { 'Content-Type': 'application/json' },
                    body: JSON.stringify({
                        wallet: session.wallet,
                        marketId: body.marketId,
                        feeTierBps,
                        creatorShareBps,
                        passthroughOnIntegrator: Boolean(body.passthroughOnIntegrator),
                    }),
                });
                const data = (await r.json()) as { ok: boolean; error?: string; market?: unknown };
                if (!r.ok || !data.ok) return jsonResponse({ ok: false, error: data.error ?? 'forbidden' }, r.status);
                const intent: UnsignedTxIntent = {
                    kind: 'update_strategy_config',
                    cluster,
                    programId: PIPELINE_PROGRAM_ID,
                    signerRequired: session.wallet,
                    custodyHeld: false,
                    disclosures: {
                        realm: 'strategy_creator',
                        feeBps: feeTierBps,
                        slippageBps: 0,
                        authority: session.wallet,
                        signerTruth: 'Creator signs update_referral_config / StrategyReferral PDA.',
                        dataMode: 'fixture_preview',
                    },
                    summary: `Set ${body.marketId.slice(0, 10)}.. tier=${feeTierBps}bp share=${creatorShareBps}bp`,
                    instructionsPreview: ['pipeline::bind_strategy_referral'],
                };
                return jsonResponse({ ok: true, market: data.market, intent });
            }
        }

        // ---------------- CONFIG ADMIN REALM (stacc WhirlpoolsConfig authority) ----------------
        if (path.startsWith('/api/admin/')) {
            if (!requireRealm(session, 'config_admin')) {
                return jsonResponse({ ok: false, error: 'realm_forbidden' }, 403);
            }
            if (method === 'GET' && path === '/api/admin/configs') {
                const tenantCheck = assertNoCrossTenantWalletParam(url, undefined, session.wallet);
                if (!tenantCheck.ok) return jsonResponse({ ok: false, error: tenantCheck.error }, 403);
                const r = await store.fetch(
                    `https://do.internal/tenant/admin/configs?wallet=${encodeURIComponent(session.wallet)}`,
                );
                const data = (await r.json()) as Record<string, unknown>;
                return jsonResponse({ ...data, realm: 'config_admin', dataMode: 'fixture_preview' }, r.status);
            }
            if (method === 'POST' && path === '/api/admin/config') {
                const csrf = checkCsrfAndOrigin(request, session, resolveAllowedOrigin(request, env.ALLOWED_ORIGINS));
                if (!csrf.ok) return jsonResponse({ ok: false, error: csrf.error }, 403);
                const body = await readJsonLimited<{
                    wallet?: unknown;
                    configAddress?: unknown;
                    protocolFeeRate?: unknown;
                    paused?: unknown;
                    permissionedSwapOnly?: unknown;
                }>(request);
                if (
                    !body ||
                    typeof body.configAddress !== 'string' ||
                    body.configAddress.length < 10 ||
                    body.configAddress.length > 64
                ) {
                    return jsonResponse({ ok: false, error: 'invalid_config_address' }, 400);
                }
                const tenantCheck = assertNoCrossTenantWalletParam(url, body.wallet, session.wallet);
                if (!tenantCheck.ok) return jsonResponse({ ok: false, error: tenantCheck.error }, 403);
                const protocolFeeRate = Number(body.protocolFeeRate);
                if (!Number.isInteger(protocolFeeRate) || protocolFeeRate < 0 || protocolFeeRate > 2_500) {
                    return jsonResponse({ ok: false, error: 'invalid_protocol_fee_rate' }, 400);
                }
                const r = await store.fetch('https://do.internal/tenant/admin/update', {
                    method: 'POST',
                    headers: { 'Content-Type': 'application/json' },
                    body: JSON.stringify({
                        wallet: session.wallet,
                        configAddress: body.configAddress,
                        protocolFeeRate,
                        paused: Boolean(body.paused),
                        permissionedSwapOnly: Boolean(body.permissionedSwapOnly),
                    }),
                });
                const data = (await r.json()) as { ok: boolean; error?: string; config?: unknown };
                if (!r.ok || !data.ok) return jsonResponse({ ok: false, error: data.error ?? 'forbidden' }, r.status);
                const intent: UnsignedTxIntent = {
                    kind: 'update_whirlpool_config',
                    cluster,
                    programId: CANONICAL_WHIRLPOOL_PROGRAM_ID,
                    signerRequired: session.wallet,
                    custodyHeld: false,
                    disclosures: {
                        realm: 'config_admin',
                        feeBps: protocolFeeRate,
                        slippageBps: 0,
                        authority: session.wallet,
                        signerTruth: 'Grandfathered config feeAuthority signs Orca instruction; zero keys stored.',
                        dataMode: 'fixture_preview',
                    },
                    summary: `Set ${body.configAddress.slice(0, 10)}.. proto=${protocolFeeRate}bp paused=${Boolean(body.paused)}`,
                    instructionsPreview: ['whirlpool::set_default_protocol_fee_rate'],
                };
                return jsonResponse({ ok: true, config: data.config, intent });
            }
        }

        return jsonResponse({ ok: false, error: 'not_found' }, 404);
    }

    return jsonResponse({ ok: false, error: 'not_found' }, 404);
}

export default {
    fetch(request: Request, env: Env): Promise<Response> {
        return handleRequest(request, env);
    },
};
