# Integrating Pipeline (desks, terminals, bots, indexers)

Integrate once and every Pipeline market, including ones created after you integrate, is discoverable, quotable, tradable and chartable with no per-market or per-strategy code.

Libraries:

| Library | Language | Purpose |
|---|---|---|
| `pipeline-client` | Rust | Addresses, instruction builders, account decoders |
| `pipeline-events` | Rust | Event decoding |
| `pipeline-quoter` | Rust | Embedded-VM quoting |
| `pipeline-cpi` | Rust (on-chain) | Swaps and routes from your own program ([`CPI-GUIDE.md`](CPI-GUIDE.md)) |
| `sdk/ts` | TypeScript | The same for TypeScript |

All are Apache-2.0, on crates.io (`cargo add pipeline-client`, and `cargo add pipeline-cpi` for on-chain programs) and npm (`npm install @pipeline-sol/sdk`). Router program: `PiPEf4fFBpYXCtgfiWgVWzZNXnq2wZ7bnXidJCTwf34`.

## 1. Discover strategies and markets

- **Accounts:** `getProgramAccounts` on the router, filtered by the 8-byte Anchor discriminator:
  - `Strategy`: `sha256("account:Strategy")[..8]`. Holds the program ID and metadata URL.
  - `Market`: `sha256("account:Market")[..8]`. Holds the strategy, market state, mints, vaults and exact-out support.

  Decoders: `pipeline_client::decode_strategy` / `decode_market`, or the TypeScript SDK.
- **Events:** subscribe to the router and decode `MarketCreated` and `StrategyRegistered` (section 4) to learn about new ones as they appear.
- **Metadata:** fetch the strategy's metadata URL for its name, image, links and market-creation form (see `docs/STRATEGY-GUIDE.md` section 7). Treat metadata as untrusted user content. In TypeScript, `fetchStrategyMetadata` fetches and validates it (https, IPFS and Arweave, with size and time limits).
- **Creating markets without per-strategy code:** metadata describes a strategy's setup as typed arguments plus account sources. `buildCreateMarketFromMetadata` turns it and the user's inputs into the router's `create_market`, so one generic form works for every strategy that publishes metadata.
- **Swaps and market creation only.** A strategy's other instructions (adding liquidity, claims and so on) are ordinary instructions on its own program, reached through the strategy's own front-end. Pipeline's SDK, metadata and hosted API don't describe or build them.

## 2. Quote

Three options, from fastest to simplest:

1. **`pipeline-quoter`, embedded.**
   - Load each strategy's program (from its ProgramData account) and keep the market's accounts updated from your stream.
   - `Quoter::quote` runs the strategy's real `pipeline_quote` in a sandboxed VM and applies Pipeline's fee, your integrator fee and Token-2022 transfer fees: about 10–20 µs for simple strategies.
   - `Quoter::simulate_swap` simulates the whole router swap for exact numbers with any token behaviour.
   - Reload a program when its ProgramData changes, since strategies can be upgraded.
2. **The Pipeline API's quote endpoint** ([`API.md`](API.md)), hosted on devnet at <https://pipeline-devnet.up.railway.app> and on mainnet at <https://api.pipelinesol.com>. It also serves market lists with trust flags and server-side filters (`/v1/markets?exclude=…`), trades, candles, trader history and a live stream.
3. **RPC simulation** of `pipeline_quote` (TypeScript SDK `quoteStrategy`): no infrastructure, 50–300 ms.

