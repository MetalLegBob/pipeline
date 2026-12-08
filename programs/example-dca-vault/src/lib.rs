//! Example: a program-owned wallet that buys on a schedule through Pipeline.
//!
//! An owner creates a vault for one input and one output mint, funds its token accounts
//! and sets how much to spend per purchase, the least to accept for it (a limit price),
//! how often it may buy and which keeper may buy for it. When a purchase is due the
//! keeper (or the owner) cranks it: the keeper picks the market or route, the vault checks
//! the trade is its own (its mints, its token accounts at every step) and swaps the fixed
//! amount through the router with `pipeline-cpi`, signing as the vault PDA. The router
//! enforces the minimum after Pipeline's fee.
//!
//! Why a keeper: whoever picks the market also picks the price, up to the minimum. A
//! crank open to anyone with a fixed minimum lets a cranker buy through a market of their
//! own (or one they have just moved) that pays exactly the minimum, and keep the rest of
//! the purchase's value. So the owner names a keeper they trust to pick a fair market;
//! the minimum bounds the keeper's mistakes only as tightly as the owner sets it, so
//! trusting the keeper is the real protection. The owner can change the terms,
//! including the minimum and the keeper, at any time with `update`. A vault meant to be
//! cranked by anyone would need a minimum that follows the market without trusting the
//! cranker, such as one read from a price oracle at crank time (minimum = amount × oracle
//! price × (1 − tolerance)); that is left out to keep the example small.
//!
//! The vault is the trader: the vault PDA owns the vault's token accounts, and nobody but
//! this program can sign for it. The keeper also picks which of the vault's token
//! accounts a purchase uses: any account the vault PDA owns qualifies, not only its
//! associated token accounts, and a route leaves whatever its middle hops don't spend in
//! the vault's middle accounts. Those tokens stay the owner's; `withdraw` moves them out
//! of any account the vault owns.
//!
//! Instructions (first byte, then little-endian fields):
//!
//! - `0` create: `amount_per_swap u64, min_out_per_swap u64, interval_seconds i64,
//!   keeper Pubkey`. Accounts: owner (signer, writable; pays rent), vault (writable, PDA
//!   `["vault", owner, input_mint, output_mint]`), input mint, output mint, system program.
//!   The amount, the minimum and the interval must be positive and the mints different.
//! - `1` crank with a swap: `input_hook_accounts u8`. Accounts: the keeper or the owner
//!   (signer), vault (writable), then the router `swap` accounts in the router's order with
//!   the vault as the unsigned trader.
//! - `2` crank with a route: `hops u8`, then per hop `strategy_accounts u8,
//!   input_hook_accounts u8`. Accounts: the keeper or the owner (signer), vault (writable),
//!   then the router `route` accounts in the router's order.
//! - `3` withdraw: `amount u64`. Accounts: owner (signer), vault, the vault's token
//!   account, its mint, the destination, the token program, then the mint's transfer-hook
//!   accounts if it has a hook.
//! - `4` update: the same terms as create. Accounts: owner (signer), vault (writable).

use pipeline_cpi::{
    check_token_account, log_stack_height, HopShape, RouteAccounts, RouteArgs, SwapAccounts,
    SwapArgs, TOKEN_2022_PROGRAM_ID, TOKEN_PROGRAM_ID,
};
use solana_program::{
    account_info::AccountInfo,
    clock::Clock,
    entrypoint::ProgramResult,
    instruction::{AccountMeta, Instruction},
    msg,
    program::invoke_signed,
    program_error::ProgramError,
    pubkey::Pubkey,
    rent::Rent,
    sysvar::Sysvar,
};

solana_program::declare_id!("8XjwqK6qERiSUPqci7JEgUWN2P3ifpAEuMwFvrMiqQA7");

#[cfg(not(feature = "no-entrypoint"))]
solana_program::entrypoint!(process_instruction);

pub const VAULT_SEED: &[u8] = b"vault";
/// The system program's address (all zeros).
const SYSTEM_PROGRAM_ID: Pubkey = Pubkey::new_from_array([0; 32]);

