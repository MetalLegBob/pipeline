# Writing a Pipeline strategy

A **strategy** is a Solana program that holds liquidity and decides prices. Pipeline's router sends trades to it, checks the trader got at least their minimum, charges Pipeline's 0.25% fee and publishes a standard swap event. Every market on your strategy is then quotable, tradable and chartable by anything built on Pipeline, with no integration work per market.

Start from the reference implementation: `programs/test-strategy-cp` is a complete constant-product strategy in Anchor. Copy it, change `declare_id!` and the pricing in `Pool::quote`, and keep the structure. `programs/test-strategy-evil` shows the same interface implemented natively without a framework.

## 1. The interface

Implement five instructions. Each instruction's data is an 8-byte discriminator followed by one Borsh-encoded argument. The discriminators equal Anchor's `sha256("global:<name>")[..8]`, so an Anchor function with the same name matches automatically. Types, discriminators and account indices are in the `pipeline-strategy-interface` crate (Apache-2.0).

| Instruction | Argument | Called by | Must |
|---|---|---|---|
| `pipeline_init_market` | `Vec<u8>` (your own setup data) | The router, from `create_market` | Create the market state account (owned by your program) and its vaults |
| `pipeline_market_info` | none | The router, at market creation | Set return data to `MarketInfo { mints, vaults, supports_exact_out }`, optionally followed by your market's fee mint: use `encode_market_info(&info, Some(index))`. A vault can't be the market's own fee account |
| `pipeline_resolve_accounts` | `ResolveRequest { trade, round }` | Quoters and SDKs, in simulation | Set return data to `ResolveResult { accounts, complete }`: every strategy-specific account a swap needs |
| `pipeline_quote` | `TradeRequest` | Quoters and SDKs, in simulation | Set return data to `QuoteResult { amount_in, amount_out }`, read-only |
| `pipeline_swap` | `SwapRequest { trade, amount_sent, min_amount_out }` | The router, from `swap` | Send output to the trader's output account; optionally refund unused input |

### Fixed accounts

`pipeline_init_market` receives these accounts first, then whatever accounts the creator's transaction passes. The creator's own signature never reaches your program. Other accounts keep their signature only if they are fresh (empty, unfunded), such as a new keypair account you are meant to create. The router can't tell a new keypair from a wallet with no SOL (including one emptied earlier in the same transaction) or a program's PDA signing through a CPI, so anyone creating a market should sign only with new keypairs:

| Index | Account |
|---|---|
| 0 | Market signer: the router's market PDA (signer) |
| 1 | Market state (writable; your program creates it) |
| 2 | Payer (signer, writable): a router PDA funded with the creator's `max_creator_lamports` (plus anything a third party sent it, which also goes back to the creator). Pay rent from it; don't reassign or allocate it, or the router fails the transaction |
| 3 | System program |

`pipeline_market_info` receives the market state first.

`pipeline_swap`, `pipeline_quote` and `pipeline_resolve_accounts` receive these accounts first, then your strategy accounts in the order your `pipeline_resolve_accounts` returned them, then any transfer-hook accounts:

| Index | Account | In `pipeline_swap` |
|---|---|---|
| 0 | Market signer (router market PDA) | Signer |
| 1 | Market state | Writable |
| 2 | Trader's wallet | **Not a signer** |
| 3 | Trader's input token account | Writable (you may refund into it) |
| 4 | Trader's output token account | Writable (you pay into it) |
| 5 | Your input vault for the input mint | Writable; the router has just transferred input here |
| 6 | Input mint | |
| 7 | Output mint | |
| 8 | Input token program | |
| 9 | Output token program | |

In quotes and account resolution, nothing signs and the trader accounts may be placeholders. Don't read them.

### Amounts

Strategy amounts are measured at your vaults:

- **Input** is what arrives in your input vault, after any Token-2022 transfer fee.
- **Output** is what leaves your output vault, before any transfer fee.

Pay wrapped SOL with an ordinary token transfer. Sending lamports to the trader's account and calling `SyncNative` also counts as output, but if the cluster's rent has risen since the account was opened, that sync also moves the difference (about 0.0006 SOL) into the account's rent reserve, and the trader is credited that much less.

Clients convert to the trader's view.

