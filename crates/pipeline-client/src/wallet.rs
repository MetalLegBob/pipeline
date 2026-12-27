//! The instructions a wallet's transaction needs around a swap: creating token
//! accounts, wrapping native SOL before and unwrapping it after.

use crate::{
    init_fee_account, pda, swap_with_fee_side, AccountMeta, FeeSide, Instruction, Pubkey,
    SwapAccounts, SwapArgs, ASSOCIATED_TOKEN_PROGRAM_ID, SYSTEM_PROGRAM_ID, TOKEN_PROGRAM_ID,
};
use pipeline_strategy_interface::{fees, BPS_DENOMINATOR, PIPELINE_FEE_BPS};

/// Wrapped SOL (SPL Token).
pub const NATIVE_MINT: Pubkey = crate::pubkey!("So11111111111111111111111111111111111111112");

/// Whether `mint` under `token_program` is wrapped SOL.
pub fn is_native(mint: &Pubkey, token_program: &Pubkey) -> bool {
    *mint == NATIVE_MINT && *token_program == TOKEN_PROGRAM_ID
}

/// Associated Token Account program `CreateIdempotent`.
pub fn create_associated_token_idempotent(
    payer: &Pubkey,
    owner: &Pubkey,
    mint: &Pubkey,
    token_program: &Pubkey,
) -> Instruction {
    Instruction::new_with_bytes(
        ASSOCIATED_TOKEN_PROGRAM_ID,
        &[1],
        vec![
            AccountMeta::new(*payer, true),
            AccountMeta::new(pda::associated_token(owner, mint, token_program), false),
            AccountMeta::new_readonly(*owner, false),
            AccountMeta::new_readonly(*mint, false),
            AccountMeta::new_readonly(SYSTEM_PROGRAM_ID, false),
            AccountMeta::new_readonly(*token_program, false),
        ],
    )
}

/// System program `Transfer`.
pub fn system_transfer(from: &Pubkey, to: &Pubkey, lamports: u64) -> Instruction {
    let mut data = 2u32.to_le_bytes().to_vec();
    data.extend_from_slice(&lamports.to_le_bytes());
    Instruction::new_with_bytes(
        SYSTEM_PROGRAM_ID,
        &data,
        vec![AccountMeta::new(*from, true), AccountMeta::new(*to, false)],
    )
}

/// SPL Token `SyncNative`: credits lamports sent to a wrapped-SOL account as tokens.
pub fn sync_native(account: &Pubkey) -> Instruction {
    Instruction::new_with_bytes(
        TOKEN_PROGRAM_ID,
        &[17],
        vec![AccountMeta::new(*account, false)],
    )
}

/// The Compute Budget program.
pub const COMPUTE_BUDGET_PROGRAM_ID: Pubkey =
    crate::pubkey!("ComputeBudget111111111111111111111111111111");

/// Compute Budget `SetComputeUnitLimit`: the most compute units the transaction may use.
pub fn set_compute_unit_limit(units: u32) -> Instruction {
    let mut data = vec![2];
    data.extend_from_slice(&units.to_le_bytes());
    Instruction::new_with_bytes(COMPUTE_BUDGET_PROGRAM_ID, &data, vec![])
}

/// Compute Budget `SetComputeUnitPrice`: the priority fee, in micro-lamports per unit of the
/// transaction's compute limit.
pub fn set_compute_unit_price(micro_lamports: u64) -> Instruction {
    let mut data = vec![3];
    data.extend_from_slice(&micro_lamports.to_le_bytes());
    Instruction::new_with_bytes(COMPUTE_BUDGET_PROGRAM_ID, &data, vec![])
}

/// SPL Token `CloseAccount`. For wrapped SOL this returns the whole balance as SOL.
pub fn close_token_account(
    account: &Pubkey,
    destination: &Pubkey,
    owner: &Pubkey,
    token_program: &Pubkey,
) -> Instruction {
    Instruction::new_with_bytes(
        *token_program,
        &[9],
        vec![
            AccountMeta::new(*account, false),
            AccountMeta::new(*destination, false),
            AccountMeta::new_readonly(*owner, true),
        ],
    )
}

/// The most a swap can take from the trader's input account when the integrator's fee is
/// taken in the input too: [`max_input_spend_sides`] with [`FeeSide::Input`] for it.
pub fn max_input_spend(amount_in: u64, integrator_fee_bps: u16, side: FeeSide) -> Option<u64> {
    max_input_spend_sides(amount_in, integrator_fee_bps, side, FeeSide::Input)
}