pub mod instruction {
    pub const CREATE: u8 = 0;
    pub const CRANK_SWAP: u8 = 1;
    pub const CRANK_ROUTE: u8 = 2;
    pub const WITHDRAW: u8 = 3;
    pub const UPDATE: u8 = 4;
}

/// The vault's errors, as `ProgramError::Custom` codes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum VaultError {
    BadInstruction = 0xDCA0,
    NotTheVault,
    NotTheOwner,
    WrongMint,
    TooSoon,
    NotTheKeeper,
    BadTerms,
}

impl From<VaultError> for ProgramError {
    fn from(error: VaultError) -> Self {
        ProgramError::Custom(error as u32)
    }
}

/// The vault's account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Vault {
    pub owner: Pubkey,
    pub input_mint: Pubkey,
    pub output_mint: Pubkey,
    /// Who may crank the vault besides the owner.
    pub keeper: Pubkey,
    /// What each purchase sends to the strategy, in the input mint (fees come on top).
    pub amount_per_swap: u64,
    /// The least each purchase must leave the vault in the output mint: the limit price
    /// for `amount_per_swap`.
    pub min_out_per_swap: u64,
    /// The least time between purchases.
    pub interval_seconds: i64,
    pub last_swap_at: i64,
    pub swaps: u64,
    /// The input sent to strategies, before fees, over every purchase.
    pub total_sent: u64,
    /// The output kept, after fees, over every purchase.
    pub total_received: u64,
    pub bump: u8,
}

impl Vault {
    pub const MAGIC: [u8; 8] = *b"dcavault";
    pub const LEN: usize = 8 + 32 * 4 + 8 * 7 + 1;

    pub fn address(owner: &Pubkey, input_mint: &Pubkey, output_mint: &Pubkey) -> (Pubkey, u8) {
        Pubkey::find_program_address(
            &[
                VAULT_SEED,
                owner.as_ref(),
                input_mint.as_ref(),
                output_mint.as_ref(),
            ],
            &ID,
        )
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut data = Vec::with_capacity(Self::LEN);
        data.extend_from_slice(&Self::MAGIC);
        data.extend_from_slice(self.owner.as_ref());
        data.extend_from_slice(self.input_mint.as_ref());
        data.extend_from_slice(self.output_mint.as_ref());
        data.extend_from_slice(self.keeper.as_ref());
        for value in [
            self.amount_per_swap,
            self.min_out_per_swap,
            self.interval_seconds as u64,
            self.last_swap_at as u64,
            self.swaps,
            self.total_sent,
            self.total_received,
        ] {
            data.extend_from_slice(&value.to_le_bytes());
        }
        data.push(self.bump);
        data
    }

    pub fn decode(data: &[u8]) -> Option<Self> {
        if data.len() != Self::LEN || data[..8] != Self::MAGIC {
            return None;
        }
        let key = |at: usize| Pubkey::new_from_array(data[at..at + 32].try_into().unwrap());
        let number = |i: usize| {
            let at = 8 + 32 * 4 + 8 * i;
            u64::from_le_bytes(data[at..at + 8].try_into().unwrap())
        };
        Some(Self {
            owner: key(8),
            input_mint: key(40),
            output_mint: key(72),
            keeper: key(104),
            amount_per_swap: number(0),
            min_out_per_swap: number(1),
            interval_seconds: number(2) as i64,
            last_swap_at: number(3) as i64,
            swaps: number(4),
            total_sent: number(5),
            total_received: number(6),
            bump: data[Self::LEN - 1],
        })
    }

    fn load(program_id: &Pubkey, account: &AccountInfo) -> Result<Self, ProgramError> {
        if account.owner != program_id {
            return Err(VaultError::NotTheVault.into());
        }
        Self::decode(&account.try_borrow_data()?).ok_or_else(|| VaultError::NotTheVault.into())
    }

