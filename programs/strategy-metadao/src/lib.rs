//! MetaDAO decision markets on Pipeline.
//!
//! A Pipeline strategy that makes MetaDAO futarchy v0.6 markets tradable through the
//! router. It holds no liquidity: each market forwards trades to one of a futarchy DAO's
//! pools and passes the output on.
//!
//! - **Spot** markets trade the DAO's token against its quote token (for example META
//!   against USDC) in the DAO's spot pool.
//! - **Pass** and **fail** markets trade a live proposal's conditional tokens: pass-base
//!   against pass-quote, or fail-base against fail-quote. Their prices are the market's
//!   forecast of the token's value if the proposal passes or fails, and the proposal
//!   passes when the pass TWAP beats the fail TWAP by the DAO's threshold.
//!
//! A swap credits what the router sent to the market's input vault, calls futarchy's
//! `spot_swap` or `conditional_swap` with the market state as the trader, and pays the
//! trader exactly what futarchy delivered. Quotes run futarchy's AMM maths (including the
//! arbitrage between spot and conditional pools that futarchy runs after every swap) on
//! the DAO account, so they match the swap to the unit.
//!
//! One market exists per (DAO, kind) for spot and per (proposal, kind) for pass and fail,
//! at `["market", source, kind]` where `source` is the DAO or the proposal. Creating it
//! first gives no control: the market has no owner and no parameters beyond its address.

use anchor_lang::prelude::*;
use anchor_lang::solana_program::program::{invoke_signed, set_return_data};
use anchor_spl::associated_token::{get_associated_token_address, AssociatedToken};
use anchor_spl::token::{self, Mint, Token, TokenAccount};
use pipeline_strategy_interface::{self as psi, seeds as pipeline_seeds, TradeMode};

pub mod amm;
pub mod futarchy;

use amm::{AmmError, Market, SwapType};

declare_id!("H13SHCKaCbrUUwydsgSkXPDpoVDwqN6xKKH6XJB8ugma");

/// Seed prefix of every market state.
pub const MARKET_SEED: &[u8] = b"market";

/// Accounts `pipeline_resolve_accounts` returns for a spot market.
pub const SPOT_SWAP_ACCOUNTS: usize = 6;
/// Accounts `pipeline_resolve_accounts` returns for a pass or fail market.
pub const CONDITIONAL_SWAP_ACCOUNTS: usize = 23;

#[program]
pub mod strategy_metadao {
    use super::*;

