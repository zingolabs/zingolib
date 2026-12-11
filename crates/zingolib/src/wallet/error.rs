//! Errors for [`crate::wallet`] and sub-modules

use std::convert::Infallible;

use pepper_sync::{error::ScanError, wallet::OutputId};
use shardtree::error::ShardTreeError;
use zcash_primitives::transaction::TxId;
use zcash_protocol::{PoolType, ShieldedPool, consensus::BlockHeight};

use super::output::OutputRef;

/// Top level wallet errors
// TODO: remove external types from public API
#[derive(Debug, thiserror::Error)]
pub enum WalletError {
    /// Key error
    #[error("Key error. {0}")]
    KeyError(#[from] KeyError),
    /// Mnemonic not found.
    #[error("Mnemonic not found.")]
    MnemonicNotFound,
    /// Mnemonic error
    #[error("Mnemonic error. {0}")]
    MnemonicError(#[from] bip0039::Error),
    /// Value outside the valid range of zatoshis
    #[error("Value outside valid range of zatoshis. {0:?}")]
    InvalidValue(#[from] zcash_protocol::value::BalanceError),
    /// Failed to read transaction.
    #[error("Failed to read transaction. {0:?}")]
    TransactionRead(std::io::Error),
    /// Failed to write transaction.
    #[error("Failed to write transaction. {0:?}")]
    TransactionWrite(std::io::Error),
    /// Removal error. Transaction has not failed. Only failed transactions may be removed from the wallet.
    #[error(
        "Removal error. Transaction has not failed. Only failed transactions may be removed from the wallet."
    )]
    RemovalError,
    /// Transaction not found in the wallet.
    #[error("Transaction not found in the wallet: {0}")]
    TransactionNotFound(TxId),
    /// Wallet block not found in the wallet.
    #[error("Wallet block at height {0} not found in the wallet.")]
    BlockNotFound(BlockHeight),
    /// Minimum confirmations must be non-zero.
    #[error("Minimum confirmations must be non-zero.")]
    MinimumConfirmationError,
    /// Failed to scan calculated transaction.
    #[error("Failed to scan calculated transaction. {0}")]
    CalculatedTxScanError(#[from] ScanError),
    /// Address parse error
    #[error("Address parse error. {0}")]
    ParseError(#[from] zcash_address::ParseError),
    /// No sync data. Wallet has never been synced with the block chain.
    #[error("No sync data. Wallet has never been synced with the block chain.")]
    NoSyncData,
    /// The wallet holds notes whose spend status sync has not yet confirmed.
    #[error(
        "Sync incomplete: the wallet's notes await spend-status confirmation. \
         Complete sync and retry."
    )]
    SyncIncomplete,
    /// Maximum number of accounts already in use.
    #[error("Maximum number of accounts already in use.")]
    AccountCreationFailed,
    /// Shard store checkpoint not found.
    #[error("{shielded_protocol:?} shard store checkpoint not found at anchor height {height}.")]
    CheckpointNotFound {
        shielded_protocol: ShieldedPool,
        height: BlockHeight,
    },
    /// Shard tree error.
    #[error("Shard tree error. {0}")]
    ShardTreeError(#[from] ShardTreeError<Infallible>),
    /// No spendable Orchard note of the exact value required by the migration plan.
    #[error("Migration: no spendable Orchard note of value {0} zatoshis.")]
    MigrationNoteNotFound(u64),
    /// Failed to build a migration transaction.
    #[error("Migration transaction build failed: {0}")]
    MigrationBuild(String),
    /// A migration part's bound note is not in the wallet.
    #[error("Migration: bound note {0:?} not found in the wallet.")]
    MigrationBoundNoteMissing(pepper_sync::wallet::OutputId),
    /// A built part deviated from the canonical migration-transaction
    /// predicate of ZIP 318. Deviating parts are never sent: they would
    /// fingerprint the wallet.
    #[error("Migration part deviates from the canonical predicate: {0}")]
    MigrationDeviation(String),
    /// A part was asked to make a transition its state does not permit.
    #[error("Migration part cannot transition from {from} to {to}.")]
    MigrationInvalidTransition {
        /// The part's current state.
        from: &'static str,
        /// The requested state.
        to: &'static str,
    },
    /// Persisted migration state failed an integrity check.
    #[error("Migration state corrupt: {0}")]
    MigrationStateCorrupt(String),
    /// A placement asked for a transmission window whose candidate anchor set is
    /// empty: every bucket below it is ruled out by the Ironwood era floor or
    /// by the part's own bound note, leaving no boundary at age one or more to
    /// prove against. A caller that derives its window from
    /// `crate::wallet::migration::schedule::first_permitted_bucket` or from
    /// `plan_schedule` cannot reach this; a hand-computed window can.
    #[error(
        "Migration part cannot anchor in window {window}: no legal anchor bucket \
         at or above {lowest_anchor} sits below it."
    )]
    MigrationNoLegalAnchor {
        /// The transmission window the part was being placed in.
        window: u64,
        /// The lowest bucket the part's floors permit as an anchor.
        lowest_anchor: u64,
    },
    /// An immediate migration was requested but the account holds no spendable Orchard note
    /// worth more than it would cost to spend.
    #[error("No spendable Orchard notes to migrate.")]
    NothingToMigrate,
    /// `TargetValue::AllFunds(MaxSpendMode::Everything)` was requested. Its
    /// contract (fail if ANY unspendable funds exist) requires a
    /// whole-wallet audit this selector does not yet perform, and a wrong
    /// success would silently strand funds, so the request is refused with
    /// this typed error instead.
    #[error("AllFunds(Everything) is not supported: the unspendable-funds audit is unimplemented.")]
    AllFundsEverythingUnsupported,
    /// Conversion failed
    // TODO: move to lightclient?
    #[error("Conversion failed. {0}")]
    ConversionFailed(#[from] crate::utils::error::ConversionError),
    /// Cannot create a new wallet when a wallet file already exists at this path.
    #[error(
        "Cannot create a new wallet: a wallet file already exists at this path. Use WalletConfig::Read to load the existing wallet."
    )]
    WalletAlreadyCreated,
    /// The OP_RETURN send recipient is not a P2PKH, P2SH, or TEX address.
    #[error("OP_RETURN send recipient must be a P2PKH, P2SH, or TEX address.")]
    OpReturnRecipientNotTransparent,
    /// The deshield transaction has no transparent output paying the
    /// reserved source address. This is an internal invariant failure.
    #[error("Deshield output not found in the deshield transaction.")]
    DeshieldOutputNotFound,
    /// Building a transparent-only transaction failed.
    #[error("Transparent transaction build failed: {0}")]
    TransparentBuild(String),
}

