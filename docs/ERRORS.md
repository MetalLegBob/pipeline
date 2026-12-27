# Router error codes

Every error the Pipeline router (`PiPEf4fFBpYXCtgfiWgVWzZNXnq2wZ7bnXidJCTwf34`) can return,
what causes it and which instructions raise it.

## Reading an error

A failed transaction reports a custom error as a number, such as
`custom program error: 0x1784`. Anchor numbers a program's own errors from 6000 (`0x1770`) in
the order they are declared, and logs the name and message too:

```
Program log: AnchorError ... Error Code: InsufficientOutput. Error Number: 6020. Error Message: Trader received less than the minimum.
Program PiPEf4fFBpYXCtgfiWgVWzZNXnq2wZ7bnXidJCTwf34 failed: custom program error: 0x1784
```

**Check which program failed.** Every strategy and token program a swap calls can fail with
its own error, and the router passes it through unchanged. Strategies written with Anchor
number their errors from 6000 too, so `0x1784` from a strategy means that strategy's 21st
error, not the router's `InsufficientOutput`. The last `Program <id> failed` line names the
program the number belongs to.

The numbers are stable: new errors are only ever added at the end.

## Router errors

| Code | Hex | Name | Message | When |
|---|---|---|---|---|
| 6000 | 0x1770 | `NotAdmin` | Signer is not the admin | `initialize_config`: the signer isn't the router's upgrade authority. `update_config`, `propose_admin`: the signer isn't the config's admin. |
| 6001 | 0x1771 | `ListingFeeTooHigh` | Listing fee exceeds the hard maximum | `initialize_config`, `update_config`: the listing fee is above the compiled cap of 10 SOL. |
| 6002 | 0x1772 | `UnsupportedInterfaceVersion` | Unsupported strategy interface version | `register_strategy`: `interface_version` isn't the router's strategy interface version. |
| 6003 | 0x1773 | `MetadataUriTooLong` | Metadata URI is too long | `register_strategy`, `update_metadata`: the metadata URI is longer than 200 bytes. |
| 6004 | 0x1774 | `UnsupportedLoader` | Strategy program must use the upgradeable loader | `register_strategy`, `update_metadata`: the strategy program isn't owned by the upgradeable BPF loader, or its program account can't be read. |
| 6005 | 0x1775 | `WrongProgramData` | ProgramData account does not match the strategy program | `register_strategy`, `update_metadata`: the ProgramData account isn't the strategy program's, or can't be read. |
| 6006 | 0x1776 | `NotStrategyOwner` | Signer is neither the program's upgrade authority nor its registration PDA | `register_strategy`, `update_metadata`: the registrar is neither the program's upgrade authority nor its `["register"]` PDA (so an immutable program registers by signing with that PDA). |
| 6007 | 0x1777 | `WrongFeeRecipient` | Listing fee recipient does not match the config | `register_strategy`: the listing fee recipient account isn't the config's. |
| 6008 | 0x1778 | `MarketStateNotOwnedByStrategy` | Market state is not owned by the strategy program | `create_market`, `register_existing_market`: after setup, the market state isn't owned by the strategy program. |
| 6009 | 0x1779 | `BadMarketInfo` | Strategy returned invalid market info | `create_market`, `register_existing_market`: the strategy's `pipeline_market_info` set no return data, or another program did, or it doesn't decode, or it doesn't list 2 to 4 distinct mints with one vault each, or its declared fee mint isn't one of them. |
| 6010 | 0x177a | `MintNotInMarket` | Mint is not part of this market | `swap`, `route`: the input or output mint isn't one of the market's. `init_fee_account`, `sweep_fees`: the mint isn't one of the market's. |
| 6011 | 0x177b | `SameMint` | Input and output mints are the same | `swap`, `route`: a hop's input and output mint are the same. |
| 6012 | 0x177c | `WrongVault` | Input vault does not match the market | `swap`, `route`: the input vault isn't the vault the market recorded for the input mint. |
| 6013 | 0x177d | `WrongTokenProgram` | Mint is not owned by the given token program | `swap`, `route`, `init_fee_account`, `sweep_fees`, `record_lookup_table`: a token program isn't SPL Token or Token-2022, or a mint isn't owned by the token program passed for it, or a mint account is too short to be a mint. |
| 6014 | 0x177e | `WrongFeeAccount` | Fee account is not the market's fee account for this mint | `swap`, `route`: the fee account isn't the market fee authority's associated token account for the mint the fee is taken in (the output mint when it is the market's fee mint, otherwise the input mint). `sweep_fees`: likewise for the swept mint. |
| 6015 | 0x177f | `WrongTreasuryAccount` | Treasury account is not the treasury owner's account for this mint | `sweep_fees`: the destination isn't the treasury owner's associated token account for the mint. |
| 6016 | 0x1780 | `ExactOutUnsupported` | This market does not support exact-output swaps | `swap`: an exact-out swap on a market whose market info didn't declare exact-out support. |
| 6017 | 0x1781 | `MissingIntegratorFeeAccount` | An integrator fee needs an integrator fee account | `swap`, `route`: `integrator_fee_bps` is above 0 but no integrator fee account was passed. |
| 6018 | 0x1782 | `BadHookAccounts` | More hook accounts declared than remaining accounts passed | `swap`, `route`: `input_hook_accounts` is larger than the accounts passed after the fixed ones. |
| 6019 | 0x1783 | `BadTokenAccount` | Not a valid token account for this mint and program | `swap`, `route`: the trader's input or output account, or the input vault, isn't a token account of the expected mint under the expected token program (a mint or a multisig never passes); or `integrator_fee_bps` is above 0 and the integrator fee account holds neither the input nor the output mint (for a route, no mint any hop trades). `sweep_fees`: the fee account is too short to be a token account. |
| 6020 | 0x1784 | `InsufficientOutput` | Trader received less than the minimum | `swap`: the trader's output account gained less than `min_amount_out` (for fees taken in the output, what's left after them), or those fees add up to more than arrived. `route`: what the last hop left the trader is below the route's `min_amount_out`. The usual cause is price movement beyond the slippage allowed. |
| 6021 | 0x1785 | `SpendLimitExceeded` | Trader parted with more input than the swap's amount_in | `swap`, `route`: the trader's input account fell by more than `amount_in` during the strategy call. |
| 6022 | 0x1786 | `OutputWithoutInput` | Strategy delivered output without keeping any input | `swap`, `route`: the trader received output but neither the trader's input account nor the input vault shows any input kept. |
| 6023 | 0x1787 | `SetupPayerMisused` | Strategy setup changed the setup payer's owner or data | `create_market`: the strategy's setup left the setup payer with another owner or with data; it may only spend its SOL. |
| 6024 | 0x1788 | `MathOverflow` | Arithmetic overflow | `swap`, `route`: the integrator fee overflowed. `create_market`, `register_existing_market`: the strategy's market count overflowed. |
| 6025 | 0x1789 | `ListingFeeAboveMaximum` | The listing fee is above the maximum the registration accepts | `register_strategy`: the current listing fee is above `max_listing_fee_lamports`, the most the registrar agreed to pay. |
| 6026 | 0x178a | `FeeToTraderInput` | A fee account can't be the trader's account the fee is paid from | `swap`, `route`: the fee account, or the integrator fee account, is the trader's own account the fee would be paid from. |
| 6027 | 0x178b | `NothingSwapped` | Nothing was sent and nothing received | `swap`, `route`: the strategy kept no input and the trader received nothing. |
| 6028 | 0x178c | `ListingFeeBelowRent` | A non-zero listing fee must be at least the rent-exempt minimum | `initialize_config`, `update_config`: the listing fee is above 0 but below the rent-exempt minimum for an empty account. |
| 6029 | 0x178d | `OutputDecreased` | The trader's output balance fell during the swap or its fee transfers | `swap`, `route`: the trader's output account ended lower than it started, or lost more than the fee charged in it during the fee transfers (a strategy or transfer hook took it back). |
| 6030 | 0x178e | `BadRoute` | Route accounts or hops are malformed or don't chain | `route`: no hops or more than 4, too few or too many remaining accounts for the hops, a hop's market isn't a router market at its address, its strategy program isn't executable, its fee authority is wrong, its market state isn't writable, or a hop doesn't spend the previous hop's output mint from the previous hop's output account. |
| 6031 | 0x178f | `BadLookupTable` | Not a frozen, active lookup table holding the market's accounts | `record_lookup_table`: the table isn't owned by the address lookup table program, isn't frozen and active, the mints passed aren't the market's mints in order, or the table is missing one of the accounts a swap on the market needs. |
| 6032 | 0x1790 | `VaultIsFeeAccount` | A market vault can't be one of the market's fee accounts | `create_market`, `register_existing_market`: a vault the strategy declared is the market's own fee account for its mint (under either token program). |
| 6033 | 0x1791 | `NotPendingAdmin` | Signer is not the proposed admin | `accept_admin`: the signer isn't the admin last proposed with `propose_admin`. |
| 6034 | 0x1792 | `BadFeeRecipient` | The listing fee recipient must be a wallet: a system-owned account, not a program | `initialize_config`, `update_config`: the recipient isn't owned by the system program (a program, a program's account or a multisig's own account rather than its vault), or the account passed isn't the one named. |