- **Exact-in:** `trade.amount` is what the router sent (`amount_in`, before any transfer fee), the same as `amount_sent`. With a transfer-fee token less arrives, so measure your vault (`credited_input`) and price what actually arrived.
- **Exact-out** (only if `supports_exact_out`): `trade.amount` is the output you must send. You report the input you need and refund the rest.

### Fee mint

Pipeline takes its 0.25% in a market's **fee mint** when a trade's output is that mint, and in the input otherwise. Declare which of your market's mints it is by returning `encode_market_info(&info, Some(index))` from `pipeline_market_info` (for example your quote asset, such as a stablecoin or a tokenized stock). Without a declaration, the fee mint is wrapped SOL if your market trades it, otherwise none. The fee mint is recorded when the market is recorded, and nothing about your swap changes: the router takes the fee from the trader's output after you pay.

## 2. Rules

The router does not enforce these, but quoting and trading depend on them.

1. **Quote and swap must agree.** Compute both from the same function. The reference strategy's `pipeline_swap` measures the input, calls the same `Pool::quote` used by `pipeline_quote`, then settles. If they disagree, trades fail the trader's minimum and quoters see the mismatch.
2. **Credit `min(vault − reserve, amount_sent)` as input.** Use `pipeline_strategy_interface::credited_input`. Measuring the vault handles transfer-fee tokens. Capping at `amount_sent` stops a trader from depositing most of their input straight into your vault earlier in the same transaction, then swapping a token amount through Pipeline to dodge the fee and print a fake price. Treat anything beyond the cap as a donation to the pool, as the reference strategy does.
3. **Be deterministic.** Results may depend only on the accounts passed, the instruction data and the Clock and Rent sysvars. Slots are about 200 ms; under Alpenglow, timestamps are set by the block leader within bounds. Neither is precise.
4. **Check the market signer** if you only want trades routed through Pipeline. It must equal `PDA(["market", your_program_id, market_state], PIPELINE_PROGRAM_ID)`. Store it at init, as the reference strategy does. Accepting direct calls is your choice; direct calls pay no Pipeline fee. Also check that the market state really is your market type (for example an Anchor discriminator), because anyone can call `register_existing_market` on any account your program owns.
5. **List every account a swap needs** in `pipeline_resolve_accounts`. If you need to read some accounts before you know the rest, return what you know with `complete: false`. You'll be called again with those accounts appended, up to 4 rounds, about 30 accounts per round.
6. **Forward transfer-hook accounts** to your token transfers. The reference strategy passes every account after its own to `transfer_checked`. Clients add the output mint's hook accounts after yours (the hosted API and `pipeline_client::hooks` resolve them, assuming you pay from the market's output vault with the vault's owner as authority), so don't list them in `pipeline_resolve_accounts` unless your hook depends on something else. Clients list each account once: if one of your own accounts is also one a hook needs, it isn't repeated after yours, so pass your own accounts to `transfer_checked` too.
7. **Keep quotes under the quoter's compute cap** (200,000 units by default). Heavier strategies still trade, but can't be quoted off-chain.
8. **Don't let markets be blocked or hijacked.**
   - Create vaults idempotently (`init_if_needed`), because anyone can create an associated token account in advance.
   - If market setup has parameters, include them in the market state's address, so a market with bad parameters can't occupy the address of a good one. The reference strategy keys pools by mints and fee tier.
9. **Refuse to price an empty side.** A pool with zero reserves on either side should fail quotes and swaps, and its first deposit should need both tokens, as the reference strategy does.
10. **Keep a swap's input in the input vault you declared** until the swap ends. The router charges its fee on the larger of what the trader spent and what that vault kept; moving input out of it during the call (combined with something refunding the trader) can only shrink your own market's fee base, and integrators can't see where the input went.

## 3. What your strategy cannot do in a Pipeline swap

- **Take more from the trader.** You never get the trader's signature, and the router fails any swap where the trader parts with more input than `amount_in` or ends with less of the output mint than they started with, even through a token's permanent delegate. Attempts fail the whole transaction (see `crates/pipeline-tests/tests/adversarial.rs` and `security.rs`).
- **Deliver output without keeping any input.** The router rejects it.
- **Touch Pipeline's fees.** Fee accounts belong to a separate PDA you never receive.
- **Call back into the router.** Solana forbids re-entrancy.
- **Pull a second token or collateral inside a swap.** Use a separate instruction on your program that the user calls directly (section 5).

## 4. Solana limits that shape strategy design

