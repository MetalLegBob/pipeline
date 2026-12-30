# LP Gobbler + `lp-zap` Atomic Composer Strategy (`strategy-gobbler`)

License: Apache-2.0. Attribution: `@staccoverflow`.

`programs/strategy-gobbler/` is a standalone, native Solana (no-Anchor) Pipeline strategy combining stateless watched-balance delta fee math from `lp-zap` with an 8-venue AMM migration registry modeled on `lping.fun` and `staccDOTsol/autobahn`.

## Verified Program & Venue References

| Reference | Address / Value |
|---|---|
| `lp-zap` program ID | `9D2CVzKrvB8MYXZhZzRS3a7BdDBbdzVKqFd82QnVVzjA` |
| `lp-zap` fee recipient | `331nEBz4i3XjyaUHVyHnpw9xBoW7D6P1qMPnUPd76Mth` |
| `lp-zap` fee rate | `LP_ZAP_FEE_BPS = 1` (1 bp in kind per hop) |
| App target | `https://lping.fun` |
| Autobahn router repo | `https://github.com/staccDOTsol/autobahn` |
| Orca grandfathered target | `384` configs / `1,832` pools (see `docs/STRATEGY-ORCA.md`) |

Supported `VenueKind` enum (8 venues):
`OrcaWhirlpool`, `RaydiumClmm`, `RaydiumCpmm`, `RaydiumAmmV4`, `MeteoraDlmm`, `MeteoraDammV1`, `MeteoraDammV2`, `PumpSwap`.

## Core Mechanics & Safety Invariants

- **Watched-balance delta fee (`zap_hop_fee`):** Refuses negative deltas (`NegativeDelta`, `7405`), computes `delta = post_balance - pre_balance`, deducts `floor(delta * fee_bps / 10_000)` via checked `u128` arithmetic, and returns `(net, fee)`.
- **Outward CLMM tick alignment (`align_ticks_outward`):** Given `[tick_lower, tick_upper]` and destination `dst_spacing > 0`, rounds `lo` down with `div_euclid` and `hi` up with `rem_euclid`, preserving inclusive range coverage across venue migrations without narrowing the position.
- **Multi-hop composer quote (`quote_gobbler_zap`):** Loops `hop_count` in `1..=MAX_HOPS` (`8`), applying `LP_ZAP_FEE_BPS = 1` per hop and summing exact retained fees.
- **Zero intermediary custody design:** Production `lping.fun` migrations build client-side transactions directly against venue programs with retry-open reconciliation if a non-atomic open step fails after withdrawal.
- **PDA pinning:** Magic `GOBBLER1`, seeds `["gobbler-market", sha256(borsh(GobblerInitParams))]`. `supports_exact_out = false`. Error codes: `7400..=7410`.

## Registration

1. Deploy `programs/strategy-gobbler` and register with Pipeline `register_strategy`.
2. Host `programs/strategy-gobbler/metadata.json` (`fee_mint` noted as output in kind; program declares index `0` via `encode_market_info(&info, Some(0))`).
3. Create markets via `create_market` with Borsh-encoded `GobblerInitParams` specifying `src_venue`, `dst_venue`, `dst_config`, `dst_tick_spacing`, `hop_count`, and `max_fee_bps`.

## Honest Status & Limitations

- **Audits:** `0` (unaudited).
- **Test scope:** Host unit tests only (`cargo test --manifest-path programs/strategy-gobbler/Cargo.toml`: 3 passed, 0 failed). No `cargo build-sbf` build, LiteSVM run, or live 8-venue CPI execution is executed in this crate.
- **Swap handler scope:** Tracks `total_migrated` and `total_fees_collected` in state using the shared `quote_gobbler_zap` function; live cross-venue CPIs and token transfers remain to be wired per venue adapter. Note: `pipeline_resolve_accounts` returns `[out_vault, dst_config, lp_zap]` so quoters can preview required accounts.
