# Distribution / Identity / Fair Launch Strategy (`strategy-distribution`)

License: Apache-2.0. Attribution: `@staccoverflow`.

`programs/strategy-distribution/` is a standalone native Solana Pipeline strategy crate (workspace root at `programs/strategy-distribution/Cargo.toml`) that unifies four stacc distribution, identity and fair-launch primitives behind the exact five `pipeline-strategy-interface` instructions.

## Reference Metadata

| Reference | Value |
|---|---|
| nfting program | `14m2HBX8Y3FVNwdxGLhnDBHhsHG9QhjNfP7thXqm8iRb` |
| Metaplex Bubblegum program | `BGUMAp9Gq7iTEuizy4pqaxsTyUCBK68MDfK752saRPUY` |
| Ouija group program | `EsrqfUpGRmYppZJ6spQtQJ2QzdSCQHYhvYXXHgpBRqhG` |
| Ouija source | `https://github.com/staccDOTsol/ouija-solana-tor-identity-collapse` |
| Savings Wallet / Swig source | `https://github.com/staccDOTsol/savings-wallet` |
| nfting source | `https://github.com/staccDOTsol/nfting` |
| Market state magic / seed | `DISTUNLK` / `["distribution-market", sha256(borsh(DistributionInitParams))]` |
| Strategy program ID | Not yet deployed as a Pipeline strategy |

## Unifying Primitives

### 1. brickr Merkle pro-rata unlock and redistribution rounds

- Leaf hash: `sha256(leaf_index_le || recipient || shares_le)`.
- Pair hash: `sha256(min(a, b) || max(a, b))` with byte-wise lexicographic ordering.
- `verify_merkle_proof` checks proofs up to depth `32` using real SHA-256.
- `pro_rata_payout` computes `floor(amount * shares / round_total_shares)` with checked `u128` intermediates.
- `DistributionRound` implements unlock gating, round snapshot freeze, per-round claim bitmaps, sticky qualification bitmaps, double-claim rejection, and `start_redistribution_round` which advances rounds after the timeout and uses `qualified_shares_total` as the next denominator.

### 2. toro-compose / launch-composer Nash-table fee splitter

- `NashTable` holds recipient weights in basis points.
- `split(fee)` uses deterministic largest-remainder allocation with lower-index tie breaking.
- Every split is verified in production so `sum(parts) == fee` exactly for all inputs, including `u64::MAX`.
- The default launch table allocates `70/20/10` to creator, referrer and stacc recipient. Swap fees accumulate per participant in `fees_accrued`.

### 3. nfting deterministic Bubblegum cNFT rarity-threshold mint gate

- `bubblegum_asset_id(tree, nonce)` derives the Bubblegum asset PDA with seeds `["asset", tree, nonce_le]` under `BGUMAp9Gq7iTEuizy4pqaxsTyUCBK68MDfK752saRPUY`.
- `rarity_gate` hashes the asset ID with Keccak256, converts the first eight big-endian bytes modulo the rarity map length into a mint index, and rejects scores below `min_rarity`.
- Empty rarity maps return `NoRarityData`; thresholds above `100` return `InvalidRarityThreshold`; below-threshold scores return `RarityBelowThreshold`.

### 4. Savings Wallet / Swig SIMD-0385 and Ouija identity hook

- `compile_unsigned_transaction_v1` and `parse_transaction_v1` implement the SIMD-0385 TransactionV1 (`0x81`) envelope: prefix, signature counts, config mask, blockhash, static addresses, optional priority fee, compute limit, loaded accounts data size, heap size, instruction headers, payloads, and trailing signature slots.
- Wire size is bounded by the protocol limit of `4096` bytes and static accounts by `64`.
- `ed25519_pubkey_to_onion` and `onion_to_ed25519_pubkey` implement the Tor v3 encoding: `SHA3-256(".onion checksum" || pubkey || 0x03)[..2]`, base32 lowercase, and `.onion` suffix.
- `validate_domain_hook` checks the Ed25519 to Tor v3 binding and derives a deterministic SHA-256 metadata digest used by the market state.

## Exact 5 Instruction Interface

`src/lib.rs` dispatches every `pipeline-strategy-interface` discriminator:

1. `pipeline_init_market`: validates `DistributionInitParams`, derives the market PDA, verifies the router market signer, validates the Ouija domain hook, initializes `DistributionRound`, the `NashTable`, and fee accrual slots.
2. `pipeline_market_info`: returns the two mints, two vaults, `supports_exact_out = false`, and fee mint index `0`.
3. `pipeline_resolve_accounts`: returns the output vault, merkle tree, nfting program and Bubblegum program references with `complete = true`.
4. `pipeline_quote`: ExactIn only, using the same `quote_distribution_swap` path as swaps. Deterministic fixed-price conversion with `ceil_bps` fee and Nash-table split.
5. `pipeline_swap`: verifies the router market signer, revalidates the Ouija identity hook digest, applies `credited_input`, enforces slippage, applies the rarity gate when an 8-byte nonce is supplied in `extra`, and updates fee accrual, volume and swap counters.

Both `custom-heap = []` and `custom-panic = []` features are present alongside `no-entrypoint`. Production paths contain zero `.unwrap()` calls. Error codes occupy `8100..=8133`.

## Registration

1. Build with `cargo build-sbf --manifest-path programs/strategy-distribution/Cargo.toml` when an SBF toolchain is available.
2. Register the deployed program with Pipeline `register_strategy` and publish `programs/strategy-distribution/metadata.json`.
3. Create markets with `pipeline_init_market` using Borsh-encoded `DistributionInitParams`. The identity onion must match the configured Ed25519 public key.
4. Use empty swap `extra` for ungated trades or an 8-byte little-endian Bubblegum nonce to activate the rarity gate.

## Honest Status and Limitations

- **Audits:** 0 (unaudited).
- **Test scope:** Host unit tests only via `cargo test --manifest-path programs/strategy-distribution/Cargo.toml` (7 passed, 0 failed, 0 warnings). No SBF build, LiteSVM router integration, or live mainnet acceptance run was executed.
- **Swap handler scope:** The strategy updates internal accounting and validates signer, identity hook, rarity gate and slippage, but does not yet perform live SPL or Token-2022 vault transfer CPIs. Distribution claims and redistribution rounds are exposed as pure host-tested state transitions and still need dedicated on-chain instructions and live token settlement before production use.
- **Not deployed:** `strategy-distribution` is not yet deployed to devnet or mainnet as a registered Pipeline strategy program.
- **ExactOut:** unsupported and rejected with `ExactOutUnsupported` (`8105`).
