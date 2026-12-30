# sneds.fun / freemoney.fun Pinocchio Strategy Model (`strategy-sneds`)

License: Apache-2.0. Attribution: `@staccoverflow`.

`programs/strategy-sneds/` is a standalone, native Solana (no-Anchor) Pipeline strategy crate modeling the `sneds.fun` / `freemoney.fun` feature set associated with the live mainnet Pinocchio program `2wC42SyLrdC5xSXsuUPzx6tPFaA8dTR7EPiAreeo7cbf` (confirmed executable on mainnet-beta). It implements exactly the five `pipeline-strategy-interface` instructions and is exact-in only.

## Reference Metadata

| Reference | Address / Value |
|---|---|
| sneds.fun site | `https://sneds.fun` |
| freemoney.fun site | `https://freemoney.fun` |
| Mainnet Pinocchio program | `2wC42SyLrdC5xSXsuUPzx6tPFaA8dTR7EPiAreeo7cbf` |
| Pipeline router program | `PiPEf4fFBpYXCtgfiWgVWzZNXnq2wZ7bnXidJCTwf34` |
| Orca Whirlpool program reference | `whirLbMiicVdio4qvUfM5KAg6Ct8VwpYzGff3uctyCc` |
| STACC fee recipient | `331nEBz4i3XjyaUHVyHnpw9xBoW7D6P1qMPnUPd76Mth` |
| STACC rake | `STACC_RAKE_BPS = 10` (0.10%, floor rounded) |
| Market state magic / seed | `SNEDSMK1` / `["sneds-market", sha256(borsh(SnedsInitParams))]` |
| Audits | `0` (unaudited) |

## Core Models & Safety Invariants

1. **N*N class composer (`nxn_class_composer`):**
   - `ClassComposer` holds `class_count` in `2..=8` and an N x N matrix of weights in basis points. Every row must sum to exactly `10_000`, with each entry at most `10_000`.
   - `nxn_class_composer` routes an amount from the input class across all N classes using the selected matrix row. Each allocation is `floor(amount * weight / 10_000)` and the remainder goes to the last non-zero weight, so allocations always sum to `amount` exactly.
   - Quotes require `matrix[input_class][output_class] > 0` or fail with `InvalidClassRoute` (`8207`). Swap state accumulates per-class totals in `class_routed_totals`.
2. **5-knob PDA cascade (`K1..K5`):**
   - Bounds are `K1 <= 2500`, `K2 <= 2000`, `K3 <= 1500`, `K4 <= 1000`, `K5 <= 500` bps, and the sum of all five knobs is capped at `MAX_CASCADE_BPS = 5000`.
   - `derive_knob_cascade` chains five program-derived addresses from the market state using seeds `["sneds-knob", "K1".."K5", previous_pda, knob_u16_le]`, so every knob changes its own and all subsequent cascade addresses.
   - Out-of-bounds knobs fail validation (`InvalidKnobConfig`, `8209`). `pipeline_resolve_accounts` returns the five cascade PDAs as read-only accounts; quote and swap validate them when supplied.
3. **Tag 12 `AssertMinEv` hard floor:**
   - Wire entry is `[12, 8, min_ev_u64_le]`.
   - `assert_min_ev(expected_out, min_ev)` reverts with `MinEvNotMet` (`8211`) whenever `expected_out < min_ev`. The check runs inside the shared `quote_sneds` path used by both quote and swap.
4. **Tag 13 recursive referral tree split:**
   - Wire entry is `[13, 0]`. Node 0 is the root with `parent = None`; every later node references an earlier parent index, with at most `16` nodes and depth at most `8`. Child shares of any parent sum to at most `10_000` bps.
   - The split is recursive: allocations flow from the root pool to children by `share_bps`, and each node keeps the residual after its children. Payouts plus dust conserve the fee exactly: `sum(payouts) + dust == fee`.
   - A root share below 100%, an empty tree, or any unreferred residual becomes `dust` sent to `STACC_FEE_RECIPIENT` (`331nEBz4i3XjyaUHVyHnpw9xBoW7D6P1qMPnUPd76Mth`). Without Tag 13, the full rake is treated as unreferred and defaults to that recipient.
5. **Tag 15 zero-oracle Whirlpool `sqrt_price_x64` sanity band:**
   - Wire entry is `[15, 16, sqrt_price_x64_u128_le]`.
   - `check_whirlpool_sqrt_price_band` enforces Orca global bounds `[4_295_048_016, 79_226_673_515_401_279_992_447_579_055]` and a configured multiplicative sanity band around `sqrt_price_reference_x64` (`band <= 5000` bps). Out-of-range values fail `SqrtPriceOutOfBounds` (`8213`) or `SqrtPriceOutsideBand` (`8214`).
   - No oracle account or live pool read is required. The check is deterministic and zero-oracle.
