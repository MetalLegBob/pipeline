# Fomo3D / Last Bid Wins Strategy (`strategy-fomo3d`)

License: Apache-2.0. Attribution: `@staccoverflow`.

`programs/strategy-fomo3d/` is a standalone, native Solana (no-Anchor) Pipeline strategy porting the conserved buy split, Q64.64 per-key dividend accumulator, and round-clock extension mechanics from `staccDOTsol/fomo3d.autist.design` (`fomo-sol/program/src/state.rs`).

## Reference Metadata

| Reference | Value |
|---|---|
| Source repository | `https://github.com/staccDOTsol/fomo3d.autist.design` |
| Web target | `https://lastbidwins.fun` |
| Market state magic / seed | `FOMOPPL1` / `["fomo-market", sha256(borsh(FomoInitParams))]` |
| Strategy program ID | Not yet deployed as a Pipeline strategy |

## Mechanics & Accounting Invariants

- **Conserved `60/30/10` buy split (`split_buy`):**
  - `pot`: `6_000 bps` (`60%`) funds the round pot.
  - `div`: `3_000 bps` (`30%`) distributes to existing keys via Q64.64 `acc_per_key`.
  - `referral`: `500 bps` (`5%`) diverted from the `10%` creator share when a direct referrer is present (`0` otherwise).
  - `creator`: exact residual `amount - pot - div - referral`, guaranteeing `pot + div + referral + creator == amount` with zero rounding leak.
- **Q64.64 dividend accumulator:** `acc_add` advances `acc_per_key` by `floor((div << 64) / total_keys)` using checked `u128` shifts and additions. `dividends_owed` computes `floor((acc - snap) * keys >> 64)`; rounding dust remains inside the pot vault.
- **Round clock extension:** First buy starts `end_ts = now_ts + start_secs`. Any buy exceeding `record_buy` sets `new_leader = true` and extends `end_ts = now_ts + extend_secs` when remaining time is under `window_secs`.
- **Anti-dust floor:** `MIN_BUY_FLOOR = 10_000` base units; `params.min_buy < MIN_BUY_FLOOR` and buys below `min_buy` are rejected (`InvalidParams` / `BelowMinBuy`).
- **Direction & mode:** `supports_exact_out = false`. Error codes: `7200..=7210`.

## Registration

1. Deploy `programs/strategy-fomo3d` with the upgradeable loader and register via Pipeline `register_strategy`.
2. Host `programs/strategy-fomo3d/metadata.json` at an `https://`, `ipfs://`, or `ar://` URI.
3. Call `create_market` with Borsh-encoded `FomoInitParams` (`start_secs`, `window_secs`, `extend_secs`, `min_buy >= 10_000`) and `init_fee_account` for `quote_mint` (fee mint index `0`) and `key_mint`.

## Honest Status & Limitations

- **Audits:** `0` (unaudited).
- **Test scope:** Host unit tests only (`cargo test --manifest-path programs/strategy-fomo3d/Cargo.toml`: 3 passed, 0 failed). No `cargo build-sbf` build or LiteSVM end-to-end test was run.
- **Swap handler scope:** `process_instruction` validates signer, magic, and inputs and updates accounting state, without yet performing live SPL/Token-2022 transfer CPIs, per-player snapshot PDAs, or round-end pot settlement instructions.
