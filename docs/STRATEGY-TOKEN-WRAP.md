# Token-Wrap++ / OnlyKings / Brickr / SOLs4Rent Strategy (`strategy-token-wrap`)

License: Apache-2.0. Attribution: `@staccoverflow`.

`programs/strategy-token-wrap/` is a standalone, native Solana (no-Anchor) Pipeline strategy unifying four composable wrapper and atomic execution primitives behind the 5-instruction `pipeline-strategy-interface` (`INIT_MARKET`, `MARKET_INFO`, `RESOLVE_ACCOUNTS`, `QUOTE`, `SWAP`).

## Verified Program & Repository References

| Adapter Mode (`WrapAdapterKind`) | Reference | Address / Value |
|---|---|---|
| `TokenWrapPlusPlus` | SPL Token Wrap (`token-wrap++` / `we-all-eat-wrap`) | `TwRapQCDhWkZRrDaHfZGuHxkZ91gHDRkyuzNqeU5MgR` |
| `TokenWrapPlusPlus` | Existing fork deployment (per `HOOK-WRAP-SPEC.md`) | `BDFzgK2BjLoZbV6SEewxQyf9eaXyvqKo4JPMsSybsmMs` |
| `TokenWrapPlusPlus` | Deflationary economics base PR | `https://github.com/solana-program/token-wrap/pull/694` |
| `OnlyKingsIsotope` | `isotope-launch` program (`OnlyKingsDotFun`) | `LNCHrLBqZpUmvvB7Nn5VZbdD5mW9WVWdU1Hs2k9bKqm` |
| `OnlyKingsIsotope` | `isotope-ve` program (`OnlyKingsDotFun`) | `VEEgcPaDDxbc3WBCTfkMLUxrhUzaiofJxw3Gh2RjFFT` |
| `Brickr` | Composable tranche wrapper | Uses `TOKEN_WRAP_FORK_ID` placeholder target (no dedicated mainnet ID yet) |
| `Sols4RentFloat` | Fixed 1% developer recipient (`rent-float`) | `WzMaL78srutrF6CsxEkWuhMaDF5HZA6jNRaEPengqpb` |

## Modes & Mathematical Invariants

1. **`TokenWrapPlusPlus` (`token-wrap++` / `we-all-eat-wrap`):**
   - Unlocks Token-2022 transfer-fee and transfer-hook mints for plain-SPL routers via 1:1-to-appreciating PR #694 escrow/supply shares.
   - `Wrap` (`0 -> 1`): deducts Token-2022 transfer fee (`ceil_bps`) and wrap fee (`ceil_bps`), then mints `floor(priced_in * wrapped_supply / escrow_reserve)` (1:1 when empty, gated by `min_initial_wrap`).
   - `Unwrap` (`1 -> 0`): deducts `unwrap_fee_bps` (`ceil_bps`), then releases `floor(redeem_tokens * escrow_reserve / wrapped_supply)`.
   - Rounding strictly favors remaining holders, so `escrow_reserve / wrapped_supply` is non-decreasing across wraps, unwraps, and burns.
   - `hail_mary_pda(hook_program_id, amount)` derives `PDA(["hail-mary", amount_u64_le])` matching `we-all-eat-wrap/docs/HOOK-WRAP-SPEC.md`. When `hook_wrapped` is true, `pipeline_resolve_accounts` appends this PDA for exact-amount commitments.
2. **`OnlyKingsIsotope` (`OnlyKingsDotFun`):**
   - `split_isotope_graduation(quote_total)` conserves the 3-way graduation split: `pair_quote = floor(q/3)`, `pair_protocol = floor(q/3)`, `join_multipool = q - 2 * floor(q/3)`.
   - `collection_fee_ppm(normal_fee_bps, divisor, rebalances_pool)` returns `max(1 ppm, floor(normal_ppm / divisor))` for balance-restoring swaps and full `normal_ppm` off-balance (`divisor in 1..=10_000`).
   - `creator_referrer: [u8; 32]` aligns with `programs/pipeline/src/referral.rs`.
3. **`Brickr`:**
   - Reuses the exact holder-protective PR #694 share pricing and `MAX_WRAP_FEE_BPS = 500` fee cap for composable wrapped tranche markets.
4. **`Sols4RentFloat` (`rent-float` 99%/1% atomic execution market):**
   - Exact `RentFloatQuote::new(principal, premium)`: requires `principal > 0`, `premium > 0`, and `premium % 100 == 0`. Splits `developer_premium = premium / 100` (1% to `WzMaL78srutrF6CsxEkWuhMaDF5HZA6jNRaEPengqpb`) and `source_premium = premium - developer_premium` (99% returned in kind to source owner).
   - `validate_rent_float_source` enforces distinct account aliases (`AccountAlias`, `7914`) and `source_lamports >= rent_floor` and `>= principal` (`SourceNotRentExempt`, `7913`).
   - `quote_rent_float` rounds `ceil_bps(net_in, rent_premium_bps)` up to the next multiple of `100` units so every split is exact with zero rounding dust.

## Safety & PDA Layout

- Zero `.unwrap()` in production code; all math uses checked `u128` intermediates (`ArithmeticOverflow`, `7911`).
- Market state PDA derives from `["token-wrap-market", sha256(borsh(TokenWrapInitParams))]` with magic `TWRPPPL1`.
- Fee caps: `wrap_fee_bps <= 500`, `unwrap_fee_bps <= 500`, `rent_premium_bps <= 500`, `t22_transfer_fee_bps < 10_000`.
- `supports_exact_out = false`. Error codes: `7900..=7915`.

## Registration

1. Build and deploy `programs/strategy-token-wrap` with the upgradeable loader.
2. Call Pipeline `register_strategy` pointing `metadata_uri` to `programs/strategy-token-wrap/metadata.json`.
3. Call `create_market` with Borsh-encoded `TokenWrapInitParams` and `init_fee_account` for both mints (`fee_mint` index `0`).

## Honest Status & Limitations

- **Audits:** `0` (unaudited).
- **Test scope:** Host unit tests only (`cargo test --manifest-path programs/strategy-token-wrap/Cargo.toml`: 6 passed, 0 failed, 0 warnings). No `cargo build-sbf` compilation or LiteSVM router CPI integration run has been executed.
- **Swap handler scope:** Validates signer, credits input via `credited_input`, computes the shared `quote_token_wrap` transition, and updates accounting state. Live CPI invocations to `token-wrap`, `isotope-launch`/`isotope-ve`, `rent-float`, and SPL/Token-2022 vaults remain to be wired before production deployment.
- **`we-all-eat-wrap` `hail-mary` routing caveat:** On hook-wrapped mints, exact-in swaps whose wrapped amount is computed dynamically on-chain fail in Token-2022 if pool state shifts between quote and execution; routers must fix the wrapped leg amount (exact-in sells, exact-out buys) when wiring live CPIs.