    /// Called by the router from `create_market`. `data` is a Borsh-encoded
    /// [`InitParams`].
    pub fn pipeline_init_market(ctx: Context<InitMarket>, data: Vec<u8>) -> Result<()> {
        let params = InitParams::try_from_slice(&data).map_err(|_| MetadaoError::BadInitData)?;
        let kind = MarketKind::from_u8(params.kind)?;
        let market_key = ctx.accounts.market_state.key();
        let market_signer = pipeline_market_signer(&market_key);
        require_keys_eq!(
            ctx.accounts.market_signer.key(),
            market_signer,
            MetadaoError::NotPipeline
        );

        let dao_info = ctx.accounts.dao.to_account_info();
        require_keys_eq!(
            *dao_info.owner,
            futarchy::FUTARCHY_PROGRAM_ID,
            MetadaoError::NotFutarchy
        );
        let dao = futarchy::decode_dao_amm(&dao_info.try_borrow_data()?)
            .ok_or(MetadaoError::NotFutarchy)?;
        let dao_key = dao_info.key();
        let base_mint = ctx.accounts.base_mint.key();
        let quote_mint = ctx.accounts.quote_mint.key();

        let mut conditional = ConditionalAccounts::default();
        let proposal_key = match kind {
            MarketKind::Spot => {
                require_keys_eq!(
                    ctx.accounts.source.key(),
                    dao_key,
                    MetadaoError::WrongAccount
                );
                require!(
                    base_mint == dao.base_mint && quote_mint == dao.quote_mint,
                    MetadaoError::WrongMint
                );
                Pubkey::default()
            }
            MarketKind::Pass | MarketKind::Fail => {
                let source = ctx.accounts.source.to_account_info();
                require_keys_eq!(
                    *source.owner,
                    futarchy::FUTARCHY_PROGRAM_ID,
                    MetadaoError::NotFutarchy
                );
                let proposal = futarchy::decode_proposal(&source.try_borrow_data()?)
                    .ok_or(MetadaoError::NotFutarchy)?;
                require_keys_eq!(proposal.dao, dao_key, MetadaoError::WrongAccount);
                require!(
                    proposal.state == futarchy::PROPOSAL_PENDING,
                    MetadaoError::ProposalNotLive
                );
                let (expected_base, expected_quote) = match kind {
                    MarketKind::Pass => (proposal.pass_base_mint, proposal.pass_quote_mint),
                    _ => (proposal.fail_base_mint, proposal.fail_quote_mint),
                };
                require!(
                    base_mint == expected_base && quote_mint == expected_quote,
                    MetadaoError::WrongMint
                );
                let ata = |owner: &Pubkey, mint: &Pubkey| get_associated_token_address(owner, mint);
                conditional = ConditionalAccounts {
                    question: proposal.question,
                    base_vault: proposal.base_vault,
                    base_vault_underlying: ata(&proposal.base_vault, &dao.base_mint),
                    quote_vault: proposal.quote_vault,
                    quote_vault_underlying: ata(&proposal.quote_vault, &dao.quote_mint),
                    pass_base_mint: proposal.pass_base_mint,
                    pass_quote_mint: proposal.pass_quote_mint,
                    fail_base_mint: proposal.fail_base_mint,
                    fail_quote_mint: proposal.fail_quote_mint,
                    amm_pass_base_vault: ata(&dao_key, &proposal.pass_base_mint),
                    amm_pass_quote_vault: ata(&dao_key, &proposal.pass_quote_mint),
                    amm_fail_base_vault: ata(&dao_key, &proposal.fail_base_mint),
                    amm_fail_quote_vault: ata(&dao_key, &proposal.fail_quote_mint),
                };
                source.key()
            }
        };

        let market = &mut ctx.accounts.market_state;
        market.kind = kind;
        market.source = ctx.accounts.source.key();
        market.dao = dao_key;
        market.proposal = proposal_key;
        market.mints = [base_mint, quote_mint];
        market.vaults = [
            ctx.accounts.vault_base.key(),
            ctx.accounts.vault_quote.key(),
        ];
        market.market_signer = market_signer;
        market.bump = ctx.bumps.market_state;
        market.amm_base_vault = dao.amm_base_vault;
        market.amm_quote_vault = dao.amm_quote_vault;
        market.conditional = conditional;
        Ok(())
    }

    /// Mints `[base, quote]` and this market's vaults for them. Pipeline's fee mint is
    /// the quote side (USDC, or pass or fail USDC).
    pub fn pipeline_market_info(ctx: Context<MarketInfoAccounts>) -> Result<()> {
        let market = &ctx.accounts.market_state;
        let info = psi::MarketInfo {
            mints: market.mints.map(|m| m.to_bytes()).to_vec(),
            vaults: market.vaults.map(|v| v.to_bytes()).to_vec(),
            supports_exact_out: false,
        };
        set_return_data(&psi::encode_market_info(&info, Some(1)));
        Ok(())
    }

    /// Every account a swap needs, from the market state alone, in one round.
    pub fn pipeline_resolve_accounts(
        ctx: Context<ReadTrade>,
        request: psi::ResolveRequest,
    ) -> Result<()> {
        let market = &ctx.accounts.market_state;
        let (_, output_vault) = market.vaults_for(&request.trade)?;
        let accounts = market
            .swap_accounts(output_vault)
            .into_iter()
            .map(|(address, writable)| psi::AccountRef {
                address: address.to_bytes(),
                writable,
            })
            .collect();
        let result = psi::ResolveResult {
            accounts,
            complete: true,
        };
        set_return_data(&borsh_encode(&result)?);
        Ok(())
    }