- **Accounts must be listed in advance.** Mechanisms that touch an open-ended set of things in one trade, such as matching many orders, paying every holder or scanning history, need to be bounded per trade or handled by keepers across transactions.
- **Call depth is 4 nested levels.** Router → your strategy → token program → transfer hook uses three of them. Calling one other protocol from your strategy works, even with hooked tokens when the trader signs directly. Calling something that itself calls further programs fails with hooked tokens, and traders using smart wallets or vaults use one more level (see [`CPI-GUIDE.md`](CPI-GUIDE.md) section 6).
- **Compute.** About 1.3M units remain for your strategy per transaction, and multi-hop routes share one budget. The reference strategy uses about 9–10k units per swap.
- **Write locks.** Every trade writes your market state. Avoid a strategy-wide account written on every trade, because it serialises all your markets.
- **State size.** Accounts max out at 10 MB and return data at 1 KB.

## 5. Instructions that aren't swaps

Anything that isn't a swap, such as adding liquidity, claims or keeper jobs, is an ordinary instruction on your program. Users call it directly, through your own front-end; it costs no Pipeline fee and is not routed through the router.

Pipeline distributes swaps and market creation only. Its SDK, metadata and hosted API don't describe or build your other instructions, so desks built on Pipeline won't show forms for them: a user who signs one is trusting your program and your front-end, not Pipeline.

## 6. Registering and creating markets

1. Deploy your program with the upgradeable loader.
2. **Register** it with the router's `register_strategy`, signed by the program's upgrade authority. This pays the one-time listing fee (0.001 SOL on mainnet, 0.01 SOL on devnet). An immutable program registers by signing through a CPI with its own `["pipeline-register"]` PDA (see `forward_to_router` in the hostile test strategy). Upgrades are free; your registration persists.
3. **Create markets through the router, or record them straight after creating them** (below).
4. Point your registration at a **metadata JSON file** (`update_metadata` changes it).

### Every market must be recorded

Registering your program does not make its markets visible. The router, indexers, desks and
quoters only know about markets that have a router `Market` account. A pool your program
creates on its own is invisible to all of them, and can't be traded through Pipeline, until
someone records it. There are two ways to get a market recorded, and both should happen in the
transaction that creates the pool:

- **Create it through the router (recommended).** Anyone calls `create_market` with your
  setup data; the router calls your `pipeline_init_market`, then `pipeline_market_info`, and
  records the market in the same instruction. The creator sets `max_creator_lamports`: the
  router lends exactly that much to your setup through the payer account and returns whatever
  you don't spend. Setup can't touch the creator's wallet or token accounts, so seed liquidity
  with a separate instruction on your program that the creator signs directly, in the same
  transaction.
- **Create it yourself, then record it.** If your program creates pools with its own
  instruction, put the router's `register_existing_market` **in the same transaction, right
  after it**. Your program can't make that call itself through a CPI: the router calls back
  into your program to read `pipeline_market_info`, and Solana doesn't allow a program to be
  re-entered through another program. So it has to be a separate instruction, built by your
  front end or SDK.

Either way, also add `init_fee_account` for each of the market's mints (idempotent; anyone can
pay). A mint can't be sold through Pipeline until its fee account exists. A complete "new
pool" transaction therefore looks like:

```
[create_market]                     or   [your_init_pool, register_existing_market]
[init_fee_account × each mint]           [init_fee_account × each mint]
[your deposit instruction]               (liquidity, if your init didn't add it)
```

If a market was created without being recorded, anyone can record it later with
`register_existing_market`; nothing is lost except the time it wasn't visible.

Things worth knowing:

- **A fresh signer can be pre-funded.** If someone sends lamports to a new keypair account before the creator's `create_market` lands, it is no longer fresh, the router drops its signature, and setup fails. The creator can retry with another keypair; a market state at a PDA you derive avoids this.
- **The `["pipeline-register"]` PDA is your program's registration authority.** If your program exposes an instruction that signs with it for anyone, anyone can register your program (paying the fee) or change its metadata. Only sign with it deliberately.
- **The router doesn't tell you who created a market.** If a market's address comes only from public seeds (mints, fee tier), whoever creates it first gets it. Put the creator in the seeds if that matters.
- **Anyone can register any account your program owns** with `register_existing_market`, so `pipeline_market_info` must check that the account is really one of your markets (rule 4).

## 7. Metadata JSON (version 1)

