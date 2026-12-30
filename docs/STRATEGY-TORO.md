# Toro Protocol & Immutable ToroSOL v2 Strategy (`strategy-toro`)

License: Apache-2.0. Attribution: `@staccoverflow`.

`programs/strategy-toro/` is a standalone, native Solana (no-Anchor) Pipeline strategy implementing appreciating-floor wrapper markets behind the 5-instruction `pipeline-strategy-interface` (`INIT_MARKET`, `MARKET_INFO`, `RESOLVE_ACCOUNTS`, `QUOTE`, `SWAP`).

## Connection to Perpetual-Motion Rising-Floor Design Space

`strategy-toro` directly bridges Toro's production appreciating-floor mechanics to the perpetual-motion rising-floor design space explored by `@fffactoryhq` and `MetalLegBob`'s Pipeline router:

- Every wrap (`underlying -> yielding`) and unwrap (`yielding -> underlying`) prices against the monotonic backing ratio `escrow(X) / supply(yielding-X)`.
- Fee tolls and burns stay inside escrow or retire supply, so the redemption floor steps upward continuously from organic flow with zero external emissions or admin subsidy.
- Pairing this appreciating-floor wrapper with Pipeline's permissionless strategy registry exposes rising-floor assets directly to any aggregator, desk, or multi-hop route built on Pipeline.

## Verified Mainnet References

| Reference | Address / Value |
|---|---|
| `toro-protocol` program | `toroWtvp7DNVwSBp3RiYf3g8yydrmRUgmmvfHkwBbqG` |
| `toro-protocol` alt | `62sN5ruWpmEssLxmfwgvEPpsE9oAcUAhJgtWeDdNahHP` |
| Immutable `torosol-v2` program (upgrade authority `None`) | `54LiNvF98vqGxZvwsMtLiHrioJa779hWidbfWUBYaGNC` |
| `toroSOL` mint | `Gmd2K22WVRjhMH7eFfAWNa2y782zKSgHcgd8Gd457Mzt` |
| Sanctum stake-pool program | `SP12tWFxD9oJsVWNavTTBZvMbA6gkAmxtVgxdqvyvhY` |
| Strategy adapter placeholder ID | `toroStr111111111111111111111111111111111111` (undeployed) |

## Core Mechanics & Safety Invariants

- **Exact PR #694 ratio math:** `Wrap` (`0 -> 1`) mints `floor(priced_in * wrapped_supply / escrow_reserve)` and retains the entire toll in escrow. `Unwrap` (`1 -> 0`) pays `floor(redeem_tokens * escrow_reserve / wrapped_supply)` and retires `redeem_tokens + burn_amount`. Rounding strictly favors remaining holders, so `nav_x64 = floor(escrow * 2^64 / supply)` is non-decreasing across wrap and unwrap.
- **Anti-inflation first deposit guard:** When `wrapped_supply == 0`, deposits below `min_initial_wrap` revert with `BelowMinInitialWrap` (`7108`).
- **60/40 burn-vs-POL waterfall:** Default `burn_share_bps = 6_000` (60% burned, 40% POL accrued); `burn_amount + pol_amount == toll_amount`.
- **Hard fee caps:** `wrap_fee_bps` and `unwrap_fee_bps` capped at `MAX_WRAP_UNWRAP_FEE_BPS = 1_000` (10%); `t22_transfer_fee_bps < 10_000`.
- **PR #1508 `SlotReferenceFee` dual quadratic repetition ratchet:**
  - `base_bps = 0`, `cap_bps = 500`, `fast_free_references = 1`, `fast_floor_bps = 5`, `slow_free_references = 16`, `slow_floor_bps = 2`, `slow_window_slots = 150`, `min_reference_amount = 100_000`.
  - Fast ratchet triggers only for repeat actors (`FAST_OWN_MIN = 3` in the same slot), protecting single-swap bystanders in busy slots.
  - Slow ratchet decays smoothly via `SLOW_HIT_SCALE = 1_000` milli-hits over quiet elapsed slots.
  - Dust swaps below `min_reference_amount` mutate zero counters or timestamps.
- **Token-2022 `TransferFeeConfig` net safety:** Deducts `checked_bps_ceil(gross_in, t22_transfer_fee_bps)` before pricing.
- **PDA policy pinning:** Market state uses `["toro-market", sha256(borsh(ToroInitParams))]` with magic `TOROSTR1`. `supports_exact_out = false`. Error codes: `7100..=7114`.

## Registration

1. Build and deploy `programs/strategy-toro` (replacing placeholder ID once deployed).
2. Call Pipeline `register_strategy` pointing `metadata_uri` to `programs/strategy-toro/metadata.json`.
3. Call `create_market` with Borsh-encoded `ToroInitParams` and `init_fee_account` for both mints.
4. Set `fee_mint` index `0` (underlying mint, returned via `encode_market_info(&info, Some(0))`).

## Honest Status & Limitations

- **Audits:** `0` (unaudited).
- **Test scope:** Host unit tests only (`cargo test --manifest-path programs/strategy-toro/Cargo.toml`: 5 passed, 0 failed). No `cargo build-sbf` bytecode compilation or LiteSVM router CPI run has been executed yet.
- **Swap handler scope:** `pipeline_swap` currently validates signer, credits input via `credited_input`, executes the shared `quote_toro_swap` math, and persists updated accounting state. Full SPL Token / Token-2022 vault transfer CPIs and per-actor ratchet PDA reads/writes remain to be wired before production deployment.
- **Ratchet account in `QUOTE`/`SWAP`:** `process_instruction` currently passes `RatchetState::default()` for the actor ratchet; persisting per-trader `RatchetState` PDAs is a required follow-up for live repeat-actor enforcement.
