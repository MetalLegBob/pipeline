# Recursive Geometric Referral Fee Engine and Tiered Route-Capped Fees

License scope: `programs/pipeline/src/referral.rs` and the minimal hook in `programs/pipeline/src/lib.rs` are covered by `programs/pipeline/LICENSE` (Business Source License 1.1, converting to GPL-2.0-or-later on 2028-11-08). Formal proofs, tests, and docs are Apache-2.0 per `LICENSING.md`.

## 1. Summary

- **Pure trading-fee revenue sharing:** zero recruitment buy-ins, zero entry fees, zero minting. Only the realized protocol swap fee is split geometrically up the referral tree.
- **Tiered, route-capped fee schedule:** replaces unconditional flat `25 bps` (`0.25%`) per-hop stacking with configurable tiers (`0`, `1`, `2`, `5`, up to `25 bps` legacy max) charged **once per route** by default (or cumulatively clamped to `route_fee_cap_bps <= 25`).
- **Arbitrary infinite tree depth without CU blow-up:** `O(1)` swap-time credit into `pending_upstream`, permissionless `crank_referral_distribute` steps, and owner-signed CEI pull `claim_referral_fees`. Optional inline shallow-depth split (`<= 8` levels) shares identical exact floor math.
- **Mathematically cycle-proof:** `ReferralNode` PDAs (`["referral", authority]`) enforce strictly monotonic `bind_seq` (`parent.bind_seq < child.bind_seq`), non-decreasing `bind_slot`, and an ancestor walk guard up to `MAX_ANCESTOR_WALK = 64`. Rebinding is disabled by default (immutable once bound) and opt-in cooldown rebinding still enforces `new_parent.bind_seq < node.bind_seq`.
- **Strategy-market creator integration:** `StrategyReferral` (`["strategy-referral", market]`) binds each market's creator and parent pointer into the same cycle-proof tree, plus optional per-strategy `fee_bps_override` and `passthrough_on_integrator`.

## 2. Arb, Aggregator Clearing-Rate Math, and `SlotReferenceFee` Dual Ratchet

Legacy flat `25 bps` **per hop** kills rational orderflow:

- LST/SOL spreads typically clear at `1-10 bps`.
- Stable / Orca lowest fee tiers run at `1 bps`.
- Jupiter router fee is `0 bps`.
- A trader clearing a pool through a route requires gross price edge:

```text
delta_p_bps > pool_fee_bps + router_fee_bps + slippage_bps + gas_bps
```

On multi-hop routes of `k` hops, legacy Pipeline imposes `router_fee_bps = 25 * k`:

| Route Hops (`k`) | Legacy Flat (`25 * k`) | Tiered `OncePerRoute` (`0 bps` passthrough) | Tiered `OncePerRoute` (`1 bps` LST/stable) | Tiered `OncePerRoute` (`2 bps` tight stable) | Tiered `OncePerRoute` (`5 bps` standard AMM) | `CappedCumulative` (`cap = 25 bps`) |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | `25 bps` | `0 bps` | `1 bps` | `2 bps` | `5 bps` | `<= 25 bps` |
| 2 | `50 bps` | `0 bps` | `1 bps` | `2 bps` | `5 bps` | `<= 25 bps` |
| 3 | `75 bps` | `0 bps` | `1 bps` | `2 bps` | `5 bps` | `<= 25 bps` |
| 4 | `100 bps` | `0 bps` | `1 bps` | `2 bps` | `5 bps` | `<= 25 bps` |

Example break-even clearing spread (assuming `slippage = 1 bps`, `gas = 0.2 bps`):

- **LST/SOL 1-hop (`pool = 1 bps`):** legacy requires `> 27.2 bps` (uncompetitive); tiered `1 bps` requires `> 3.2 bps`; passthrough `0 bps` requires `> 2.2 bps`.
- **3-hop stable/LST route (`pools = 1 + 1 + 1 = 3 bps`):** legacy requires `> 79.2 bps`; tiered `OncePerRoute` at `1 bps` requires `> 5.2 bps` (`15x` tighter clearing threshold).
- **Whatever fee is collected** (whether `1`, `2`, `5`, dynamic ratchet `1..=25 bps`, or `25 bps`) feeds identically into the geometric referral engine below. When `effective_fee_bps == 0` (passthrough), zero protocol fee is transferred and zero referral accrual occurs.

### `SlotReferenceFee` Dual Ratchet (`up/hit, down/time`)

Inspired by slot-reference ordinal congestion pricing (`solana-program/token-2022#1508` and `ethereum/EIPs#12384`):

```text
fee_bps = clamp(max(fast_bps, slow_bps), base_bps, cap_bps)
```