Point your registration's `metadata_uri` at a JSON file on IPFS (`ipfs://`), Arweave (`ar://`) or any `https://` URL. Desks use it for names, links, trust facts you declare, and forms for creating markets. Treat it as public: anyone can read it, and desks treat it as untrusted.

The JSON Schema is [`sdk/ts/schema/strategy-metadata.v1.json`](../sdk/ts/schema/strategy-metadata.v1.json). The TypeScript SDK reads and uses the file:

| Helper | Does |
|---|---|
| `parseStrategyMetadata(json)` | Validates a document. Returns `{ ok, value, warnings }` or `{ ok: false, errors }` |
| `fetchStrategyMetadata(uri)` | Fetches `https://`, `ipfs://` or `ar://` (64 KiB limit, 10 s timeout), then validates |
| `buildCreateMarketFromMetadata(...)` | Turns your `init` into the router's `create_market` |
| `buildSeedData(seed, args)` | Encodes the `data` of a `SeedRequest` from your `seed` |
| `resolveSeedAccounts(...)` | Turns your `seed` into the new market state, its router market, the `data` and your own seed accounts |

This example describes the constant-product test strategy (`programs/test-strategy-cp`). The SDK's tests build its `init` and `seed` from this exact document and check the result against the program's accounts.

```json
{
  "schema": "pipeline-strategy-metadata/1",
  "name": "Constant product",
  "description": "x*y=k pool with a configurable fee.",
  "image": "https://example.com/logo.png",
  "category": "amm",
  "tags": ["cpmm", "fees"],
  "links": {
    "website": "https://example.com",
    "source": "https://github.com/example/cp",
    "docs": "ipfs://bafybeigdyrzt5sfp7udm7hu76uh7y26nf3efuylqabf3oclgtqy55fbzdi/docs.html",
    "idl": "ar://abc123/idl.json",
    "twitter": "https://x.com/example",
    "github": "https://github.com/example",
    "discord": "https://discord.gg/example",
    "telegram": "https://t.me/example"
  },
  "source": { "repository": "https://github.com/example/cp", "commit": "dac82fef2b88", "path": "programs/cp" },
  "init": {
    "description": "Creates a pool for two mints.",
    "idl_type": "InitParams",
    "market_state": "pda:strategy:str:pool,key:input:mint_a,key:input:mint_b,arg:fee_bps",
    "args": [{ "name": "fee_bps", "type": "u16", "label": "Pool fee (basis points)" }],
    "accounts": [
      { "name": "mint_a", "source": "input:mint_a" },
      { "name": "mint_b", "source": "input:mint_b" },
      { "name": "vault_a", "source": "ata:market_state,input:mint_a", "writable": true },
      { "name": "vault_b", "source": "ata:market_state,input:mint_b", "writable": true },
      { "name": "token_program_a", "source": "token_program_of:input:mint_a" },
      { "name": "token_program_b", "source": "token_program_of:input:mint_b" },
      { "name": "associated_token_program", "source": "associated_token_program" }
    ]
  },
  "seed": {
    "description": "Opens a pool funded by a seeder, such as a launchpad graduating a token. The pool has no LP shares, so seeded liquidity stays in it.",
    "idl_type": "InitParams",
    "market_state": "pda:strategy:str:seeded,key:seeder,key:mint:0,key:mint:1,arg:fee_bps",
    "args": [{ "name": "fee_bps", "type": "u16", "label": "Pool fee (basis points)" }],
    "accounts": [
      { "name": "vault_a", "source": "ata:market_state,mint:0", "writable": true },
      { "name": "vault_b", "source": "ata:market_state,mint:1", "writable": true },
      { "name": "associated_token_program", "source": "associated_token_program" }
    ]
  },
  "conformance": {
    "report": "https://example.com/report.json",
    "sha256": "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08"
  },
  "security": {
    "contact": "security@example.com",
    "policy": "https://example.com/security",
    "audits": [{ "by": "Example Audits", "url": "https://example.com/audit.pdf", "date": "2026-10-01" }]
  }
}
```

### Fields

Only `schema` and `name` are required. Unknown keys are allowed everywhere and ignored, so later additions don't break older readers.