    fn store(&self, account: &AccountInfo) -> ProgramResult {
        account
            .try_borrow_mut_data()?
            .copy_from_slice(&self.encode());
        Ok(())
    }
}

pub fn process_instruction(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    data: &[u8],
) -> ProgramResult {
    let (&tag, args) = data.split_first().ok_or(VaultError::BadInstruction)?;
    match tag {
        instruction::CREATE => create(program_id, accounts, args),
        instruction::CRANK_SWAP => crank_swap(program_id, accounts, args),
        instruction::CRANK_ROUTE => crank_route(program_id, accounts, args),
        instruction::WITHDRAW => withdraw(program_id, accounts, args),
        instruction::UPDATE => update(program_id, accounts, args),
        _ => Err(VaultError::BadInstruction.into()),
    }
}

/// The owner's terms for the vault's purchases, as `create` and `update` take them.
struct Terms {
    amount_per_swap: u64,
    min_out_per_swap: u64,
    interval_seconds: i64,
    keeper: Pubkey,
}

impl Terms {
    const LEN: usize = 8 * 3 + 32;

    /// Reads and checks the terms: a zero amount buys nothing, and an interval that isn't
    /// positive lets the vault spend everything at once (the interval is an `i64`, so a
    /// `u64` above `i64::MAX` reads as negative and is refused too). A zero minimum is
    /// refused as an obvious mistake, but this check doesn't make a minimum meaningful: a
    /// minimum of 1 protects no better than 0. The minimum only limits a keeper's error
    /// as far as the owner sets it near the market; trusting the keeper is the real
    /// protection.
    fn parse(args: &[u8]) -> Result<Self, ProgramError> {
        if args.len() != Self::LEN {
            return Err(VaultError::BadInstruction.into());
        }
        let terms = Self {
            amount_per_swap: read_u64(args, 0),
            min_out_per_swap: read_u64(args, 8),
            interval_seconds: read_u64(args, 16) as i64,
            keeper: Pubkey::new_from_array(args[24..56].try_into().unwrap()),
        };
        if terms.amount_per_swap == 0 || terms.min_out_per_swap == 0 || terms.interval_seconds <= 0
        {
            return Err(VaultError::BadTerms.into());
        }
        Ok(terms)
    }

    fn apply(&self, state: &mut Vault) {
        state.amount_per_swap = self.amount_per_swap;
        state.min_out_per_swap = self.min_out_per_swap;
        state.interval_seconds = self.interval_seconds;
        state.keeper = self.keeper;
    }
}

fn create(program_id: &Pubkey, accounts: &[AccountInfo], args: &[u8]) -> ProgramResult {
    let [owner, vault, input_mint, output_mint, system] = accounts else {
        return Err(ProgramError::NotEnoughAccountKeys);
    };
    if !owner.is_signer {
        return Err(ProgramError::MissingRequiredSignature);
    }
    let terms = Terms::parse(args)?;
    if input_mint.key == output_mint.key {
        return Err(VaultError::BadTerms.into());
    }
    let (address, bump) = Vault::address(owner.key, input_mint.key, output_mint.key);
    if *vault.key != address || *system.key != SYSTEM_PROGRAM_ID {
        return Err(VaultError::NotTheVault.into());
    }
    let mut state = Vault {
        owner: *owner.key,
        input_mint: *input_mint.key,
        output_mint: *output_mint.key,
        keeper: terms.keeper,
        amount_per_swap: 0,
        min_out_per_swap: 0,
        interval_seconds: 0,
        last_swap_at: 0,
        swaps: 0,
        total_sent: 0,
        total_received: 0,
        bump,
    };
    terms.apply(&mut state);
    create_vault_account(program_id, owner, vault, system, &vault_seeds(&state))?;
    state.store(vault)
}

