# SexiCurves Multi-Rung CLMM/DLMM Ladder Strategy (`strategy-sexicurves`)

License: Apache-2.0. Attribution: `@staccoverflow`.

`programs/strategy-sexicurves/` is a standalone, native Solana (no-Anchor) Pipeline strategy mirroring the power-law bonding curve math from `sexicurves` (`EnbEwqDBTaUPNAfncLM7b1R9mxod1CmLp4ULNxFoNF1Q`), partitioning token supply into `k` liquidity rungs deployed across Orca Whirlpool, Raydium CLMM, or Meteora DLMM.

## Reference Metadata

| Reference | Value |
|---|---|
| `sexicurves` program ID | `EnbEwqDBTaUPNAfncLM7b1R9mxod1CmLp4ULNxFoNF1Q` |
| Exponent range | `n in 2..=9` (`n = 2` matches pump.fun constant-product curve) |
| Dead-gap cap | `MAX_DEAD_GAP_BPS = 500` (5%) |
| Market state magic / seed | `SEXICRV1` / `["sexicurves-market", sha256(borsh(CurveParams))]` |

## Curve Math & Invariants

- **Price family:** `P(s) = (vq0 / V) * (1 - s / V)^(-n)` for `0 <= s < V`, with cumulative integral `quote_in_cumulative(s) = ceil((vq0 / (n - 1)) * ((V / (V - s))^(n - 1) - 1))`.
- **Deterministic fixed-point arithmetic:** Uses Q64 (`1u128 << 64`) checked multiplication (`pow_q64`) and integer ceiling division so quotes stay 100% deterministic with zero floating-point drift.
- **Classic pump.fun parity (`n = 2`):** Verified by unit test with `vq0 = 30 SOL`, `V = 1,073M`, `S = 793.1M`: raises approximately `85.005 SOL` across the full curve.
- **Buy & sell quotes:**
  - `quote_buy_tokens` binary-searches the maximum token output `mid` satisfying `quote_in_cumulative(mid) <= base_q + quote_amount`.
  - `quote_sell_tokens` returns `quote_in_cumulative(sold_now) - quote_in_cumulative(sold_now - tokens_in)`.
  - Round-trip buy followed by immediate sell never exceeds input quote.
- **Rung partitioning:** `rung_width = curve_s / rungs_k`; `dead_gap_bps` separates adjacent rung refills (bounded by `500 bps`).
- **Direction & mode:** `(0, 1)` buys tokens with quote, `(1, 0)` sells tokens for quote. `supports_exact_out = false`. Error codes: `7500..=7510`.

## Registration

1. Deploy `programs/strategy-sexicurves` and register with Pipeline `register_strategy`.
2. Host `programs/strategy-sexicurves/metadata.json` (`fee_mint` index `0`, `quote_mint`).
3. Call `create_market` with Borsh-encoded `CurveParams` and `init_fee_account` for both mints.

## Honest Status & Limitations

- **Audits:** `0` (unaudited).
- **Test scope:** Host unit tests only (`cargo test --manifest-path programs/strategy-sexicurves/Cargo.toml`: 2 passed, 0 failed). No `cargo build-sbf` build or LiteSVM router integration test was run.
- **Swap handler scope:** Tracks `sold` and `quote_reserve` via shared buy/sell math functions; live vault transfer CPIs and automated CLMM/DLMM rung placement CPIs remain separate wiring steps.
- **Overflow bounds:** Large `n` values close to the asymptote `s -> V` can overflow `u128` inside `pow_q64` and safely return `ArithmeticOverflow` (`7510`).