/// The most a swap can take from the trader's input account: `amount_in`, plus Pipeline's
/// fee on it when `pipeline_side` is the input, plus the integrator's when
/// `integrator_side` is. A fee taken in the output comes out of what the trader receives
/// instead. `None` if the total doesn't fit in a u64.
pub fn max_input_spend_sides(
    amount_in: u64,
    integrator_fee_bps: u16,
    pipeline_side: FeeSide,
    integrator_side: FeeSide,
) -> Option<u64> {
    let (pipeline, integrator) = fees_on(
        FeeSide::Input,
        amount_in,
        integrator_fee_bps,
        pipeline_side,
        integrator_side,
    )?;
    amount_in.checked_add(pipeline)?.checked_add(integrator)
}

/// The largest `SwapArgs::amount_in` whose [`max_input_spend_sides`] stays within
/// `budget`. To sell a whole balance, pass it as the budget: with both fees in the output
/// this is all of it, and otherwise what leaves room for the fees on the input (at most
/// two units may be left over from rounding).
pub fn amount_for_input_budget(
    budget: u64,
    integrator_fee_bps: u16,
    pipeline_side: FeeSide,
    integrator_side: FeeSide,
) -> u64 {
    let mut rate = BPS_DENOMINATOR as u128;
    if pipeline_side == FeeSide::Input {
        rate += PIPELINE_FEE_BPS as u128;
    }
    if integrator_side == FeeSide::Input {
        rate += integrator_fee_bps as u128;
    }
    // The exact-rate estimate ignores that fees round up, so it is never too small; step
    // down past the rounding.
    let mut amount = (budget as u128 * BPS_DENOMINATOR as u128 / rate) as u64;
    while max_input_spend_sides(amount, integrator_fee_bps, pipeline_side, integrator_side)
        .is_none_or(|spend| spend > budget)
    {
        amount -= 1;
    }
    amount
}

/// The smallest amount arriving in the trader's output account that leaves them at least
/// `kept` after the fees taken there. An exact-out swap asks the strategy for this much.
/// `None` if no u64 amount does (fees of 100% or more leave nothing).
pub fn received_for_kept(
    kept: u64,
    integrator_fee_bps: u16,
    pipeline_side: FeeSide,
    integrator_side: FeeSide,
) -> Option<u64> {
    if kept == 0 {
        return Some(0);
    }
    let mut rate = 0;
    if pipeline_side == FeeSide::Output {
        rate += PIPELINE_FEE_BPS;
    }
    if integrator_side == FeeSide::Output {
        rate += integrator_fee_bps as u64;
    }
    let left = BPS_DENOMINATOR.checked_sub(rate).filter(|left| *left > 0)?;
    // The exact-rate estimate ignores that fees round up, so nothing smaller can do; step
    // up past the rounding. Each fee rounds up by less than one unit, so this takes at
    // most `2 × 10,000 / left` steps.
    let estimate = (kept as u128 * BPS_DENOMINATOR as u128).div_ceil(left as u128);
    let mut received = u64::try_from(estimate).ok()?;
    loop {
        let (pipeline, integrator) = fees_on(
            FeeSide::Output,
            received,
            integrator_fee_bps,
            pipeline_side,
            integrator_side,
        )?;
        let fees = pipeline.checked_add(integrator)?;
        if received.checked_sub(fees).is_some_and(|left| left >= kept) {
            return Some(received);
        }
        received = received.checked_add(1)?;
    }
}

/// Pipeline's and the integrator's fees on `amount` for those of them taken on `side`,
/// 0 for the others. `None` if the integrator's doesn't fit in a u64.
fn fees_on(
    side: FeeSide,
    amount: u64,
    integrator_fee_bps: u16,
    pipeline_side: FeeSide,
    integrator_side: FeeSide,
) -> Option<(u64, u64)> {
    let pipeline = if pipeline_side == side {
        fees::pipeline_fee(amount)
    } else {
        0
    };
    let integrator = if integrator_side == side {
        fees::ceil_bps(amount, integrator_fee_bps as u64)?
    } else {
        0
    };
    Some((pipeline, integrator))
}