    /// Remaining accounts: what `pipeline_resolve_accounts` returned.
    pub fn pipeline_quote<'info>(
        ctx: Context<'info, ReadTrade<'info>>,
        request: psi::TradeRequest,
    ) -> Result<()> {
        let market = &ctx.accounts.market_state;
        let trade = &request;
        market.vaults_for(trade)?;
        require!(
            trade.mode == TradeMode::ExactIn,
            MetadaoError::ExactOutUnsupported
        );
        market.check_accounts(ctx.remaining_accounts, None)?;
        let amount_out = market.quote(ctx.remaining_accounts, trade.amount, swap_type(trade))?;
        let quote = psi::QuoteResult {
            amount_in: trade.amount,
            amount_out,
        };
        set_return_data(&borsh_encode(&quote)?);
        Ok(())
    }

    /// Remaining accounts: what `pipeline_resolve_accounts` returned.
    pub fn pipeline_swap<'info>(
        ctx: Context<'info, SwapAccounts<'info>>,
        request: psi::SwapRequest,
    ) -> Result<()> {
        let market = &ctx.accounts.market_state;
        require_keys_eq!(
            ctx.accounts.market_signer.key(),
            market.market_signer,
            MetadaoError::NotPipeline
        );
        let trade = &request.trade;
        require!(
            trade.mode == TradeMode::ExactIn,
            MetadaoError::ExactOutUnsupported
        );
        let (input_vault, output_vault) = market.vaults_for(trade)?;
        require_keys_eq!(
            ctx.accounts.input_vault.key(),
            input_vault,
            MetadaoError::WrongAccount
        );
        let remaining = ctx.remaining_accounts;
        market.check_accounts(remaining, Some(output_vault))?;

        // The market keeps no reserves; anything already in the vault is a donation and
        // stays there. Credit what this call sent.
        let input = psi::credited_input(
            token_balance(&ctx.accounts.input_vault)?,
            0,
            request.amount_sent,
        );
        let output_vault_info = &remaining[5];
        let output_before = token_balance(output_vault_info)?;

        let swap_type = swap_type(trade);
        let market_key = market.key();
        let token_program = ctx.accounts.input_token_program.key();
        let [vault_base, vault_quote] = market.vaults;
        let (user_input, user_output) = match swap_type {
            SwapType::Buy => (vault_quote, vault_base),
            SwapType::Sell => (vault_base, vault_quote),
        };
        let instruction = match market.kind {
            MarketKind::Spot => futarchy::spot_swap(
                &futarchy::SpotSwapAccounts {
                    dao: market.dao,
                    user_base_account: vault_base,
                    user_quote_account: vault_quote,
                    amm_base_vault: market.amm_base_vault,
                    amm_quote_vault: market.amm_quote_vault,
                    user: market_key,
                    token_program,
                },
                input,
                swap_type,
                request.min_amount_out,
            ),
            MarketKind::Pass | MarketKind::Fail => {
                let c = &market.conditional;
                futarchy::conditional_swap(
                    &futarchy::ConditionalSwapAccounts {
                        dao: market.dao,
                        amm_base_vault: market.amm_base_vault,
                        amm_quote_vault: market.amm_quote_vault,
                        proposal: market.proposal,
                        amm_pass_base_vault: c.amm_pass_base_vault,
                        amm_pass_quote_vault: c.amm_pass_quote_vault,
                        amm_fail_base_vault: c.amm_fail_base_vault,
                        amm_fail_quote_vault: c.amm_fail_quote_vault,
                        trader: market_key,
                        user_input_account: user_input,
                        user_output_account: user_output,
                        base_vault: c.base_vault,
                        base_vault_underlying_token_account: c.base_vault_underlying,
                        quote_vault: c.quote_vault,
                        quote_vault_underlying_token_account: c.quote_vault_underlying,
                        pass_base_mint: c.pass_base_mint,
                        fail_base_mint: c.fail_base_mint,
                        pass_quote_mint: c.pass_quote_mint,
                        fail_quote_mint: c.fail_quote_mint,
                        question: c.question,
                        token_program,
                    },
                    market.kind.market(),
                    swap_type,
                    input,
                    request.min_amount_out,
                )
            }
        };

        let kind_seed = [market.kind as u8];
        let bump = [market.bump];
        let source = market.source;
        let signer_seeds: &[&[u8]] = &[MARKET_SEED, source.as_ref(), &kind_seed, &bump];
        let mut infos = ctx.accounts.to_account_infos();
        infos.extend_from_slice(remaining);
        invoke_signed(&instruction, &infos, &[signer_seeds])?;

        let delivered = token_balance(output_vault_info)?
            .checked_sub(output_before)
            .ok_or(MetadaoError::WrongAccount)?;
        if delivered > 0 {
            token::transfer(
                CpiContext::new_with_signer(
                    ctx.accounts.output_token_program.key(),
                    token::Transfer {
                        from: output_vault_info.clone(),
                        to: ctx.accounts.trader_output.to_account_info(),
                        authority: ctx.accounts.market_state.to_account_info(),
                    },
                    &[signer_seeds],
                ),
                delivered,
            )?;
        }
        Ok(())
    }
}

/// `pipeline_init_market` data.
#[derive(AnchorSerialize, AnchorDeserialize)]
pub struct InitParams {
    /// A [`MarketKind`]: 0 spot, 1 pass, 2 fail.
    pub kind: u8,
}