**Before quoting a new market, resolve its accounts** with `pipeline_resolve_accounts` (the quoter's `resolve_accounts`, or the SDK). This tells you which strategy-specific accounts to cache and to include in swaps.

**Keep the quoter's clock current** with `set_clock(slot, epoch, timestamp)`; the epoch decides which Token-2022 transfer fee applies.

**Pass the trader** if you know them. Some strategies price by trader, and anonymous quotes may differ from what the trader actually gets.

## 3. Build a swap

Use `pipeline_client::swap` (or the SDK) with:

- the trader, market state, the trader's input and output token accounts, the market's input vault (`Market::vaults`), both mints and their token programs;
- **strategy accounts**: the result of account resolution, then any transfer-hook accounts for the **output** mint;
- **input hook accounts**: the transfer-hook accounts for the **input** mint, if it has a hook;

  In Rust, `pipeline_client::hooks` resolves both: `swap_transfers_with_refund` lists the transfers a swap makes of each mint, and `resolve_all` reads the mint's hook's extra-account-meta list and resolves every entry for them (fixed addresses, PDAs seeded by the transfer's accounts, their data or the amount, and addresses read from data), asking you for each account it needs to read. Put the input mint's result in the input hook accounts (the router passes them to the strategy too) and add the output mint's to the strategy accounts with `hooks::merge`. A strategy that keeps less input than it is sent refunds the rest from its input vault, which is another hooked transfer of the input mint: an exact-out swap always does when `amount_in` leaves room for slippage, so pass an `InputRefund` with the vault's owner as authority and the amount the strategy won't keep (`amount_in` less the quote's input, without an input transfer fee). `swap_transfers` is the same without a refund. Fees and refunds of 0 are left out, because the router skips fees of 0; the payout is always listed, since a strategy may pay out even 0 and Token-2022 calls the hook for any amount. It reads the list as Token-2022 does (a test checks it against `spl-tlv-account-resolution`): a mint with no validation account, or nothing but lamports at its address, needs only the hook program, since Token-2022 then calls the hook with just the transfer's accounts; every entry is passed unsigned, as Token-2022 passes it to the hook (`spl-tlv-account-resolution` 0.11; earlier versions failed the transfer for a signer entry not already among the hook's accounts, whatever the client passed), and an entry whose address is already one of the hook's accounts (the transfer's, the validation account or an earlier entry) is writable only if it was there. No entry can read past byte 510 of an account other than the validation account, so you may fetch only the first `hooks::ACCOUNT_DATA_READ_LIMIT` (512) bytes of each. When an account the transaction creates is read (the trader's new output account, say), give the resolver `hooks::new_associated_token_account_data`, which lays it out as the associated token program will, Token-2022 extensions included. Resolving starts again after each account it asks for; pass one `hooks::PdaCache` to `resolve_all_cached` throughout so each PDA is derived only once. The extra-account-meta list is the token issuer's data, so the resolver treats it as untrusted: a list a transfer couldn't follow on chain (more than 15 PDA seeds, a seed over 32 bytes, reads past an account's end, more than 250 entries) is a `HookError`, never a panic. A swap that calls hooks needs more than the default compute (`wallet::set_compute_unit_limit`; simulate it to find how much, as the hosted API does), and with hooks on both mints may need the market's lookup table to fit.
- optionally, your integrator fee account (a token account in the input or the output mint) and fee rate.

Arguments:

| Mode | `amount_in` | `amount_out` |
|---|---|---|
| Exact-in | The amount sent to the strategy | Ignored |
| Exact-out (if the market supports it) | The most to send | The strategy-level output from the quote |

**`min_amount_out` is what the trader must keep in their output account.** Set it from the quote minus your slippage tolerance. The router enforces it independently of the strategy.

**Which side pays Pipeline's fee.** Each market has a fee mint: the one its strategy declares, or wrapped SOL if the market trades it, or none. When a trade's output is the fee mint (selling a token for SOL, for example), the router takes 0.25% of what arrives from the trader's output, and the trader keeps the rest; otherwise it takes 0.25% of the input. Pass the fee account for the side that pays: the Rust and TypeScript `swap` builders pick it from the default rule, and `FeeSide::of(market, output_mint)` (`feeSideOf`) gives it from the market's record, which you need for a market that declares a fee mint. The wrong side fails with `WrongFeeAccount`.

**Which side pays your fee.** You choose, by the account you pass. An account in the input mint is paid `ceil(net_sent × rate)` on top of the input; one in the output mint is paid `ceil(received × rate)` out of what the trader receives. To always earn SOL, pass your wrapped-SOL account on buys and on sells. It doesn't depend on the market's fee mint. An account in neither mint fails with `BadTokenAccount`, and it must exist before the swap. In a route your fee is charged once, at the first hop that trades your account's mint. Use an associated token account: its address fixes its mint, so nobody, including you, can move the fee to the other side after the trader has signed.

The router reads the mint once, when its instruction starts. If other code in the transaction changes the account after that, the swap or route fails.

**What the trader pays:** the input pays `amount_in` plus the fees taken in it. The most a swap can cost in the input token is `wallet::max_input_spend_sides(amount_in, integrator_fee_bps, pipeline_side, integrator_side)`, and `wallet::amount_for_input_budget` gives the most to send within a budget (`maxInputSpend` and `amountForInputBudget` in the SDK). `fees::max_total_spend` and `fees::amount_for_budget` are the same with both fees on the input. For an exact-out trade, ask the strategy for enough that the trader still keeps the amount they want after the fees in the output (`wallet::received_for_kept`; the quoter does this).