1. **Fast global per-slot ratchet (`up/hit`, decays `down/time`):** tracks `(fast_last_slot, fast_slot_hits)` on `ReferralConfig`. After `fast_free_references` (default `2`), `raw_fast = base_bps + fast_floor_bps * n^2` capped at `cap_bps <= 25`. **Bystander immunity:** `fast_bps = raw_fast` ONLY when `actor_slot_hits >= fast_repeat_threshold` (default `3`, configurable down to `2`). Bystanders in a busy slot pay `base_bps` (`0-1 bps`).
2. **Slow per-actor ratchet (quiet-side rule):** tracks `(last_slot, slot_hits, slow_hits)` on the trader's own `ActorRatchet` PDA (`["actor-ratchet", trader]`), never on pool vaults so innocent traders behind a busy pool never inherit the pool's ordinal. `slow_hits` uses fixed-point milli-hit scaling (`SLOW_HIT_SCALE = 1_000`) so 1 swap/slot accumulates smoothly above `slow_free_references` (default `16`) instead of rounding down to zero on every single slot. After `slow_free_references`, `slow_bps = base_bps + slow_floor_bps * m^2` capped at `cap_bps`, decaying monotonically over `slow_window_slots` (default `150`): `floor(slow_hits * (window - dt) / window)` for `dt < window`, else `0`.
3. **Dust immunity:** swaps with realized `net_sent < min_reference_amount` (default `1_000`) never advance any counter or slot timestamp, preventing dust-griefing of anyone's ordinal (including `ExactOut` calls where `args.amount_in` is a max cap) while still charging any already-elevated actor their current decayed rate.
4. **Anti-bypass:** integrator passthrough (`0 bps`) applies only when `combined == base_bps`; repeat/elevated actors cannot dodge the ratchet by setting `integrator_fee_bps = 1`.

## 3. PDA Accounts and Seeds

| Account | Seeds | Purpose |
| --- | --- | --- |
| `ReferralConfig` | `["referral-config"]` | Global ratio (`[1000, 7500]`, default `5000`), `next_bind_seq` (starts at `1`), `default_fee_bps`, `route_fee_cap_bps <= 25`, `creator_share_bps <= 5000`, `charge_mode`, `dust_recipient`, `inline_max_depth <= 8`, `passthrough_on_integrator`, `paused`. |
| `ReferralNode` | `["referral", authority]` | `authority`, `parent` (`default` = root), `bind_seq` (immutable once set), `bind_slot`, `depth`, `rebind_cooldown_enabled`, `rebind_cooldown_slots`, `last_rebind_slot`. |
| `ReferralLedger` | `["referral-ledger", owner, mint]` | Per-mint deferred ledger: `claimable`, `pending_upstream`, `total_earned`, `total_claimed`, `total_forwarded`. |
| `StrategyReferral` | `["strategy-referral", market]` | Market `creator`, `parent` pointer, optional `fee_bps_override <= 25`, optional `passthrough_on_integrator`. |
| `ActorRatchet` | `["actor-ratchet", trader]` | Quiet-side per-trader `SlotReferenceFee` state: `last_slot`, `slot_hits`, `slow_hits`. |
| `referral_vault` | `["referral-vault"]` | Custody PDA owning ATAs for accrued referral fees. Never signs strategy CPIs. |

Note: third parties cannot initialize another wallet's `ReferralNode` (requires `authority: Signer`), preventing referrer-squatting griefing.

## 4. Cycle-Proof Invariant

1. On `bind_referral_node`, `child.bind_seq = next_bind_seq` (strictly positive and monotonically incremented).
2. If `parent` is provided, `parent` must already exist with `parent.bind_seq < child.bind_seq` and `parent.bind_slot <= child.bind_slot`.
3. Up to `MAX_ANCESTOR_WALK = 64` supplied ancestors are verified for exact link continuity, strict `bind_seq` decrease, non-increasing `bind_slot`, and absence of `authority`.
4. Trees deeper than 64 remain valid without an artificial depth cap: strict `parent.bind_seq < child.bind_seq` alone makes cycles of any finite length mathematically impossible.
5. On `rebind_referral_node` (only if user opted in at bind time and cooldown elapsed), `node.bind_seq` never changes and `new_parent.bind_seq < node.bind_seq` is enforced, preserving ordering for all existing descendants without rewriting them.

## 5. Exact Geometric Split and Deferred Accrual

For ratio `r = ratio_bps / 10_000` (default `5_000`, so `r = 1/2`), with `1_000 <= ratio_bps <= 7_500`:

