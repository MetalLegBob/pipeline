# Strategy Ladder Launch (`strategy-ladder-launch`)

License: Apache-2.0. Attribution: `@staccoverflow`.

`programs/strategy-ladder-launch/` is a standalone, native Solana (no Anchor) Pipeline strategy crate that unifies four additional verified Solana mainnet deployments behind the exact 5 instruction `pipeline-strategy-interface`. It is a host-tested prototype, not a deployed or audited production adapter.

## Verified Mainnet Deployments

| Adapter | Mainnet address | Model |
|---|---|---|
| `ladder-launch` | `5aeHmtp3DeEmvrSQr48JEhnhsjHi8Ahg9FLZPsk1Q7po` | Free-seat Orca Whirlpool ladder with conserved tranche splitting |
| `ngu-crank` | `8zsAWAkwFycqFt4Zz1cTHWziprM7VHpZ1XVhUNrHQUXw` | Risk-capped Sanctum stake-pool burner crank |
| `we-all-eat` token-wrap fork | `4mEQkdKdjZS7q4963gduWRVqtKhkqpWuAr6oh2GUeB35` | Deflationary escrow/supply share wrapper |
| `art-launch` | `6T2rjZXJRE15kUpavwJRCnFSmTsmeJJuWR29gBvG9FPY` | Fixed-price primary mint with royalty split and edition cap |

Pinned reference programs: Orca Whirlpools `whirLbMiicVdio4qvUfM5KAg6Ct8VwpYzGff3uctyCc`, Sanctum stake pools `SP12tWFxD9oJsVWNavTTBZvMbA6gkAmxtVgxdqvyvhY`.

## Exact 5 Instruction Interface

`src/lib.rs` dispatches every `pipeline-strategy-interface` discriminator:

1. `pipeline_init_market`: validates `StrategyInitParams`, derives the market PDA from `["ladder-market", sha256(borsh(params))]`, verifies the router market signer, and initializes the Borsh `StrategyMarketState` with magic `LDRLNCH1`.
2. `pipeline_market_info`: returns the two mints, two vaults, `supports_exact_out = false`, and fee mint index `0`.
3. `pipeline_resolve_accounts`: returns the output vault plus the adapter target program, plus Orca Whirlpool for `ladder-launch` or Sanctum stake pool for `ngu-crank`, with `complete = true`.
4. `pipeline_quote`: ExactIn only, returning `QuoteResult { amount_in, amount_out }` from the same `quote_strategy` function used by swaps.
5. `pipeline_swap`: verifies the router market signer, credits input via `credited_input`, applies the shared quote transition, and writes updated reserves, supplies, burn counters, fee totals, and swap count.

`no-entrypoint`, `custom-heap = []`, and `custom-panic = []` features are present. Production paths use checked `u128` intermediates and no raw unwrap calls. Error codes occupy `7500..=7516`.

## Conserved Free-Seat Ladder Tranche Math

`split_ladder_tranches(total, seat_count)` splits distributable input across `1..=32` free seats:

- `base = total / seat_count`
- every seat receives `base`, with activation cost `0`
- the final seat receives `base + (total % seat_count)`
- sum of tranches equals `total` exactly, verified before output

`quote_ladder` applies `ceil_bps` Token-2022 transfer fee and `ceil_bps` ladder fee, splits the remainder, and asserts tranche conservation in production. Buy mints ladder output against escrow; sell burns output and enforces supply and escrow bounds.

## Risk-Capped Burn-Rate Crank Math

`plan_ngu_burn(supply, requested, max_burn_rate_bps, absolute_cap)` enforces two independent caps:

- `rate_cap = floor(supply * max_burn_rate_bps / 10_000)`, with `max_burn_rate_bps <= 10_000`
- `burned = min(requested, rate_cap, absolute_cap, supply)`
- `burn_bps = floor(burned * 10_000 / supply) <= max_burn_rate_bps`
- `capped = burned < requested`

`quote_ngu_crank` prices pool-token/SOL trades against the post-burn effective supply using the Sanctum pool lamport/supply snapshot, applies `ceil_bps` entry and exit fees, decrements `pool_token_supply`, increments `total_burned`, and rejects unverified pool snapshots with `UnverifiedPoolRejected`.

## Wrap Share Pricing

`quote_we_all_eat_wrap` implements the `we-all-eat` token-wrap fork share pricing:

- deposit: deduct `ceil_bps` transfer fee and wrap fee, then mint `floor(priced_in * supply / escrow)`; first deposit mints 1:1 and enforces `min_initial_wrap`
- redeem: deduct `ceil_bps` unwrap fee, then release `floor(redeem_tokens * escrow / supply)`
- fees round up, outputs round down, share price never decreases on wrap or redeem, and burning supply raises backing per remaining share

## Art Launch Split

`quote_art_launch` deducts `ceil_bps` transfer fee, then deducts `ceil_bps` creator royalty and `ceil_bps` protocol fee so `fee_retained` and `dev_premium` are exact and conserved. Buys mint art at `art_price_num / art_price_den` under `edition_cap`; sells burn net art and pay out `gross_payment - royalty - protocol` within escrow bounds.

## Registration

1. Build with `cargo build-sbf --manifest-path programs/strategy-ladder-launch/Cargo.toml`.
2. Register the deployed program with Pipeline `register_strategy` and publish `programs/strategy-ladder-launch/metadata.json`.
3. Create markets with `pipeline_init_market` using `StrategyInitParams`; use `create_market` plus `init_fee_account` for both mints.
4. Verify `metadata.json` fields and market PDAs before executing any live transaction.

## Honest Status and Limitations

- **Audits:** 0 (unaudited).
- **Test scope:** Host unit tests only via `cargo test --manifest-path programs/strategy-ladder-launch/Cargo.toml` (5 passed, 0 failed, 0 warnings). No SBF binary build, LiteSVM router integration, or live mainnet acceptance run was executed here.
- **Snapshot model:** adapter parameters and pool snapshots live in `StrategyMarketState`; live Orca Whirlpool tick/account reads, live Sanctum StakePool account deserialization, and live Token-2022/SPL vault transfer CPIs must be wired before production mainnet use.
- **Not deployed:** `strategy-ladder-launch` is not yet deployed to devnet or mainnet as a registered Pipeline strategy program.
- **ExactOut:** unsupported and rejected with `ExactOutUnsupported` (`7505`).
