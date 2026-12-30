# Orca Whirlpools Strategy Adapter (`strategy-orca`)

License: Apache-2.0. Attribution: `@staccoverflow`.

`programs/strategy-orca/` is a standalone, native Solana (no-Anchor) Pipeline strategy program that wraps Orca Whirlpools (`whirLbMiicVdio4qvUfM5KAg6Ct8VwpYzGff3uctyCc`) and compatible Whirlpool-layout fork programs behind Pipeline's standard 5-instruction strategy interface.

## Operating Modes: Canonical Adapter vs `stacc`-Controlled `PinnedConfig`

| Property | `AdapterMode::Canonical` (`0`) | `AdapterMode::PinnedConfig` (`1`) |
|---|---|---|
| Whirlpool owner program | Strictly `whirLbMiicVdio4qvUfM5KAg6Ct8VwpYzGff3uctyCc` | Canonical Orca program OR custom `stacc` Whirlpool-layout program ID |
| `pool.whirlpools_config` check | Optional (`[0; 32]` allows any config on canonical program; non-zero pins it) | Required, non-zero; rejects mismatched config (`ConfigMismatch`) |
| Config authority checks | Optional | Pins `fee_authority`, `collect_protocol_fees_authority`, `reward_emissions_super_authority` against live `WhirlpoolsConfig` account |
| Reward authority check | Optional | Pins `whirlpool.reward_infos[0].extension` (`RewardAuthorityMismatch`) |
| Fee tier & tick-spacing bounds | Validated (`min_tick_spacing..=max_tick_spacing`, `max_fee_rate <= 60_000`, `max_protocol_fee_rate <= 2_500`) | Strictly enforced per market PDA |
| Optional access guard | Optional | Pins a readonly initialized `access_guard` account (key match + non-empty data only; see Honest Limitations below) |
| Market state PDA seeds | `["orca-market", whirlpool, [0], sha256(policy)]` | `["orca-market", whirlpool, [1], sha256(policy)]` |
| Typical use case | Routing existing Orca liquidity through Pipeline with zero direct Orca client code | Launching custom LST/SOL or curated pools with `stacc`-owned fee tiers, reward emissions, and access rules |

Because `sha256(policy)` is embedded in the `OrcaMarketState` PDA seeds, a market initialized with weaker bounds or a different config cannot squat the address of a stricter market (Pipeline `STRATEGY-GUIDE.md` Rule 8).

## Why `stacc`'s 384 Grandfathered `WhirlpoolsConfig` Accounts Matter

Creating new Orca `WhirlpoolsConfig` accounts on canonical `whirLbMiicVdio4qvUfM5KAg6Ct8VwpYzGff3uctyCc` is **no longer permissionless**: `wp2/programs/whirlpool/src/auth/admin.rs` restricts `initialize_config` to hardcoded `ADMINS` keys:

- Mainnet: `GwH3Hiv5mACLX3ufTw1pFsrhSPon5tdw252DBs4Rx4PV`, `AqiJTdr9jLPDAk5prGhWFHtSM1qJszAsdZVV7oeinxhh`
- Devnet: `3otH3AHWqkqgSVfKFkrxyDqd2vK6LcaqigHrFEmWcGuo`, `9Pxdxw2iC1FY5qG3wsRLU6tDjstzEUvTEpPoFQeXZYMy`
- Localnet: `tstYmkF9JHjZbSugJe1H3ygUTox1bqSxpn5QjxMwVrm`, `tstxHWKz4c1ChCqTcqvTMfcrxKQCs4ka1ypdTuZu5pH`

Canonical Orca only exposes a handful (~6) of standard public fee configs. By contrast, verified local snapshots (`orca-bump/inventory.json`, `orca-bump/full-run.txt`, `orca-bump/verify.txt`) show that **`stacc` (`12Nqk2jyA3XNe3rPxAaLFixytmohnMrBfCsdwrCfWNm2`) already holds `fee_authority` over `384` grandfathered `WhirlpoolsConfig` accounts covering `1,832` existing pools**:

