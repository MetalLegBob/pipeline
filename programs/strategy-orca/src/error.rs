// SPDX-License-Identifier: Apache-2.0
//! Explicit error codes for `strategy-orca`.

use solana_program_error::ProgramError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum OrcaStrategyError {
    BadInitData = 6000,
    BadTradeRequest = 6001,
    NotPipelineSigner = 6002,
    InvalidMarketStatePda = 6003,
    InvalidMarketDiscriminator = 6004,
    WrongAccount = 6005,
    WrongProgramOwner = 6006,
    InvalidWhirlpoolLayout = 6007,
    InvalidConfigLayout = 6008,
    InvalidTickArrayLayout = 6009,
    InvalidTickArraySequence = 6010,
    InvalidTickSpacing = 6011,
    TickArrayWhirlpoolMismatch = 6012,
    InvalidStartTick = 6013,
    TickNotFound = 6014,
    WrongTokenProgram = 6015,
    WrongMintOrder = 6016,
    CanonicalProgramMismatch = 6017,
    ConfigMismatch = 6018,
    ConfigAuthorityMismatch = 6019,
    RewardAuthorityMismatch = 6020,
    FeeRateOutOfBounds = 6021,
    ProtocolFeeRateOutOfBounds = 6022,
    TickSpacingOutOfBounds = 6023,
    AccessGuardRequired = 6024,
    UnsupportedAdaptiveFeePool = 6025,
    TransferHookUnsupported = 6026,
    ZeroTradableAmount = 6027,
    ZeroLiquidity = 6028,
    InsufficientLiquidity = 6029,
    InsufficientInput = 6030,
    SlippageExceeded = 6031,
    SqrtPriceOutOfBounds = 6032,
    InvalidSqrtPriceLimitDirection = 6033,
    MathOverflow = 6034,
    DivideByZero = 6035,
    TokenMaxExceeded = 6036,
    TransferFeeCalculationError = 6037,
    MaxSwapIterationsExceeded = 6038,
    InvalidResolveRound = 6039,
    VaultInvariantViolated = 6040,
}

impl From<OrcaStrategyError> for ProgramError {
    fn from(err: OrcaStrategyError) -> Self {
        ProgramError::Custom(err as u32)
    }
}
