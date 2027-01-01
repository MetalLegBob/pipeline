# BlenderVaults + `delta-LP` Strategy (`strategy-blender`)

License: Apache-2.0. Attribution: `@staccoverflow`.

`programs/strategy-blender/` is a standalone, native Solana (no-Anchor) Pipeline strategy exposing tokenized delta-neutral vaults (`bVAULT`, `bSHORT-Lx`, `bLONG-Lx`) and optional binary-hedge hooks behind Pipeline's 5-instruction interface.

## Verified Program References

| Reference | Address / Value |
|---|---|
| `blender_vaults` program | `8gyrzcYivmXj4itFgTTbXbdnusVUQRQ6AyqhQvqo8XXQ` |
| `blender_venue` program | `9ENg28pf5XrzQb9syLZyb9VWmUT4widnNyR3aaCN43k7` |
| `blender_binary` program | `55U6wiXKCSjh8YzN1hmcaag2cEmRKW7NXGVpC15dKwen` |
| `predict_pm_amm` reference | `EvWE8LGzzyZRDASKLnLBy9qZRuL8iaJYiPf2mRZh75yV` |
| Market state magic / seed | `BLENDRV1` / `["blender-market", sha256(borsh(BlenderInitParams))]` |

Upstream math note: `programs/strategy-blender/metadata.json` references 340 Lean 4.36.0 theorems (0 `sorry`) in the upstream `blender-vaults` repository; those proofs cover the upstream split model and do not constitute a security audit of this Pipeline strategy crate.

## Core Mechanics & Safety Invariants

- **Master delta-neutral hedge split (`delta_neutral_split`):**
  - `lp_bps = floor(L * 10_000 / (L + w_b))`
  - `perp_bps = 10_000 - lp_bps`
  - Conserves `lp_bps + perp_bps == 10_000` identically.
  - Spot Cash-and-Carry (`w_b = 10_000`, `L = 30_000` = 3x): `75%` spot / `25%` perp.
  - CPMM delta-neutral LP (`w_b = 5_000`): exact conserved split for leverage `L` up to `MAX_LEVERAGE_BPS = 200_000` (20x cap).
- **Holder-protective NAV share mint/redeem (`quote_blender`):**
  - Deposit (`0 -> 1`): charges `ceil_bps(amount_in, entry_fee_bps)` and mints `floor(net * share_supply / total_nav_quote)` (1:1 when supply or NAV is zero).
  - Redeem (`1 -> 0`): computes `floor(amount_in * total_nav_quote / share_supply)` and deducts `ceil_bps(gross_out, exit_fee_bps)`.
  - Hard fee caps: `entry_fee_bps <= 500`, `exit_fee_bps <= 500` (`MAX_HEDGE_FEE_BPS`).
  - Checked `u128` intermediates and `checked_add`/`checked_sub` state updates prevent overflow or draining past `share_supply`/`total_nav_quote`.
- **Optional binary hedge account:** When `binary_hedge_enabled` is true, `pipeline_resolve_accounts` appends `BLENDER_BINARY_ID` alongside `[out_vault, BLENDER_VAULTS_ID, BLENDER_VENUE_ID]`.
- **Direction & mode:** `supports_exact_out = false`. Error codes: `7600..=7610`.

## Registration

1. Deploy `programs/strategy-blender` and register via Pipeline `register_strategy`.
2. Host `programs/strategy-blender/metadata.json` (`fee_mint` index `0`, `quote_mint`).
3. Call `create_market` with Borsh-encoded `BlenderInitParams` and `init_fee_account` for both mints.

## Honest Status & Limitations

- **Audits:** `0` (unaudited).
- **Test scope:** Host unit tests only (`cargo test --manifest-path programs/strategy-blender/Cargo.toml`: 2 passed, 0 failed). No `cargo build-sbf` compilation or LiteSVM router integration run has been executed.
- **Swap handler scope:** Tracks `total_nav_quote` and `share_supply` with the shared `quote_blender` math; live vault token transfers, perp venue CPIs, and oracle NAV sync (`last_sync_slot`) remain to be wired before production deployment.
