# Pipeline API

The Pipeline API is a hosted back end for desks, terminals, bots and chart sites, so they don't each need their own indexer. It:

- indexes every Pipeline strategy, market and swap;
- serves lists, trade history and price candles, with trust facts and filters;
- quotes by running the strategy's own code;
- builds ready-to-sign swap transactions;
- streams live events.

It holds no keys or funds, and everything it serves can be rebuilt from the chain. Everything here can also be done directly with the TypeScript SDK or the Rust crates.

| Cluster | Hosted API |
|---|---|
| Mainnet (early testing) | <https://api.pipelinesol.com> |
| Devnet | <https://pipeline-devnet.up.railway.app> |

Both serve the same endpoints. `GET /` returns the `cluster` you are talking to.

There are no API keys. Limits are per IP:

- **Reads:** 20 requests per second, with bursts of up to 100.
- **Quotes and swap building:** 5 per second, with bursts of up to 20.

Going over a limit returns `429` with a `retry-after` header.

**Conventions.**

- Token amounts are strings of integers in the token's smallest units, because u64 values don't fit in a JavaScript number.
- Addresses are base58.
- Times are RFC 3339 in responses. As query parameters, they are Unix seconds.
- Only finalized transactions are indexed. Under Alpenglow, finality takes about 150 ms.

## Endpoints