#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, Debug, PartialEq, Eq, InitSpace)]
pub enum MarketKind {
    /// The DAO's spot pool: base token against quote token.
    Spot,
    /// A live proposal's pass pool: pass-base against pass-quote.
    Pass,
    /// A live proposal's fail pool: fail-base against fail-quote.
    Fail,
}

impl MarketKind {
    fn from_u8(kind: u8) -> Result<Self> {
        match kind {
            0 => Ok(MarketKind::Spot),
            1 => Ok(MarketKind::Pass),
            2 => Ok(MarketKind::Fail),
            _ => err!(MetadaoError::BadInitData),
        }
    }

    fn market(self) -> Market {
        match self {
            MarketKind::Spot => Market::Spot,
            MarketKind::Pass => Market::Pass,
            MarketKind::Fail => Market::Fail,
        }
    }
}

/// Futarchy accounts a pass or fail market's swaps use, recorded at creation so account
/// resolution needs no lookups. All default for a spot market.
#[derive(
    AnchorSerialize, AnchorDeserialize, Clone, Copy, Debug, Default, PartialEq, Eq, InitSpace,
)]
pub struct ConditionalAccounts {
    pub question: Pubkey,
    /// The proposal's conditional vault for the DAO's base token, and its underlying
    /// token account.
    pub base_vault: Pubkey,
    pub base_vault_underlying: Pubkey,
    /// The proposal's conditional vault for the DAO's quote token, and its underlying
    /// token account.
    pub quote_vault: Pubkey,
    pub quote_vault_underlying: Pubkey,
    pub pass_base_mint: Pubkey,
    pub pass_quote_mint: Pubkey,
    pub fail_base_mint: Pubkey,
    pub fail_quote_mint: Pubkey,
    /// The DAO's token accounts for each conditional mint.
    pub amm_pass_base_vault: Pubkey,
    pub amm_pass_quote_vault: Pubkey,
    pub amm_fail_base_vault: Pubkey,
    pub amm_fail_quote_vault: Pubkey,
}

#[account]
#[derive(InitSpace)]
pub struct MetadaoMarket {
    pub kind: MarketKind,
    /// The DAO for a spot market, the proposal for pass and fail. Part of the address.
    pub source: Pubkey,
    pub dao: Pubkey,
    /// The proposal, or the default key for a spot market.
    pub proposal: Pubkey,
    /// `[base, quote]` as this market trades them: the DAO's tokens, or the proposal's
    /// pass or fail tokens.
    pub mints: [Pubkey; 2],
    /// This market's token accounts for `mints`: its associated token accounts. They hold
    /// a trade's input and output only during the swap.
    pub vaults: [Pubkey; 2],
    /// The Pipeline market PDA allowed to call `pipeline_swap`.
    pub market_signer: Pubkey,
    pub bump: u8,
    /// The DAO's spot pool token accounts.
    pub amm_base_vault: Pubkey,
    pub amm_quote_vault: Pubkey,
    pub conditional: ConditionalAccounts,
}

impl MetadaoMarket {
    /// Input and output vaults for a trade; mint index 0 is base, 1 is quote.
    fn vaults_for(&self, trade: &psi::TradeRequest) -> Result<(Pubkey, Pubkey)> {
        match (trade.input_index, trade.output_index) {
            (0, 1) => Ok((self.vaults[0], self.vaults[1])),
            (1, 0) => Ok((self.vaults[1], self.vaults[0])),
            _ => err!(MetadaoError::WrongAccount),
        }
    }

    /// The accounts after the fixed trade accounts, with their writable flags.
    fn swap_accounts(&self, output_vault: Pubkey) -> Vec<(Pubkey, bool)> {
        let mut accounts = vec![
            (futarchy::FUTARCHY_PROGRAM_ID, false),
            (self.dao, true),
            (self.amm_base_vault, true),
            (self.amm_quote_vault, true),
            (futarchy::FUTARCHY_EVENT_AUTHORITY, false),
            (output_vault, true),
        ];
        if self.kind != MarketKind::Spot {
            let c = &self.conditional;
            accounts.extend([
                (self.proposal, false),
                (c.amm_pass_base_vault, true),
                (c.amm_pass_quote_vault, true),
                (c.amm_fail_base_vault, true),
                (c.amm_fail_quote_vault, true),
                (c.base_vault, true),
                (c.base_vault_underlying, true),
                (c.quote_vault, true),
                (c.quote_vault_underlying, true),
                (c.pass_base_mint, true),
                (c.fail_base_mint, true),
                (c.pass_quote_mint, true),
                (c.fail_quote_mint, true),
                (futarchy::CONDITIONAL_VAULT_PROGRAM_ID, false),
                (futarchy::VAULT_EVENT_AUTHORITY, false),
                (c.question, false),
                (anchor_spl::token::ID, false),
            ]);
        }
        accounts
    }

