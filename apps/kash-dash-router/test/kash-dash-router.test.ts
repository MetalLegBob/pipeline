// Automated security, auth, realm-isolation, XSS, CSP, and exact math tests
// for apps/kash-dash-router (Cloudflare Worker + SIWS + RouterAuthDO).
// Run: node --test test/kash-dash-router.test.ts
// License: Apache-2.0. Author: @staccoverflow (staccDOTsol).

import assert from 'node:assert/strict';
import { readFileSync, readdirSync, statSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { describe, it } from 'node:test';

import {
    SIWS_STATEMENT,
    SESSION_COOKIE_NAME_SECURE,
    buildSiwsMessage,
} from '../src/auth.ts';
import { encodeBase58 } from '../src/base58.ts';
import { handleRequest } from '../src/index.ts';
import {
    DEFAULT_SLOT_FEE_CONFIG,
    SLOW_HIT_SCALE,
    STACC_WHIRLPOOL_CONFIG_AUTHORITY,
    computeGeometricSplit,
    computeRouteFeeBps,
    decaySlowHits,
    evaluateSlotReferenceFee,
    quoteLstSwapPreview,
} from '../src/math.ts';
import { escapeHtml, safeJsonForScript } from '../src/security.ts';
import { createMemoryAuthNamespace } from '../src/store.ts';
import type { Env, Realm } from '../src/types.ts';

const TEST_ORIGIN = 'https://kash-dash-router.test';
const TEST_SECRET = 'unit-test-only-ephemeral-session-secret-0123456789abcdef';

interface TestWallet {
    pubkey: string;
    sign(message: string): Promise<string>;
}

async function generateTestWallet(): Promise<TestWallet> {
    const pair = (await crypto.subtle.generateKey({ name: 'Ed25519' }, true, ['sign', 'verify'])) as CryptoKeyPair;
    const rawPub = new Uint8Array(await crypto.subtle.exportKey('raw', pair.publicKey));
    const pubkey = encodeBase58(rawPub);
    return {
        pubkey,
        async sign(message: string): Promise<string> {
            const sig = new Uint8Array(
                await crypto.subtle.sign('Ed25519', pair.privateKey, new TextEncoder().encode(message)),
            );
            return encodeBase58(sig);
        },
    };
}

function makeEnv(overrides: Partial<Env> = {}): Env {
    return {
        AUTH_STATE: createMemoryAuthNamespace(),
        SESSION_SECRET: TEST_SECRET,
        CLUSTER: 'solana:devnet',
        ALLOWED_ORIGINS: TEST_ORIGIN,
        ALLOW_FIXTURE_DATA: 'true',
        CONFIG_ADMIN_WALLETS: '',
        STRATEGY_CREATOR_WALLETS: '',
        ...overrides,
    };
}

function extractCookiePair(setCookie: string | null): string {
    assert.ok(setCookie, 'expected Set-Cookie header');
    return setCookie.split(';')[0]!;
}

async function siwsLogin(
    env: Env,
    wallet: TestWallet,
    realm: Realm = 'trader',
): Promise<{
    verifyRes: Response;
    cookie: string;
    csrfToken: string;
    body: { ok: boolean; error?: string; session?: { wallet: string; realm: Realm; authorizedRealms: Realm[]; csrfToken: string } };
}> {
    const chRes = await handleRequest(
        new Request(`${TEST_ORIGIN}/api/auth/challenge`, {
            method: 'POST',
            headers: { 'Content-Type': 'application/json', Origin: TEST_ORIGIN },
            body: JSON.stringify({ wallet: wallet.pubkey, realm }),
        }),
        env,
    );
    assert.equal(chRes.status, 200);
    const ch = (await chRes.json()) as { ok: boolean; nonce: string; message: string };
    assert.equal(ch.ok, true);
    const signature = await wallet.sign(ch.message);
    const verifyRes = await handleRequest(
        new Request(`${TEST_ORIGIN}/api/auth/verify`, {
            method: 'POST',
            headers: { 'Content-Type': 'application/json', Origin: TEST_ORIGIN },
            body: JSON.stringify({
                wallet: wallet.pubkey,
                nonce: ch.nonce,
                message: ch.message,
                signature,
            }),
        }),
        env,
    );
    const body = (await verifyRes.json()) as {
        ok: boolean;
        error?: string;
        session?: { wallet: string; realm: Realm; authorizedRealms: Realm[]; csrfToken: string };
    };
    const setCookie = verifyRes.headers.get('Set-Cookie');
    return {
        verifyRes,
        cookie: setCookie ? extractCookiePair(setCookie) : '',
        csrfToken: body.session?.csrfToken ?? '',
        body,
    };
}

describe('Auth bypass & fail-closed secret protection', () => {
    it('fails closed with 503 when SESSION_SECRET is missing or too short', async () => {
        const wallet = await generateTestWallet();
        const envMissing = makeEnv({ SESSION_SECRET: undefined });
        const envShort = makeEnv({ SESSION_SECRET: 'short' });

        for (const env of [envMissing, envShort]) {
            const ch = await handleRequest(
                new Request(`${TEST_ORIGIN}/api/auth/challenge`, {
                    method: 'POST',
                    headers: { 'Content-Type': 'application/json', Origin: TEST_ORIGIN },
                    body: JSON.stringify({ wallet: wallet.pubkey }),
                }),
                env,
            );
            assert.equal(ch.status, 503);
            const dash = await handleRequest(new Request(`${TEST_ORIGIN}/api/trader/dashboard`), env);
            assert.equal(dash.status, 503);
        }
    });

    it('rejects all protected endpoints with 401 when unauthenticated or cookie tampered', async () => {
        const env = makeEnv();
        const endpoints = [
            '/api/auth/session',
            '/api/trader/dashboard',
            '/api/creator/markets',
            '/api/admin/configs',
        ];
        for (const path of endpoints) {
            const r1 = await handleRequest(new Request(`${TEST_ORIGIN}${path}`), env);
            assert.equal(r1.status, 401, `expected 401 on ${path}`);

            const r2 = await handleRequest(
                new Request(`${TEST_ORIGIN}${path}`, {
                    headers: { Cookie: `${SESSION_COOKIE_NAME_SECURE}=v1.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb` },
                }),
                env,
            );
            assert.equal(r2.status, 401, `expected 401 for forged HMAC on ${path}`);
        }
    });

    it('sets HttpOnly; SameSite=Strict; Secure on __Host-kash_session cookie and revokes on logout', async () => {
        const wallet = await generateTestWallet();
        const env = makeEnv();
        const login = await siwsLogin(env, wallet, 'trader');
        assert.equal(login.verifyRes.status, 200);
        const setCookie = login.verifyRes.headers.get('Set-Cookie') ?? '';
        assert.ok(setCookie.startsWith(`${SESSION_COOKIE_NAME_SECURE}=`));
        assert.ok(setCookie.includes('HttpOnly'));
        assert.ok(setCookie.includes('SameSite=Strict'));
        assert.ok(setCookie.includes('Secure'));
        assert.ok(setCookie.includes('Path=/'));

        const okRes = await handleRequest(
            new Request(`${TEST_ORIGIN}/api/trader/dashboard`, { headers: { Cookie: login.cookie } }),
            env,
        );
        assert.equal(okRes.status, 200);

        const logoutRes = await handleRequest(
            new Request(`${TEST_ORIGIN}/api/auth/logout`, {
                method: 'POST',
                headers: { Cookie: login.cookie, Origin: TEST_ORIGIN, 'x-csrf-token': login.csrfToken },
                body: '{}',
            }),
            env,
        );
        assert.equal(logoutRes.status, 200);

        const afterLogout = await handleRequest(
            new Request(`${TEST_ORIGIN}/api/trader/dashboard`, { headers: { Cookie: login.cookie } }),
            env,
        );
        assert.equal(afterLogout.status, 401);
    });
});

describe('SIWS replay, expiry, domain/statement binding & signature forgery', () => {
    it('blocks nonce replay on second verify attempt', async () => {
        const wallet = await generateTestWallet();
        const env = makeEnv();
        const chRes = await handleRequest(
            new Request(`${TEST_ORIGIN}/api/auth/challenge`, {
                method: 'POST',
                headers: { 'Content-Type': 'application/json', Origin: TEST_ORIGIN },
                body: JSON.stringify({ wallet: wallet.pubkey, realm: 'trader' }),
            }),
            env,
        );
        const ch = (await chRes.json()) as { nonce: string; message: string };
        const sig = await wallet.sign(ch.message);

        const v1 = await handleRequest(
            new Request(`${TEST_ORIGIN}/api/auth/verify`, {
                method: 'POST',
                headers: { 'Content-Type': 'application/json', Origin: TEST_ORIGIN },
                body: JSON.stringify({ wallet: wallet.pubkey, nonce: ch.nonce, message: ch.message, signature: sig }),
            }),
            env,
        );
        assert.equal(v1.status, 200);

        const v2 = await handleRequest(
            new Request(`${TEST_ORIGIN}/api/auth/verify`, {
                method: 'POST',
                headers: { 'Content-Type': 'application/json', Origin: TEST_ORIGIN },
                body: JSON.stringify({ wallet: wallet.pubkey, nonce: ch.nonce, message: ch.message, signature: sig }),
            }),
            env,
        );
        assert.equal(v2.status, 401);
        const err = (await v2.json()) as { error: string };
        assert.equal(err.error, 'nonce_already_used');
    });

    it('rejects expired nonce, wrong domain, wrong statement, and forged signature', async () => {
        const wallet = await generateTestWallet();
        const other = await generateTestWallet();
        const env = makeEnv();

        // 1. Expired nonce directly seeded in DO
        const store = env.AUTH_STATE.get(env.AUTH_STATE.idFromName('pipeline-router-primary'));
        const pastIssued = new Date(Date.now() - 600_000).toISOString();
        const pastExpiry = new Date(Date.now() - 300_000).toISOString();
        const expiredNonce = 'expiredNonceTestValue_0123456789';
        await store.fetch('https://do.internal/nonce/create', {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({
                nonce: expiredNonce,
                domain: 'kash-dash-router.test',
                uri: TEST_ORIGIN,
                chainId: 'solana:devnet',
                statement: SIWS_STATEMENT,
                requestedRealm: 'trader',
                issuedAt: pastIssued,
                expirationTime: pastExpiry,
                expiresAtMs: Date.now() - 300_000,
                used: false,
            }),
        });
        const expMsg = buildSiwsMessage({
            domain: 'kash-dash-router.test',
            address: wallet.pubkey,
            statement: SIWS_STATEMENT,
            uri: TEST_ORIGIN,
            version: '1',
            chainId: 'solana:devnet',
            nonce: expiredNonce,
            issuedAt: pastIssued,
            expirationTime: pastExpiry,
            realm: 'trader',
        });
        const expSig = await wallet.sign(expMsg);
        const expRes = await handleRequest(
            new Request(`${TEST_ORIGIN}/api/auth/verify`, {
                method: 'POST',
                headers: { 'Content-Type': 'application/json', Origin: TEST_ORIGIN },
                body: JSON.stringify({ wallet: wallet.pubkey, nonce: expiredNonce, message: expMsg, signature: expSig }),
            }),
            env,
        );
        assert.equal(expRes.status, 401);
        assert.equal(((await expRes.json()) as { error: string }).error, 'nonce_expired');

        // 2. Wrong domain (phishing host)
        const ch2Res = await handleRequest(
            new Request(`${TEST_ORIGIN}/api/auth/challenge`, {
                method: 'POST',
                headers: { 'Content-Type': 'application/json', Origin: TEST_ORIGIN },
                body: JSON.stringify({ wallet: wallet.pubkey, realm: 'trader' }),
            }),
            env,
        );
        const ch2 = (await ch2Res.json()) as { nonce: string; message: string };
        const evilDomainMsg = ch2.message.replace('kash-dash-router.test wants you', 'evil.example wants you');
        const badDomRes = await handleRequest(
            new Request(`${TEST_ORIGIN}/api/auth/verify`, {
                method: 'POST',
                headers: { 'Content-Type': 'application/json', Origin: TEST_ORIGIN },
                body: JSON.stringify({
                    wallet: wallet.pubkey,
                    nonce: ch2.nonce,
                    message: evilDomainMsg,
                    signature: await wallet.sign(evilDomainMsg),
                }),
            }),
            env,
        );
        assert.equal(badDomRes.status, 401);

        // 3. Signature by wrong wallet
        const ch3Res = await handleRequest(
            new Request(`${TEST_ORIGIN}/api/auth/challenge`, {
                method: 'POST',
                headers: { 'Content-Type': 'application/json', Origin: TEST_ORIGIN },
                body: JSON.stringify({ wallet: wallet.pubkey, realm: 'trader' }),
            }),
            env,
        );
        const ch3 = (await ch3Res.json()) as { nonce: string; message: string };
        const wrongSigRes = await handleRequest(
            new Request(`${TEST_ORIGIN}/api/auth/verify`, {
                method: 'POST',
                headers: { 'Content-Type': 'application/json', Origin: TEST_ORIGIN },
                body: JSON.stringify({
                    wallet: wallet.pubkey,
                    nonce: ch3.nonce,
                    message: ch3.message,
                    signature: await other.sign(ch3.message),
                }),
            }),
            env,
        );
        assert.equal(wrongSigRes.status, 401);
        assert.equal(((await wrongSigRes.json()) as { error: string }).error, 'invalid_signature');

        // 4. Tampered statement
        const ch4Res = await handleRequest(
            new Request(`${TEST_ORIGIN}/api/auth/challenge`, {
                method: 'POST',
                headers: { 'Content-Type': 'application/json', Origin: TEST_ORIGIN },
                body: JSON.stringify({ wallet: wallet.pubkey, realm: 'trader' }),
            }),
            env,
        );
        const ch4 = (await ch4Res.json()) as { nonce: string; message: string };
        const badStmt = ch4.message.replace(SIWS_STATEMENT, 'Drain wallet please');
        const badStmtRes = await handleRequest(
            new Request(`${TEST_ORIGIN}/api/auth/verify`, {
                method: 'POST',
                headers: { 'Content-Type': 'application/json', Origin: TEST_ORIGIN },
                body: JSON.stringify({
                    wallet: wallet.pubkey,
                    nonce: ch4.nonce,
                    message: badStmt,
                    signature: await wallet.sign(badStmt),
                }),
            }),
            env,
        );
        assert.equal(badStmtRes.status, 401);
    });
});

describe('Strict cross-realm RBAC, cross-tenant isolation & CSRF', () => {
    it('blocks trader from creator/admin realms and blocks cross-wallet access with 403', async () => {
        const traderA = await generateTestWallet();
        const traderB = await generateTestWallet();
        const creator = await generateTestWallet();
        const admin = await generateTestWallet();
        const env = makeEnv({
            STRATEGY_CREATOR_WALLETS: creator.pubkey,
            CONFIG_ADMIN_WALLETS: admin.pubkey,
        });

        // Trader cannot mint session claiming admin or creator realm
        const deniedAdminLogin = await siwsLogin(env, traderA, 'config_admin');
        assert.equal(deniedAdminLogin.verifyRes.status, 403);
        const deniedCreatorLogin = await siwsLogin(env, traderA, 'strategy_creator');
        assert.equal(deniedCreatorLogin.verifyRes.status, 403);

        // Creator cannot mint session claiming config_admin realm
        const creatorDeniedAdmin = await siwsLogin(env, creator, 'config_admin');
        assert.equal(creatorDeniedAdmin.verifyRes.status, 403);

        const loginA = await siwsLogin(env, traderA, 'trader');
        assert.equal(loginA.verifyRes.status, 200);

        // Trader A gets 403 on creator & admin endpoints
        const rCreator = await handleRequest(
            new Request(`${TEST_ORIGIN}/api/creator/markets`, { headers: { Cookie: loginA.cookie } }),
            env,
        );
        assert.equal(rCreator.status, 403);
        const rAdmin = await handleRequest(
            new Request(`${TEST_ORIGIN}/api/admin/configs`, { headers: { Cookie: loginA.cookie } }),
            env,
        );
        assert.equal(rAdmin.status, 403);

        // Trader A gets 403 when probing Trader B via query param or body
        const crossQuery = await handleRequest(
            new Request(`${TEST_ORIGIN}/api/trader/dashboard?wallet=${traderB.pubkey}`, {
                headers: { Cookie: loginA.cookie },
            }),
            env,
        );
        assert.equal(crossQuery.status, 403);

        const crossBody = await handleRequest(
            new Request(`${TEST_ORIGIN}/api/trader/swap`, {
                method: 'POST',
                headers: {
                    Cookie: loginA.cookie,
                    Origin: TEST_ORIGIN,
                    'x-csrf-token': loginA.csrfToken,
                    'Content-Type': 'application/json',
                },
                body: JSON.stringify({ wallet: traderB.pubkey, amountIn: '1000000', hops: 2, slippageBps: 50 }),
            }),
            env,
        );
        assert.equal(crossBody.status, 403);

        // Creator sees only own markets; admin sees only own configs
        const loginCreator = await siwsLogin(env, creator, 'strategy_creator');
        assert.equal(loginCreator.verifyRes.status, 200);
        const cMarketsRes = await handleRequest(
            new Request(`${TEST_ORIGIN}/api/creator/markets`, { headers: { Cookie: loginCreator.cookie } }),
            env,
        );
        assert.equal(cMarketsRes.status, 200);
        const cMarkets = (await cMarketsRes.json()) as { markets: { creator: string }[] };
        assert.ok(cMarkets.markets.length > 0);
        assert.ok(cMarkets.markets.every((m) => m.creator === creator.pubkey));

        // Creator still gets 403 on admin endpoint
        const cToAdmin = await handleRequest(
            new Request(`${TEST_ORIGIN}/api/admin/configs`, { headers: { Cookie: loginCreator.cookie } }),
            env,
        );
        assert.equal(cToAdmin.status, 403);

        // Admin sees only own configs
        const loginAdmin = await siwsLogin(env, admin, 'config_admin');
        assert.equal(loginAdmin.verifyRes.status, 200);
        const aRes = await handleRequest(
            new Request(`${TEST_ORIGIN}/api/admin/configs`, { headers: { Cookie: loginAdmin.cookie } }),
            env,
        );
        assert.equal(aRes.status, 200);
        const aData = (await aRes.json()) as { configs: { feeAuthority: string }[]; summary: { totalConfigs: number } };
        assert.equal(aData.summary.totalConfigs, 384);
        assert.ok(aData.configs.every((c) => c.feeAuthority === admin.pubkey));
        assert.equal(STACC_WHIRLPOOL_CONFIG_AUTHORITY, '12Nqk2jyA3XNe3rPxAaLFixytmohnMrBfCsdwrCfWNm2');
    });

    it('enforces CSRF token and Origin header on state-changing POST routes', async () => {
        const wallet = await generateTestWallet();
        const env = makeEnv();
        const login = await siwsLogin(env, wallet, 'trader');

        const missingCsrf = await handleRequest(
            new Request(`${TEST_ORIGIN}/api/trader/claim-fees`, {
                method: 'POST',
                headers: { Cookie: login.cookie, Origin: TEST_ORIGIN, 'Content-Type': 'application/json' },
                body: '{}',
            }),
            env,
        );
        assert.equal(missingCsrf.status, 403);

        const wrongOrigin = await handleRequest(
            new Request(`${TEST_ORIGIN}/api/trader/claim-fees`, {
                method: 'POST',
                headers: {
                    Cookie: login.cookie,
                    Origin: 'https://attacker.example',
                    'x-csrf-token': login.csrfToken,
                    'Content-Type': 'application/json',
                },
                body: '{}',
            }),
            env,
        );
        assert.equal(wrongOrigin.status, 403);

        const validPost = await handleRequest(
            new Request(`${TEST_ORIGIN}/api/trader/claim-fees`, {
                method: 'POST',
                headers: {
                    Cookie: login.cookie,
                    Origin: TEST_ORIGIN,
                    'x-csrf-token': login.csrfToken,
                    'Content-Type': 'application/json',
                },
                body: '{}',
            }),
            env,
        );
        assert.equal(validPost.status, 200);
    });

    it('rejects self-referral and cycle-forming referrer binds', async () => {
        const wA = await generateTestWallet();
        const wB = await generateTestWallet();
        const env = makeEnv();
        const loginA = await siwsLogin(env, wA, 'trader');
        const loginB = await siwsLogin(env, wB, 'trader');

        const selfRes = await handleRequest(
            new Request(`${TEST_ORIGIN}/api/trader/bind-referrer`, {
                method: 'POST',
                headers: { Cookie: loginA.cookie, Origin: TEST_ORIGIN, 'x-csrf-token': loginA.csrfToken, 'Content-Type': 'application/json' },
                body: JSON.stringify({ parentReferrer: wA.pubkey }),
            }),
            env,
        );
        assert.equal(selfRes.status, 400);

        // Valid bind: A -> B (B becomes seq 100, A becomes seq 101)
        const okBind = await handleRequest(
            new Request(`${TEST_ORIGIN}/api/trader/bind-referrer`, {
                method: 'POST',
                headers: { Cookie: loginA.cookie, Origin: TEST_ORIGIN, 'x-csrf-token': loginA.csrfToken, 'Content-Type': 'application/json' },
                body: JSON.stringify({ parentReferrer: wB.pubkey }),
            }),
            env,
        );
        assert.equal(okBind.status, 200);

        // Cycle attempt: B -> A must fail (A.bindSeq > B.bindSeq & cycle detected)
        const cycleRes = await handleRequest(
            new Request(`${TEST_ORIGIN}/api/trader/bind-referrer`, {
                method: 'POST',
                headers: { Cookie: loginB.cookie, Origin: TEST_ORIGIN, 'x-csrf-token': loginB.csrfToken, 'Content-Type': 'application/json' },
                body: JSON.stringify({ parentReferrer: wA.pubkey }),
            }),
            env,
        );
        assert.equal(cycleRes.status, 400);
    });

    it('rejects u64-overflowing swap amounts cleanly with 400', async () => {
        const wallet = await generateTestWallet();
        const env = makeEnv();
        const login = await siwsLogin(env, wallet, 'trader');
        const res = await handleRequest(
            new Request(`${TEST_ORIGIN}/api/trader/swap`, {
                method: 'POST',
                headers: { Cookie: login.cookie, Origin: TEST_ORIGIN, 'x-csrf-token': login.csrfToken, 'Content-Type': 'application/json' },
                body: JSON.stringify({ amountIn: '99999999999999999999', hops: 2, slippageBps: 50 }),
            }),
            env,
        );
        assert.equal(res.status, 400);
    });
});

describe('XSS escaping, CSP nonce headers & zero innerHTML sinks', () => {
    it('escapes malicious XSS payloads, strips bad ?ref=, sets strict CSP with unique nonce', async () => {
        const env = makeEnv();
        const xssPayload = '"><script>alert(1)</script><img src=x onerror=alert(2)>';
        const r1 = await handleRequest(
            new Request(`${TEST_ORIGIN}/?ref=${encodeURIComponent(xssPayload)}`),
            env,
        );
        assert.equal(r1.status, 200);
        const html1 = await r1.text();
        assert.ok(!html1.includes('<script>alert(1)</script>'));
        assert.ok(!html1.includes('onerror=alert(2)'));
        assert.ok(!html1.includes('innerHTML'));
        assert.ok(!html1.includes('outerHTML'));
        assert.ok(!html1.includes('document.write'));

        const csp1 = r1.headers.get('Content-Security-Policy') ?? '';
        assert.ok(csp1.includes("default-src 'none'"));
        assert.ok(csp1.includes("frame-ancestors 'none'"));
        assert.ok(csp1.includes("object-src 'none'"));
        assert.ok(/script-src 'nonce-[A-Za-z0-9+/=]+'/.test(csp1));
        assert.equal(r1.headers.get('X-Content-Type-Options'), 'nosniff');
        assert.equal(r1.headers.get('X-Frame-Options'), 'DENY');
        assert.equal(r1.headers.get('Referrer-Policy'), 'no-referrer');
        assert.ok((r1.headers.get('Cache-Control') ?? '').includes('no-store'));

        const r2 = await handleRequest(new Request(`${TEST_ORIGIN}/`), env);
        const csp2 = r2.headers.get('Content-Security-Policy') ?? '';
        assert.notEqual(csp1, csp2, 'CSP nonce must be unique per request');

        assert.equal(escapeHtml('<script>"x"</script>'), '&lt;script&gt;&quot;x&quot;&lt;&#x2F;script&gt;');
        assert.ok(!safeJsonForScript({ s: '</script><svg>' }).includes('</script>'));
    });
});

describe('Exact geometric referral, SlotReferenceFee & LST math parity', () => {
    it('matches pipe-fee-tree geometric split exactly (fee=100, r=1/2 -> [50,25,12,6,3,2,1], dust=1)', () => {
        const res = computeGeometricSplit(100n, 5_000, 64);
        assert.deepEqual(
            res.steps.map((s) => s.earn),
            ['50', '25', '12', '6', '3', '2', '1'],
        );
        assert.equal(res.residualDust, '1');
        assert.equal(res.totalAccounted, '100');
        assert.equal(res.conserved, true);
        assert.equal(res.dustShortCircuit, true);

        // Conserved across 200 varying fees and ratios (including u64 edges)
        const ratios = [1_000, 2_500, 5_000, 7_500];
        for (const ratio of ratios) {
            for (let f = 0n; f < 50n; f += 1n) {
                const s = computeGeometricSplit(f * 137n + f, ratio, 64);
                assert.equal(s.conserved, true);
            }
            const big = computeGeometricSplit(18_446_744_073_709_551_615n, ratio, 256);
            assert.equal(big.conserved, true);
        }
        // Depth-64 exhaustion for r=1/2 on u64::MAX
        const u64MaxSplit = computeGeometricSplit(18_446_744_073_709_551_615n, 5_000, 64);
        assert.equal(u64MaxSplit.conserved, true);
        assert.ok(BigInt(u64MaxSplit.residualDust) <= 1n);
    });

    it('matches OncePerRoute & CappedCumulative non-stacking fee math', () => {
        const once = computeRouteFeeBps([1, 1, 1, 1], 'once_per_route', 25);
        assert.equal(once.totalBps, 1);
        assert.equal(once.legacyFlatBps, 100);
        assert.equal(once.savingsBps, 99);

        const capped = computeRouteFeeBps([10, 10, 10, 10], 'capped_cumulative', 25);
        assert.equal(capped.totalBps, 25);
        assert.deepEqual(capped.hopFeesBps, [10, 10, 5, 0]);

        const pass = computeRouteFeeBps([5, 5, 5], 'once_per_route', 25, true, 10);
        assert.equal(pass.totalBps, 0);
    });

    it('matches SlotReferenceFee dual ratchet bounds, bystander, dust immunity & anti-bypass', () => {
        // Bystander immunity: even with 10 fast slot hits, actor's 1st hit pays base_bps (1)
        const bystander = evaluateSlotReferenceFee({
            fastLastSlot: 100n,
            fastSlotHits: 10,
            actorLastSlot: 99n,
            actorSlotHits: 0,
            actorSlowHits: 0n,
            slot: 100n,
            amount: 1_000_000n,
        });
        assert.equal(bystander.isRepeatActor, false);
        assert.equal(bystander.fastBps, 1);
        assert.equal(bystander.feeBps, 1);

        // Repeat actor (3rd hit in busy slot) pays quadratic surge capped at 25
        const repeat = evaluateSlotReferenceFee({
            fastLastSlot: 100n,
            fastSlotHits: 5,
            actorLastSlot: 100n,
            actorSlotHits: 2,
            actorSlowHits: 0n,
            slot: 100n,
            amount: 1_000_000n,
            passthroughOnIntegrator: true,
            integratorFeeBps: 5,
        });
        assert.equal(repeat.isRepeatActor, true);
        assert.ok(repeat.feeBps > 1 && repeat.feeBps <= 25);
        // Anti-bypass: passthrough cannot zero an elevated fee
        assert.ok(repeat.feeBps > 0);

        // Dust immunity: swap < minReferenceAmount mutates zero counters/slots
        const dust = evaluateSlotReferenceFee({
            fastLastSlot: 100n,
            fastSlotHits: 4,
            actorLastSlot: 100n,
            actorSlotHits: 2,
            actorSlowHits: 5n * SLOW_HIT_SCALE,
            slot: 100n,
            amount: 999n,
        });
        assert.equal(dust.isDust, true);
        assert.equal(dust.nextFastSlotHits, 4);
        assert.equal(dust.nextActorSlotHits, 2);
        assert.equal(dust.nextActorSlowHits, 5n * SLOW_HIT_SCALE);

        // Slow decay monotonicity over slowWindowSlots=150
        const s0 = decaySlowHits(100n, 20n * SLOW_HIT_SCALE, 100n, DEFAULT_SLOT_FEE_CONFIG.slowWindowSlots);
        const s1 = decaySlowHits(100n, 20n * SLOW_HIT_SCALE, 150n, DEFAULT_SLOT_FEE_CONFIG.slowWindowSlots);
        const s2 = decaySlowHits(100n, 20n * SLOW_HIT_SCALE, 250n, DEFAULT_SLOT_FEE_CONFIG.slowWindowSlots);
        assert.ok(s0 > s1 && s1 > s2 && s2 === 0n);
    });

    it('matches LST floor-rounded quote preview with Token-2022 transfer fee', () => {
        const out = quoteLstSwapPreview({
            totalLamports: 1_100_000_000n,
            poolTokenSupply: 1_000_000_000n,
            depositFeeBps: 10,
            withdrawFeeBps: 10,
            t22TransferFeeBps: 50,
            amountIn: 100_000_000n,
            direction: 'lst_to_sol',
        });
        // t22Fee = ceil(100M * 50/10000) = 500_000 -> netLst = 99_500_000
        // raw = floor(99_500_000 * 1.1) = 109_450_000 -> wfee = ceil(109_450_000 * 10/10000) = 109_450
        assert.equal(out, 109_340_550n);
    });
});

describe('Repository hygiene guard across owned deliverables', () => {
    it('contains zero em/en-dashes, zero retired handle, zero disallowed names', () => {
        const repoRoot = resolve(import.meta.dirname, '../../..');
        const targets = [
            join(repoRoot, 'apps/kash-dash-router/src'),
            join(repoRoot, 'apps/kash-dash-router/test'),
            join(repoRoot, 'apps/kash-dash-router/wrangler.jsonc'),
            join(repoRoot, 'apps/kash-dash-router/package.json'),
            join(repoRoot, 'sdk/ts/src/referral-lst-orca.ts'),
            join(repoRoot, 'docs/KASH-DASH-ROUTER.md'),
        ];
        const files: string[] = [];
        for (const t of targets) {
            try {
                const st = statSync(t);
                if (st.isDirectory()) {
                    for (const f of readdirSync(t)) files.push(join(t, f));
                } else {
                    files.push(t);
                }
            } catch {
                // Skip optional doc before creation
            }
        }
        const retiredHandleRe = new RegExp('@STACC' + 'art', 'i');
        const disallowedNameRe = new RegExp('\\bBr' + 'yce\\b', 'i');
        const efRe = new RegExp('\\bEthereum ' + 'Foundation\\b', 'i');
        for (const file of files) {
            const text = readFileSync(file, 'utf8');
            assert.equal(text.includes('\u2014'), false, `em-dash in ${file}`);
            assert.equal(text.includes('\u2013'), false, `en-dash in ${file}`);
            assert.equal(retiredHandleRe.test(text), false, `retired handle in ${file}`);
            assert.equal(disallowedNameRe.test(text), false, `disallowed name in ${file}`);
            assert.equal(efRe.test(text), false, `EF mention in ${file}`);
        }
    });
});
