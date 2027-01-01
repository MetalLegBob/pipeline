// Sign-In With Solana (SIWS) Ed25519 challenge-nonce verification + HMAC-SHA256
// opaque session cookies + strict CSRF & realm RBAC.
// License: Apache-2.0. Author: @staccoverflow (staccDOTsol).

import { decodeBase58Bytes, isValidSolanaPubkey } from './base58.ts';
import {
    base64UrlToBytes,
    bytesToBase64Url,
    parseCookieHeader,
    parseCsvList,
    randomBase64Url,
    timingSafeEqualStr,
} from './security.ts';
import type { Env, Realm, SessionRecord, SiwsChallengeRecord } from './types.ts';

export const SIWS_STATEMENT =
    'Sign in to Pipeline kash-dash router. Read/intent session only; zero fund custody, zero transaction execution.';
export const SIWS_VERSION = '1';
export const NONCE_TTL_MS = 300_000; // 5 minutes max
export const SESSION_TTL_MS = 3_600_000; // 1 hour
export const SESSION_COOKIE_NAME_SECURE = '__Host-kash_session';
export const SESSION_COOKIE_NAME_DEV = 'kash_session';

export function sessionCookieName(request: Request): string {
    return new URL(request.url).protocol === 'https:' ? SESSION_COOKIE_NAME_SECURE : SESSION_COOKIE_NAME_DEV;
}

export function buildSessionCookie(request: Request, token: string, maxAgeSec: number): string {
    const name = sessionCookieName(request);
    // Always include HttpOnly, SameSite=Strict, Secure, Path=/.
    return `${name}=${token}; Path=/; Max-Age=${maxAgeSec}; HttpOnly; SameSite=Strict; Secure`;
}

export function buildClearSessionCookie(request: Request): string {
    return buildSessionCookie(request, '', 0);
}

export function buildSiwsMessage(params: {
    domain: string;
    address: string;
    statement: string;
    uri: string;
    version: string;
    chainId: string;
    nonce: string;
    issuedAt: string;
    expirationTime: string;
    realm: Realm;
}): string {
    return [
        `${params.domain} wants you to sign in with your Solana account:`,
        params.address,
        '',
        params.statement,
        '',
        `URI: ${params.uri}`,
        `Version: ${params.version}`,
        `Chain ID: ${params.chainId}`,
        `Nonce: ${params.nonce}`,
        `Issued At: ${params.issuedAt}`,
        `Expiration Time: ${params.expirationTime}`,
        `Realm: ${params.realm}`,
    ].join('\n');
}

export interface ParsedSiwsMessage {
    domain: string;
    address: string;
    statement: string;
    uri: string;
    version: string;
    chainId: string;
    nonce: string;
    issuedAt: string;
    expirationTime: string;
    realm: Realm;
}

function isValidRealm(v: string): v is Realm {
    return v === 'trader' || v === 'strategy_creator' || v === 'config_admin';
}

export function parseSiwsMessage(message: string): ParsedSiwsMessage | null {
    if (typeof message !== 'string' || message.length > 2048) return null;
    const lines = message.replace(/\r\n/g, '\n').split('\n');
    if (lines.length !== 12) return null;
    const suffix = ' wants you to sign in with your Solana account:';
    const header = lines[0] ?? '';
    if (!header.endsWith(suffix)) return null;
    const domain = header.slice(0, -suffix.length);
    const address = lines[1] ?? '';
    if (lines[2] !== '' || lines[4] !== '') return null;
    const statement = lines[3] ?? '';
    const field = (idx: number, prefix: string): string | null => {
        const line = lines[idx] ?? '';
        return line.startsWith(prefix) ? line.slice(prefix.length) : null;
    };
    const uri = field(5, 'URI: ');
    const version = field(6, 'Version: ');
    const chainId = field(7, 'Chain ID: ');
    const nonce = field(8, 'Nonce: ');
    const issuedAt = field(9, 'Issued At: ');
    const expirationTime = field(10, 'Expiration Time: ');
    const realmStr = field(11, 'Realm: ');
    if (!uri || !version || !chainId || !nonce || !issuedAt || !expirationTime || !realmStr) return null;
    if (!isValidRealm(realmStr)) return null;
    if (!isValidSolanaPubkey(address)) return null;
    return {
        domain,
        address,
        statement,
        uri,
        version,
        chainId,
        nonce,
        issuedAt,
        expirationTime,
        realm: realmStr,
    };
}

export function createChallengeRecord(params: {
    domain: string;
    uri: string;
    chainId: string;
    requestedRealm: Realm;
    nowMs: number;
}): SiwsChallengeRecord {
    const nonce = randomBase64Url(24);
    const expiresAtMs = params.nowMs + NONCE_TTL_MS;
    return {
        nonce,
        domain: params.domain,
        uri: params.uri,
        chainId: params.chainId,
        statement: SIWS_STATEMENT,
        requestedRealm: params.requestedRealm,
        issuedAt: new Date(params.nowMs).toISOString(),
        expirationTime: new Date(expiresAtMs).toISOString(),
        expiresAtMs,
        used: false,
    };
}

export async function verifyEd25519Signature(
    walletBase58: string,
    message: string,
    signatureBase58: string,
): Promise<boolean> {
    const pubkeyBytes = decodeBase58Bytes(walletBase58, 32);
    const sigBytes = decodeBase58Bytes(signatureBase58, 64);
    if (!pubkeyBytes || !sigBytes) return false;
    try {
        const key = await crypto.subtle.importKey('raw', pubkeyBytes, { name: 'Ed25519' }, false, ['verify']);
        const data = new TextEncoder().encode(message);
        return await crypto.subtle.verify('Ed25519', key, sigBytes, data);
    } catch {
        return false;
    }
}