/// Everything a trader's transaction needs for one swap, in order:
///
/// 1. create the trader's output token account if it doesn't exist, when
///    `accounts.trader_output` is the trader's associated token account;
/// 2. if `wrap_sol` and the input is wrapped SOL: create the trader's wrapped-SOL account
///    if needed (again only when `accounts.trader_input` is the associated token
///    account) and wrap enough SOL for the most the swap can take from it
///    ([`max_input_spend`]);
/// 3. create the market's fee account for the mint the fee is taken in, if it doesn't exist;
/// 4. the swap;
/// 5. if `wrap_sol`: close the trader's wrapped-SOL input and/or output account, so any
///    unspent input and all SOL output arrive as native SOL.
///
/// The trader pays for everything and is the only signer. A token account at any other
/// address than the associated one needs its own signer to be created, so this never
/// creates one: a caller that passes another `trader_input` or `trader_output` must create
/// it beforehand. With `wrap_sol`, a wrapped-SOL input or output account is closed at the
/// end whatever its address, and any wrapped SOL the trader already held in it is unwrapped
/// too. The whole amount is wrapped from native SOL even if the account already holds
/// some; [`swap_with_setup_top_up`] wraps only what is missing.
///
/// The fee goes on the side the router uses for a market that declares no fee mint; use
/// [`swap_with_setup_fee_side`] for a market that declares one.
pub fn swap_with_setup(
    accounts: &SwapAccounts,
    args: &SwapArgs,
    wrap_sol: bool,
) -> Vec<Instruction> {
    swap_with_setup_fee_side(
        accounts,
        args,
        wrap_sol,
        FeeSide::by_default(&accounts.output_mint),
    )
}

/// [`swap_with_setup`], paying Pipeline's fee on `side` (see [`FeeSide::of`]).
pub fn swap_with_setup_fee_side(
    accounts: &SwapAccounts,
    args: &SwapArgs,
    wrap_sol: bool,
    side: FeeSide,
) -> Vec<Instruction> {
    swap_with_setup_sides(accounts, args, wrap_sol, side, FeeSide::Input)
}

/// [`swap_with_setup_fee_side`] for an integrator whose fee account holds the mint on
/// `integrator_side` (see [`FeeSide::of_integrator`]). The side only changes how much SOL is
/// wrapped for a wrapped-SOL input; the router reads it from the account itself.
pub fn swap_with_setup_sides(
    accounts: &SwapAccounts,
    args: &SwapArgs,
    wrap_sol: bool,
    side: FeeSide,
    integrator_side: FeeSide,
) -> Vec<Instruction> {
    setup(accounts, args, wrap_sol, side, integrator_side, 0)
}

/// [`swap_with_setup_fee_side`] with `wrap_sol`, for a caller that knows how much wrapped
/// SOL the trader's input account already holds (`wrapped_input_balance`, 0 if it doesn't
/// exist): only the part of [`max_input_spend`] that balance doesn't cover is wrapped from
/// native SOL, and nothing is wrapped when it covers all of it (the account is synced
/// either way, so lamports sent to it without a sync count). A balance that is lower
/// when the transaction runs makes the swap fail, so read it shortly before. The account
/// is still closed at the end, so its whole balance comes back as native SOL. For an input
/// other than wrapped SOL the balance is ignored.
pub fn swap_with_setup_top_up(
    accounts: &SwapAccounts,
    args: &SwapArgs,
    side: FeeSide,
    wrapped_input_balance: u64,
) -> Vec<Instruction> {
    setup(
        accounts,
        args,
        true,
        side,
        FeeSide::Input,
        wrapped_input_balance,
    )
}

