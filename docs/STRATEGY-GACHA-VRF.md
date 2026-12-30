# Real World Gacha + `cc-vrf` 128-Root Ring Strategy (`strategy-gacha-vrf`)

License: Apache-2.0. Attribution: `@staccoverflow`.

`programs/strategy-gacha-vrf/` is a standalone, native Solana (no-Anchor) Pipeline strategy combining `real-world-gacha` fee accounting with `cc-vrf` RFC 9381 `ECVRF-EDWARDS25519-SHA512-TAI` 128-root Merkle ring validation.

## Verified Mainnet References

| Reference | Address / Value |
|---|---|
| `real-world-gacha` program | `DwSZhGWAdrAp3Tu7FDpXnainQKpXkW5bozG681gAXpL5` |
| `real-world-gacha` lookup table | `Dz4J7eyMDNMjGWSHrs8SKz9zUzf3HFokRKNUx3vYkXsR` |
| `cc-vrf` program | `ccvrfu3fSpbnPLiUqdWAt85Zn9nq96ekwGTbHqGtdgQ` |
| `VrfRootRing` discriminator | `[0x44, 0xf3, 0xcb, 0xc9, 0x31, 0xda, 0xe4, 0x2e]` |
| `VrfRootRing` layout | `7,352` bytes, version `1`, capacity `128` entries (`56` bytes each after header) |
| Market state magic / seed | `GACHAVRF` / `["gacha-vrf-market", sha256(borsh(GachaVrfParams))]` |

## Core Mechanics & Safety Invariants

- **Ring validation (`read_ring_entry_root`):**
  - Requires exact length `RING_ACCOUNT_LEN = 7_352` and exact Anchor discriminator `RING_DISCRIMINATOR`.
  - Validates `version == 1` and `capacity == 128`.
  - Rejects `seq == 0`, future `seq >= next_seq`, and evicted ring slots whose stored `entry_seq != seq` (`SeqNotLive`, `7707`).
- **Zero-fee draw expansion (`expand_draw_u64`):** Domain-separated SHA-256 (`"cc-vrf:gacha-draw:v1" || root || market || draw_nonce_le`) expands one committed Merkle root into unbounded deterministic draws with zero per-draw external oracle fee.
- **Conserved fee split (`quote_gacha_base`):**
  - `pot_fee = floor(amount_in * pot_fee_bps / 10_000)` (capped at `MAX_POT_FEE_BPS = 500`).
  - `creator_fee = floor(amount_in * creator_fee_bps / 10_000)` (capped at `500 bps`).
  - `net_out = amount_in - pot_fee - creator_fee` via checked subtraction.
  - `win_one_in > 0` and `bonus_bps <= 100_000`.
- **Resolved accounts:** `pipeline_resolve_accounts` returns `[out_vault (writable), vrf_ring (readonly), CC_VRF_PROGRAM_ID (readonly)]` with `complete: true`.
- **Direction & mode:** `supports_exact_out = false`. Error codes: `7700..=7709`.

## Registration

1. Deploy `programs/strategy-gacha-vrf` and register with Pipeline `register_strategy`.
2. Host `programs/strategy-gacha-vrf/metadata.json` (`fee_mint` index `0`, `quote_mint`).
3. Call `create_market` with Borsh-encoded `GachaVrfParams` pinning `vrf_ring` and fee caps.

## Honest Status & Limitations

- **Audits:** `0` (unaudited).
- **Test scope:** Host unit tests only (`cargo test --manifest-path programs/strategy-gacha-vrf/Cargo.toml`: 2 passed, 0 failed). No `cargo build-sbf` compilation or LiteSVM router integration run was executed.
- **Swap handler scope:** Increments `pot_accrued` and `draw_nonce` after validating signer and `credited_input`; live vault transfer CPIs, live `VrfRootRing` account ownership check inside `SWAP`, and prize-payout settlement instructions remain to be wired before production deployment.