**Selling a whole balance:** pass the balance to `amount_for_input_budget` as the budget. With both fees in the output (a market whose fee mint is SOL, sold for SOL, with your wrapped-SOL account) `amount_in` is the whole balance. If Pipeline's fee is on the input, 0.25% must be left for it.

**Multi-hop:** use the router's `route` instruction (up to 4 hops, exact-in). Each hop pays 0.25%, spends exactly what the previous hop left the trader, and never touches intermediate tokens the trader already held. Put the trader's end-to-end minimum on the route. Routes with three or four hops usually need the markets' lookup tables to fit in a transaction. Chaining single `swap` instructions still works: give every hop its own minimum and size each later hop from the previous hop's minimum with `amount_for_budget`.

**Lookup tables:** a market may have one address lookup table recorded in the router (`["lookup", market]`), holding every account the router needs for that market. Use it to build v0 transactions. Anyone can create and record one: `create_market_lookup_table` (Rust) and `createMarketLookupTable` (SDK) return the transactions that create the table, fill it, freeze it and record it, so send them after creating a market. The hosted API switches to a v0 transaction with the recorded table when a swap doesn't fit in a legacy one.

**Before the first swap that pays Pipeline's fee in a mint,** that market's fee account for the mint must exist. Add `init_fee_account` (idempotent) to the transaction if needed.

**Native SOL:** wrap into a WSOL token account before the swap and close it after, as usual.

## 4. Index trades and build charts

Every swap emits one `SwapEvent` as a router self-CPI, so it is not lost to log truncation.

- **Find it:** the event appears in the transaction's inner instructions, as an instruction to the router whose data starts with Anchor's event tag. Decode it with `pipeline_events::decode`.
- **Fields:** market, strategy, trader, input and output mints, mode, `net_sent` (input the swap was charged for, excluding fees), `received` (output that arrived), `pipeline_fee` and `fee_mint` (the mint it was taken in), the integrator account, `integrator_fee` and `integrator_fee_mint` (the mint that was taken in), slot and timestamp. The trader kept `received` less each fee whose mint is the output mint (`SwapEvent::kept`). A `route` emits one event per hop.
- **Older layouts:** `fee_mint` and then `integrator_fee_mint` were each added at the event's end; before that, the fee was in the input mint. `pipeline_events::decode` and the SDK's `decodeEvent` read all three layouts. If you decode events yourself, accept each length: a decoder that expects exactly one will miss every swap in the others.
- **Price** is `received / net_sent` in the mints' units. Adjust for decimals; Token-2022 transfer fees are already reflected in both numbers.
- **Volume** is `net_sent` in the input mint.
- **`integrator`** is whatever account the trader passed. A non-zero `integrator_fee` means that amount was transferred to it; the field alone proves nothing about who built the trade.
- **When the numbers can differ from what moved:** `net_sent` is what the swap is charged for: the trader's net spend, or what the market's input vault kept if that is more (at most `amount_in`). `received` is what arrived in the trader's output account, so an input mint's transfer hook that tops up that account during the swap inflates it. Both are measured on-chain and can't be faked by the strategy, but a token issuer's hook can move them; treat prices from tokens with hooks accordingly.

The same decoder handles `MarketCreated`, `StrategyRegistered`, `MetadataUpdated`, `FeesSwept` and `ConfigChanged`. Trades made by calling a strategy directly, bypassing Pipeline, do not produce Pipeline events.

## 5. What to show users

Pipeline does not vet strategies, so it's up to front ends what to show and filter. Show
neutral facts and no judgements. The TypeScript SDK collects them for you:

```ts
const market = await inspectMarket(rpc, marketAddress, { cluster: 'mainnet' });
market.flags;          // ['upgradeable', 'verified-build', 'token-2022', 'transfer-fee', …]
const shown = filterMarkets(markets, { exclude: ['permanent-delegate', 'freeze-authority'] });
```

