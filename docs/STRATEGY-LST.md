# All-LSTs & Permissionless Multi-LST Basket Strategy (`strategy-lst`)

License: Apache-2.0. Attribution: `@staccoverflow`.

`programs/strategy-lst/` is a standalone, native Solana (no-Anchor) Pipeline strategy exposing SOL-backed liquid staking tokens (LSTs) to Pipeline's 5-instruction strategy interface. It is modeled on `staccDOTsol/permissionless-lst-engine`, `staccDOTsol/permissionless-lst` PR #1, and `okxlabs/Web3-DEX-Router-Solana-V1` PR #4.

## Operating Modes

| Mode | Description |
|---|---|
| `LstMode::SingleStakePool` | Mode A: single vanilla SPL or Sanctum Stake Pool pair (`mints[0] = wSOL`, `mints[1] = LST`), priced at exact `total_lamports / pool_token_supply` net of deposit/withdraw fees and Token-2022 transfer fees. |
| `LstMode::MultiLstBasket` | Mode B: permissionless Infinity-style basket of 2 to 4 (`MAX_BASKET_LSTS = 4`) verified SOL-backed LSTs. Supports both `wSOL <-> LST` and direct `LST_A <-> LST_B` via internal lamport backing valuation with zero admin whitelist. |

## Verified Program References

| Reference | Address / URL |
|---|---|
| SPL Stake Pool program | `SPoo1Ku8WFXoNDMHPsrGSTSG1Y47rzgn41SLUNakuHy` |
| Sanctum Stake Pool program | `SP12tWFxD9oJsVWNavTTBZvMbA6gkAmxtVgxdqvyvhY` |
| `permissionless-lst-engine` reference ID | `5f7YRhNMtZxAANQQV4B78keMFGiz8gTvAHA4p3Dj3kLp` |
| Fork PR (admission, valuation, Opcode 23 fee ATAs) | `https://github.com/staccDOTsol/permissionless-lst/pull/1` |
| Router integration PR | `https://github.com/okxlabs/Web3-DEX-Router-Solana-V1/pull/4` |

Note on `staccDOTsol/permissionless-lst/pull/1`: the fork introduces permissionless SOL-backed LST admission, internal valuation, fixed backing-value pricing, and Opcode 23 for permissionless Token-2022 protocol-fee ATA creation (including prefunded accounts and extensions). That fork controller remains undeployed and unfunded as a separate repo; `strategy-lst` implements the Pipeline strategy math adapter.

## Trust Flags & Admission Rules

Every non-wSOL leg carries a `StakePoolSnapshot` validated before every quote and swap:

- **Program pinning (`InvalidProgramPin`, `7312`):** `stake_pool_program` must equal one of the three pinned IDs above.
- **Backing flag (`UnbackedLstRejected`, `7310`):** `verified_sol_backed` must be `true`. Unbacked or spoofed mints are rejected unconditionally.
- **Zero-supply guard (`ZeroSupply`, `7307`):** `pool_token_supply == 0` or `total_lamports == 0` is refused.
- **Fee caps (`InvalidFee`, `7304`):** `deposit_fee_bps <= 500`, `withdraw_fee_bps <= 500`, `basket_fee_bps <= 500`, `t22_transfer_fee_bps < 10_000`.
- **Creator referrer hook:** `LstInitParams.creator_referrer: [u8; 32]` aligns with `programs/pipeline/src/referral.rs` (`StrategyReferral`) so market creators can participate in the recursive geometric referral tree.

## Token-2022 `TransferFeeConfig` Safety & Rounding

- `lst_to_lamports`: deducts `ceil_bps(lst_amount, t22_transfer_fee_bps)` first, computes `mul_div_floor(net_lst, total_lamports, pool_token_supply)`, then deducts `ceil_bps(raw_lamports, withdraw_fee_bps)`.
- `quote_lst_swap`: deducts `ceil_bps(lamports, basket_fee_bps)` between input valuation and output conversion.
- `lamports_to_lst`: deducts `ceil_bps(lamports_in, deposit_fee_bps)` and computes `mul_div_floor(net_lamports, pool_token_supply, total_lamports)`.
- All intermediates use checked `u128` arithmetic and return `ArithmeticOverflow` (`7309`) instead of panicking or wrapping.
- Every fee rounds up (`div_ceil`) and every output rounds down (`floor`), strictly against an attacker. Round-trip swaps (`wSOL -> LST_A -> LST_B -> wSOL`) never create lamports.
- Output values are reported in vault-level units (before any output Token-2022 transfer fee), matching `pipeline-strategy-interface`.

## Registration Guide

1. Market state PDA derives from `["lst-market", sha256(borsh(LstInitParams))]` with magic `LSTMKT01`.
2. `pipeline_market_info` returns `supports_exact_out = false` and declares fee mint index `0` (`encode_market_info(&info, Some(0))`, typically wSOL).
3. `pipeline_resolve_accounts` returns `[output_vault (writable)]` with `complete: true`.
4. After deploying and registering with Pipeline `register_strategy`, publish `programs/strategy-lst/metadata.json` and call `create_market` + `init_fee_account` for every mint in the basket.
5. Error codes: `7300..=7312`.

## Honest Status & Limitations

- **Audits:** `0` (unaudited).
- **Test scope:** Host unit tests only (`cargo test --manifest-path programs/strategy-lst/Cargo.toml`: 3 passed, 0 failed). No live mainnet stake-pool CPI mocks, SBF binary build, or LiteSVM router integration run was executed here.
- **Snapshot vs live account deserialization:** `StakePoolSnapshot` currently rides in `LstMarketState.params.pools` rather than deserializing live SPL/Sanctum StakePool accounts on each call. Reading live on-chain `StakePool` state (verifying owner and freshness epoch) and executing live SPL/Token-2022 vault transfer CPIs are required before production mainnet use.
- **Placeholder/reference program:** `strategy-lst` has not yet been deployed to devnet or mainnet as a registered Pipeline strategy.
