# pipeline-client

Rust client for the [Pipeline](https://github.com/MetalLegBob/pipeline) router: program
addresses and PDAs, instruction builders, account decoders, and trust facts.

```toml
[dependencies]
pipeline-client = "0.10"
```

- `pda`, `decode_strategy`, `decode_market`, `decode_config`: find and read every
  strategy and market.
- `swap`, `create_market`, `register_existing_market`, `init_fee_account`,
  `register_strategy`, `update_metadata`, `sweep_fees`: build router instructions.
- `wallet::swap_with_setup`: a complete swap transaction, with token-account setup and
  SOL wrapping (`swap_with_setup_top_up` wraps only what an existing wrapped-SOL
  balance doesn't cover).
- `facts`: Token-2022 mint extensions and program facts (upgradeable, frozen, code hash,
  verified build) as the same flags the TypeScript SDK uses.
- `metadata`: validates strategy metadata (version 1).
- `curve`: [Pipeline UBC](https://github.com/MetalLegBob/pipeline-ubc), the bonding curve
  that launches tokens and graduates them into any registered AMM: launch, fund, graduate,
  redeem and claim instructions, and the curve account.

## Launching on the bonding curve

```rust
use pipeline_client::{curve, pda, pubkey, Pubkey, TOKEN_PROGRAM_ID};

const WRAPPED_SOL: Pubkey = pubkey!("So11111111111111111111111111111111111111112");

/// The launch, its token's address and its market. `mint_key` is a fresh keypair's address:
/// it signs with the creator, and is never needed again.
fn launch(creator: Pubkey, mint_key: Pubkey) -> (solana_instruction::Instruction, Pubkey, Pubkey) {
    // Pipeline CPMM, which takes no seed data. Any registered target works.
    let target = pubkey!("PiPEXZ22yHJYUqXQWYdYcd8wZ3gAMEy5FC34eNkUa5X");
    let params = curve::InitParams::new_token(
        "My token", "MINE", "https://example.com/mine.json", creator, target, vec![],
    );
    // The most SOL the launch may take from the creator, for rent.
    let most = 100_000_000;
    let launch = curve::create_new_mint_launch(
        &creator, &mint_key, &WRAPPED_SOL, &TOKEN_PROGRAM_ID, &params, most, vec![],
    );
    let mint = curve::new_mint_address(&mint_key);
    let market = pda::market(&curve::PROGRAM_ID, &curve::curve_for_new_mint(&mint));
    (launch, mint, market)
}
```

Set a compute limit of 400,000. Then send `init_fee_account` for both mints in a second
transaction: the market can't be traded without them. `curve::graduate` builds the
graduation; the TypeScript SDK's `planGraduation` also works out its accounts.

See `docs/INTEGRATOR-GUIDE.md` in the repository.

Licensed under Apache-2.0.