/// Creates the vault's account at its PDA, paid for by the owner. The address is public,
/// so anyone can send it lamports first, and the system program's `CreateAccount` refuses
/// an address that holds any. Then the owner tops it up to rent exemption and the vault
/// allocates and assigns it to this program itself, signing as the PDA.
fn create_vault_account<'info>(
    program_id: &Pubkey,
    owner: &AccountInfo<'info>,
    vault: &AccountInfo<'info>,
    system: &AccountInfo<'info>,
    seeds: &[&[u8]],
) -> ProgramResult {
    // System program instructions: a u32 tag, then the fields.
    const CREATE_ACCOUNT: u32 = 0;
    const ASSIGN: u32 = 1;
    const TRANSFER: u32 = 2;
    const ALLOCATE: u32 = 8;
    let system_call = |tag: u32, fields: &[&[u8]], metas: Vec<AccountMeta>| {
        let mut data = tag.to_le_bytes().to_vec();
        for field in fields {
            data.extend_from_slice(field);
        }
        Instruction {
            program_id: SYSTEM_PROGRAM_ID,
            accounts: metas,
            data,
        }
    };
    let infos = [owner.clone(), vault.clone(), system.clone()];
    let rent = Rent::get()?.minimum_balance(Vault::LEN);
    let space = (Vault::LEN as u64).to_le_bytes();
    if vault.lamports() == 0 {
        let create = system_call(
            CREATE_ACCOUNT,
            &[&rent.to_le_bytes(), &space, program_id.as_ref()],
            vec![
                AccountMeta::new(*owner.key, true),
                AccountMeta::new(*vault.key, true),
            ],
        );
        return invoke_signed(&create, &infos, &[seeds]);
    }
    let top_up = rent.saturating_sub(vault.lamports());
    if top_up > 0 {
        let transfer = system_call(
            TRANSFER,
            &[&top_up.to_le_bytes()],
            vec![
                AccountMeta::new(*owner.key, true),
                AccountMeta::new(*vault.key, false),
            ],
        );
        invoke_signed(&transfer, &infos, &[])?;
    }
    let allocate = system_call(
        ALLOCATE,
        &[&space],
        vec![AccountMeta::new(*vault.key, true)],
    );
    invoke_signed(&allocate, &infos, &[seeds])?;
    let assign = system_call(
        ASSIGN,
        &[program_id.as_ref()],
        vec![AccountMeta::new(*vault.key, true)],
    );
    invoke_signed(&assign, &infos, &[seeds])
}

/// Changes the vault's terms: the owner keeps the minimum near the market this way, or
/// replaces the keeper.
fn update(program_id: &Pubkey, accounts: &[AccountInfo], args: &[u8]) -> ProgramResult {
    let [owner, vault] = accounts else {
        return Err(ProgramError::NotEnoughAccountKeys);
    };
    let mut state = Vault::load(program_id, vault)?;
    if !owner.is_signer || *owner.key != state.owner {
        return Err(VaultError::NotTheOwner.into());
    }
    Terms::parse(args)?.apply(&mut state);
    state.store(vault)
}

/// Checks the cranker may buy for the vault and that a purchase is due, returning the
/// vault's state.
fn ready(
    program_id: &Pubkey,
    cranker: &AccountInfo,
    vault: &AccountInfo,
    now: i64,
) -> Result<Vault, ProgramError> {
    let state = Vault::load(program_id, vault)?;
    if !cranker.is_signer || (*cranker.key != state.keeper && *cranker.key != state.owner) {
        return Err(VaultError::NotTheKeeper.into());
    }
    if state.swaps > 0 && now < state.last_swap_at.saturating_add(state.interval_seconds) {
        return Err(VaultError::TooSoon.into());
    }
    Ok(state)
}

/// Checks the trade is the vault's own: the vault trades, its input mint for its output
/// mint. The router checks the market side; only the caller can check whose token
/// accounts the trader's are.
fn check_trade(
    state: &Vault,
    vault: &AccountInfo,
    trader: &AccountInfo,
    input_mint: &Pubkey,
    output_mint: &Pubkey,
) -> ProgramResult {
    if trader.key != vault.key {
        return Err(VaultError::NotTheVault.into());
    }
    if *input_mint != state.input_mint || *output_mint != state.output_mint {
        return Err(VaultError::WrongMint.into());
    }
    Ok(())
}

