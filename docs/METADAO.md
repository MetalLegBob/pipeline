# MetaDAO decision markets on Pipeline

The MetaDAO strategy (`programs/strategy-metadao`) makes MetaDAO's futarchy markets tradable
through the Pipeline router, so every desk, bot and chart built on Pipeline can quote and
trade a DAO's token and the pass and fail markets of its live proposals with no MetaDAO-specific
code. The TypeScript SDK's `@pipeline-sol/sdk/metadao` module adds what a decision-market
front end needs on top: reading DAOs
and proposals, a snapshot of where each proposal's markets stand, and the conditional vault
instructions that move a trader in and out of a decision.

> **Status: not deployed.** The program declares `H13SHCKaCbrUUwydsgSkXPDpoVDwqN6xKKH6XJB8ugma`.
> It targets futarchy v0.6 (`FUTARELBfJfQ8RDGhg1wdhddq1odMAJUePHFuBYfUxKq`) and the
> conditional vault (`VLTX1ishMBbcX3rdBWGssxawAo1Q2X2qxYFYqiGodVg`).

## How futarchy decides, and what each market trades

A futarchy DAO holds one AMM pool of its token against a quote token (META against USDC,
say). While a proposal is live, the DAO also runs a **pass** pool and a **fail** pool. They
trade conditional tokens that the conditional vault mints one-for-one from the real ones:
1 USDC splits into 1 pass-USDC and 1 fail-USDC. If the proposal passes, pass tokens redeem
for the real token and fail tokens are worthless; if it fails, the reverse.

So the pass pool's price is what traders think the token is worth if the proposal passes,
and the fail pool's price is what it is worth if it fails. When the proposal ends, futarchy
compares the two pools' TWAPs and passes the proposal if the pass TWAP beats the fail TWAP
by the proposal's threshold.

The strategy offers one Pipeline market per pool:

| Kind | Source | Mints `[base, quote]` | Trades in |
|---|---|---|---|
| Spot (0) | the DAO | the DAO's token, its quote token | the spot pool |
| Pass (1) | a live proposal | pass-token, pass-quote | the pass pool |
| Fail (2) | a live proposal | fail-token, fail-quote | the fail pool |

Each market lives at `["market", source, kind]` under the strategy, has no owner, and anyone
can create it. Pipeline's fee mint is the quote side, so the 0.25% fee is taken in USDC (or
pass- or fail-USDC) on both buys and sells.

## The strategy holds no liquidity

A swap credits what the router sent to the market's input vault, calls futarchy's
`spot_swap` or `conditional_swap` with the market state as the trader, and pays the trader
exactly what futarchy delivered. The vaults hold a trade's tokens only during the swap;
anything sent to them otherwise is neither credited nor paid out.

Quotes run futarchy's AMM on the DAO account: a 0.5% protocol fee on the input, constant
product pricing, and, while a proposal is live, the arbitrage between the spot pool and the
conditional pools that futarchy runs after every swap (part of its profit goes to the
trader). The tests check every quote against futarchy's real execution to the unit.

## Using it

### Create a market

```ts
import {
    createMetadaoMarketInstructions,
    decodeFutarchyDao,
    fetchLiveProposals,
    MetadaoMarketKind,
} from '@pipeline-sol/sdk/metadao';

const dao = { address: daoAddress, account: decodeFutarchyDao(daoAccountData)! };
const spot = await createMetadaoMarketInstructions({ creator, dao, kind: MetadaoMarketKind.Spot });

const [proposal] = await fetchLiveProposals(rpc, daoAddress);
const pass = await createMetadaoMarketInstructions({ creator, dao, kind: MetadaoMarketKind.Pass, proposal });
```

Each returns `[create_market, init_fee_account × 2]`. The strategy's metadata
(`programs/strategy-metadao/metadata.json`) describes the same call, so generic
metadata-driven forms (`buildCreateMarketFromMetadata`) work too. Pass and fail markets can
only be created while the proposal is live.

### Trade

Quote and swap like any Pipeline market (`quoteStrategy`, `swap`). To skip account
resolution, `metadaoSwapAccounts(decodeMetadaoMarket(stateData), outputMint)` lists the
strategy accounts from the market state alone. Two things differ from a simple pool:

- **Set a compute limit of about 600,000 units** (`METADAO_SWAP_COMPUTE_UNITS`). Futarchy's
  arbitrage alone uses up to about 400,000.
- **Pass and fail swaps need the market's lookup table.** They name about 40 accounts, too
  many for a legacy transaction. Create the table once per market with
  `createMarketLookupTable`, filled with `metadaoLookupTableAddresses(...)`, and send swaps
  as v0 transactions. Spot swaps fit without one.

Markets are exact-in only. A pass or fail market stops quoting and trading when its
proposal is decided.

### Enter and leave a decision

A trader holds pass- or fail-tokens by splitting real ones in the conditional vault, which
is MetaDAO's instruction, not Pipeline's:

```ts
// 100 USDC → 100 pass-USDC + 100 fail-USDC (create the trader's conditional token accounts first)
await splitConditionalTokens({ owner, dao: dao.account, proposal: proposal.account, side: 'quote', amount: 100_000_000n });
// …buy pass-META through the pass market, sell it later…
await mergeConditionalTokens({ owner, dao: dao.account, proposal: proposal.account, side: 'quote', amount });
// after the decision: winning tokens → real tokens, losing tokens → nothing
await redeemConditionalTokens({ owner, dao: dao.account, proposal: proposal.account, side: 'base' });
```

### Read a decision

`decisionMarketSnapshot(dao, now)` gives the spot, pass and fail prices, the pass and fail
TWAPs futarchy will compare, and how far pass leads fail in basis points. Prices are quote
units per base unit × 10¹² (`FUTARCHY_PRICE_SCALE`), as futarchy stores them.

## Limits

- **Call depth.** A pass or fail swap runs the router, the strategy, futarchy, the
  conditional vault and the token program: five levels, Solana's current limit. Only a
  top-level `swap` or `route` can make one; a program calling the router through a CPI
  (`pipeline-cpi`, smart wallets) can trade spot markets but not pass or fail markets.
- **Futarchy upgrades.** Quotes mirror futarchy v0.6's maths and fees. If futarchy changes
  them, swaps still pay what futarchy delivers and the router still enforces the trader's
  minimum, but quotes drift until the strategy is updated.
- **Liquidated DAOs.** Futarchy refuses conditional swaps once a DAO is liquidated; the
  strategy's quotes don't check for it, so such a quote fails only at execution.
- **Quote cost.** The arbitrage search makes quotes heavier than a simple pool's; the
  heaviest case in the tests uses about 150,000 of the quoter's default 200,000 units.

## Tests

`crates/pipeline-tests/tests/metadao.rs` runs the strategy through the router against
MetaDAO's real futarchy and conditional vault programs (binaries and provenance in
`crates/pipeline-tests/fixtures/metadao`): spot markets with and without a live proposal,
pass and fail markets with conditional prices above, below and on either side of spot, a
decided proposal, donations to the vaults, and market creation with the wrong DAO, proposal
or mints. `sdk/ts/test/metadao.test.ts` decodes MetaDAO's DAO account from mainnet and
checks the SDK's account lists against what the strategy returned in those tests.