    /// Checks that `remaining` starts with this market's swap accounts. The output vault
    /// is checked only when given; quotes don't read it.
    fn check_accounts(
        &self,
        remaining: &[AccountInfo],
        output_vault: Option<Pubkey>,
    ) -> Result<()> {
        let expected = self.swap_accounts(output_vault.unwrap_or_default());
        require!(
            remaining.len() >= expected.len(),
            MetadaoError::WrongAccount
        );
        for (index, ((address, _), info)) in expected.iter().zip(remaining).enumerate() {
            if index == 5 && output_vault.is_none() {
                continue;
            }
            require_keys_eq!(info.key(), *address, MetadaoError::WrongAccount);
        }
        Ok(())
    }

    /// Futarchy's output for `input` of `swap_type` in this market, from the DAO
    /// account (and, for pass and fail, the proposal, which must still be trading).
    /// `remaining` must have passed [`Self::check_accounts`].
    fn quote(&self, remaining: &[AccountInfo], input: u64, swap_type: SwapType) -> Result<u64> {
        let dao_info = &remaining[1];
        require_keys_eq!(
            *dao_info.owner,
            futarchy::FUTARCHY_PROGRAM_ID,
            MetadaoError::NotFutarchy
        );
        let dao = futarchy::decode_dao_amm(&dao_info.try_borrow_data()?)
            .ok_or(MetadaoError::NotFutarchy)?;
        if self.kind != MarketKind::Spot {
            let proposal_info = &remaining[SPOT_SWAP_ACCOUNTS];
            require_keys_eq!(
                *proposal_info.owner,
                futarchy::FUTARCHY_PROGRAM_ID,
                MetadaoError::NotFutarchy
            );
            let proposal = futarchy::decode_proposal(&proposal_info.try_borrow_data()?)
                .ok_or(MetadaoError::NotFutarchy)?;
            require!(
                proposal.state == futarchy::PROPOSAL_PENDING,
                MetadaoError::ProposalNotLive
            );
        }
        dao.state
            .quote(input, swap_type, self.kind.market())
            .map_err(|error| {
                match error {
                    AmmError::EmptyPool => MetadaoError::EmptyPool,
                    AmmError::MarketClosed => MetadaoError::ProposalNotLive,
                    AmmError::Math => MetadaoError::Math,
                }
                .into()
            })
    }
}

/// Mint index 1 (quote) in means buying the base token.
fn swap_type(trade: &psi::TradeRequest) -> SwapType {
    if trade.input_index == 1 {
        SwapType::Buy
    } else {
        SwapType::Sell
    }
}

/// The Pipeline market PDA for a market state of this program.
fn pipeline_market_signer(market_state: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(
        &[
            pipeline_seeds::MARKET,
            crate::ID.as_ref(),
            market_state.as_ref(),
        ],
        &Pubkey::new_from_array(psi::PIPELINE_PROGRAM_ID),
    )
    .0
}

fn borsh_encode<T: AnchorSerialize>(value: &T) -> Result<Vec<u8>> {
    let mut encoded = Vec::new();
    value.serialize(&mut encoded)?;
    Ok(encoded)
}

fn token_balance(account: &AccountInfo) -> Result<u64> {
    require_keys_eq!(
        *account.owner,
        anchor_spl::token::ID,
        MetadaoError::WrongAccount
    );
    let data = account.try_borrow_data()?;
    require!(data.len() >= 72, MetadaoError::WrongAccount);
    Ok(u64::from_le_bytes(data[64..72].try_into().unwrap()))
}

/// The kind byte of the init data, which is part of the market state's address.
fn kind_seed(data: &[u8]) -> &[u8] {
    data.get(..1).unwrap_or(&[255])
}