/// Checks a swap (or a route's hop) spends from and pays into the vault's own token
/// accounts. Whatever stays in either account, a strategy's refund included, then stays
/// the vault's.
fn check_vault_accounts(
    vault: &AccountInfo,
    trader_input: &AccountInfo,
    input_mint: &AccountInfo,
    trader_output: &AccountInfo,
    output_mint: &AccountInfo,
) -> ProgramResult {
    check_token_account(trader_input, vault.key, input_mint.key)?;
    check_token_account(trader_output, vault.key, output_mint.key)
}

fn crank_swap(program_id: &Pubkey, accounts: &[AccountInfo], args: &[u8]) -> ProgramResult {
    let [cranker, vault, router_accounts @ ..] = accounts else {
        return Err(ProgramError::NotEnoughAccountKeys);
    };
    let [input_hook_accounts] = args else {
        return Err(VaultError::BadInstruction.into());
    };
    let now = Clock::get()?.unix_timestamp;
    let mut state = ready(program_id, cranker, vault, now)?;
    let swap = SwapAccounts::from_router_order(router_accounts, *input_hook_accounts)?;
    check_trade(
        &state,
        vault,
        swap.trader,
        swap.input_mint.key,
        swap.output_mint.key,
    )?;
    check_vault_accounts(
        vault,
        swap.trader_input,
        swap.input_mint,
        swap.trader_output,
        swap.output_mint,
    )?;

    start_purchase(&mut state, vault, now)?;
    log_stack_height("dca-vault");
    let result = pipeline_cpi::swap(
        &swap,
        &SwapArgs::exact_in(state.amount_per_swap, state.min_out_per_swap),
        &[&vault_seeds(&state)],
    )?;
    let kept = result.kept(swap.output_mint.key);
    msg!(
        "dca-vault: sent {}, kept {}, pipeline fee {}",
        result.net_sent,
        kept,
        result.pipeline_fee
    );
    finish_purchase(&mut state, vault, result.net_sent, kept)
}

fn crank_route(program_id: &Pubkey, accounts: &[AccountInfo], args: &[u8]) -> ProgramResult {
    let [cranker, vault, router_accounts @ ..] = accounts else {
        return Err(ProgramError::NotEnoughAccountKeys);
    };
    let (&hops, shapes) = args.split_first().ok_or(VaultError::BadInstruction)?;
    if shapes.len() != 2 * hops as usize {
        return Err(VaultError::BadInstruction.into());
    }
    let shapes: Vec<HopShape> = shapes
        .chunks_exact(2)
        .map(|shape| HopShape {
            strategy_accounts: shape[0],
            input_hook_accounts: shape[1],
        })
        .collect();
    let now = Clock::get()?.unix_timestamp;
    let mut state = ready(program_id, cranker, vault, now)?;
    let route = RouteAccounts::from_router_order(router_accounts, &shapes)?;
    let (first, last) = match (route.hops.first(), route.hops.last()) {
        (Some(first), Some(last)) => (first, last),
        _ => return Err(VaultError::BadInstruction.into()),
    };
    check_trade(
        &state,
        vault,
        route.trader,
        first.input_mint.key,
        last.output_mint.key,
    )?;
    // Every hop, not only the ends. The router chains hops by address (each hop spends
    // from the previous hop's output account) but never asks who owns that account: a
    // middle account of someone else's, with the vault approved as its delegate, would
    // keep whatever a later hop refunds or leaves unspent.
    for hop in &route.hops {
        check_vault_accounts(
            vault,
            hop.trader_input,
            hop.input_mint,
            hop.trader_output,
            hop.output_mint,
        )?;
    }

    start_purchase(&mut state, vault, now)?;
    log_stack_height("dca-vault");
    let result = pipeline_cpi::route(
        &route,
        &RouteArgs {
            amount_in: state.amount_per_swap,
            min_amount_out: state.min_out_per_swap,
            integrator_fee_bps: 0,
        },
        &[&vault_seeds(&state)],
    )?;
    msg!(
        "dca-vault: route sent {}, kept {}",
        result.net_sent,
        result.amount_out
    );
    finish_purchase(&mut state, vault, result.net_sent, result.amount_out)
}