## Anchor errors

The router's account constraints also fail with Anchor's own errors, which use the same
numbers in every Anchor program. The ones a client is likely to meet:

| Code | Hex | Name | Usual cause |
|---|---|---|---|
| 101 | 0x65 | `InstructionFallbackNotFound` | Unknown instruction discriminator: the wrong program, or a client built for another version. |
| 102 | 0x66 | `InstructionDidNotDeserialize` | The instruction's arguments don't decode: a client built for another version. |
| 2000 | 0x7d0 | `ConstraintMut` | An account that must be writable was passed read-only. |
| 2001 | 0x7d1 | `ConstraintHasOne` | An account doesn't match the one recorded in another account. |
| 2002 | 0x7d2 | `ConstraintSigner` | An account that must sign didn't. |
| 2006 | 0x7d6 | `ConstraintSeeds` | An address isn't the expected PDA: usually a market, strategy or fee authority derived from the wrong program or state. |
| 2012 | 0x7dc | `ConstraintAddress` | An account isn't the expected address. |
| 3001 | 0xbb9 | `AccountDiscriminatorNotFound` | An account the router expected to hold its data is empty. |
| 3002 | 0xbba | `AccountDiscriminatorMismatch` | An account holds a different kind of router account than expected. |
| 3005 | 0xbbd | `AccountNotEnoughKeys` | Too few accounts were passed to the instruction. |
| 3007 | 0xbbf | `AccountOwnedByWrongProgram` | An account isn't owned by the program it should be. |
| 3008 | 0xbc0 | `InvalidProgramId` | A program account isn't the program expected (for example the system program). |
| 3012 | 0xbc4 | `AccountNotInitialized` | An account that must exist doesn't: often a market or strategy registration that was never created. |

A swap whose fee account doesn't exist yet fails in the token program's fee transfer rather
than in the router: anyone can create it with `init_fee_account`.

The full list is in [`anchor-lang`](https://docs.rs/anchor-lang/latest/anchor_lang/error/enum.ErrorCode.html).