/// Accounts passed by the router to `pipeline_init_market`: the four fixed accounts,
/// then this strategy's own.
#[derive(Accounts)]
#[instruction(data: Vec<u8>)]
pub struct InitMarket<'info> {
    pub market_signer: Signer<'info>,
    #[account(
        init,
        payer = payer,
        space = 8 + MetadaoMarket::INIT_SPACE,
        seeds = [MARKET_SEED, source.key().as_ref(), kind_seed(&data)],
        bump,
    )]
    pub market_state: Account<'info, MetadaoMarket>,
    /// The router's setup payer, funded by the market creator.
    #[account(mut)]
    pub payer: Signer<'info>,
    pub system_program: Program<'info, System>,
    /// CHECK: the DAO for a spot market, the proposal for pass and fail; checked in the
    /// handler.
    pub source: UncheckedAccount<'info>,
    /// CHECK: owner and layout checked in the handler.
    pub dao: UncheckedAccount<'info>,
    pub base_mint: Account<'info, Mint>,
    pub quote_mint: Account<'info, Mint>,
    #[account(
        init_if_needed,
        payer = payer,
        associated_token::mint = base_mint,
        associated_token::authority = market_state,
        associated_token::token_program = token_program,
    )]
    pub vault_base: Account<'info, TokenAccount>,
    #[account(
        init_if_needed,
        payer = payer,
        associated_token::mint = quote_mint,
        associated_token::authority = market_state,
        associated_token::token_program = token_program,
    )]
    pub vault_quote: Account<'info, TokenAccount>,
    pub token_program: Program<'info, Token>,
    pub associated_token_program: Program<'info, AssociatedToken>,
}

#[derive(Accounts)]
pub struct MarketInfoAccounts<'info> {
    pub market_state: Account<'info, MetadaoMarket>,
}

/// The fixed trade accounts, read-only, for quotes and account resolution. Only the
/// market state is read; the others may be placeholders.
#[derive(Accounts)]
pub struct ReadTrade<'info> {
    /// CHECK: unused in reads.
    pub market_signer: UncheckedAccount<'info>,
    pub market_state: Account<'info, MetadaoMarket>,
    /// CHECK: unused in reads.
    pub trader: UncheckedAccount<'info>,
    /// CHECK: unused in reads.
    pub trader_input: UncheckedAccount<'info>,
    /// CHECK: unused in reads.
    pub trader_output: UncheckedAccount<'info>,
    /// CHECK: unused in reads.
    pub input_vault: UncheckedAccount<'info>,
    /// CHECK: unused in reads.
    pub input_mint: UncheckedAccount<'info>,
    /// CHECK: unused in reads.
    pub output_mint: UncheckedAccount<'info>,
    /// CHECK: unused in reads.
    pub input_token_program: UncheckedAccount<'info>,
    /// CHECK: unused in reads.
    pub output_token_program: UncheckedAccount<'info>,
}

#[derive(Accounts)]
pub struct SwapAccounts<'info> {
    pub market_signer: Signer<'info>,
    #[account(mut)]
    pub market_state: Account<'info, MetadaoMarket>,
    /// CHECK: identity only; never a signer here.
    pub trader: UncheckedAccount<'info>,
    /// CHECK: never debited; futarchy takes input from the market's own vault.
    #[account(mut)]
    pub trader_input: UncheckedAccount<'info>,
    /// CHECK: receives the output; the token program checks it.
    #[account(mut)]
    pub trader_output: UncheckedAccount<'info>,
    /// CHECK: compared with the market's vault for the input mint.
    #[account(mut)]
    pub input_vault: UncheckedAccount<'info>,
    /// CHECK: futarchy checks the mints of every account it moves.
    pub input_mint: UncheckedAccount<'info>,
    /// CHECK: futarchy checks the mints of every account it moves.
    pub output_mint: UncheckedAccount<'info>,
    pub input_token_program: Program<'info, Token>,
    pub output_token_program: Program<'info, Token>,
}

#[error_code]
pub enum MetadaoError {
    #[msg("Init data is not valid InitParams")]
    BadInitData,
    #[msg("Caller is not this market's Pipeline market")]
    NotPipeline,
    #[msg("Account is not a futarchy DAO or proposal")]
    NotFutarchy,
    #[msg("Unexpected account")]
    WrongAccount,
    #[msg("Mint is not one this market trades")]
    WrongMint,
    #[msg("The proposal's markets are not trading")]
    ProposalNotLive,
    #[msg("Futarchy markets only trade exact-in")]
    ExactOutUnsupported,
    #[msg("A futarchy pool on this trade's path is empty")]
    EmptyPool,
    #[msg("Futarchy would refuse this trade")]
    Math,
}