fn setup(
    accounts: &SwapAccounts,
    args: &SwapArgs,
    wrap_sol: bool,
    side: FeeSide,
    integrator_side: FeeSide,
    wrapped_input_balance: u64,
) -> Vec<Instruction> {
    let trader = accounts.trader;
    let market = pda::market(&accounts.strategy_program, &accounts.market_state);
    let wrap_input = wrap_sol && is_native(&accounts.input_mint, &accounts.input_token_program);
    let unwrap_output =
        wrap_sol && is_native(&accounts.output_mint, &accounts.output_token_program);

    let mut instructions = vec![];
    // Only the associated token account can be created with the trader as the one
    // signer, and creating it is only useful when it is the account the swap names.
    let output_ata = pda::associated_token(
        &trader,
        &accounts.output_mint,
        &accounts.output_token_program,
    );
    if accounts.trader_output == output_ata {
        instructions.push(create_associated_token_idempotent(
            &trader,
            &trader,
            &accounts.output_mint,
            &accounts.output_token_program,
        ));
    }
    if wrap_input {
        let most = max_input_spend_sides(
            args.amount_in,
            args.integrator_fee_bps,
            side,
            integrator_side,
        )
        .expect("fees on a u64 amount fit in a u64");
        let native_ata = pda::associated_token(&trader, &NATIVE_MINT, &TOKEN_PROGRAM_ID);
        if accounts.trader_input == native_ata {
            instructions.push(create_associated_token_idempotent(
                &trader,
                &trader,
                &NATIVE_MINT,
                &TOKEN_PROGRAM_ID,
            ));
        }
        let missing = most.saturating_sub(wrapped_input_balance);
        if missing > 0 {
            instructions.push(system_transfer(&trader, &accounts.trader_input, missing));
        }
        // Always synced, even with nothing to wrap: it is cheap and idempotent, and it
        // also counts lamports that reached the account without a sync, which a
        // caller's balance may include.
        instructions.push(sync_native(&accounts.trader_input));
    }
    let (fee_mint, fee_token_program) = match side {
        FeeSide::Input => (&accounts.input_mint, &accounts.input_token_program),
        FeeSide::Output => (&accounts.output_mint, &accounts.output_token_program),
    };
    instructions.push(init_fee_account(
        &trader,
        &market,
        fee_mint,
        fee_token_program,
    ));
    instructions.push(swap_with_fee_side(accounts, args, side));
    if wrap_input {
        instructions.push(close_token_account(
            &accounts.trader_input,
            &trader,
            &trader,
            &TOKEN_PROGRAM_ID,
        ));
    }
    if unwrap_output {
        instructions.push(close_token_account(
            &accounts.trader_output,
            &trader,
            &trader,
            &TOKEN_PROGRAM_ID,
        ));
    }
    instructions
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{TradeMode, PROGRAM_ID};

    const TOKEN: Pubkey = TOKEN_PROGRAM_ID;

    fn key(n: u8) -> Pubkey {
        Pubkey::new_from_array([n; 32])
    }

    /// A swap of wrapped SOL (`sol_in`) or token mint `key(9)` into the other, from and to
    /// the trader's associated token accounts.
    fn accounts(sol_in: bool) -> SwapAccounts {
        let trader = key(1);
        let (input_mint, output_mint) = if sol_in {
            (NATIVE_MINT, key(9))
        } else {
            (key(9), NATIVE_MINT)
        };
        SwapAccounts {
            trader,
            strategy_program: key(2),
            market_state: key(3),
            trader_input: pda::associated_token(&trader, &input_mint, &TOKEN),
            trader_output: pda::associated_token(&trader, &output_mint, &TOKEN),
            input_vault: key(4),
            input_mint,
            output_mint,
            input_token_program: TOKEN,
            output_token_program: TOKEN,
            integrator_fee_account: Some(key(5)),
            strategy_accounts: vec![],
            input_hook_accounts: vec![],
        }
    }

    fn args(amount_in: u64, integrator_fee_bps: u16) -> SwapArgs {
        SwapArgs {
            mode: TradeMode::ExactIn,
            amount_in,
            amount_out: 0,
            min_amount_out: 1,
            integrator_fee_bps,
            input_hook_accounts: 0,
            extra: vec![],
        }
    }

    /// The lamports of every system transfer in `instructions`.
    fn wrapped(instructions: &[Instruction]) -> Vec<u64> {
        instructions
            .iter()
            .filter(|ix| ix.program_id == SYSTEM_PROGRAM_ID)
            .map(|ix| u64::from_le_bytes(ix.data[4..12].try_into().unwrap()))
            .collect()
    }

    /// The token accounts the instructions create through the associated token program.
    fn created(instructions: &[Instruction]) -> Vec<Pubkey> {
        instructions
            .iter()
            .filter(|ix| ix.program_id == ASSOCIATED_TOKEN_PROGRAM_ID)
            .map(|ix| ix.accounts[1].pubkey)
            .collect()
    }

    fn programs(instructions: &[Instruction]) -> Vec<Pubkey> {
        instructions.iter().map(|ix| ix.program_id).collect()
    }

    const SIDES: [(FeeSide, FeeSide); 4] = [
        (FeeSide::Input, FeeSide::Input),
        (FeeSide::Input, FeeSide::Output),
        (FeeSide::Output, FeeSide::Input),
        (FeeSide::Output, FeeSide::Output),
    ];

    /// The amount for a budget fits in it, and one more would not, on every pair of sides.
    #[test]
    fn a_budget_is_used_up_on_every_pair_of_sides() {
        for (pipeline, integrator) in SIDES {
            for bps in [0, 1, 50, 100, 9_999, 10_000, u16::MAX] {
                for budget in [
                    0,
                    1,
                    2,
                    3,
                    399,
                    400,
                    401,
                    1_000_003,
                    10u64.pow(15),
                    u64::MAX,
                ] {
                    let spend = |amount| max_input_spend_sides(amount, bps, pipeline, integrator);
                    let amount = amount_for_input_budget(budget, bps, pipeline, integrator);
                    assert!(spend(amount).unwrap() <= budget);
                    if let Some(more) = amount.checked_add(1) {
                        assert!(spend(more).is_none_or(|spend| spend > budget));
                    }
                }
            }
        }
        let whole = 1_234_567_891;
        assert_eq!(
            amount_for_input_budget(whole, 100, FeeSide::Output, FeeSide::Output),
            whole
        );
    }

    /// The amount to receive leaves what was asked for, and nothing smaller does.
    #[test]
    fn the_amount_to_receive_is_the_smallest_that_leaves_enough() {
        for (pipeline, integrator) in SIDES {
            for bps in [0, 1, 50, 100, 5_000, 9_974, 9_975, 9_999, 10_000, u16::MAX] {
                let kept_of = |received| {
                    let (a, b) =
                        fees_on(FeeSide::Output, received, bps, pipeline, integrator).unwrap();
                    received as i128 - a as i128 - b as i128
                };
                for kept in [0, 1, 2, 7, 399, 1_000] {
                    match received_for_kept(kept, bps, pipeline, integrator) {
                        Some(received) => {
                            assert!(kept_of(received) >= kept as i128);
                            // Every smaller amount, not just the next: what is kept can
                            // drop by one when both fees round up together.
                            for less in received.saturating_sub(50_000)..received {
                                assert!(kept_of(less) < kept as i128);
                            }
                        }
                        None => {
                            let pipeline = (pipeline == FeeSide::Output) as u32 * 25;
                            assert!(integrator == FeeSide::Output);
                            assert!(pipeline + bps as u32 >= 10_000);
                        }
                    }
                }
            }
        }
        let out = FeeSide::Output;
        assert_eq!(received_for_kept(u64::MAX, 0, out, out), None);
        assert_eq!(
            received_for_kept(u64::MAX, 0, FeeSide::Input, FeeSide::Input),
            Some(u64::MAX)
        );
    }

    #[test]
    fn associated_accounts_are_set_up_as_before() {
        let a = accounts(true);
        let ixs = swap_with_setup_fee_side(&a, &args(1_000_000_000, 0), true, FeeSide::Input);
        assert_eq!(
            programs(&ixs),
            [
                ASSOCIATED_TOKEN_PROGRAM_ID,
                ASSOCIATED_TOKEN_PROGRAM_ID,
                SYSTEM_PROGRAM_ID,
                TOKEN,
                PROGRAM_ID,
                PROGRAM_ID,
                TOKEN,
            ]
        );
        assert_eq!(created(&ixs), [a.trader_output, a.trader_input]);
        assert_eq!(wrapped(&ixs), [1_002_500_000]);
        assert_eq!(ixs[2].accounts[1].pubkey, a.trader_input);
        assert_eq!(ixs[3].accounts[0].pubkey, a.trader_input);
        assert_eq!(ixs[6].accounts[0].pubkey, a.trader_input);

        // Selling for SOL: the output account is created and closed, nothing is wrapped.
        let a = accounts(false);
        let ixs = swap_with_setup_fee_side(&a, &args(5, 0), true, FeeSide::Output);
        assert_eq!(
            programs(&ixs),
            [ASSOCIATED_TOKEN_PROGRAM_ID, PROGRAM_ID, PROGRAM_ID, TOKEN]
        );
        assert_eq!(created(&ixs), [a.trader_output]);
        assert_eq!(ixs[3].accounts[0].pubkey, a.trader_output);
    }

    #[test]
    fn another_output_account_is_not_replaced_by_the_associated_one() {
        let mut a = accounts(true);
        a.trader_output = key(7);
        let ixs = swap_with_setup_fee_side(&a, &args(1_000, 0), true, FeeSide::Input);
        // Only the wrapped-SOL input is created; the swap names the caller's account.
        assert_eq!(created(&ixs), [a.trader_input]);
        // The router's `swap` names the trader's output account sixth.
        let swap = ixs.iter().rfind(|ix| ix.program_id == PROGRAM_ID).unwrap();
        assert_eq!(swap.accounts[5].pubkey, key(7));

        // A wrapped-SOL output at another address is not created, but still closed.
        let mut a = accounts(false);
        a.trader_output = key(7);
        let ixs = swap_with_setup_fee_side(&a, &args(1_000, 0), true, FeeSide::Output);
        assert!(created(&ixs).is_empty());
        let close = ixs.last().unwrap();
        assert_eq!(close.program_id, TOKEN);
        assert_eq!(close.accounts[0].pubkey, key(7));
    }

    #[test]
    fn another_wrapped_sol_input_is_funded_but_not_created() {
        let mut a = accounts(true);
        a.trader_input = key(8);
        let ixs = swap_with_setup_fee_side(&a, &args(1_000, 0), true, FeeSide::Input);
        assert_eq!(created(&ixs), [a.trader_output]);
        let transfer = ixs.iter().find(|ix| ix.program_id == SYSTEM_PROGRAM_ID);
        assert_eq!(transfer.unwrap().accounts[1].pubkey, key(8));
        assert_eq!(ixs.last().unwrap().accounts[0].pubkey, key(8));
    }

    #[test]
    fn output_fee_swaps_wrap_only_the_input_they_spend() {
        let a = accounts(true);
        let wrap = |amount, bps, side| {
            wrapped(&swap_with_setup_fee_side(
                &a,
                &args(amount, bps),
                true,
                side,
            ))
        };
        let sol = 1_000_000_000;
        assert_eq!(
            wrap(sol, 0, FeeSide::Input),
            [sol + fees::pipeline_fee(sol)]
        );
        assert_eq!(wrap(sol, 0, FeeSide::Output), [sol]);
        assert_eq!(wrap(sol, 50, FeeSide::Output), [sol + 5_000_000]);
        assert_eq!(wrap(sol, 50, FeeSide::Input), [sol + 2_500_000 + 5_000_000]);
        // Rounding up, as the router does.
        assert_eq!(wrap(1, 1, FeeSide::Output), [2]);
        assert_eq!(
            max_input_spend(u64::MAX, 0, FeeSide::Output),
            Some(u64::MAX)
        );
        assert_eq!(max_input_spend(u64::MAX, 1, FeeSide::Output), None);
        assert_eq!(max_input_spend(u64::MAX, 0, FeeSide::Input), None);
    }

    #[test]
    #[should_panic(expected = "fees on a u64 amount fit in a u64")]
    fn an_unpayable_amount_still_panics() {
        swap_with_setup_fee_side(&accounts(true), &args(u64::MAX, 1), true, FeeSide::Output);
    }

    #[test]
    fn top_up_wraps_only_what_the_account_lacks() {
        let a = accounts(true);
        let sol = 1_000_000_000;
        let most = sol + fees::pipeline_fee(sol);
        let top_up = |held| swap_with_setup_top_up(&a, &args(sol, 0), FeeSide::Input, held);
        assert_eq!(
            top_up(0),
            swap_with_setup_fee_side(&a, &args(sol, 0), true, FeeSide::Input)
        );
        assert_eq!(wrapped(&top_up(400)), [most - 400]);
        // Covered already: no transfer, but the account is still synced, and closed after.
        let covered = top_up(most);
        assert!(wrapped(&covered).is_empty());
        assert_eq!(
            programs(&covered),
            [
                ASSOCIATED_TOKEN_PROGRAM_ID,
                ASSOCIATED_TOKEN_PROGRAM_ID,
                TOKEN,
                PROGRAM_ID,
                PROGRAM_ID,
                TOKEN,
            ]
        );
        assert_eq!(covered[2], sync_native(&a.trader_input));
        assert_eq!(programs(&top_up(most + 1)), programs(&covered));
        // With the fee on the output, the input needs only `amount_in`.
        let output_fee = swap_with_setup_top_up(&a, &args(sol, 0), FeeSide::Output, sol);
        assert!(wrapped(&output_fee).is_empty());
        // A token input has nothing to wrap, whatever the balance.
        let b = accounts(false);
        assert_eq!(
            swap_with_setup_top_up(&b, &args(5, 0), FeeSide::Output, 3),
            swap_with_setup_fee_side(&b, &args(5, 0), true, FeeSide::Output)
        );
    }
}