| Field | Meaning |
|---|---|
| `schema` | Always `pipeline-strategy-metadata/1` |
| `name` | Up to 64 characters |
| `description` | Up to 2,000 characters |
| `image` | Logo or icon URL |
| `category` | `amm`, `launchpad`, `order-book`, `auction`, `lbp` or `other` |
| `tags` | Up to 16 free tags, 32 characters each |
| `links` | `website`, `docs`, `source` (a link for people), `idl` (your Anchor IDL or Codama file); social accounts `twitter`, `github`, `discord`, `telegram`, `farcaster`; and any other named URL. A social link on an unexpected site (a `twitter` link not on x.com or twitter.com, say) is accepted with a warning |
| `source` | `{ repository, commit?, path? }`: the code a verified build is made from. `path` is the program's directory |
| `init` | How to create a market (below) |
| `seed` | How another program creates and funds a market through `pipeline_seed_liquidity` (below; optional, see section 9) |
| `conformance` | `{ report, sha256? }`: a `pipeline-check` JSON report and its SHA-256 in hex |
| `security` | `{ contact, policy?, audits? }`. `contact` is an email address, URL or handle; each audit is `{ by, url?, date? }` with `date` as `YYYY-MM-DD` |

Every URL must start with `https://`, `ipfs://` or `ar://`. Other schemes, including `http://`, make the document invalid.

An unknown `category` is a warning, not an error, so new values can be added later.

Metadata describes market creation and seeding only. Earlier revisions had an `actions` section for other instructions; a document that still has one is valid, but readers ignore the section and report a warning.

### `init`: creating a market

`init` describes the `create_market` call.

| Field | Meaning |
|---|---|
| `args` | Encoded in order with Borsh, with no discriminator, to form `init_data` (the `data` your `pipeline_init_market` receives) |
| `accounts` | Your own setup accounts. They are passed after the router's four fixed accounts (market signer, market state, payer, system program) |
| `market_state` | Where the market state lives. `new_keypair` (the default): the creator generates a keypair, which signs. Or an account source, usually a `pda:` |
| `idl_type` | The IDL type `init_data` decodes to, if you publish an IDL |
| `description` | Shown on the create form |

`init` can't use the sources that need an existing market (`mint:i`, `vault:i`, `token_program:i`, `wallet_token_account:i`). Use `input:` for the mints instead, as in the example. `market_state` can't be `market_state` or `market`.

### `seed`: accepting graduations

`seed` describes a `pipeline_seed_liquidity` call (section 9), so a launcher can open a market on your strategy without code written for it. Leave it out if you don't implement seeding.

| Field | Meaning |
|---|---|
| `args` | Encoded in order with Borsh, with no discriminator, to form `SeedRequest.data` |
| `accounts` | Your own seed accounts. They are passed after the five fixed seed accounts and the three accounts per mint; transfer-hook accounts follow them |
| `market_state` | An account source giving the new market state's address, usually a `pda:` derived from `key:seeder`. If you leave it out, the seeder must know the address some other way |
| `idl_type` | The IDL type `data` decodes to, if you publish an IDL |
| `description` | Shown to the launcher |

Inside `seed`, `mint:i` and `token_program:i` are the seeded mints and their token programs, in the order the seeder passes them. `seeder`, `escrow:i` and `lp_recipient` are only available in `seed`. `seed` can't use `wallet`, `vault:i` or `wallet_token_account:i`: there is no user wallet, and the vaults are yours to list. `market_state` can't be `new_keypair` (nobody can sign for it), `market_state` or `market`.

The example's pool lives at `["seeded", seeder, mint_a, mint_b, fee_bps]` and its vaults are its associated token accounts, so the whole call comes from the seeder, the mints and the fee.

### Arguments

Each argument is `{ name, type, label?, description?, decimals_of? }`. `name` is an identifier (letters, digits, `_`). `decimals_of` is an account source naming the mint whose decimals a form should use for the amount, such as `mint:0`.

| Type | Borsh encoding |
|---|---|
| `u8`, `u16`, `u32`, `u64` | Little-endian unsigned integer |
| `i64` | Little-endian signed integer |
| `bool` | One byte, 0 or 1 |
| `pubkey` | 32 bytes |
| `bytes` | u32 length, then the bytes |
| `string` | u32 length, then UTF-8 |

### Accounts

Each account is `{ name, source, signer?, writable? }`. `signer` and `writable` default to `false`.