/// Records a purchase as made before the vault calls the router, so that anything
/// running during the swap reads the vault as already used for this interval. (The
/// runtime also refuses a call back into a program that is already running, so nothing
/// can crank the vault again from inside its own swap.)
fn start_purchase(state: &mut Vault, vault: &AccountInfo, now: i64) -> ProgramResult {
    state.last_swap_at = now;
    state.swaps = state.swaps.saturating_add(1);
    state.store(vault)
}

/// Adds what the purchase sent and kept to the vault's totals.
fn finish_purchase(state: &mut Vault, vault: &AccountInfo, sent: u64, kept: u64) -> ProgramResult {
    state.total_sent = state.total_sent.saturating_add(sent);
    state.total_received = state.total_received.saturating_add(kept);
    state.store(vault)
}

/// Moves tokens out of one of the vault's token accounts. The vault signs, and the mint's
/// transfer hook, if it has one, runs with the caller's hook accounts. Token-2022 calls a
/// hook with the transfer's authority as a non-signer and demotes every extra account to
/// a non-signer, so a hook can't use the vault's signature to move the vault's other
/// tokens (`a_hook_cannot_spend_the_vaults_other_tokens` in the tests).
fn withdraw(program_id: &Pubkey, accounts: &[AccountInfo], args: &[u8]) -> ProgramResult {
    let [owner, vault, source, mint, destination, token_program, hook_accounts @ ..] = accounts
    else {
        return Err(ProgramError::NotEnoughAccountKeys);
    };
    if args.len() != 8 {
        return Err(VaultError::BadInstruction.into());
    }
    let state = Vault::load(program_id, vault)?;
    if !owner.is_signer || *owner.key != state.owner {
        return Err(VaultError::NotTheOwner.into());
    }
    if *token_program.key != TOKEN_PROGRAM_ID && *token_program.key != TOKEN_2022_PROGRAM_ID {
        return Err(ProgramError::IncorrectProgramId);
    }
    check_token_account(source, vault.key, mint.key)?;
    // TransferChecked (12) has the same layout in SPL Token and Token-2022; the token
    // program checks that it owns the accounts and runs the mint's hook, if any.
    let decimals = *mint
        .try_borrow_data()?
        .get(44)
        .ok_or(VaultError::WrongMint)?;
    let mut data = vec![12];
    data.extend_from_slice(args);
    data.push(decimals);
    let mut metas = vec![
        AccountMeta::new(*source.key, false),
        AccountMeta::new_readonly(*mint.key, false),
        AccountMeta::new(*destination.key, false),
        AccountMeta::new_readonly(*vault.key, true),
    ];
    metas.extend(hook_accounts.iter().map(|account| AccountMeta {
        pubkey: *account.key,
        is_signer: false,
        is_writable: account.is_writable,
    }));
    let mut infos = vec![
        source.clone(),
        mint.clone(),
        destination.clone(),
        vault.clone(),
        token_program.clone(),
    ];
    infos.extend(hook_accounts.iter().cloned());
    invoke_signed(
        &Instruction {
            program_id: *token_program.key,
            accounts: metas,
            data,
        },
        &infos,
        &[&vault_seeds(&state)],
    )
}

/// The vault PDA's signer seeds, with its bump.
fn vault_seeds(state: &Vault) -> [&[u8]; 5] {
    [
        VAULT_SEED,
        state.owner.as_ref(),
        state.input_mint.as_ref(),
        state.output_mint.as_ref(),
        std::slice::from_ref(&state.bump),
    ]
}

fn read_u64(data: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(data[at..at + 8].try_into().unwrap())
}