| Endpoint | Returns |
|---|---|
| `GET /` | What this service is, its `cluster`, and the [terms](#terms) it is offered on |
| `GET /health` | Router address, `cluster`, the cluster's finalized slot, the slot and time of the last indexed router transaction, `ingest` (whether the live stream is healthy, how far behind it is, and when polling last ran), and `checks` (the checker's settings and counts of runs, failed runs and errors, and the RPC requests and time runs take) |
| `GET /v1/flags` | Every trust flag with its meaning (see [Trust facts and flags](#trust-facts-and-flags)) |
| `GET /v1/strategies?exclude=&require=` | Registered strategies: program ID, metadata URL, fetched metadata and its status, listing fee paid, registration time, market count, upgrade authority (`upgradeable: false` means frozen), last deploy slot, program facts, code hash, verified-build record and `flags`. `exclude` and `require` filter on flags as for markets |
| `GET /v1/strategies/{program}` | One strategy |
| `GET /v1/markets?mint=&strategy=&sort=&limit=&offset=&exclude=&require=` | Markets, each with its strategy, mints, vaults, vault balances, `flags`, `checks` (see [Hosted checks](#hosted-checks)) and `graduation` (see [Graduation](#graduation)). Every mint lists its decimals, token program, mint and freeze authorities, supply, Token-2022 extensions and flags. Each market also has 24-hour stats: trade count, volume per input mint and last trade time. `sort` is `trades_24h` (default) or `newest`. `limit` is at most 500. `exclude` and `require` are comma-separated flags: only markets with none of the `exclude` flags and all of the `require` flags are listed. Unknown flags are refused with 400, listing the valid ones |
| `GET /v1/markets/{market}` | One market, with its strategy, fee authority and fee accounts |
| `GET /v1/markets/{market}/checks` | The market's hosted checks status and its latest full `pipeline-check` report (see [Hosted checks](#hosted-checks)) |
| `GET /v1/markets/{market}/trades?before_slot=&limit=` | Swaps, newest first (`limit` at most 1000), each with its amounts, both fees and the mint each was taken in (`fee_mint`, `integrator_fee_mint`). To page back, pass the oldest `slot` you have as `before_slot` |
| `GET /v1/traders/{address}/trades?before_slot=&limit=` | One trader's swaps on every market, newest first, each with its `market`. Paged like market trades |
| `GET /v1/markets/{market}/candles?interval=&from=&to=&base=&quote=` | OHLCV candles built from swaps. Intervals are `1m`, `5m`, `15m`, `1h` (default), `4h` and `1d`. The default range is the last 500 intervals, and the most is 5000. Prices are in `quote` per `base`, after decimals. `base` defaults to the market's first mint, and `quote` to the other mint of a two-mint market |
| `GET /v1/mints/{mint}` | A mint's details, facts and flags, and the markets that trade it |
| `GET /v1/quote?market=&input_mint=&output_mint=&amount=&mode=&trader=&integrator_fee_bps=&integrator_fee_mint=` | A quote (see below) |
| `POST /v1/swap-transaction` | An unsigned swap transaction (see below) |
| `WS /v1/stream?types=&markets=&mints=` | Live events (see below) |

The hosted instance may hide strategies whose metadata is offensive or illegal. Hidden strategies are left out of lists unless you pass `include_hidden=true`, and every strategy shows its `hidden` flag.

### Trust facts and flags

Pipeline admits any strategy, so the API shows neutral facts and never judges, scores or hides on them. Each fact has a machine-readable flag, with the same names and meanings as the TypeScript SDK's `FLAGS` and `FLAG_DESCRIPTIONS` (`GET /v1/flags` lists them). The Rust crate `pipeline-client` (`facts` and `metadata` modules) and the SDK decode the same bytes to the same flags; shared test vectors in `crates/pipeline-client/tests/fixtures/trust-facts.json` keep them in step.

- **Strategy** (`flags` on each strategy):
  - program: `upgradeable`, `frozen`, `program-missing`. `program` holds the loader, whether code is deployed, the upgrade authority, ProgramData address and last deploy slot. `executable_sha256` is the SHA-256 of the deployed code with trailing zeros removed, as `solana-verify get-program-hash` prints it;
  - metadata: `metadata-missing` (empty URI), `metadata-unreachable` (unsupported URI, network error, timeout, HTTP error or over 64 KiB), `metadata-invalid` (not JSON, or not valid [strategy metadata version 1](STRATEGY-GUIDE.md)), `conformance-report` (valid metadata links a `pipeline-check` conformance report for the deployed code) or `conformance-stale` (the report is for another program, or other code than is deployed). The API fetches the report with the same rules as metadata, up to 1 MiB, checks it against `conformance.sha256` if the metadata pins one, and compares its `strategy.program_id` and `strategy.executable_sha256` with the deployed program on every refresh, so an upgrade makes it stale at once. `conformance` holds `status` (`current`, `stale` or `unverified`), `reason`, the `url` fetched, what the report says (`program_id`, `executable_sha256`, `result`, `generated_at`, `report_sha256`) and any fetch `error`; an unreachable or unreadable report sets neither flag. `metadata_status` is `missing`, `not-fetched`, `unreachable`, `invalid` or `valid`, with `metadata_errors`, `metadata_warnings` and `metadata_url` (the URL fetched). `metadata` is the document as published, valid or not;
  - verified build (mainnet only): `verified-build` when OtterSec's verified-builds API reports the program verified and its `on_chain_hash` equals our `executable_sha256`; otherwise `unverified-build`. Neither is set when the API can't be reached or off mainnet, where `verified_build.status` is `not-applicable`.
- **Mint** (`flags` on each mint): `token-2022`, `mint-authority`, `freeze-authority`, `transfer-hook` (every transfer calls a hook program, which can refuse it, so holders may be unable to sell), `transfer-hook-authority` (someone can change the hook program at any time, including to one that blocks sales), `transfer-fee` (a non-zero fee in force at the current epoch, or scheduled), `transfer-fee-authority`, `permanent-delegate`, `non-transferable`, `default-frozen`, `pausable`, `paused`, `closable-mint`, `interest-bearing`, `scaled-ui-amount`, `confidential-transfers`, `permissioned-burn`, `unknown-extension`, and `mint-unreadable` for an account that is missing or not a mint (`readable: false`). `extensions` holds the decoded Token-2022 extensions by name (transfer fee schedule, hook program, token metadata name, symbol and URI, and so on) and `extension_types` their type numbers.
- **Market**: its strategy's flags, every mint's, and one of `checks-passed`, `checks-failed` and `checks-pending` (see [Hosted checks](#hosted-checks)). A new market's facts are read as soon as it is indexed; until then it has only `checks-pending`, and a mint not read yet has `flags: null`.

For example, `/v1/markets?exclude=permanent-delegate,freeze-authority` lists markets where no mint has a permanent delegate or freeze authority, and `/v1/markets?require=frozen` only markets whose strategy can no longer be upgraded.

### Hosted checks

The API runs [`pipeline-check`](https://github.com/MetalLegBob/pipeline/tree/main/crates/pipeline-check) on every market. Each run clones the market from the cluster with read-only RPC calls into a local VM and quotes and trades it through the real router, exactly as `pipeline-check --url <cluster> --market <market>` does. Nothing is ever sent to the cluster. The results are a published signal, never an admission gate.

- **When:** about 30 seconds after a market is created (its creator often adds fee accounts or liquidity in the next transaction, so an immediate run would warn about things seconds from existing); as soon as its strategy is upgraded (the API watches every strategy's ProgramData account, so within seconds); and then every 15 minutes, spread evenly over the interval. At most two run at once.
- **Status.** Each market has a `checks` object and exactly one of three flags:

  | `status` | Flag | When |
  |---|---|---|
  | `passed` | `checks-passed` | The latest run against the strategy's current code had no Fail. Warn and Skip are allowed: a market that refuses every quote (closed, or not open yet) only warns |
  | `failed` | `checks-failed` | The latest run against the strategy's current code had at least one Fail |
  | `pending` | `checks-pending` | No run has completed yet, or the strategy's code changed since the last run |

  A result never carries over to new code. An upgrade makes the market `pending` the moment the API sees the new code hash, until the re-run completes. A periodic re-run of unchanged code keeps showing the previous result until it finishes.
- **`checks` fields:** `status`; `pending_reason` (`never-run`, `code-changed`, or `code-unknown` while the API hasn't read the strategy's code yet); `running`; and, for the latest completed run, `run_at`, `slot` (the slot the market was cloned at), `strategy_executable_sha256` and `router_executable_sha256` (the code it checked), `checker_version`, `result` (the report's overall `pass`, `warn`, `fail` or `skip`), `summary` (`pass`, `warn`, `fail` and `skip` counts) and `failed_checks` (the ids of failing checks). `last_error` is the latest attempt that could not produce a report (a clone error or a timeout), if it is newer than the last run.
- **`GET /v1/markets/{market}/checks`** returns `checks`, the full latest report (`report`, in the [`pipeline-check-report/1`](https://github.com/MetalLegBob/pipeline/tree/main/crates/pipeline-check#report-json-pipeline-check-report1) layout) and `report_current` (whether the report is for the strategy's current code; a report for older code is still returned, for reference).

For example, `/v1/markets?require=checks-passed` lists only markets whose current code passed, and `/v1/markets?exclude=checks-failed` hides markets whose current code failed.

### Graduation

Some strategies are launchpads: their markets trade until they raise a threshold, then move their liquidity into a market of another strategy. For launchpad strategies whose markets graduate into another AMM, each market on `/v1/markets` and `/v1/markets/{market}` has a `graduation` object, decoded from its market-state account; other markets have `graduation: null`. Fields:

- `status`: `awaiting_funds`, `trading`, `complete` (the threshold is reached and anyone may graduate it), `graduated`, `refunding` (a launch that didn't graduate in time, being refunded) or `cancelled` (a launch cancelled before it opened). Refunds can open before the status says `refunding`: see `refunds_open`.
- `target_program` and `target_name`: the strategy it graduates into, and that strategy's metadata `name` when its metadata is valid (otherwise `null`).
- `opened_at`: when the launch opened for trading; `null` before.
- `deadline_at`: when trading stops and refunds open if the launch hasn't reached its threshold; `null` if it has no deadline or hasn't opened.
- `completed_at` and `graduation_closes_at`: when the threshold was reached, and when graduating stops being allowed and refunds open instead; `null` before completion.
- `refunds_open`: whether holders may return their tokens for a refund now, decided when the market is read. A `trading` launch with `refunds_open` can no longer be traded.
- `price_tolerance_bps` and `price_check_on_target`: how far the new market's mid price may be from the launch's final price. 10000 turns the check off.
- `lp_policy` (`locked`, `burn` or `creator`) and `lp_recipient`: where the new market's LP tokens go.
- `threshold` and `raised`: quote to raise, and raised so far, in the quote mint's smallest units.
- `refund_quote` and `refund_tokens`: the refund pool and the tokens it is shared between, fixed by the first refund; `"0"` before. A launch that reached its deadline refunds the quote it raised; one that completed but didn't graduate in time refunds its whole balance less the creator's fees. `redeemed`: tokens returned so far.
- `refund_rate`: `{ "quote", "tokens" }`; returning `r` tokens pays `floor(r × quote / tokens)` quote. Fixed once `refunding`; before, what the first refund would fix as of the launch's last recorded balance. `null` if nothing was sold.
- `graduated_at`, `graduated_program` and `graduated_market` (the market it graduated into); `null` until graduated.

Amounts are strings. `graduation` updates as the market-state account changes; `refunds_open` is decided whenever the market is read, so it follows the clock. Status changes are not on the live stream.

### Quotes

`mode` is `exact_in` (the default) or `exact_out`.

- **Exact-in:** `amount` is what the trader sends to the strategy. The fees taken in the input mint come on top.
- **Exact-out:** `amount` is what you want to receive.

The API loads the strategy's deployed program, fetches the market's current accounts plus any accounts the strategy asks for, and runs the strategy's quote at the cluster's current slot. Results match the chain exactly when the state hasn't changed: on devnet, a 2,000,000-unit swap was quoted at 3,987,840 out and received 3,987,840.

One quote may load at most 8 MiB of account data (the market's accounts plus the strategy's), and fetching the strategy's accounts may take at most 5 seconds. Quotes over either limit fail with 422 and the reason. Build trades on markets that need more with the SDK.

```json
{
  "mode": "exact_in",
  "amount_in": "2000000",
  "net_sent": "2000000",
  "pipeline_fee": "5000",
  "fee_mint": "4uwo…",
  "integrator_fee": "0",
  "integrator_fee_mint": "4uwo…",
  "total_spend": "2005000",
  "amount_out": "3987840",
  "strategy_amount_out": "3987840",
  "compute_units": 4841,
  "slot": 519763335,
  "strategy_accounts": [{ "address": "4V34…", "writable": true, "signer": false }]
}
```

`fee_mint` is the mint Pipeline's fee is taken in, and `amount_out` is what the trader keeps after every fee taken in the output (`strategy_amount_out` is before them).

`strategy_accounts` are the extra accounts the swap needs, in order. With them and the SDK, a client can build the swap itself.

### Swap transactions

`POST /v1/swap-transaction` takes the quote parameters as JSON, plus five more:

- `trader` (required);
- `slippage_bps` (default 50, which is 0.5%);
- `integrator_fee_account` (optional): your token account in the input or the output mint;
- `wrap_sol` (default `true`);
- `priority_fee_micro_lamports` (optional): the priority fee, in micro-lamports per compute unit. 0 means none. Without it, the API uses its own estimate on mainnet and none on devnet.

You are paid in the mint your account holds: on top of what the trader sends for the input mint, or out of what they receive for the output mint. The API reads the mint from the account. A quote has no account to read, so give it `integrator_fee_mint` (the input mint by default); `integrator_fee_mint` in the response is the side used. When both your fee and Pipeline's are in the output, the trader can sell their whole balance: send it as `amount`. Use an associated token account, whose address fixes its mint.

To charge an integrator fee, send `integrator_fee_bps` (a quote parameter, the rate in basis points, on top of Pipeline's fee) together with `integrator_fee_account`. One without the other is refused with 400: an account with no rate would earn nothing, and a rate with no account builds a swap the router refuses. An account with `integrator_fee_bps: 0` is allowed and charges nothing.

It returns the quote, `min_amount_out`, `max_total_spend`, `compute_unit_limit`, `priority_fee_micro_lamports`, `priority_fee_lamports` (what that costs the trader in all), `simulated_compute_units`, `simulation_error`, the individual `instructions`, `transaction`, `version` and `lookup_table`. `max_total_spend` is the most the transaction can take from the trader's input account: what it sends (for exact-out, the quote's input plus the slippage tolerance) and the fees on all of it; the quote's `total_spend` is what the quote expects it to take. `transaction` is an unsigned transaction in base64 with a recent blockhash, paid for by the trader. The trader signs it and sends it. It is a legacy transaction when one fits in 1,232 bytes (`version: "legacy"`), and otherwise a v0 transaction that loads addresses from the market's recorded lookup table (`version: "v0"`, with `lookup_table` set). A swap too large for a legacy transaction on a market without a lookup table is refused with 422. The transaction does the following, in order:

1. Sets a compute-unit limit (`SetComputeUnitLimit`, the first of `instructions`; an integrator adding its own compute-budget instructions must drop this one and the next). The API simulates the transaction once (`simulateTransaction`, without signature checks, with a fresh blockhash, at most 2 seconds) at the 1,400,000 maximum and sets the limit to the units it used plus a fifth and 50,000, never below the strategy's quoted units plus 200,000 (`simulated_compute_units` is what it used). If it can't be simulated (the trader can't afford it yet, say), `simulated_compute_units` is `null`, `simulation_error` says why, and the limit is estimated: the strategy's quoted units, 200,000 for the rest of the swap, and for each hooked transfer 60,000 plus 5,000 per entry on its mint's list, never below what the runtime would give the transaction without asking (200,000 per instruction, 3,000 for System and Compute Budget instructions). Either way at most 1,400,000. The instruction takes about 40 bytes, so when the runtime's default covers the swap and the transaction would only fit with the lookup table, or not at all, with it, it is left out; `compute_unit_limit` is then that default, and otherwise the limit set. When the swap fits only without the instruction, it is simulated that way, under the default: if that runs, it is sent so; if it runs out of compute, the request fails (422), since the swap needs more than the default and can't carry a limit.
2. Sets a priority fee (`SetComputeUnitPrice`), if there is one: yours, when you send `priority_fee_micro_lamports`, and otherwise on mainnet the RPC provider's estimate for the market's accounts, capped. It takes about 12 bytes, or 44 when the transaction has no compute limit. If it doesn't fit it is left out, and `priority_fee_micro_lamports` in the response is 0.
3. Creates the trader's output token account, if it doesn't exist yet.
4. **If the input is SOL:** wraps enough of the trader's SOL to cover the most the swap can spend, including fees.
5. Creates the market's Pipeline fee account for the mint the fee is taken in, if it doesn't exist yet.
6. Swaps. For exact-in, the minimum received is the quote less the slippage tolerance. For exact-out, the maximum spend is the quote plus the slippage tolerance, and the strategy refunds anything unused.
7. **If SOL is on either side:** closes the temporary wrapped-SOL account. Any refund and all SOL output come back as plain SOL.

So traders only ever deal in SOL, never wrapped SOL. Closing the account also unwraps any wrapped SOL the trader already held in it. To trade from an existing wrapped-SOL balance instead, pass `wrap_sol: false`.

**Transfer hooks.** The API resolves the hook accounts of both mints from each hook's extra-account-meta list, for every transfer the swap makes: the trade, the strategy's refund of unused input (exact-out swaps, which send room for slippage, and any exact-in quote where the strategy keeps less than it is sent), and the fees taken in the input mint go in the swap's input hook accounts, and the strategy's payout (and the fees taken in the output) go after the strategy's accounts, which the strategy passes on to its transfer. Fees of 0 aren't transferred, so they aren't resolved; an integrator account given with no integrator fee needn't exist. The payout is resolved even when the quote expects 0, since a strategy may still make it and Token-2022 calls the hook for any amount. Entries that read an account the transaction creates (the trader's output account, a new fee account) resolve against that account as the associated token program will create it, Token-2022 extensions included. Three things are best guesses: the payout and the refund are assumed to come from the market's vaults with the vault's owner as authority, the refund is assumed to be what is sent less the quote's `net_sent` (off by the transfer fee for an input mint that has one), and entries seeded by an amount use the quote's amounts. A hook keyed on anything else needs its accounts listed by the strategy. Resolving one swap reads at most 64 accounts (the same limit as `pipeline-check`), only their first 512 bytes (all a list can read) except the validation accounts, which may hold at most 64 KiB, derives each PDA once, and must finish within 5 seconds; a hook list the resolver can't follow (more than 15 PDA seeds, a seed over 32 bytes, reads past an account's end, more than 250 entries) fails the request with an error. A mint whose hook has no validation account, or nothing but lamports at its address, needs only the hook program, as Token-2022 then calls the hook with only the transfer's accounts.

For tokens other than SOL, the trader must already hold the input token in their associated token account.

Amounts so large that the most the swap can spend, with slippage and fees, does not fit in a u64 are refused with 422.

The same transaction builder is available to Rust clients as `pipeline_client::wallet::swap_with_setup_sides` (`swap_with_setup` for a market with the default fee mint and an integrator paid on the input).


### Live stream

Connect a WebSocket to `/v1/stream`. Each message is a JSON object with a `type`:

- `swap`: market, trader, mints, `net_sent`, `received`, `pipeline_fee` and its `fee_mint`, `integrator_fee` and its `integrator_fee_mint`, signature, slot and block time.
- `market_created`: market, strategy and mints.
- `strategy_registered`: strategy.
- `lagged`: you were too slow and missed `missed` events. Re-read the REST endpoints to catch up.

You can filter with query parameters. Each takes a comma-separated list:

- `types`
- `markets`
- `mints`: matches swaps and new markets involving any of the listed mints.

For example, `/v1/stream?types=swap&mints=<mint>` streams every trade of a token, on every market.

## Freshness

New router transactions are indexed within about a second of finality. Vault balances and mint facts update as the accounts change, and strategy upgrades are seen within seconds; strategy metadata and conformance reports are fetched every hour (every 5 minutes while unreachable, and soon after the URI changes). Hosted checks run about 30 seconds after a market is created, when its strategy is upgraded, and every 15 minutes.

Metadata is fetched over https only (`ipfs://` and `ar://` through public gateways), with a 64 KiB cap and a timeout, and only from public internet addresses. It is shown as published, unvetted.

## Terms

Pipeline is open, permissionless software. Anyone can list a strategy, token or market, and a listing is not a review or an endorsement: strategies and tokens may be unaudited, upgradeable, faulty or malicious, and you can lose everything you trade. Flags and checks are automated facts, not advice. This API is provided as is, with no warranty of accuracy or availability. It never holds funds or keys: you review and sign every transaction yourself, and you are responsible for complying with the laws that apply to you.
