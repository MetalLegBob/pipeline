# Toro Protocol and ToroSOL v3 Atlas Carry Strategy (`strategy-toro`)

License: Apache-2.0. Attribution: `@staccoverflow`.

`programs/strategy-toro/` is a standalone, native Solana (no-Anchor) Pipeline strategy implementing Toro Protocol appreciating-floor ToroSOL v3 markets and the Atlas carry module behind the 5-instruction `pipeline-strategy-interface` (`INIT_MARKET`, `MARKET_INFO`, `RESOLVE_ACCOUNTS`, `QUOTE`, `SWAP`).

## Verified Mainnet References

| Reference | Address / Value |
|---|---|
| Toro Protocol program | `toroWtvp7DNVwSBp3RiYf3g8yydrmRUgmmvfHkwBbqG` |
| ToroSOL v3 mint | `Gmd2K22WVRjhMH7eFfAWNa2y782zKSgHcgd8Gd457Mzt` |
| Sanctum stake-pool program | `SP12tWFxD9oJsVWNavTTBZvMbA6gkAmxtVgxdqvyvhY` |
| Strategy adapter placeholder ID | `toroStr111111111111111111111111111111111111` (undeployed) |
| Audits | `0` (unaudited) |

## ToroSOL v3 Atlas Carry Module (`v3_carry`)

- **0 bps calm floor preset (`v3_calm_preset`):** returns `SlotRefConfig` with `base_bps = 0`, `cap_bps = 500`, `fast_free_references = 1`, `fast_floor_bps = 5`, `slow_free_references = 16`, `slow_floor_bps = 2`, `slow_window_slots = 150`, and `min_reference_amount = 100_000`. Bystanders and dust swaps pay 0 bps; repeat actors ratchet quadratically under `cap_bps`.
- **CLMM tight-vs-wide break-even deadzone (`ClmmAndDeadzone` and `deadzone_break_even_bps`):** uses checked `u128` arithmetic and a checked floor integer square root. Impermanent loss in bps is modeled as `C * d_bps^2 / (8 * 100_000_000)` for concentration `C`, so break-even deadzone sizing solves `d_bps = floor(sqrt(8 * 100_000_000 * fee_harvest_bps / C))`. Higher concentration produces a tighter break-even deadzone than a wide range for the same fee budget.
- **Three-pool triangle closure (`triangle_closure_bps`):** compounds signed net-of-fee directed edges `(1 + ab) * (1 + bc) * (1 + ca)` exactly in checked `i128` and returns closure in bps. A positive result identifies a profitable 3-pool arb cycle net of fees; zero or negative closes flat or losing.
- **Cross-LST dislocation (`cross_lst_dislocation_bps`):** compares a Q64 DEX price against a Q64 Sanctum stake-pool NAV, returning signed bps where positive is a DEX premium and negative is a discount. Zero NAV inputs fail closed with `ZeroNav`.
- **BlenderInterop hedge ratio hook (`BlenderInterop` and `blender_hedge_ratio_hook`):** computes `f_lp = floor(leverage_bps * 10_000 / (leverage_bps + base_weight_bps))` and `f_perp = 10_000 - f_lp`, verifying `f_lp + f_perp == 10000` on every result.
- **Token-2022 native metadata flag (`T22_NATIVE_METADATA_FLAG`):** boolean flag set to `true` and mirrored as `"t22_native_metadata": true` in `programs/strategy-toro/metadata.json`.
- **Checked arithmetic invariant:** `v3_carry` uses checked `u128` and `i128` intermediates with zero `.unwrap()` calls.

## Core Mechanics and Safety Invariants

- **Exact PR #694 ratio math:** `Wrap` (`0 -> 1`) mints `floor(priced_in * wrapped_supply / escrow_reserve)` and retains the entire toll in escrow. `Unwrap` (`1 -> 0`) pays `floor(redeem_tokens * escrow_reserve / wrapped_supply)` and retires `redeem_tokens + burn_amount`. Rounding strictly favors remaining holders, so `nav_x64 = floor(escrow * 2^64 / supply)` is non-decreasing across wrap and unwrap.
- **Anti-inflation first deposit guard:** When `wrapped_supply == 0`, deposits below `min_initial_wrap` revert with `BelowMinInitialWrap` (`7108`).
- **60/40 burn-vs-POL waterfall:** Default `burn_share_bps = 6_000` (60% burned, 40% POL accrued); `burn_amount + pol_amount == toll_amount`.
- **Hard fee caps:** `wrap_fee_bps` and `unwrap_fee_bps` capped at `MAX_WRAP_UNWRAP_FEE_BPS = 1_000` (10%); `t22_transfer_fee_bps < 10_000`.
- **PR #1508 `SlotReferenceFee` dual quadratic repetition ratchet:** `v3_calm_preset()` sets `base_bps = 0`. Fast ratchet triggers only for repeat actors (`FAST_OWN_MIN = 3` in the same slot), protecting single-swap bystanders in busy slots. Slow ratchet decays smoothly via `SLOW_HIT_SCALE = 1_000` milli-hits over quiet elapsed slots. Dust swaps below `min_reference_amount` mutate zero counters or timestamps.
- **Token-2022 `TransferFeeConfig` net safety:** Deducts `checked_bps_ceil(gross_in, t22_transfer_fee_bps)` before pricing.
- **PDA policy pinning:** Market state uses `["toro-market", sha256(borsh(ToroInitParams))]` with magic `TOROSTR1`. `supports_exact_out = false`. Error codes: `7100..=7123`.

## Registration

1. Build and deploy `programs/strategy-toro` (replacing the placeholder ID once deployed).
2. Call Pipeline `register_strategy` pointing `metadata_uri` to `programs/strategy-toro/metadata.json`.
3. Call `create_market` with Borsh-encoded `ToroInitParams` and `init_fee_account` for both mints.
4. Set `fee_mint` index `0` (underlying mint, returned via `encode_market_info(&info, Some(0))`).

## Honest Status and Limitations

- **Audits:** `0` (unaudited).
- **Test scope:** Host unit tests cover the core wrapper math and the ToroSOL v3 Atlas carry module. On-chain settlement CPIs remain separate from the pure carry math.
- **Swap handler scope:** `pipeline_swap` validates the signer, credits input via `credited_input`, executes the shared `quote_toro_swap` math, and persists updated accounting state. Per-actor ratchet PDA reads and writes remain to be wired before production deployment.
- **Carry math scope:** `v3_carry` functions are deterministic pure math helpers exposed for Pipeline integration and host tests; live CLMM pool state reads, live triangle route execution, live Sanctum stake-pool NAV account deserialization, and live Blender hedge venue CPIs remain follow-up integration work.