| Facts | Helper | Examples of flags |
|---|---|---|
| The strategy program: upgradeable or frozen, upgrade authority, last deploy, code hash | `inspectProgram` | `upgradeable`, `frozen` |
| Verified build: OtterSec's record matches the deployed code (mainnet only) | `fetchVerifiedBuild` | `verified-build`, `unverified-build` |
| The strategy's metadata: present, reachable, valid; whether its linked conformance report is for the deployed code | `inspectStrategy` | `metadata-missing`, `metadata-invalid`, `conformance-report`, `conformance-stale` |
| Each mint: authorities and Token-2022 extensions | `inspectMint` | `mint-authority`, `freeze-authority`, `transfer-hook`, `transfer-fee`, `permanent-delegate`, `non-transferable`, `default-frozen`, `pausable` |
| Hosted checks: the latest `pipeline-check` run against the strategy's current code | The hosted API's `checks` on each market, and `/v1/markets/{market}/checks` for the report | `checks-passed`, `checks-failed`, `checks-pending` |

A market's flags are its strategy's flags plus every mint's; the hosted API adds exactly one
`checks-*` flag. The full list, with exact meanings, is `FLAGS` and `FLAG_DESCRIPTIONS` in
the SDK.

**Hosted checks.** The hosted API runs `pipeline-check` on every market: about 30 seconds after
it is created, as soon as its strategy is upgraded, and every 15 minutes. `checks-passed` means the
latest run against the strategy's current code had no Fail (warnings, such as a closed market
refusing quotes, are allowed); `checks-failed` that it had at least one; `checks-pending` that
no run has completed for the current code yet. A pass never carries over to new code: an
upgrade makes the market pending at once. Filter with `/v1/markets?require=checks-passed`.

**Conformance reports.** A strategy can publish its own `pipeline-check` report and link it
from its metadata (`conformance`). The SDK and the hosted API fetch it (1 MiB at most, checked
against `conformance.sha256` when given) and compare its `strategy.program_id` and
`strategy.executable_sha256` with the deployed program: `conformance-report` when they match,
`conformance-stale` when the report is for other code (after an upgrade, say). A report that
can't be fetched or read sets neither, and `conformance.reason` says why. Also worth showing: liquidity
(vault balances), market age and volume.

`inspectProgram` downloads the program's code to hash it (up to a few MB); cache results per
program and pass `hashExecutable: false` when you only need the upgrade status.

## 6. Limits worth knowing

- **Restrictive transfer hooks.** A mint whose hook rejects transfers into the market's fee account cannot be sold through Pipeline, though it can be bought.
- **Transfer-fee input tokens.** Pipeline's fee transfer and later sweeps pay the token's transfer fee like any transfer, so the issuer collects a cut of Pipeline's fee in that token. This is the issuer's power over its own token.
- **Frozen fee accounts.** Mints whose accounts start frozen (Token-2022 DefaultAccountState), or whose freeze authority freezes a market's fee account, cannot be sold through that market.
- **CPI Guard.** Traders with Token-2022 CPI Guard enabled on their input account cannot swap through the router, because it moves their tokens in a cross-program call.
- **Permanent delegates.** A mint's permanent delegate can move Pipeline's collected fees in that mint, so they should be swept often. Traders are protected: the router never lets a swap take more than `amount_in` plus the two fees, or lower the trader's output balance.
- **Creating markets.** A strategy's setup never receives the creator's signature. It spends from a router payer funded with `max_creator_lamports` (unused SOL is returned), so set that to the rent you expect. Any other account that signs and is empty, unfunded and system-owned keeps its signature for the strategy (so it can create it); a wallet with no SOL, including one emptied earlier in the same transaction, or a program's PDA signing through a CPI, looks the same. Sign `create_market` only with new keypairs.
- **Exact-out with transfer-fee input tokens.** Unused input refunded by the strategy pays the token's transfer fee again, and Pipeline's fee is measured on the trader's real loss. Keep `amount_in` close to the quote for such tokens.
- **Call depth.** Calls nest at most 4 levels. A trader using a smart wallet, combined with a hooked token and a strategy that calls another protocol, can exceed it. Programs that call the router: see [`CPI-GUIDE.md`](CPI-GUIDE.md) section 6.
- **Compute.** A typical swap costs 40–55k compute units in total. Strategies vary.
- **Account limits.** A transaction can lock at most 64 accounts, and on a single swap that binds first: with distinct accounts the router's 32 KiB heap holds its 48 remaining accounts (strategy plus hook accounts) and a four-hop route's 6 extra strategy accounts per hop. The heap runs out first when an account is repeated many times (about 93 times in a swap's hook accounts), or on a route whose tokens have hooks with many accounts of their own. The transaction then reverts with nothing moved; a shorter route works. The router uses the default allocator, so requesting a bigger heap frame doesn't help. Swaps with several hooked transfers need a compute-budget request above the default 200,000 units.
