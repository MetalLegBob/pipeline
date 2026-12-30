# `orca-stacc-config`

Zero-dependency dry-run manifest generator for deploying a `stacc`-controlled Orca `WhirlpoolsConfig`, configuring fee tiers, token badges, and reward authorities, and generating Pipeline `strategy-orca` market registration manifests.

## Safety

- Strictly **dry-run only**: refuses `--execute`, `--send`, and `--keypair`.
- Never reads private keys, signs transactions, or contacts mainnet RPC endpoints.
- All JSON files contain pubkeys and instruction metadata only (passes `scripts/check-no-keypairs.sh`).

## Usage

```bash
# Verify PDAs, discriminators, and example manifest generation
node scripts/orca-stacc-config/orca-stacc-config.mjs --self-test

# Generate dry-run manifest from a config file
node scripts/orca-stacc-config/orca-stacc-config.mjs \
  --config scripts/orca-stacc-config/config.example.json \
  --out /tmp/orca-stacc-manifest.json

# Ingest stacc's 384 grandfathered WhirlpoolsConfigs / 1,832 pools (read-only, dry-run)
node scripts/orca-stacc-config/orca-stacc-config.mjs \
  --inventory /Users/stacc/orca-bump/inventory.json \
  --max-protocol-fee-rate 1 \
  --out /tmp/orca-stacc-384-manifest.json
```

In `--inventory` mode, each pool is strictly pinned to its own `whirlpools_config` and live authority roles (handling partial-role configs cleanly), while adaptive-fee pools (`feeTierIndexSeed !== tickSpacing`) are separated into `skipped_adaptive_fee` because `strategy-orca` rejects them until the volatility accumulator is mirrored. Live mint owners (SPL Token vs Token-2022) must be checked before submitting `create_market` so adapter ATAs match the mint's token program.

Schema: [`config.schema.json`](./config.schema.json). Attribution: `@staccoverflow`. License: Apache-2.0.
