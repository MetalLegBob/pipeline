// Security utilities: strict HTML escaping, safe JSON embedding, CSP nonces,
// response hardening headers, constant-time comparisons, and Origin checks.
// License: Apache-2.0. Author: @staccoverflow (staccDOTsol).

const ESCAPE_HTML_MAP: Readonly<Record<string, string>> = {
    '&': '&amp;',
    '<': '&lt;',
    '>': '&gt;',
    '"': '&quot;',
    "'": '&#39;',
    '`': '&#96;',
    '/': '&#x2F;',
};

export function escapeHtml(input: string): string {
    return String(input).replace(/[&<>"'`/]/g, (ch) => ESCAPE_HTML_MAP[ch] ?? ch);
}

/** Escapes characters that could prematurely terminate `<script>` or break JS line parsing. */
export function safeJsonForScript(value: unknown): string {
    return JSON.stringify(value)
        .replace(/</g, '\\u003c')
        .replace(/>/g, '\\u003e')
        .replace(/&/g, '\\u0026')
        .replace(/\u2028/g, '\\u2028')
        .replace(/\u2029/g, '\\u2029');
}

export function randomBase64Url(byteLength = 24): string {
    const bytes = new Uint8Array(byteLength);
    crypto.getRandomValues(bytes);
    let bin = '';
    for (let i = 0; i < bytes.length; i += 1) {
        bin += String.fromCharCode(bytes[i]!);
    }
    return btoa(bin).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/g, '');
}

export function randomCspNonce(): string {
    const bytes = new Uint8Array(16);
    crypto.getRandomValues(bytes);
    let bin = '';
    for (let i = 0; i < bytes.length; i += 1) {
        bin += String.fromCharCode(bytes[i]!);
    }
    return btoa(bin);
}

export function base64UrlToBytes(input: string): Uint8Array | null {
    if (typeof input !== 'string' || !/^[A-Za-z0-9_-]+$/.test(input)) {
        return null;
    }
    const padded = input.replace(/-/g, '+').replace(/_/g, '/') + '='.repeat((4 - (input.length % 4)) % 4);
    try {
        const bin = atob(padded);
        const out = new Uint8Array(bin.length);
        for (let i = 0; i < bin.length; i += 1) {
            out[i] = bin.charCodeAt(i);
        }
        return out;
    } catch {
        return null;
    }
}

export function bytesToBase64Url(bytes: Uint8Array): string {
    let bin = '';
    for (let i = 0; i < bytes.length; i += 1) {
        bin += String.fromCharCode(bytes[i]!);
    }
    return btoa(bin).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/g, '');
}

/** Constant-time string comparison (UTF-8 byte XOR). */
export function timingSafeEqualStr(a: string, b: string): boolean {
    const enc = new TextEncoder();
    const ab = enc.encode(a);
    const bb = enc.encode(b);
    const len = Math.max(ab.length, bb.length);
    let diff = ab.length ^ bb.length;
    for (let i = 0; i < len; i += 1) {
        diff |= (ab[i] ?? 0) ^ (bb[i] ?? 0);
    }
    return diff === 0;
}

export function buildCsp(nonce: string): string {
    return [
        "default-src 'none'",
        `script-src 'nonce-${nonce}'`,
        `style-src 'nonce-${nonce}'`,
        "img-src 'self' data:",
        "connect-src 'self'",
        "font-src 'self'",
        "base-uri 'none'",
        "form-action 'self'",
        "frame-ancestors 'none'",
        "object-src 'none'",
    ].join('; ');
}

export function baseSecurityHeaders(nonce?: string): Headers {
    const headers = new Headers();
    headers.set('X-Content-Type-Options', 'nosniff');
    headers.set('X-Frame-Options', 'DENY');
    headers.set('Referrer-Policy', 'no-referrer');
    headers.set('Permissions-Policy', 'camera=(), microphone=(), geolocation=(), payment=()');
    headers.set('Strict-Transport-Security', 'max-age=31536000; includeSubDomains');
    headers.set('Cross-Origin-Opener-Policy', 'same-origin');
    headers.set('Cross-Origin-Resource-Policy', 'same-origin');
    headers.set('Cache-Control', 'no-store, no-cache, must-revalidate');
    headers.set('Pragma', 'no-cache');
    if (nonce) {
        headers.set('Content-Security-Policy', buildCsp(nonce));
    } else {
        headers.set('Content-Security-Policy', "default-src 'none'; frame-ancestors 'none'; base-uri 'none'");
    }
    return headers;
}

export function jsonResponse(body: unknown, status = 200, extraHeaders?: Record<string, string>): Response {
    const headers = baseSecurityHeaders();
    headers.set('Content-Type', 'application/json; charset=utf-8');
    if (extraHeaders) {
        for (const [k, v] of Object.entries(extraHeaders)) {
            headers.set(k, v);
        }
    }
    return new Response(JSON.stringify(body), { status, headers });
}

export function htmlResponse(html: string, nonce: string, status = 200): Response {
    const headers = baseSecurityHeaders(nonce);
    headers.set('Content-Type', 'text/html; charset=utf-8');
    return new Response(html, { status, headers });
}

export function parseCsvList(value: string | undefined): string[] {
    if (!value) return [];
    return value
        .split(',')
        .map((s) => s.trim())
        .filter((s) => s.length > 0);
}

export function resolveAllowedOrigin(request: Request, configuredCsv: string | undefined): string | null {
    const allowed = parseCsvList(configuredCsv);
    const reqUrl = new URL(request.url);
    const originHeader = request.headers.get('Origin');
    if (allowed.length === 0) {
        // Strict same-origin fallback when ALLOWED_ORIGINS is unset (e.g. local tests).
        if (originHeader && originHeader !== reqUrl.origin) return null;
        return reqUrl.origin;
    }
    const candidate = originHeader ?? reqUrl.origin;
    return allowed.includes(candidate) ? candidate : null;
}

export function sanitizeRefParam(raw: string | null): string {
    if (!raw) return '';
    // Keep strictly alphanumeric characters for referral prefill (base58 subset).
    const trimmed = raw.trim().slice(0, 64);
    return /^[1-9A-HJ-NP-Za-km-z]{32,44}$/.test(trimmed) ? trimmed : '';
}

export function parseCookieHeader(cookieHeader: string | null): Map<string, string> {
    const map = new Map<string, string>();
    if (!cookieHeader) return map;
    const parts = cookieHeader.split(';');
    for (const part of parts) {
        const idx = part.indexOf('=');
        if (idx <= 0) continue;
        const name = part.slice(0, idx).trim();
        const val = part.slice(idx + 1).trim();
        if (name && val) map.set(name, val);
    }
    return map;
}

export function sanitizeLogMeta(meta: Record<string, unknown>): Record<string, unknown> {
    const redacted: Record<string, unknown> = {};
    for (const [k, v] of Object.entries(meta)) {
        if (/secret|token|cookie|sig|signature|authorization|key/i.test(k)) {
            redacted[k] = '[REDACTED]';
        } else {
            redacted[k] = v;
        }
    }
    return redacted;
}