6. **Explicit transparent stacc protocol rake:**
   - `STACC_FEE_RECIPIENT = 331nEBz4i3XjyaUHVyHnpw9xBoW7D6P1qMPnUPd76Mth`.
   - `STACC_RAKE_BPS = 10` (0.10%). `split_stacc_rake(gross)` returns `(net_out, rake)` with floor rounding so dust stays with the trader.
   - The rake is deducted inside both `pipeline_quote` and `pipeline_swap` through `quote_sneds`, conserving `net_out + rake == amount_in`. `amount_out` equals the class composition total of `net_out`, and Tag 13 splits the `rake`.
   - The same recipient, rate, deduction points, and conservation equation are disclosed in `programs/strategy-sneds/metadata.json`.

### Extra TLV Wire Format

`TradeRequest.extra` is a sequence of `[tag, length, payload...]` entries. Duplicate tags, unknown tags, truncated entries, and wrong payload lengths are rejected with `InvalidExtra` (`8210`).

| Tag | Name | Length | Payload |
|---|---|---|---|
| `12` | `AssertMinEv` | `8` | `min_ev` as little-endian `u64` |
| `13` | `ReferralTree` | `0` | Enables the configured recursive referral tree |
| `15` | `SqrtPriceBand` | `16` | Observed `sqrt_price_x64` as little-endian `u128` |

## Pipeline Interface Compliance

- **`pipeline_init_market`:** Decodes Borsh `SnedsInitParams` from the raw argument bytes, validates mints, vaults, mint classes, class composer, knob bounds, sqrt reference band, and referral tree, checks the derived market PDA and Pipeline market signer, then writes `SnedsMarketState`.
- **`pipeline_market_info`:** Returns `MarketInfo { mints, vaults, supports_exact_out: false }` with fee mint index `0` via `encode_market_info`.
- **`pipeline_resolve_accounts`:** Returns `[output_vault (writable), sneds_program_id, K1..K5 cascade PDAs]` with `complete: true`.
- **`pipeline_quote`:** Read-only. Parses tags, validates the class route, checks Tag 15, applies rake and class composer, checks Tag 12, and computes the Tag 13 split through the shared `quote_sneds`.
- **`pipeline_swap`:** Checks the router market signer, optionally validates supplied K1..K5 cascade accounts, credits input with `pipeline_strategy_interface::credited_input`, calls the same `quote_sneds`, enforces `min_amount_out`, updates swap, rake, referral, and class-flow accounting, and writes the market state.

Error codes occupy `8200..=8220`. Production code contains zero `.unwrap()` calls.

## Registration

1. Deploy `programs/strategy-sneds` and register with Pipeline `register_strategy`.
2. Host `programs/strategy-sneds/metadata.json` (`fee_mint` index `0`, `audits: 0`, and the `stacc_rake` disclosure).
3. Call `create_market` with Borsh-encoded `SnedsInitParams` and `init_fee_account` for both market mints.

## Honest Status & Limitations

- **Audits:** `0` (unaudited).
- **Test scope:** Host unit tests only (`cargo test --manifest-path programs/strategy-sneds/Cargo.toml`: 10 passed, 0 failed, 0 warnings). No `cargo build-sbf` build, LiteSVM router integration test, or live mainnet transaction was executed inside this crate.
- **Swap handler scope:** The handler validates signer and cascade accounts, credits input, applies the shared quote model, and updates accounting state. Live SPL/Token-2022 vault transfer CPIs, live Whirlpool swaps, and on-chain account settlement remain separate wiring steps before production deployment.
- **Pricing model scope:** This crate models a 1:1 net flow with the explicit 10 bps rake (`amount_out = amount_in - rake`) and conserved N*N class flow allocation. It does not model AMM price impact or constant-product reserves.
- **Tag 15 scope:** The sanity band check validates the observed `sqrt_price_x64` carried in instruction extra data against the configured reference band and Orca global bounds. It does not read a live Whirlpool account or oracle.
- **Reference program scope:** `2wC42SyLrdC5xSXsuUPzx6tPFaA8dTR7EPiAreeo7cbf` is modeled as live mainnet Pinocchio reference metadata. This crate does not CPI into that program and makes no claim of live integration beyond the host-tested strategy logic.