| Source | Account |
|---|---|
| `wallet` | The market creator's wallet (`init` only) |
| `market_state` | The market's state account |
| `market` | The router's market account |
| `strategy_program` | Your program |
| `system_program` | The system program |
| `associated_token_program` | The associated token account program |
| `mint:i` | `seed` only. The seeded mint at index `i` (0–3) |
| `token_program:i` | `seed` only. The token program of mint `i` |
| `vault:i`, `wallet_token_account:i` | An existing market's vault, and the user's associated token account, for mint `i`. Neither `init` nor `seed` can use them |
| `seeder` | `seed` only. The seeder PDA (seed account 0) |
| `escrow:i` | `seed` only. The seeder's escrow for mint `i` |
| `lp_recipient` | `seed` only. The LP recipient (seed account 4) |
| `fixed:<address>` | A fixed address |
| `input:<name>` | An address the user enters |
| `pda:<program>:<seed>,<seed>…` | A PDA. `<program>` is an address, or `strategy` for your program |
| `ata:<owner>,<mint>` | The associated token account of `<owner>` for `<mint>`; both are sources |
| `ata:<owner>,<mint>,<token_program>` | The same, under the token program given by a third source (such as `fixed:<address>` or `account:<name>`, or `token_program:i` in `seed`) instead of the mint's |
| `token_program_of:<mint>` | The token program that owns the mint given by a source |
| `account:<name>` | The address of an earlier account in the same section's `accounts`, by its `name` |

A `pda:` seed is one of:

| Seed | Bytes |
|---|---|
| `str:<text>` | UTF-8 text, at most 32 bytes, with no commas |
| `hex:<bytes>` | Raw bytes as hex, at most 32 |
| `key:<source>` | The 32 bytes of another source's address |
| `arg:<name>` | The Borsh encoding of the named argument. The example's `arg:fee_bps` is the two little-endian bytes the test strategy uses as its fee seed |

Sources nested inside `pda:`, `ata:` and `token_program_of:` can't themselves be `pda:` or `ata:` sources, but they can be `account:` sources. That is how to use a derived address inside another source: list it as an account first, then refer to it by name. A vault that is the associated token account of a mint your strategy derives:

```json
"accounts": [
  { "name": "bear_mint", "source": "pda:strategy:str:bear,key:market_state", "writable": true },
  { "name": "bear_vault", "source": "ata:market_state,account:bear_mint", "writable": true }
]
```

`account:<name>` can only refer to an account before it in the same section (`init` or `seed`), so accounts resolve in order. A reference to the account itself, a later one, an unknown name, or a name more than one account has makes the document invalid; the name must be an identifier. `market_state` can't use `account:` (it is resolved before the accounts). `decimals_of` can refer to any of the section's accounts; the TypeScript SDK's `resolveInit` and `resolveSeedAccounts` return them by name as `accountAddresses` (or call `resolveMetadataAccountList`). A PDA has at most 15 seeds (Solana allows 16, including the bump the SDK adds).

For a two-part `ata:` and for `token_program_of:` on a mint that isn't one of the market's, the SDK needs the mint's token program. Pass it in, or give the SDK an RPC client to look it up. A mint your strategy creates in the same call doesn't exist yet, so nobody can look it up: name its token program in the `ata:` source instead, and the accounts resolve from the document alone:

```json
"accounts": [
  { "name": "bear_token_program", "source": "fixed:TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb" },
  { "name": "bear_mint", "source": "pda:strategy:str:bear,key:market_state", "writable": true },
  { "name": "bear_vault", "source": "ata:market_state,account:bear_mint,account:bear_token_program", "writable": true }
]
```

## 8. Testing

Test your strategy against the real router in LiteSVM: `crates/pipeline-tests` shows the setup (`tests/common/mod.rs`) and the kinds of checks worth copying, including quote-versus-execution equivalence (`tests/quoter.rs`). Build programs with `scripts/build-programs.sh`, then run `cargo test`.

## 9. Optional: accepting graduations