- `384` grandfathered configs (`123` currently empty and ready for brand-new custom pools; `153` config extensions; `675` fee tiers; `69` adaptive fee tiers across `64` configs).
- `1,832` pools scanned (`207` with live liquidity in the snapshot; `270` with protocol fees owed).
- `15` partial-role configs lacking `rewardEmissionsSuperAuthority` (handled accurately in `--inventory` manifest generation by pinning only roles actually held by `stacc`).
- **Verified `1`-bp protocol fee target:** `orca-bump/verify.txt` confirms all `384` configs and all `1,832` pools are at `protocol_fee_rate = 1` bp of LP trading fee (down from legacy `2500`, i.e., `25%` of LP fee; `753` updates across `38/38` batches, `0` failures).

Wrapping those `384` grandfathered configs through `strategy-orca` in `AdapterMode::PinnedConfig` turns Pipeline into an instant **custom-fee-tier, reward-controlled, optional-access-guard CLMM layer on canonical Orca** that new entrants cannot recreate without Orca admin approval.

### Alignment with `MetalLegBob/pipeline#7` (Low `1`-bp Protocol Fee Economics)

As documented in [MetalLegBob/pipeline#7](https://github.com/MetalLegBob/pipeline/issues/7), flat `25 bps` (`0.25%`) *per hop* prices out rational LST, stable, and arbitrage flow (`1-10 bps` clearing spreads on Solana; `1 bps` lowest Orca tiers; `0 bps` default router fee on Jupiter; `~50-100 bps` compounded across 2-4 hops). Pairing:

- `stacc`'s **`1`-bp protocol-fee-of-LP-fee** Whirlpool configs (which keep total pool friction razor-thin for LST/SOL and pegged pairs, e.g. `1`-bp LP fee * `1/10,000` protocol cut = `0.0001 bps` effective protocol take), with
- Pipeline's **route-once / `up/hit, down/time` dual fee ratchet** (`0-1 bps` base floor for calm swaps and bystanders),

makes LST/stable/arb pools genuinely competitive on net output after fees.

### Additional Config Path: Custom Whirlpool-Layout Program

For deployments beyond the `384` grandfathered canonical configs, teams can also deploy a dedicated Whirlpool-layout program binary with `stacc` as admin and set `InitParams.policy.expected_whirlpool_program` to that program ID in `PinnedConfig` mode. `scripts/orca-stacc-config/orca-stacc-config.mjs` supports both single-config manifests (`--config`) and full read-only ingestion of the `384`-config / `1,832`-pool inventory (`--inventory`) without touching private keys or mainnet RPCs.

## Architecture & Pipeline Compliance

1. **Custody vaults and direct output delivery:** `pipeline_market_info` declares `[mint_a, mint_b]` and `[adapter_vault_a, adapter_vault_b]` (ATAs owned by the `OrcaMarketState` PDA). Pipeline transfers input into `adapter_vault_in`, `strategy-orca` invokes Orca `swap_v2` with `market_state` signing as `token_authority`, and Orca sends output directly to `trader_output` (saving one output transfer fee and CPI). Any leftover input above `recorded_dust` (partial fills or `ExactOut`) is refunded to `trader_input`.
2. **Two-round `pipeline_resolve_accounts`:**
   - Round 0 returns `[whirlpool (writable)]` with `complete: false`.
   - Round 1 parses `whirlpool.tick_current_index`, derives the exact 3 tick-array PDAs (`start_tick_indexes_for_swap`) and `oracle` PDA, and returns `[whirlpool, orca_vault_a, orca_vault_b, tick_array_0, tick_array_1, tick_array_2, oracle, whirlpool_program, memo_program, (config), (access_guard)]` with `complete: true`.
3. **Exact Q64.64 quoting and layout verification:** Shared `prepare_and_quote` drives both `pipeline_quote` and `pipeline_swap`, verifying discriminators, owners, `FixedTickArray` (9,988 bytes) and `DynamicTickArray` (variable-length `u128` bitmap popcount layout), `start_tick_index` bounds (including negative left-edge arrays), and Token-2022 `TransferFeeConfig` rounding (including Orca's 100% transfer-fee inverse cap fix).
4. **Combo with `strategy-lst`:** Set `access_guard` to the `strategy-lst` allowlist/state PDA (or protocol guard PDA) and pin `tick_spacing` to `[1, 8]` with tight `max_fee_rate` bounds to curate LST/SOL concentrated-liquidity markets routed through Pipeline.

## Registration & Market Creation Steps

1. Build `strategy-orca` SBF binary with `cargo build-sbf --manifest-path programs/strategy-orca/Cargo.toml` and deploy with the upgradeable loader.
2. Call Pipeline's `register_strategy` signed by the upgrade authority, pointing `metadata_uri` at a hosted copy of `programs/strategy-orca/metadata.json`.
3. Generate the dry-run manifest:
   ```bash
   node scripts/orca-stacc-config/orca-stacc-config.mjs --self-test
   node scripts/orca-stacc-config/orca-stacc-config.mjs \
     --config scripts/orca-stacc-config/config.example.json \
     --out /tmp/orca-stacc-manifest.json
   ```
4. For each pool, submit in one transaction (reviewed offline before signing):
   - Optional `initialize_config` / `initialize_config_extension` / `initialize_fee_tier` / `initialize_token_badge` / `initialize_pool_v2` (for new `PinnedConfig` pools).
   - Pipeline `create_market` with `init_data_hex` and `strategy_setup_accounts` from the manifest (or `register_existing_market` if initialized separately).
   - Pipeline `init_fee_account` for both `mint_a` and `mint_b`.
5. Keep `create_market` / `swap` transactions reviewed with `pipeline-client` so `max_creator_lamports`, rent, and slippage are verified before execution.

## Honest Limitations

- **Token-2022 `TransferHook` unsupported through Pipeline (`TransferHookUnsupported`):** Solana's max CPI call depth is 4. `Router [1] -> strategy-orca [2] -> Orca swap_v2 [3] -> Token-2022 [4]` fills all 4 frames; a transfer hook at depth 5 fails at runtime. Active `TransferHook` mints are rejected cleanly with error code `6026` before invoking CPI.
- **Adaptive-fee pools rejected (`UnsupportedAdaptiveFeePool`):** Pools where `fee_tier_index != tick_spacing` use an oracle-backed volatility accumulator. Until that accumulator is mirrored in `math.rs`, those pools are rejected cleanly with error code `6025` to prevent quote/swap divergence.
- **`access_guard` is not a signer or allowlist check yet:** Because Pipeline strips signer privileges from remaining accounts (`programs/pipeline/src/lib.rs`), `access_guard` enforces exact account key match plus non-empty initialized data only. True permissioned swap/LP gating (e.g. an allowlist or pause byte) requires extending `prepare_and_quote` to deserialize the guard account's owner/discriminator/state schema (or calling a dedicated gatekeeper instruction directly).
- **Rule 10 forwarding caveat:** Because Orca `swap_v2` pulls tokens from `token_owner_account` into Orca's own vault, `adapter_vault_in` does not retain the swapped input after `pipeline_swap` returns. Pipeline still charges its fee on `max(trader_spent, vault_kept).min(amount_in)`, so ordinary SPL Token and non-hooked Token-2022 transfers charge the full input; only a hypothetical refill hook could shrink `trader_spent`, and hooked mints are already refused.
- **Two-hop input transfer fee:** On Token-2022 mints with `TransferFeeConfig`, `trader -> adapter_vault_in -> orca_vault_in` incurs two input transfer fees. Output transfers go directly from Orca's vault to `trader_output` (one output transfer fee). Quotes model both hops explicitly.
- **Placeholder strategy program ID:** `DEFAULT_STRATEGY_PROGRAM_ID_STR` (`orcaStr111...`) and `config.example.json` use placeholder/example keys until deployment. No real keypairs are committed and no mainnet transactions have been broadcast.
- **Host unit tests only:** On-chain CPI execution against a live LiteSVM router + Orca Whirlpool SBF binary has not yet been run inside this standalone crate.
