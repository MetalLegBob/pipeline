# SQUARE x r-freestacc x FOMO Capital Tower x HoloSol Strategy (`strategy-square`)

License: Apache-2.0. Attribution: `@staccoverflow` (`staccDOTsol`). Status: host-tested prototype, audits: 0, unaudited.

`programs/strategy-square/` is a standalone, native Solana (no-Anchor) Pipeline strategy unifying five flagship primitives behind the exact five-instruction `pipeline-strategy-interface` (`pipeline_init_market`, `pipeline_market_info`, `pipeline_resolve_accounts`, `pipeline_quote`, `pipeline_swap`).

## Reference Metadata

| Reference | Value / Status |
|---|---|
| `r-freestacc` quote mint | `pSYRpDqr847kB2nD5ZhjcPsHLV2ZpUxweXm1MwiSTcc` (verified) |
| Sanctum stake pool program | `SP12tWFxD9oJsVWNavTTBZvMbA6gkAmxtVgxdqvyvhY` (verified) |
| `$SQUARE` program ID | `UNVERIFIED_SPEC_PLACEHOLDER_NO_MAINNET_SQUARE_ID` (no mainnet program ID fabricated) |
| `fomox402` / FOMO Capital Tower program ID | `UNVERIFIED_SPEC_PLACEHOLDER_NO_MAINNET_FOMOX402_ID` (no mainnet program ID fabricated) |
| HoloSol LP snapshot verifier | Spec model, no mainnet program ID claimed |
| Market state magic / seed | `SQUAREM1` / `["strategy-square-market", sha256(borsh(SquareInitParams))]` |
| Strategy program ID | Not yet deployed as a Pipeline strategy |

The `$SQUARE` and `fomox402` symbols above are deliberately explicit spec placeholders, not fabricated base58 program IDs. Only the `r-freestacc` mint and Sanctum stake pool program are pinned as verified mainnet references.

## 1. `$SQUARE` Quadratic / Anti-Cabal Token-2022 Transfer-Tax / Floor Model

- **Fast ratchet:** `fast_fee_bps(n) = min(10_000, 10 * n^2)` for the market's `n`-th counted transfer in the current slot, with the first `2` free. Above the dust threshold the count is global across actors.
- **Slow ratchet:** `slow_fee_bps(m) = min(10_000, 2 * m^2)` for an actor's `m`-th counted reference in the current `slow_window_slots` window, with the first `6` free.
- **Anti-cabal rule:** the larger of the fast and slow rates wins (`quadratic_max_bps`). Bystanders in busy slots are protected by dust immunity and free tiers.
- **Dust immunity:** only transfers with `amount * 1_000_000 >= total_supply * 100` (`0.01%` of supply) advance the global fast counter.
- **Birth-slot exemption:** transfers in `birth_slot` neither count nor pay the quadratic ratchet, matching the `$SQUARE` plumbing exemption.
- **Token-2022 transfer tax:** separately configured `t22_transfer_fee_bps` rounds up with `ceil_bps`, matching Token-2022 `TransferFee` rounding. The quadratic fee floors with `floor_bps`, matching the `$SQUARE` reference. Conservation holds: `net_amount + total_fee == amount`.
- **Floor price model:** `floor_price_quote_per_square` bounds both directions. Quote to SQUARE caps output at `swap_input / floor_price` so the implied price never falls below the floor. SQUARE to quote raises output to at least `net_square_in * floor_price` when pool quote reserve covers it, otherwise `InsufficientFloorLiquidity` (`8112`) is returned.

## 2. `r-freestacc` Sanctum LST Fair-Ordering Funding Hook

- Quote mint is pinned to `R_FREESTACC_MINT` (`pSYRpDqr847kB2nD5ZhjcPsHLV2ZpUxweXm1MwiSTcc`), and `sanctum_stake_pool_program` is pinned to `SP12tWFxD9oJsVWNavTTBZvMbA6gkAmxtVgxdqvyvhY` during parameter validation.
- Collected square tax is split into a funding pool (`funding_share_bps`) and treasury via floor rounding. Conservation: `to_quote + to_square + treasury == fee_amount`.
- Fair routing sends the funding pool to the underweight reserve side (smaller of quote or square reserve), or splits it 50/50 on a tie.
- Fair ordering: each funding event carries `(funding_epoch, actor)`. The order key is `sha256("strategy-square:fair-order:v1" || epoch_le8 || actor)`. Epochs must be non-decreasing and keys must strictly increase within the same epoch, rejecting replays and unordered insertions (`FairOrderViolation`, `8114`).

## 3. `fomox402` / FOMO Capital Tower Agent-Payable Last-Bidder-Wins Auction State

