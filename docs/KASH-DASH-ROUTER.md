# `kash-dash-router`: Auth-Scoped, Realm-of-Control Pipeline Dashboard

License: Apache-2.0. Author: `@staccoverflow` (`staccDOTsol`).

## 1. Overview

`apps/kash-dash-router/` is a standalone, zero-dependency Cloudflare Worker + Durable Object (`RouterAuthDO`) implementing a compact, dark-first dashboard modeled on the live `kash-dash.jarettrsdunn.workers.dev` terminal aesthetic (`#05060a` ground, `#00ff9c` accent, monospace tabular-nums, compact KPI cards, single obvious primary CTA per view).

Companion additive TypeScript helpers live in `sdk/ts/src/referral-lst-orca.ts` (zero edits to existing `sdk/ts/src/index.ts` exports).

## 2. Security & Auth Architecture (Fail-Closed)

1. **Wallet-signed SIWS (`Sign-In With Solana`, Ed25519):**
   - `POST /api/auth/challenge` generates a 24-byte `crypto.getRandomValues` nonce with a 5-minute TTL (`NONCE_TTL_MS = 300_000`), bound to exact `domain`, `uri`, `chainId` (`solana:devnet` or `solana:mainnet`), fixed `SIWS_STATEMENT`, `version: "1"`, and `realm`.
   - `POST /api/auth/verify` atomically consumes the nonce inside `RouterAuthDO` before issuing any session (single-use; replay returns `401 nonce_already_used`; expired returns `401 nonce_expired`), checks every bound field, and verifies the 64-byte Ed25519 signature via WebCrypto `crypto.subtle.verify`.
2. **Opaque HMAC-SHA256 Session Cookies:**
   - Format: `v1.<sessionId>.<hmac_sha256_b64url>`.
   - Secret loaded strictly from `env.SESSION_SECRET` (`>= 32` UTF-8 bytes; missing/short fails closed with `503`). Zero hardcoded fallback secrets.
   - Verified with WebCrypto `crypto.subtle.verify('HMAC', ...)` (constant-time).
   - Cookie attributes: `__Host-kash_session=<token>; Path=/; Max-Age=3600; HttpOnly; SameSite=Strict; Secure` (uses `kash_session` only on non-HTTPS local URLs).
3. **CSRF & Origin Protection:**
   - Every state-changing `POST` checks exact `Origin` match against `env.ALLOWED_ORIGINS` and constant-time match of `x-csrf-token` against the session's random CSRF token (`403` on failure).
4. **Strict XSS & CSP Hardening:**
   - Every HTML response generates a fresh per-request 128-bit CSP nonce (`default-src 'none'; script-src 'nonce-<N>'; style-src 'nonce-<N>'; img-src 'self' data:; connect-src 'self'; font-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'; object-src 'none'`).
   - All server-interpolated values use `escapeHtml` and `safeJsonForScript`.
   - Client JavaScript contains zero `innerHTML`, `outerHTML`, or `document.write` sinks (uses `createElement` and `textContent` exclusively).
   - Responses set `X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY`, `Referrer-Policy: no-referrer`, `Permissions-Policy`, `HSTS`, `COOP`, `CORP`, and `Cache-Control: no-store`.
5. **Non-Custodial Signer Truth:**
   - The Worker holds zero Solana private keys and executes zero on-chain transactions. Every action returns an explicit unsigned transaction intent (`custodyHeld: false`) alongside compact disclosures (fee bps, slippage, realm authority, signer truth, `fixture_preview` data mode).

## 3. Strict Realm-of-Control Isolation Matrix