/// Price error. Exists only in nym builds: the fetch compiles only with
/// the mixnet stack, so other builds have no fetch and therefore no
/// fetch failures.
#[cfg(feature = "nym")]
#[derive(Debug, thiserror::Error)]
pub enum PriceError {
    /// Price error
    #[error("price error.")]
    PriceError(#[from] crate::price::PriceError),
    /// Every source in the three-source race failed; the report names each
    /// source's typed failure with its cause chain.
    #[error("price race failed.")]
    RaceFailed(#[from] crate::price::PriceRaceFailure),
    /// Price list not initialised
    #[error("price list not initialised. please wait for sync to obtain time of wallet birthday")]
    NotInitialised,
    /// The run reached no source at all: it acquired no transport, or every
    /// exit it drew carried nothing. Shared with every speed-priority
    /// operation, because neither failure is about prices.
    #[error("the price run reached no source.")]
    Speed(#[source] crate::mixnet::speed::SpeedError),
}

/// Summary error
#[derive(Debug, thiserror::Error)]
pub enum SummaryError {
    /// Key error.
    #[error("key error. {0}")]
    KeyError(#[from] KeyError),
    /// Address parse error
    #[error("address parse error. {0}")]
    ParseError(#[from] zcash_address::ParseError),
    /// Spend error
    #[error("spend error. {0}")]
    SpendError(#[from] SpendError),
}

/// Errors associated with calculating transaction fee
#[derive(Debug)]
pub enum FeeError {
    /// Transparent spend not found in wallet
    SpendNotFound { txid: TxId, spend: String },
    /// Balance error
    BalanceError(zcash_protocol::value::BalanceError),
}

impl std::error::Error for FeeError {}

impl std::fmt::Display for FeeError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match &self {
            Self::SpendNotFound { txid, spend } => {
                write!(
                    f,
                    "Transparent spend not found for transaction id {txid}. Is the wallet fully synced? \nMissing spend: {spend}"
                )
            }
            Self::BalanceError(e) => write!(f, "{e}"),
        }
    }
}

impl From<zcash_protocol::value::BalanceError> for FeeError {
    fn from(value: zcash_protocol::value::BalanceError) -> Self {
        Self::BalanceError(value)
    }
}

/// Errors associated with spends
#[derive(Debug, thiserror::Error)]
pub enum SpendError {
    /// Transaction spends not found in wallet
    #[error(
        "spend not found for transaction id {txid}. is the wallet fully synced?\nmissing spend: {spend}"
    )]
    SpendNotFound {
        pool: PoolType,
        txid: TxId,
        spend: String,
    },
    /// Output has incorrect spending transaction id
    #[error("output has incorrect spending transaction id: {txid}.\noutput id: {output_id}")]
    IncorrectSpendingTransaction { output_id: OutputId, txid: TxId },
}

/// Errors associated with balance calculation
#[derive(Debug, thiserror::Error)]
pub enum BalanceError {
    /// Key error
    #[error("key error. {0}")]
    KeyError(#[from] KeyError),
    /// Conversion failed
    #[error("conversion failed. {0}")]
    ConversionFailed(#[from] crate::utils::error::ConversionError),
    /// Summation overflow
    #[error("overflow occured during summation.")]
    Overflow,
}

pub use zl_common::keys::KeyError;

#[allow(missing_docs)] // error types document themselves
#[derive(Debug, thiserror::Error)]
pub enum CalculateTransactionError<NoteRef> {
    #[error("No unified spending key found for this account. {0}")]
    NoSpendingKey(#[from] KeyError),
    #[error("Failed to load sapling paramaters. {0}")]
    SaplingParams(#[from] crate::wallet::sapling_params::SaplingParamsError),
    #[error("Failed to calculate transaction. {0}")]
    Calculation(
        zcash_client_backend::data_api::error::Error<
            WalletError,
            Infallible,
            Infallible,
            zcash_primitives::transaction::fees::zip317::FeeError,
            zcash_primitives::transaction::fees::zip317::FeeError,
            NoteRef,
        >,
    ),
    #[error("Only tex multistep transactions are supported!")]
    NonTexMultiStep,
}

/// Errors that can result from constructing send proposals.
#[derive(Debug, thiserror::Error)]
pub enum ProposeSendError {
    /// error in using trait to create spend proposal
    #[error("{0}")]
    Proposal(
        zcash_client_backend::data_api::error::Error<
            WalletError,
            WalletError,
            zcash_client_backend::data_api::wallet::input_selection::GreedyInputSelectorError,
            zcash_primitives::transaction::fees::zip317::FeeError,
            zcash_primitives::transaction::fees::zip317::FeeError,
            OutputRef,
        >,
    ),
    /// failed to construct a transaction request
    #[error("{0}")]
    TransactionRequestFailed(#[from] zcash_client_backend::zip321::Zip321Error),
}

/// Errors that can result from reserving a refund address for a counterparty.
#[derive(Debug, thiserror::Error)]
pub enum ReserveRefundAddressError {
    /// The newest reserved refund addresses make an unfunded run as long as
    /// the gap limit of transparent address discovery.
    #[error(
        "the newest {gap_limit} reserved refund addresses are unfunded. fund {unfunded_address} to reserve another"
    )]
    UnfundedRun {
        /// The gap limit of transparent address discovery.
        gap_limit: u8,
        /// The newest reserved refund address, the one whose funding ends the run.
        unfunded_address: String,
    },
    /// Key error.
    #[error("{0}")]
    Key(#[from] KeyError),
}

/// Errors that can result from funding a refund address.
#[derive(Debug, thiserror::Error)]
pub enum RefundAddressFundingError {
    /// The address is outside the reserved refund addresses of the sending account.
    #[error("{0} is outside the reserved refund addresses of the sending account")]
    Unreserved(String),
    /// Address parse error.
    #[error("address parse error. {0}")]
    AddressParseError(#[from] zcash_address::ParseError),
}

/// Errors that can result from constructing shield proposals.
#[derive(Debug, thiserror::Error)]
pub enum ProposeShieldError {
    /// error in using trait to create shielding proposal
    #[error("{0}")]
    Component(
        zcash_client_backend::data_api::error::Error<
            WalletError,
            WalletError,
            zcash_client_backend::data_api::wallet::input_selection::GreedyInputSelectorError,
            zcash_primitives::transaction::fees::zip317::FeeError,
            zcash_primitives::transaction::fees::zip317::FeeError,
            Infallible,
        >,
    ),
    /// Insufficient transparent funds to shield.
    #[error("insufficient transparent funds to shield.")]
    InsufficientFunds,
    /// Address parse error.
    #[error("address parse error. {0}")]
    AddressParseError(#[from] zcash_address::ParseError),
}
