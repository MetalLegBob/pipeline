# N*N Matrix Strategy (Apache-2.0)

Assigned to `programs/strategy-nxn/` and maintained by **@staccoverflow (staccDOTsol)**.
License: Apache-2.0 (see `LICENSE-APACHE`).

## Overview

`strategy-nxn` is a standalone Pipeline strategy crate that models the full composable
12x12 N*N Matrix across all 12 staccDOTsol Solana mainnet offerings. Each axis of the
matrix is a composable leg. Every directed pair `(row, column)` is valid, including all
12 diagonal pairs `(i, i)` and all 132 cross pairs. Routes can be selected as:

- a `PairRoute { from, to }` for any of the 144 directed pairs, or
- a 12-bit `RouteSelection::Bitmask(mask)` over any non-empty subset of the 12 legs.

The crate implements exactly the five `pipeline-strategy-interface` instructions:
`pipeline_init_market`, `pipeline_market_info`, `pipeline_resolve_accounts`,
`pipeline_quote` and `pipeline_swap`. It rejects exact-out trades, unknown
discriminators and all malformed route selections. Production paths contain zero
unwrap calls.

## Matrix Legs

| # | Bit | Leg | Mainnet references | Conservative envelope (bps) |
| ---: | ---: | --- | --- | ---: |
| 0 | `0x001` | Toro / ToroSOL v2 | `toroWtvp7DNVwSBp3RiYf3g8yydrmRUgmmvfHkwBbqG`, immutable `54LiNvF98vqGxZvwsMtLiHrioJa779hWidbfWUBYaGNC` | 5 |
| 1 | `0x002` | Orca Whirlpools | `whirLbMiicVdio4qvUfM5KAg6Ct8VwpYzGff3uctyCc`, config authority `12Nqk2jyA3XNe3rPxAaLFixytmohnMrBfCsdwrCfWNm2`, 384 grandfathered configs, 1,832 pools, 1 bp protocol fee target | 1 |
| 2 | `0x004` | Permissionless-LST | `5f7YRhNMtZxAANQQV4B78keMFGiz8gTvAHA4p3Dj3kLp` | 1 |
| 3 | `0x008` | Fomo3D / Last Bid Wins | `https://lastbidwins.fun`, `staccDOTsol/fomo3d.autist.design` | 5 |
| 4 | `0x010` | LP-Gobbler / lp-zap | `9D2CVzKrvB8MYXZhZzRS3a7BdDBbdzVKqFd82QnVVzjA` | 1 |
| 5 | `0x020` | SexiCurves | `EnbEwqDBTaUPNAfncLM7b1R9mxod1CmLp4ULNxFoNF1Q` | 2 |
| 6 | `0x040` | BlenderVaults / delta-LP | `8gyrzcYivmXj4itFgTTbXbdnusVUQRQ6AyqhQvqo8XXQ`, `9ENg28pf5XrzQb9syLZyb9VWmUT4widnNyR3aaCN43k7`, `55U6wiXKCSjh8YzN1hmcaag2cEmRKW7NXGVpC15dKwen` | 2 |
| 7 | `0x080` | 100x.broker | hooked-ngu `+-100x` UP/DOWN pairs + `dnvault`; no deployed strategy program ID yet | 5 |
| 8 | `0x100` | Gacha-VRF | `DwSZhGWAdrAp3Tu7FDpXnainQKpXkW5bozG681gAXpL5`, `ccvrfu3fSpbnPLiUqdWAt85Zn9nq96ekwGTbHqGtdgQ` | 5 |
| 9 | `0x200` | TokenWrap++ | `TwRapQCDhWkZRrDaHfZGuHxkZ91gHDRkyuzNqeU5MgR`, OnlyKings `LNCHrLBqZpUmvvB7Nn5VZbdD5mW9WVWdU1Hs2k9bKqm` / `VEEgcPaDDxbc3WBCTfkMLUxrhUzaiofJxw3Gh2RjFFT`, SOLs4Rent 99/1 recipient `WzMaL78srutrF6CsxEkWuhMaDF5HZA6jNRaEPengqpb` | 1 |
| 10 | `0x400` | SlotReferenceFee dual ratchet | Dual quadratic `up/hit` and `down/time` repetition ratchet with bystander and dust immunity | 10 |
| 11 | `0x800` | Deferred Geometric Referral Tree | O(1) deferred credit, geometric crank, dust short-circuit, cycle-proof `bind_seq` ordering | 1 |

All 12 legs and their per-leg envelopes sum to 39 bps when fully composed, which is
above the 25 bps composite cap by design so cap enforcement is exercised.

## Routing, Fee Cap and Monotonic Composition

- **Pair fee:** `from.envelope + to.envelope`, capped by the market's `fee_cap_bps`.
  The largest pair is SlotReferenceFee + SlotReferenceFee at 20 bps, so all 144 pairs
  are valid under the 25 bps cap.
- **Bitmask fee:** sum of selected leg envelopes in ascending leg order. Any mask
  with unknown bits above bit 11 is rejected with `InvalidLegMask`. An empty mask is
  rejected with `EmptyRoute`. Any sum above `fee_cap_bps` is rejected with
  `FeeCapExceeded`.
- **Duplicate rejection:** explicit leg lists reject repeated legs with
  `DuplicateLeg`. Diagonal pairs `(i, i)` remain valid because they are exactly two
  sequential hops through the same leg, while a duplicated route list such as
  `[A, A]` is invalid.
- **Conservative rounding:** every per-leg fee uses `ceil(amount * bps / 10_000)` in
  checked `u128` arithmetic. Output is therefore never optimistic.