- `earn = floor(pending * ratio_bps / 10_000)` (checked `u128` multiplication, zero overflow).
- `forward = pending - earn`.
- **Dust short-circuit:** if `earn == 0` (`pending <= 1` at `r = 1/2`, or `pending <= 9` at `r = 1/10`), flush `pending` straight to `dust_ledger` (`Treasury` or `StrategyClaim`). Zero stuck dust.
- **Root settlement:** if `node.parent == default`, `forward` flushes straight to `dust_ledger`.
- **Example (`fee = 100`, `r = 1/2`):** payouts `[50, 25, 12, 6, 3, 2, 1]`, residual `1` swept to `dust_ledger`, total `= 100`.
- **Dual-root split (`split_entry_fee`):** when both trader parent and market creator are set, `strategy = floor(fee * creator_share_bps / 10_000)` and `trader = fee - strategy`. Default `creator_share_bps = 0` routes referred swaps to trader's tree and unreferred swaps to market creator's tree.
- **Security of fee attribution and Token-2022 collateralization:** `swap_with_referral` derives `primary_ledger.owner` strictly from on-chain PDAs (never caller input). Both `swap_with_referral` and `sweep_fee_to_referral_pool` measure `checked_balance` before and after `transfer_checked` and credit strictly `after.saturating_sub(before)` (emitting the net amount) so Token-2022 `TransferFeeConfig` mints can never under-collateralize the referral ledger. `sweep_fee_to_referral_pool` credits strictly `strategy_referral.creator` (if configured) or `treasury_owner`. `crank_referral_distribute` pins any supplied `StrategyReferral` account to PDA `[STRATEGY_REFERRAL, sr.market, sr.bump]`; note that `StrategyClaim` dust trusts the passed valid `StrategyReferral` PDA unless `ReferralLedger` is later scoped to an origin market. `claim_referral_fees` requires `owner: Signer` and debits `claimable` before `transfer_checked` (CEI).

## 6. Compute Unit (CU) and Account Budget (Analytical Estimate)

Actual SBF measurements require `cargo-build-sbf >= 4.4` (sBPF v3; current host has `3.1.10`). Estimated budgets:

| Instruction | Extra Accounts | Estimated Extra CU | Scaling |
| --- | ---: | ---: | --- |
| `swap_with_referral` (deferred accrual) | +4 (`config`, `vault`, `fee_ata`, `primary_ledger`, opt nodes) | ~8k - 15k CU | **O(1)** for any depth `D` |
| `crank_referral_distribute` (1 hop) | 6 - 7 | ~10k - 18k CU | **O(1)** per hop (`<= 64` steps for `u64::MAX` at `r = 1/2`) |
| `claim_referral_fees` | 8 | ~18k - 28k CU (incl. `transfer_checked`) | **O(1)** |
| `bind_referral_node` (0 - 64 ancestors) | 5 + `a` | ~12k + ~1.5k * `a` CU | Bounded by `MAX_ANCESTOR_WALK = 64` |
| Inline split helper (`<= 8` levels) | up to 8 ledgers | ~60k - 140k CU | Capped at `MAX_INLINE_DEPTH = 8` |

## 7. Formal Verification (`referral_tree_z3.py`)

Location: `programs/pipeline-strategy-interface/proofs/referral_tree_z3.py`.
Verified theorems over the full `u64` / integer domain:

1. Single-step geometric split fits in `u128`, `0 <= earn <= rem`, `earn + fwd == rem`.
2. `ratio_bps == 5_000` equals exact `floor(rem / 2)`.
3. Dust short-circuit fires only when `rem <= 9` (`rem <= 1` at `r = 1/2`).
4. Strict decay when `earn >= 1` guarantees finite termination.
5. `r = 1/2` reaches `rem <= 1` within 64 steps for all `u64` fees (zero stuck dust even for `D = infinity`).
6. 8-level inline split conserves `sum(payouts) + residual == fee` with zero overflow.
7. Inductive global ledger conservation holds across `credit`, `crank_step` (internal/root/dust), and `claim`.
8. Dual-root entry split conserves `trader + strategy == fee`.
9. Strict monotonic `bind_seq` makes cycles of lengths `1, 2, 3, 4, 8` unsatisfiable and preserves descendant order on opt-in rebind.
10. `OncePerRoute` and `CappedCumulative` enforce `total_bps <= route_fee_cap_bps <= 25`, passthrough yields `0`, and `ceil_bps` is monotone and fits in `u64`.
11. `SlotReferenceFee` stays bounded in `[base_bps, cap_bps]` and is monotone `up/hit` (fast and slow).
12. `SlotReferenceFee` slow ratchet decays monotonically `down/time` and resets to `0` at `dt >= window`.
13. `SlotReferenceFee` bystander immunity: `actor_slot_hits < fast_repeat_threshold` implies `fast_bps == base_bps`.
14. `SlotReferenceFee` dust immunity: `swap_amt < min_reference_amount` leaves all three ratchet counters unchanged.

## 8. Migration Notes and Upstream PR Split

- **Zero breaking changes:** existing `Config`, `Strategy`, `Market`, `swap`, `route`, and `sweep_fees` accounts and discriminators remain untouched.
- **Additive rollout:** initialize `ReferralConfig` once via router admin (`init_referral_config`), deploy `StrategyReferral` per market (`set_strategy_referral`), let users opt in via `bind_referral_node`, and route volume through `swap_with_referral` (or migrate collected fees via `sweep_fee_to_referral_pool`).
- **PR split recommendation:** Apache-2.0 proofs/tests/docs (`referral_tree_z3.py`, `referral_tree.rs`, `REFERRAL-TREE.md`) can be reviewed independently of the BSL 1.1 router change (`programs/pipeline/src/referral.rs` + surgical `lib.rs` hook).
- **Remaining gap:** full sBPF v3 bytecode build and LiteSVM end-to-end execution require `cargo-build-sbf >= 4.4` (platform tools `v1.58`).