A strategy can let another program create and fund a new market in one call. A launchpad can use this to graduate a token straight into your AMM. Implement `pipeline_seed_liquidity` (discriminator `sha256("global:pipeline_seed_liquidity")[..8]`, argument `SeedRequest { amounts, data }`), and its read-only companion `pipeline_check_seed` ([below](#pipeline_check_seed-required-of-graduation-targets)), which Pipeline's launchpad requires of every graduation target. Types and account indices are in `pipeline_strategy_interface::seed_accounts`.

| Index | Account |
|---|---|
| 0 | Seeder: a PDA of the calling program (signer). It owns the escrows |
| 1 | New market state (writable; you create it) |
| 2 | Payer (signer, writable): a system account with a bounded amount of SOL. Pay rent from it; don't reassign or allocate it, or the caller fails the transaction |
| 3 | System program |
| 4 | LP recipient: owner for any LP tokens or position you issue (ignore it if you have none) |
| 5… | For each mint: mint, the seeder's escrow (writable), token program |
| then | Your own accounts (vaults and so on), then transfer-hook accounts |

**Rules:**

- **Derive the new market state's address from the seeder.** For example, the reference strategy uses `["seeded", seeder, mint_a, mint_b, fee]`, so nobody can create or fund the market first at a bad price. Never let a market state address be used twice: the router's market records are permanent, so a market state that was recorded, closed and created again keeps its old record and can't be registered, and a seeder may refuse an address the router already has a record for.
- **Create the market state with transfer + allocate + assign** (as Anchor's `init` does), not a plain system `CreateAccount`. Anyone can compute a seeder-derived address and send it the rent-exempt minimum (about 0.0009 SOL) in advance, and `CreateAccount` then fails on every attempt.
- **Keep the accounts you create cheap.** Whoever graduates a token pays their rent. Pipeline's launchpad pays that caller a fixed 0.015 SOL, and an ordinary graduation already costs about 0.007 SOL, so a market that needs much more than that gives nobody a reason to do it.
- **Validate every account the caller chooses.** The accounts after the per-mint ones, and every account your `pipeline_quote` reads, are chosen by whoever calls the seeder (for a launchpad graduation, any keeper), not by the person who set up the launch. Derive or check every account you write to or price from (vaults, LP accounts, resolved accounts) from your market state and mints. Take fees, admins and recipients from `data` only.
- **Derive your vaults from your market state** (for example its associated token accounts, owned by the market state) and check every vault the seeder passes against that. Never record a vault because the seeder named it: whoever called the seeder could then name accounts it controls and own the new market's funds. A seeder may require each declared vault to be an initialised token account of its mint held by the new market state itself (the market state is its owner, with no delegate and no close authority), and refuse the market otherwise; that can't protect a market that adopts caller-named accounts for anything else.
- **Take exactly `amounts[i]` from each escrow**, and open the market at the price those amounts imply. A seeder may refuse a market that leaves any of the amounts it offered in its escrows. `data` carries your setup parameters, such as a fee tier.
- **Forward transfer-hook accounts** to every transfer of a hooked mint. A launched token, or its quote token, may have a transfer hook; the seeder passes its hook accounts after your own accounts, and the reference strategy forwards them all to `transfer_checked`.
- **Put what prices your pool into the vaults your `pipeline_market_info` declares.** A seeder may call your `pipeline_market_info` right after seeding, with the new market state as its first account, and require that the vault you declare for each seeded mint is held by the market state (above) and received what left its escrow for the pool (counting the Token-2022 transfer fees withheld in it, however many transfers you use). Answer it from the market state, plus any extra accounts you document: a seeder may pass extra read-only accounts after the market state for a market info that reads more than its state. Your market info must also pass the router's checks, so the market can be registered: distinct mints, a vault for each, no vault that is the market's own Pipeline fee account for its mint (`VaultIsFeeAccount`), and any fee mint you declare among them. A seeder may run the same checks. Answer the router and the seeder alike: a market info that changes between seeding and registration leaves a market nobody can register. If a seeder offers a separate share on top of the pool's amount, you may keep it in the declared vault (account for it in your state) or in an account of your own, which you must derive and check like a vault, since the seeder doesn't.
- **Store the router's market signer** for the new market state, as `pipeline_init_market` does.
- **Set return data** to `SeedResult { taken, lp_amount }`. Callers measure their escrows rather than trust it.
- **List the new market's mints in any order you like**, and add mints of your own if your design needs them. A seeder finds its mints in your market info by address and uses your indices in its quotes.
- **Make `pipeline_quote` work on the freshly seeded market, in the same transaction.** A seeder may check the opening price by quoting a small buy and a small sell against the new market right after seeding, against the price of what reached your vaults after transfer fees. Expect this call shape: every account read-only; `trader` is `None` and `extra` is empty; exact-in; mint indices as your market info lists them; the fixed quote accounts name the new market (its router market signer, market state, mints and token programs) and the input vault is the one your market info declares for the input mint, and no other token account of the market's mints appears anywhere in the list; the trader accounts are placeholders; then whatever your `pipeline_resolve_accounts` lists, as the caller resolved it. The market doesn't exist before seeding, so callers can't simulate your account resolution in advance: keep the accounts your quote needs derivable from the market's address and mints, and check them.

### `pipeline_check_seed`: required of graduation targets

Implement `pipeline_check_seed` alongside `pipeline_seed_liquidity` (discriminator `sha256("global:pipeline_check_seed")[..8]`, `pipeline_strategy_interface::discriminator::CHECK_SEED`; account indices in `check_seed_accounts`). Pipeline's launchpad calls it when a token launches and refuses to launch into a target without it, so it is required of every graduation target.

It answers one question: would `pipeline_seed_liquidity` with this request and these mints be accepted? Return `Ok` for yes; any error is the refusal, and the launch fails with your error.

**Argument:** the same `SeedRequest { amounts, data }` that `pipeline_seed_liquidity` would get. Pipeline's launchpad passes the launch's seed data and the least it can offer at graduation: the quote and tokens it would seed if the launch raised exactly its target, less the higher of each mint's current and scheduled transfer fee on the way into its escrows.

Graduation offers at least these amounts, usually more, and the price can differ. Launch fees add quote, so the opening price can be higher than the checked one; after a launch completes with an exact-out buy, it can be very slightly lower. A quote token with a transfer fee can deliver less if its issuer raises the fee later. **Accept any seed at least as large as the checked one, at the checked price or above**, with a small tolerance below it. Don't put a maximum, a range or a price band in your validation: a seed outside it makes your seeding refuse, and the launch then refunds its buyers.

| Index | Account |
|---|---|
| 0 | Mint 0 |
| 1 | Mint 0's token program |
| 2 | Mint 1 |
| 3 | Mint 1's token program |
| 4… | Any extra accounts the launcher passes, for a check that reads more |

Mints come in the order `pipeline_seed_liquidity` gets them (for Pipeline's launchpad: the token, then the quote). Every account is read-only and nothing signs, even if the launch transaction marks an account writable or signing, so the check can't write anything.

**Rules:**

- **Agree with `pipeline_seed_liquidity`.** Refuse whatever it would refuse for this request, these mints and these token programs, and accept whatever it would accept. The simple way is one validation function called from both, as `programs/test-strategy-cp` does: decode and validate `data`, the number of amounts and any minimums on them, the mints and their token programs.
- **Write nothing and expect no signer.** Only what exists at launch can be checked; the seeder, the escrows, the payer's SOL and the new market's address only exist at graduation.
- **Actually check.** A program whose dispatcher answers `Ok` to any instruction it doesn't recognise passes the check without looking, and its launches can then refund. Return an error for unknown instructions.
- **Seeding runs deeper than the check.** The check runs read-only with no transfers; seeding runs seeder, your program, token program, transfer hook, inside one transaction's call-depth, compute and instruction-trace limits. Whatever your seeding does beyond the check (calling other programs, routing through Pipeline) must fit there, or graduation fails although the check passed. Trading on one of your own program's markets during seeding is refused outright: the runtime doesn't allow the re-entry.
- **Don't be a seeded mint's transfer-hook program.** Token-2022 would call your program as the hook while your program is moving the seed, and the runtime refuses that re-entry. Pipeline's launchpad refuses a target that is the hook program of either mint at launch (`TargetIsTransferHook`).
- **A check that accepts a seed its seeding then refuses** leaves the launch to refund its buyers at one average price once graduation's window closes, which favours early buyers over late ones. Keep the two in step when you upgrade.

A launchpad may stop trying: Pipeline's launchpad, for one, refunds its buyers instead if graduation hasn't succeeded 3 days after the launch completes, so a target whose seeding or opening price keeps failing loses the launch rather than delaying it.

The caller then records the market with the router's `register_existing_market` (passing the same extra market-info accounts, if any) and `init_fee_account` for every mint. Do it in the same transaction as the seeding, so the market is complete and tradable from its first block; when that doesn't fit, use a v0 transaction with an address lookup table. Pipeline's launchpad does this. See `pipeline_seed_liquidity` and `pipeline_check_seed` in `programs/test-strategy-cp` (about 80 lines together). Describe `data` and your own accounts in the `seed` section of your metadata (section 7) so launchers can fill them in.
