# Captain Hook Strategy (`strategy-captain-hook`)

License: Apache-2.0. Attribution: `@staccoverflow`.

`programs/strategy-captain-hook/` is a standalone, native Solana (no Anchor) Pipeline strategy for Captain Hook (`captainhook.fun` / `plague`). It implements the exact five `pipeline-strategy-interface` instructions, uses checked `u128` arithmetic, and has no unwrap panics in production paths.

## Verified References

| Reference | Address / URL |
|---|---|
| Live Pinocchio TransferHook program | `VwcGiFProGtfYLKsDpJuxZoYMFZpuZ1XT6MGmBd9AwU` |
| XEEu/THOOOK Token-2022 mint | `XEEu6i2pqjsZn63spYuyDCd5yizaE1pJ7iPbNPW1oMo` |
| Whirlpool reference | `9zST8JLNeJXH518mDmAQRiKfYtoG8AymytyoEK8pkdfa` |
| Site | `https://captainhook.fun` |
| Alias | `plague` |
| Market state magic / seed | `CAPTHOOK` / `["captain-hook-market", sha256(borsh(CaptainHookInitParams))]` |

Market mints are ordered `[quote_mint, token_mint]`, where `token_mint` is pinned to the XEEu/THOOOK mint and the TransferHook plus Whirlpool references are pinned in `CaptainHookInitParams::validate`. `fee_mint` is index `0` (quote mint), returned via `encode_market_info(&info, Some(0))`. `supports_exact_out = false`.

## Core Mechanics and Safety Invariants

- **Holder-gate policy (`check_holder_gate`):** every trade checks the trader's pre-existing THOOOK balance against `holder_gate_min_balance`. Buys read the trader output token account; sells reconstruct the pre-existing balance from the trader input account plus the sent amount. Quotes can supply an explicit balance override in `TradeRequest.extra` (`[0, balance_le_u64]`). Below threshold fails closed with `HolderGateDenied` (`7910`).
- **Hook-aware buy and sell quoting (`quote_swap_net`, `quote_trade`, `quote_buy`, `quote_sell`):** constant-product reserves quote gross output, then the hook tax is applied with ceiling basis points against the trader:
  - Buy `(0 -> 1)`: gross THOOOK out is reduced by `ceil_bps(gross, hook_buy_tax_bps)`; the net amount is returned in `QuoteResult.amount_out`. The vault loses the gross amount.
  - Sell `(1 -> 0)`: gross THOOOK input is reduced by `ceil_bps(gross, hook_sell_tax_bps)` before pricing; `QuoteResult.amount_in` reports the net kept by the vault. Quote output has no hook tax.
  - `pipeline_swap` measures actual input vault delta through `credited_input` and calls the same `quote_swap_net` path, so quote and swap agree.
- **English hook auctions (`place_hook_bid`, `start_hook_auction`, `settle_hook_auction`):**
  - Opening bid must meet `auction_reserve_price`.
  - Each later bid must reach `highest_bid + max(ceil_bps(highest_bid, min_bid_increment_bps), 1)`, otherwise `BidBelowMinIncrement` (`7913`).
  - A bid landing with remaining time `<= extend_window_secs` extends `end_ts` by `extend_secs` (anti-snipe clock extension).
  - Bids at or after `end_ts` fail with `AuctionEnded`; settlement requires `now_ts >= end_ts`.
  - On-chain auction actions read the Solana Clock sysvar (`SysvarC1ock11111111111111111111111111111111`) and fail closed with `MissingClockSysvar` (`7919`) if it is absent.
- **State account:** tracks current reserves, quote volume, cumulative THOOOK hook tax, swap count, and the single live `HookAuction` record.

## Instructions and Extra Actions

The five standard instructions are `pipeline_init_market`, `pipeline_market_info`, `pipeline_resolve_accounts`, `pipeline_quote`, and `pipeline_swap`. `pipeline_resolve_accounts` returns `[output_vault (writable), transfer_hook_program (readonly), whirlpool (readonly), clock_sysvar (readonly)]` with `complete: true`.

`TradeRequest.extra` action tags:

| Tag layout | Meaning |
|---|---|
| empty or `[0]` | Token trade |
| `[0, balance_le_u64]` | Token trade with pre-existing holder balance override |
| `[1, bid_le_u64]` | Place English hook auction bid |
| `[2]` | Settle ended auction |
| `[3, borsh(StartAuctionArgs)]` | Start a new English hook auction |

## Registration

1. Build and deploy `programs/strategy-captain-hook` and register it with Pipeline `register_strategy`.
2. Host `programs/strategy-captain-hook/metadata.json`.
3. Call `create_market` with Borsh-encoded `CaptainHookInitParams` and initialize fee accounts for mints `0` and `1`.
4. Fund the quote and token vaults and sync the initial reserves in the market state.

## Honest Status and Limitations

- **Audits:** 0 (unaudited).
- **Test scope:** Host unit tests only. `cargo test --manifest-path programs/strategy-captain-hook/Cargo.toml` passes 9 tests with 0 warnings. No `cargo build-sbf` build, LiteSVM router run, or live mainnet execution was performed.
- **Swap transfer CPIs:** `pipeline_swap` validates the market signer, measures the input vault balance, applies hook-aware net quoting, enforces slippage and holder gating, and updates accounting state. Live SPL Token and Token-2022 vault transfer CPIs and TransferHook execution remain to be wired before production deployment.
- **Auction escrow CPIs:** The English auction state machine, clock extension, minimum increment checks, and settlement transitions are implemented and tested on host. Bid escrow transfers and seller settlement payouts are not yet wired.
- **Program identity:** No strategy program ID has been deployed for this crate.