| Realm | How Granted | Accessible Scope | Denied (`403`) |
| --- | --- | --- | --- |
| `trader` | Any wallet completing SIWS | Own swaps, own `parentReferrer`, own `?ref=` link, own subtree stats, own claimable deferred geometric fees (`sum 1/2^k`), own balances, own `ActorRatchet` status | Other wallets (`?wallet=` or body `wallet` rejected `403`), `/api/creator/*`, `/api/admin/*` |
| `strategy_creator` | Wallet owns >= 1 registered market or is in `STRATEGY_CREATOR_WALLETS` | Own LST / Orca / custom markets, fee tier bps (`0..25`), creator referral share bps (`0..5000`), trust flags | Other creators' markets, `/api/admin/*` |
| `config_admin` | Wallet explicitly listed in `CONFIG_ADMIN_WALLETS` (e.g. `12Nqk2jyA3XNe3rPxAaLFixytmohnMrBfCsdwrCfWNm2`) | Own `WhirlpoolsConfig` registry (`384` grandfathered configs / `1,832` pools summary, `1 bp` protocol fee target vs legacy `2,500 bp`), reward authorities, pause/access controls | Unowned configs, unauthenticated access |

## 4. API Endpoints

| Method | Path | Auth | Notes |
| --- | --- | --- | --- |
| `GET` | `/` | Public (gate) / Session | Dark-first dashboard UI with per-request CSP nonce; leaks zero wallet data before SIWS |
| `GET` | `/health` | Public | Non-sensitive status (`cluster`, `authConfigured`, `fixtureMode`, `custodyHeld: false`) |
| `POST` | `/api/auth/challenge` | Public | Issues single-use 5m SIWS nonce & canonical message |
| `POST` | `/api/auth/verify` | Public | Consumes nonce, verifies Ed25519 signature + bindings + realm, sets session cookie |
| `GET` | `/api/auth/session` | Session | Returns current wallet, realm, authorizedRealms, and CSRF token |
| `POST` | `/api/auth/logout` | Session + CSRF | Revokes session in DO and clears cookie |
| `GET` | `/api/trader/dashboard` | `trader` | Own tenant state, live `SlotReferenceFee` ratchet readout, geometric split preview |
| `POST` | `/api/trader/bind-referrer` | `trader` + CSRF | Cycle-proof `bind_seq` + ancestor walk, returns unsigned `bind_referral_node` intent |
| `POST` | `/api/trader/claim-fees` | `trader` + CSRF | Returns unsigned CEI `claim_referral_fees` intent |
| `POST` | `/api/trader/swap` | `trader` + CSRF | `OncePerRoute` tiered quote vs legacy `25 * hops` bp, returns unsigned intent |
| `GET` | `/api/creator/markets` | `strategy_creator` | Own strategy markets only |
| `POST` | `/api/creator/config` | `strategy_creator` + CSRF | Updates own market fixture config & returns unsigned intent |
| `GET` | `/api/admin/configs` | `config_admin` | Own `WhirlpoolsConfig` records + `384`/`1,832` inventory summary |
| `POST` | `/api/admin/config` | `config_admin` + CSRF | Updates own config fixture & returns unsigned Orca intent |

## 5. Local Validation (No Live Deploy)

```bash
cd apps/kash-dash-router
node --test test/*.test.ts
wrangler deploy --dry-run --outdir dist
```

## 6. Deployment Checklist (Requires Explicit User Sign-Off)

1. Set Wrangler secret: `wrangler secret put SESSION_SECRET` (random >= 32 bytes).
2. Confirm `ALLOWED_ORIGINS`, `CLUSTER`, `CONFIG_ADMIN_WALLETS`, and `STRATEGY_CREATOR_WALLETS` in `wrangler.jsonc`.
3. Set `ALLOW_FIXTURE_DATA` to `"false"` once live RPC/indexer feeds are wired.
4. Run `wrangler deploy` only after user approval.

## 7. Honest Limitations

- Live Solana RPC/indexer wiring is intentionally stubbed behind clearly labeled `FIXTURE PREVIEW` mode (`custodyHeld: false`) so no fake live revenue or unverified chain reads are ever presented.
- `sdk/ts/src/referral-lst-orca.ts` was syntax-checked and pure-math tested via Node 26 type-stripping; full `tsc` build inside `sdk/ts/` requires installing `sdk/ts/node_modules` (`@solana/kit` is not currently installed in this repo).
- `wrangler deploy --dry-run` validates Worker bundling locally without modifying any live Cloudflare account resources.