- Agent-payable bids require `bid_amount >= min_bid`, a fresh non-zero `payment_ref` (replay rejected), `now_ts < end_ts`, and an outbid of the current leader by `bid_increment_bps` (with a strict greater-than check even when the rounded increment is zero).
- The first bid in a round starts `end_ts = now_ts + start_secs`. A record bid arriving with less than `window_secs` remaining extends `end_ts` to at least `now_ts + extend_secs` and never shortens the existing deadline.
- Agent bounty is `floor(bid_amount * agent_bounty_bps / 10_000)` when an agent is supplied; the rest enters the round pot. Conservation: `agent_bounty + pot_contribution == accepted_bid`.
- `settle_auction` pays the full pot to the last leader only after `end_ts`, and rejects early or repeated settlement.
- In `pipeline_swap` / `pipeline_quote`, an optional `auction_bid` in `SquareTradeExtra` is accepted only on the quote-input direction (`0 -> 1`) and is deducted from the quote input before pricing while the strategy keeps the full input.

## 4. HoloSol Versioned Merkle-Root LP Contribution Snapshot Verifier

- Leaf layout: `{ version, account, contribution, locked_until_slot, nonce }`.
- Leaf hash: `sha256("holosol-lp-contribution-v1" || 0x00 || version_le4 || account || contribution_le8 || locked_until_slot_le8 || nonce_le8)`.
- Parent hash: `sha256(0x01 || left || right)` with index-ordered proof verification (left/right selected by leaf index bits).
- Verification requires a configured snapshot (`version > 0`, non-zero root), exact version equality, non-zero account and contribution not exceeding `total_contribution`, and a valid proof.
- Lock eligibility: `locked_until_slot > current_slot` yields zero eligible contribution; otherwise the verified contribution is eligible. Verified contributions are tracked in market state.

## 5. Explicit Transparent stacc Protocol Rake

- Recipient: `STACC_FEE_RECIPIENT = 331nEBz4i3XjyaUHVyHnpw9xBoW7D6P1qMPnUPd76Mth`.
- Rate: `STACC_RAKE_BPS = 10` (`0.10%`).
- Deduction: `split_stacc_rake` floors the rake and is called inside the shared transition used by BOTH `pipeline_quote` and `pipeline_swap`. It is not hidden in a separate path.
- Conservation: `net_out + rake == amount_in`, where `amount_in` is the pre-rake amount entering the rake split (the after-tax output or gross quote output). Rounding dust stays with the trader.
- The rake is disclosed in `programs/strategy-square/metadata.json` under `stacc_rake` with `bps: 10`, recipient, mode, and invariant.

## Interface and Accounts

- `pipeline_init_market` creates the PDA market state from `SquareInitParams` and validates all pinned references and bounds.
- `pipeline_market_info` returns mints `[quote_mint, square_mint]`, vaults `[quote_vault, square_vault]`, `supports_exact_out = false`, and fee mint index `0` (`r-freestacc`).
- `pipeline_resolve_accounts` returns the output vault (writable) with `complete: true`.
- `pipeline_quote` and `pipeline_swap` call the same `apply_swap` transition (quote runs on a clone), so quotes and swaps agree, both deduct the rake, and both update reserves, ratchets, funding accounting, auction state, and LP verification tracking.
- Protocol errors use custom codes `8100..=8125`.

## Registration

1. Build and deploy `programs/strategy-square` with the upgradeable loader.
2. Register via Pipeline `register_strategy` with `metadata_uri` pointing to a hosted copy of `programs/strategy-square/metadata.json`.
3. Call `create_market` with Borsh-encoded `SquareInitParams` and `init_fee_account` for both the `r-freestacc` quote mint and the paired SQUARE mint.
4. Seed both vaults before trading; empty-pool quotes and swaps are refused (`EmptyPool`, `8108`).

## Honest Status and Limitations

- **Audits:** `0` (unaudited).
- **Test scope:** Host unit tests only (`cargo test --manifest-path programs/strategy-square/Cargo.toml`). No `cargo build-sbf` build, LiteSVM end-to-end test, or mainnet deployment was run.
- **Swap handler scope:** Validates signer, magic, credited input, computes the shared quote/swap transition, updates accounting state, and stores state. Live SPL/Token-2022 transfer CPIs, Sanctum stake pool funding CPIs, and fee-recipient token transfers remain wiring work before production deployment.
- **Unverified integrations:** `$SQUARE` and `fomox402` / FOMO Capital Tower have no verified mainnet program IDs here and are marked as spec placeholders. The HoloSol snapshot verifier is a versioned Merkle model; no claim is made that a deployed HoloSol program uses this exact layout.
- **Input vault measurement:** `pipeline_swap` uses `credited_input(trade.amount, 0, amount_sent)` consistent with sibling strategy prototypes; the Token-2022 transfer fee is modeled inside the strategy tax math rather than read from live vault balance deltas.