- **Monotonic composition:** adding a leg to a valid route never lowers the composed
  fee and never raises the net output. Sequential application of per-leg ceilings
  preserves this property for all amounts.
- **Fee mint:** `pipeline_market_info` declares `Some(0)`, so Pipeline takes its fee
  in underlying mint index 0 when applicable.

## SlotReferenceFee Dual Ratchet

If the selected route includes `SlotReferenceFee`, the quote evaluates:

```text
fee_bps = clamp(max(fast_bps, slow_bps), base_bps, cap_bps)
```

- Fast global schedule: `base_bps + fast_floor_bps * n^2`, activated only when the
  actor itself is a repeat actor (`fast_slot_hits >= 3`) and the global slot hits
  exceed `fast_free_references`.
- Slow per-actor schedule: `base_bps + slow_floor_bps * m^2` above
  `slow_free_references` using 1,000 milli-hit fixed point, decaying linearly over
  `slow_window_slots`.
- Dust immunity: amounts below `min_reference_amount` return `base_bps` and mutate
  no ratchet state.
- Bystander immunity: non-repeat actors in a busy slot pay `base_bps`.
- The dynamic ratchet fee replaces the leg's 10 bps envelope and is rechecked
  against the market `fee_cap_bps`; exceeding the cap fails closed.

## Deferred Geometric Referral Tree

- Ratio range `[1000, 7500]` bps, default `5000` bps (50/50).
- Single step: `earn = floor(pending * ratio_bps / 10_000)`, `forward = pending - earn`.
  If `earn == 0`, the whole pending amount flushes to dust. At a root node the
  remainder also flushes to dust. `earn + forward + dust == pending` always holds.
- Inline shallow split supports a maximum depth of 8 and conserves the fee against
  its payout vector plus residual dust.
- Ledger model: `credit_deferred` is O(1), `crank_referral_step` moves one geometric
  hop per call, and `claim_referral` debits `claimable` before any transfer (CEI).
- Cycle proof: `bind_seq` is strictly positive and must strictly increase from parent
  to child; `bind_slot` is non-decreasing; ancestor walks are limited to 64 supplied
  nodes and reject duplicate authority or non-monotonic sequence.

## Five Interface Instructions

| Instruction | Argument | Behaviour |
| --- | --- | --- |
| `pipeline_init_market` | Borsh `Vec<u8>` containing `NxnInitParams` | Validates 2 to 4 distinct mints and vaults, route selection, 25 bps cap, Token-2022 fee, slot ratchet and referral config. Derives `["nxn-matrix-market", sha256(params)]` PDA, pins the router market signer and writes `NxnMarketState`. |
| `pipeline_market_info` | none | Returns market mints, vaults, `supports_exact_out = false` and fee mint index 0. |
| `pipeline_resolve_accounts` | `ResolveRequest` | Returns the output vault as writable plus read-only primary program references for selected legs, deduplicated, with `complete = true`. |
| `pipeline_quote` | `TradeRequest` | Exact-in only. Applies Token-2022 transfer fee with ceiling rounding, resolves default or `extra` route override, evaluates SlotReferenceFee if selected and returns `QuoteResult`. |
| `pipeline_swap` | `SwapRequest` | Verifies router market signer, measures `credited_input`, runs the same deterministic quote, enforces `min_amount_out`, updates swap counters and global ratchet state. |

Route override encoding in `TradeRequest.extra`:

- empty bytes: use the market default route,
- 2 bytes: little-endian 12-bit mask,
- 3 bytes: tag `1`, then `from` and `to` leg indices for an explicit pair.

## Interoperability with MetalLegBob/fantastical-finance-factory

`strategy-nxn` is intentionally independent from
`MetalLegBob/fantastical-finance-factory` and shares no custody, vault authority or
market state with it. Clean interoperability comes from the common
`pipeline-strategy-interface` v1 wire contract and the reusable composition
primitives exported by this crate:

- **MOTION / ZIG / ZAG Conversion Vault:** a factory adapter can represent each
  conversion leg as an ordered `PairRoute` or as a bitmask leg entry, reuse
  `compose_pair` / `compose_fee_bps` for the same conservative 25 bps cap, and reuse
  `apply_fee_schedule` for monotonic quote checks. The factory keeps its own execution
  accounts; this strategy never signs for or writes to factory state.
- **24-pool lattice:** the lattice can be encoded as up to 24 directed pair
  selections (or a 12-bit route subset per swap) using the same `PairRoute`,
  `RouteSelection` and `resolve_route` functions. `pipeline_resolve_accounts` returns
  external primary program references read-only, so lattice pools remain owned by
  their native programs.
- **Shared invariants:** both sides use `ceil_bps` ceiling rounding, the 25 bps
  composite cap, monotonic leg composition, the SlotReferenceFee dual ratchet math
  and the deferred geometric referral split. No factory files are modified by this
  crate.

## Build and Tests

Run:

```text
cargo test --manifest-path programs/strategy-nxn/Cargo.toml
```

The unit suite covers:

- 12x12 matrix metadata and bit uniqueness,
- all 144 directed pairs including the 12 diagonal pairs and all cross pairs,
- key cross-pair fee expectations,
- conservative fee cap enforcement for masks, pairs and prompt routes,
- monotonic fee and output composition as legs are added,
- invalid leg indices, unknown mask bits, empty routes and duplicate leg rejection,
- SlotReferenceFee up/hit, down/time, bystander and dust immunity,
- deferred geometric referral splits, inline depth bounds, ledger conservation and
  cycle-proof bind ordering,
- Token-2022 fee rounding, route override parsing and instruction dispatch errors.

Status: host-tested prototype, unaudited. Attribution: **@staccoverflow (staccDOTsol)**.