export async function importSessionHmacKey(secret: string | undefined): Promise<CryptoKey | null> {
    if (!secret || new TextEncoder().encode(secret).length < 32) {
        return null; // Fail closed: never use hardcoded fallback secrets.
    }
    return crypto.subtle.importKey(
        'raw',
        new TextEncoder().encode(secret),
        { name: 'HMAC', hash: 'SHA-256' },
        false,
        ['sign', 'verify'],
    );
}

export async function signSessionToken(sessionId: string, secretKey: CryptoKey): Promise<string> {
    const payload = `v1.${sessionId}`;
    const sig = await crypto.subtle.sign('HMAC', secretKey, new TextEncoder().encode(payload));
    return `${payload}.${bytesToBase64Url(new Uint8Array(sig))}`;
}

export async function verifySessionToken(token: string, secretKey: CryptoKey): Promise<string | null> {
    if (typeof token !== 'string' || token.length > 256) return null;
    const parts = token.split('.');
    if (parts.length !== 3 || parts[0] !== 'v1') return null;
    const sessionId = parts[1] ?? '';
    const sigB64 = parts[2] ?? '';
    if (!/^[A-Za-z0-9_-]{24,64}$/.test(sessionId)) return null;
    const sigBytes = base64UrlToBytes(sigB64);
    if (!sigBytes || sigBytes.length !== 32) return null;
    const payload = new TextEncoder().encode(`v1.${sessionId}`);
    const valid = await crypto.subtle.verify('HMAC', secretKey, sigBytes, payload);
    return valid ? sessionId : null;
}

export function extractSessionToken(request: Request): string | null {
    const cookies = parseCookieHeader(request.headers.get('Cookie'));
    const secureCookie = cookies.get(SESSION_COOKIE_NAME_SECURE);
    if (secureCookie) return secureCookie;
    const devCookie = cookies.get(SESSION_COOKIE_NAME_DEV);
    return devCookie ?? null;
}

export function computeAuthorizedRealms(
    wallet: string,
    env: Env,
    creatorOwnsMarket: boolean,
): Realm[] {
    const realms: Realm[] = ['trader'];
    const creatorAllowlist = parseCsvList(env.STRATEGY_CREATOR_WALLETS);
    const adminAllowlist = parseCsvList(env.CONFIG_ADMIN_WALLETS);
    if (creatorOwnsMarket || creatorAllowlist.includes(wallet)) {
        realms.push('strategy_creator');
    }
    if (adminAllowlist.includes(wallet)) {
        realms.push('config_admin');
    }
    return realms;
}

export function checkCsrfAndOrigin(
    request: Request,
    session: SessionRecord,
    allowedOrigin: string | null,
): { ok: true } | { ok: false; error: string } {
    if (!allowedOrigin) {
        return { ok: false, error: 'origin_forbidden' };
    }
    const reqOrigin = request.headers.get('Origin');
    if (!reqOrigin || reqOrigin !== allowedOrigin) {
        return { ok: false, error: 'origin_mismatch' };
    }
    const csrf = request.headers.get('x-csrf-token') ?? '';
    if (!csrf || !timingSafeEqualStr(csrf, session.csrfToken)) {
        return { ok: false, error: 'csrf_invalid' };
    }
    return { ok: true };
}

export function newSessionRecord(params: {
    wallet: string;
    realm: Realm;
    authorizedRealms: Realm[];
    nowMs: number;
}): SessionRecord {
    return {
        sessionId: randomBase64Url(24),
        wallet: params.wallet,
        realm: params.realm,
        authorizedRealms: params.authorizedRealms,
        csrfToken: randomBase64Url(24),
        createdAtMs: params.nowMs,
        expiresAtMs: params.nowMs + SESSION_TTL_MS,
        revoked: false,
    };
}

export function verifyChallengeBinding(params: {
    parsed: ParsedSiwsMessage;
    challenge: SiwsChallengeRecord;
    expectedDomain: string;
    expectedOrigin: string;
    expectedChainId: string;
    nowMs: number;
}): { ok: true } | { ok: false; error: string } {
    const { parsed, challenge } = params;
    if (challenge.used) return { ok: false, error: 'nonce_already_used' };
    if (params.nowMs > challenge.expiresAtMs) return { ok: false, error: 'nonce_expired' };
    if (challenge.expiresAtMs - Date.parse(challenge.issuedAt) > NONCE_TTL_MS + 1000) {
        return { ok: false, error: 'nonce_ttl_invalid' };
    }
    if (parsed.nonce !== challenge.nonce) return { ok: false, error: 'nonce_mismatch' };
    if (parsed.domain !== params.expectedDomain || parsed.domain !== challenge.domain) {
        return { ok: false, error: 'domain_mismatch' };
    }
    if (parsed.uri !== params.expectedOrigin || parsed.uri !== challenge.uri) {
        return { ok: false, error: 'uri_mismatch' };
    }
    if (parsed.chainId !== params.expectedChainId || parsed.chainId !== challenge.chainId) {
        return { ok: false, error: 'chain_id_mismatch' };
    }
    if (parsed.version !== SIWS_VERSION) return { ok: false, error: 'version_mismatch' };
    if (parsed.statement !== SIWS_STATEMENT || parsed.statement !== challenge.statement) {
        return { ok: false, error: 'statement_mismatch' };
    }
    if (parsed.issuedAt !== challenge.issuedAt || parsed.expirationTime !== challenge.expirationTime) {
        return { ok: false, error: 'timestamp_mismatch' };
    }
    if (Date.parse(parsed.expirationTime) < params.nowMs) {
        return { ok: false, error: 'nonce_expired' };
    }
    if (parsed.realm !== challenge.requestedRealm) {
        return { ok: false, error: 'realm_mismatch' };
    }
    return { ok: true };
}
