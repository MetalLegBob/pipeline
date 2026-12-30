# Hooked-NGU (`+-100x` Power-Leverage) + `dnvault` Strategy (`strategy-hooked`)

License: Apache-2.0. Attribution: `@staccoverflow`.

`programs/strategy-hooked/` is a standalone, native Solana (no-Anchor) Pipeline strategy porting the fixed-point Q64 exponential leverage curve and conserved fee split from `hooked-ngu` (`+-100x` UP/DOWN power-leverage pairs paired with `dnvault` delta-neutral volatility-harvesting LP vaults).

## Reference Metadata

| Reference | Value |
|---|---|
| Upstream workspace | `hooked-ngu` (`programs/hooked`, `programs/dnvault`) |
| Strategy program ID | Not yet deployed as a Pipeline strategy |
| Default leverage | `DEFAULT_LEVERAGE = 100` (validated `1..=100`) |
| Default redeem fee | `REDEEM_FEE_BPS = 400` (4%, capped at `1_000 bps` / 10%) |
| Related wrapper | `token-wrap++` (`TwRapQCDhWkZRrDaHfZGuHxkZ91gHDRkyuzNqeU5MgR`) |
| Market state magic / seed | `HOOKEDV1` / `["hooked-market", sha256(borsh(HookedParams))]` |

## Core Mechanics & Safety Invariants

- **Fixed-point exponential (`exp_neg_q64`):** Exact Q64 (`1u128 << 64`) implementation of `floor(exp(-y) * 2^64)` using range reduction by `LN2_Q64 = 12_786_308_645_202_655_659` and a 22-term alternating Taylor series; saturates cleanly to `0` for `y >= 44 * ONE_Q64` or shift `k >= 128`.
- **Power-leverage retention (`keep_factor_q64`):** Computes `1.0001^(-leverage * |delta_tick|)` in Q64 using `LN_1_0001_Q64 = 1_844_582_179_799_040`, matching `(1 / 1.01)^100` to within `1e-9` in unit tests. Because losses decay multiplicatively rather than through discrete liquidation triggers, markets carry zero liquidation cascades.
- **Conserved `60/30/10` fee split (`split_hooked_fee`):**
  - `mech`: `6_000 bps` (60%).
  - `burn`: `3_000 bps` (30%).
  - `dev`: exact residual `fee - mech - burn` (10%), guaranteeing `mech + burn + dev == fee`.
- **Parameter bounds (`HookedParams::validate`):** Distinct mints, `1 <= leverage <= 100`, `redeem_fee_bps <= 1_000`.
- **Direction & mode:** `supports_exact_out = false`. Error codes: `7800..=7806`.

## Registration

1. Deploy `programs/strategy-hooked` and register via Pipeline `register_strategy`.
2. Host `programs/strategy-hooked/metadata.json` (`fee_mint` index `0`, `quote_mint`).
3. Call `create_market` with Borsh-encoded `HookedParams` and `init_fee_account` for both mints.

## Honest Status & Limitations

- **Audits:** `0` (unaudited).
- **Test scope:** Host unit tests only (`cargo test --manifest-path programs/strategy-hooked/Cargo.toml`: 2 passed, 0 failed). No `cargo build-sbf` compilation or LiteSVM router test was executed.
- **Quote/swap parity note:** `pipeline_quote` currently applies `redeem_fee_bps` on `input_index == 1` exits and returns `req.amount` on `input_index == 0` entries, while `pipeline_swap` credits `vault_balance` without yet wiring `keep_factor_q64` oracle pokes, `dnvault` LP hedges, or SPL/Token-2022 vault transfer CPIs. Wire live oracle tick inputs and token transfers before production deployment.
