uniffi::setup_scaffolding!();

#[macro_use]
extern crate lazy_static;
extern crate android_logger;

#[cfg(target_os = "android")]
use android_logger::{Config, FilterBuilder};

use std::any::Any;
use std::backtrace::Backtrace;
use std::cell::RefCell;
use std::num::NonZeroU32;
use std::panic::{self, PanicHookInfo, UnwindSafe};
use std::path::PathBuf;
use std::sync::Once;
use std::sync::RwLock;
use std::time::Duration;

use json::object;

use zcash_address::unified::{Container, Encoding, Ufvk};
use zcash_keys::keys::UnifiedFullViewingKey;
use zcash_protocol::consensus::{NetworkType, NetworkUpgrade, Parameters, UPGRADES_IN_ORDER};
use zip32::AccountId;

use tokio::runtime::Runtime;
use zcash_address::ZcashAddress;
use zcash_client_backend::proposal::Proposal;
use zcash_client_backend::zip321::TransactionRequest;
use zcash_keys::encoding::AddressCodec;
use zcash_protocol::memo::MemoBytes;
use zcash_protocol::value::Zatoshis;
use zcash_protocol::{PoolType, ShieldedPool};
use zcash_transparent::address::TransparentAddress;
use zingolib::config;
use zingolib::config::{
    ChainType, ClientConfig, WalletConfig, construct_indexer_uri, lib_birthday,
};
use zingolib::data;
use zingolib::data::PollOutcome;
use zingolib::data::parsed_address::parse_address_json;
use zingolib::data::proposal::{ProportionalFeeProposal, ProportionalFeeShieldProposal, total_fee};
use zingolib::data::receivers::Receivers;
use zingolib::data::receivers::transaction_request_from_receivers;
use zingolib::lightclient;
use zingolib::lightclient::LightClient;
use zingolib::lightclient::error::{LightClientError, SendError, TransmissionError};
use zingolib::netutils::{self, GrpcIndexer, Indexer, time};

/// One-shot indexer outside any session, dialled before it returns
async fn dial_indexer(uri: http::Uri) -> Result<GrpcIndexer, netutils::GetClientError> {
    netutils::indexer_channel(uri)
        .await
        .map(GrpcIndexer::over_channel)
}
use zingolib::perspective::sync_progress;
use zingolib::utils;
use zingolib::utils::conversion::txid_from_hex_encoded_str;
use zingolib::wallet;
use zingolib::wallet::WalletSettings;
use zingolib::wallet::error::{ProposeSendError, ProposeShieldError, WalletError};
use zingolib::wallet::keys;
use zingolib::wallet::keys::{AddressOwnership, unified::ReceiverSelection};
use zingolib::wallet::migration::{
    MigrationParams, MigrationPhase, RecommendedAction, parts::PartState,
};
use zingolib::{
    KeyIdInterface, PerformanceLevel, SyncConfig, SyncMode, SyncModeError,
    TransparentAddressDiscovery, transparent,
};

use zcash_protocol::consensus::BlockHeight;
use zcash_protocol::local_consensus::LocalNetwork;

const INDEXER_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// `zec_price()`: sources raced until 90 s (a Nym fetch at the README's design floor takes 30–90 s)
const PRICE_LIMITS: zingolib::netutils::HttpLimits = zingolib::netutils::HttpLimits {
    timeout: Duration::from_secs(90),
    max_headers: 1 << 14,
    max_body: 1 << 20,
};

// Bounds the pending-URI redial in attach_pending_indexer.
const PENDING_INDEXER_DIAL_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum FailureKind {
    Panic,
    Save,
    Initialization,
    Sync,
    Rescan,
    Read,
    Send,
    Shield,
    SendAfterDeshield,
    InvalidInput,
    Wallet,
    Indexer,
    MigrationConsentStale,
    MigrationCadenceFixed,
    MigrationSplit,
    Migration,
    Mixnet,
    WalletChainMismatch,
    InitServer,
    InitKey,
    InitWalletFile,
}

impl FailureKind {
    fn with(self, detail: impl Into<String>) -> ZingolibError {
        ZingolibError::Failed {
            failure: self,
            detail: detail.into(),
        }
    }
}

impl std::fmt::Display for FailureKind {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Panic => "panic",
            Self::Save => "saving wallet",
            Self::Initialization => "initializing wallet",
            Self::Sync => "sync",
            Self::Rescan => "rescan",
            Self::Read => "read",
            Self::Send => "send",
            Self::Shield => "shield",
            Self::SendAfterDeshield => "send after deshield",
            Self::InvalidInput => "invalid input",
            Self::Wallet => "wallet",
            Self::Indexer => "indexer",
            Self::MigrationConsentStale => "consent stale",
            Self::MigrationCadenceFixed => "cadence fixed",
            Self::MigrationSplit => "note splitting",
            Self::Migration => "migration",
            Self::Mixnet => "mixnet",
            Self::WalletChainMismatch => "wallet chain mismatch",
            Self::InitServer => "initializing wallet: server",
            Self::InitKey => "initializing wallet: key",
            Self::InitWalletFile => "initializing wallet: wallet file",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct NodeReject {
    pub code: i32,
    pub reason: String,
}

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum ZingolibError {
    #[error("Error: Lightclient is not initialized")]
    LightclientNotInitialized,
    #[error("Error: Lightclient lock poisoned")]
    LightclientLockPoisoned,
    #[error("Error: {failure}: {detail}")]
    Failed {
        failure: FailureKind,
        detail: String,
    },
    #[error("Error: transmission: {detail}")]
    Transmission {
        detail: String,
        reject: Option<NodeReject>,
    },
    #[error("Error: offline: no indexer configured")]
    Offline,
    #[error("Error: progress side-channel lock poisoned")]
    SideChannelPoisoned,
    #[error("Error: no migration in progress")]
    MigrationNotInProgress,
    #[error("Error: a migration is already in progress")]
    MigrationAlreadyInProgress,
}

#[cfg(test)]
fn failed_as(error: &ZingolibError, expected: FailureKind) -> bool {
    matches!(error, ZingolibError::Failed { failure, .. } if *failure == expected)
}

#[cfg(test)]
mod failure_wire_tests {
    use super::*;

    const FIRST_WIRE_INDEX: i32 = 1;

    fn every_failure_kind() -> Vec<FailureKind> {
        (FIRST_WIRE_INDEX..)
            .map_while(|index| {
                let buffer = uniffi::RustBuffer::from_vec(index.to_be_bytes().to_vec());
                <FailureKind as uniffi::Lift<UniFfiTag>>::try_lift(buffer).ok()
            })
            .collect()
    }

    #[test]
    fn the_wire_encoding_lists_the_kinds_from_the_first() {
        assert_eq!(every_failure_kind().first(), Some(&FailureKind::Panic));
    }

    #[test]
    fn every_failure_survives_the_wire_encoding() {
        for failure in every_failure_kind() {
            let lowered = <FailureKind as uniffi::Lower<UniFfiTag>>::lower(failure);
            let lifted = <FailureKind as uniffi::Lift<UniFfiTag>>::try_lift(lowered)
                .expect("a buffer this crate lowered from a FailureKind lifts back to one");
            assert_eq!(lifted, failure);
        }
    }

    #[test]
    fn with_keeps_the_failure_and_the_detail() {
        const DETAIL: &str = "the indexer closed the stream";
        for failure in every_failure_kind() {
            let ZingolibError::Failed {
                failure: kept,
                detail,
            } = failure.with(DETAIL)
            else {
                panic!("FailureKind::with builds no other variant");
            };
            assert_eq!(kept, failure);
            assert_eq!(detail, DETAIL);
        }
    }
}

/// The separator between two layers of a rendered cause chain, and the one
/// that replaces it when the layer above already closed its own sentence
/// ("Sync error.: shard tree error" reads badly). The upstream text itself is
/// never edited: `the_funnel_preserves_the_upstream_message_verbatim_in_the_variant`
/// holds the funnel to forwarding zingolib's prose unparaphrased.
const CAUSE_CHAIN_SEPARATOR: &str = ": ";
const CAUSE_CHAIN_SEPARATOR_AFTER_SENTENCE: &str = " ";

/// Renders `error` and every `source()` link that still adds information as
/// one line, so a message crossing the FFI carries the whole cause chain
/// instead of only its outermost layer. Without this, a wrapper declared
/// `#[error("Sync error.")]` crosses as exactly that and the failure it
/// wraps never reaches the report.
///
/// Walking `source()` blindly would repeat text instead. Two shapes in
/// zingolib's taxonomy already print their own cause: `#[error(transparent)]`
/// delegates `Display` to it outright, and a variant that interpolates it
/// (`#[error("wallet error. {0}")]`) has embedded it. Both leave the cause's
/// rendering inside what we have, at the tail or before other text, so a link
/// is appended only when the text so far does not already hold it. The walk
/// continues either way:
/// a skipped layer's own source still belongs on the line.
fn chain_text(error: &(dyn std::error::Error + 'static)) -> String {
    let mut text = error.to_string();
    let mut link = error.source();
    while let Some(cause) = link {
        let cause_text = cause.to_string();
        if !text.contains(&cause_text) {
            text.push_str(if text.ends_with(['.', '!', '?', ':']) {
                CAUSE_CHAIN_SEPARATOR_AFTER_SENTENCE
            } else {
                CAUSE_CHAIN_SEPARATOR
            });
            text.push_str(&cause_text);
        }
        link = cause.source();
    }
    text
}

/// A failure to open wallet bytes: a chain mismatch keeps its own variant.
/// `LightClientError::FileError` holds its `io::Error` without naming it as
/// the source, and an `io::Error`'s `source()` skips the error it wraps, so
/// every `io::Error` on the way is opened directly.
fn open_error(error: &LightClientError) -> ZingolibError {
    let file_io = match error {
        LightClientError::FileError(io) => Some(io),
        _ => None,
    };
    let chain = std::iter::successors(Some(error as &(dyn std::error::Error + 'static)), |cause| {
        cause.source()
    });
    let mismatch = file_io
        .into_iter()
        .chain(chain.filter_map(|cause| cause.downcast_ref::<std::io::Error>()))
        .filter_map(std::io::Error::get_ref)
        .any(|inner| inner.is::<zingolib::wallet::disk::ChainMismatch>());
    if mismatch {
        FailureKind::WalletChainMismatch.with(chain_text(error))
    } else {
        load_error(error)
    }
}

/// A failure to load a wallet, named by what the user can change about it,
/// the same for all four entry points. A server that does not answer is not
/// here: `client_or_pending` carries on without it.
fn load_error(error: &LightClientError) -> ZingolibError {
    use zingolib::wallet::error::KeyError;
    let text = chain_text(error);
    match error {
        LightClientError::FileError(_) => FailureKind::InitWalletFile.with(text),
        LightClientError::ClientError(
            netutils::GetClientError::InvalidScheme | netutils::GetClientError::InvalidAuthority,
        ) => FailureKind::InitServer.with(text),
        LightClientError::WalletError(
            WalletError::MnemonicError(_)
            | WalletError::KeyError(
                KeyError::InvalidMnemonicPhrase(_)
                | KeyError::KeyParseError(_)
                | KeyError::KeyDecodingError
                | KeyError::NetworkMismatch
                | KeyError::InvalidFormat,
            ),
        ) => FailureKind::InitKey.with(text),
        _ => FailureKind::Initialization.with(text),
    }
}

fn chained<E: std::error::Error + 'static>(
    failure: FailureKind,
) -> impl FnOnce(E) -> ZingolibError {
    move |error| failure.with(chain_text(&error))
}

fn in_context<E: std::error::Error + 'static>(
    failure: FailureKind,
    context: impl std::fmt::Display,
) -> impl FnOnce(E) -> ZingolibError {
    move |error| failure.with(format!("{context}: {}", chain_text(&error)))
}

#[uniffi::export]
impl ZingolibError {
    fn text(&self) -> String {
        self.to_string()
    }
}

/// The one pure funnel from zingolib's error taxonomy to the FFI's typed
/// variants. Exhaustive at every level on purpose: a new zingolib variant
/// fails compilation here instead of degrading to prose in the data channel.
fn ffi_error(e: LightClientError) -> ZingolibError {
    use zingolib::lightclient::error::MigrationError;
    let detail = chain_text(&e);
    match e {
        LightClientError::SyncLaunchError
        | LightClientError::SyncNotRunning
        | LightClientError::SyncError(_)
        | LightClientError::SyncModeError(_) => FailureKind::Sync.with(detail),
        LightClientError::SyncPanicked(panic_message) => FailureKind::Panic.with(panic_message),
        LightClientError::SendError(inner) => match inner {
            SendError::ProposeShieldError(_) | SendError::CalculateShieldError(_) => {
                FailureKind::Shield.with(detail)
            }
            SendError::OpReturn(WalletError::ParseError(_))
            | SendError::OpReturn(WalletError::OpReturnRecipientNotTransparent) => {
                FailureKind::InvalidInput.with(detail)
            }
            SendError::ProposeSendError(_)
            | SendError::CalculateSendError(_)
            | SendError::RetargetError(_)
            | SendError::NoStoredProposal
            | SendError::OpReturn(_)
            | SendError::OpReturnNotCalculable
            | SendError::OpReturnSourceAddressStale => FailureKind::Send.with(detail),
            SendError::Unroutable(_) => ZingolibError::Transmission {
                detail,
                reject: None,
            },
            SendError::TransmissionError(transmission) => match transmission {
                TransmissionError::TransmissionFailed { reject, .. } => {
                    ZingolibError::Transmission {
                        detail,
                        reject: reject.map(|reject| NodeReject {
                            code: reject.code,
                            reason: reject.message,
                        }),
                    }
                }
                TransmissionError::IncorrectTransactionStatus(_) => {
                    FailureKind::Wallet.with(detail)
                }
                TransmissionError::IncorrectTxidFromServer(..) => FailureKind::Indexer.with(detail),
            },
            SendError::OpReturnAfterDeshield { .. } | SendError::OpReturnResumePending { .. } => {
                FailureKind::SendAfterDeshield.with(detail)
            }
        },
        LightClientError::ClientError(_) | LightClientError::IndexerError(_) => {
            FailureKind::Indexer.with(detail)
        }
        LightClientError::FileError(_) => FailureKind::Save.with(detail),
        LightClientError::WalletError(_) => FailureKind::Wallet.with(detail),
        LightClientError::Offline => ZingolibError::Offline,
        LightClientError::PriceError(_)
        | LightClientError::HttpError(_)
        | LightClientError::JsonCallError(_) => FailureKind::Read.with(detail),
        LightClientError::MigrationError(inner) => match inner {
            MigrationError::NoMigration => ZingolibError::MigrationNotInProgress,
            MigrationError::AlreadyInProgress => ZingolibError::MigrationAlreadyInProgress,
            MigrationError::ConsentStale => FailureKind::MigrationConsentStale.with(detail),
            MigrationError::CadenceFixed => FailureKind::MigrationCadenceFixed.with(detail),
            MigrationError::ScheduledMigrationExists => ZingolibError::MigrationAlreadyInProgress,
            MigrationError::PreSignedUnavailable
            | MigrationError::NoteSplittingRequired
            | MigrationError::DifferentAccount
            | MigrationError::IronwoodEraTooYoung { .. } => FailureKind::Migration.with(detail),
            MigrationError::SplitDidNotConverge(_)
            | MigrationError::SplitTransactionFailed(_)
            | MigrationError::SplitConfirmationTimeout => FailureKind::MigrationSplit.with(detail),
        },
    }
}

pub fn with_panic_guard<T, F>(f: F) -> Result<T, ZingolibError>
where
    F: FnOnce() -> Result<T, ZingolibError> + UnwindSafe,
{
    install_panic_hook_once();
    match panic::catch_unwind(f) {
        Ok(res) => res,
        Err(payload) => Err(FailureKind::Panic.with(format_panic_text(payload))),
    }
}

#[derive(Clone)]
struct PanicReport {
    msg: String,
    file: Option<String>,
    line: Option<u32>,
    col: Option<u32>,
    backtrace: Option<String>,
}

impl PanicReport {
    const EMPTY: PanicReport = PanicReport {
        msg: String::new(),
        file: None,
        line: None,
        col: None,
        backtrace: None,
    };
}

impl Default for PanicReport {
    fn default() -> Self {
        PanicReport::EMPTY
    }
}

thread_local! {
    static LAST_PANIC: RefCell<PanicReport> = const { RefCell::new(PanicReport::EMPTY) };
}

fn set_last_panic(report: PanicReport) {
    LAST_PANIC.with(|last| *last.borrow_mut() = report);
}

fn take_last_panic() -> PanicReport {
    LAST_PANIC.with(|last| std::mem::take(&mut *last.borrow_mut()))
}

fn location_text(info: &PanicHookInfo<'_>) -> String {
    info.location().map_or_else(
        || "an unknown location".to_string(),
        |location| {
            format!(
                "{}:{}:{}",
                location.file(),
                location.line(),
                location.column()
            )
        },
    )
}

static PANIC_HOOK_ONCE: Once = Once::new();

/// - Replaces the process-wide panic hook once.
/// - The hook writes each panic's message, location and backtrace to the `log` sink and to stderr.
/// - The hook stores the report for the panicking thread alone.
fn install_panic_hook_once() {
    PANIC_HOOK_ONCE.call_once(|| {
        panic::set_hook(Box::new(|info: &PanicHookInfo<'_>| {
            let payload = data::panic_text(info.payload());
            let location = location_text(info);
            let (file, line, col) = info
                .location()
                .map(|l| (Some(l.file().to_string()), Some(l.line()), Some(l.column())))
                .unwrap_or((None, None, None));
            let bt = Backtrace::force_capture().to_string();

            let report_text = format!("panic at {location}: {payload}\n{}", clean_backtrace(&bt));
            log::error!("{report_text}");
            eprintln!("{report_text}");

            set_last_panic(PanicReport {
                msg: payload,
                file,
                line,
                col,
                backtrace: Some(bt),
            });
        }));
    });
}

fn clean_backtrace(bt_raw: &str) -> String {
    const DROP: &[&str] = &["<unknown>"];

    let mut out = String::new();

    for line in bt_raw.lines() {
        let l = line.trim();
        if l.is_empty() {
            continue;
        }
        if DROP.iter().any(|d| l.contains(d)) {
            continue;
        }

        out.push_str(line);
        out.push('\n');
    }

    out
}

fn format_panic_text(payload: Box<dyn Any + Send>) -> String {
    let rpt = take_last_panic();
    let fallback = data::panic_text(payload.as_ref());

    let mut out = String::new();

    if let (Some(f), Some(l), Some(c)) = (rpt.file.as_ref(), rpt.line, rpt.col) {
        out.push_str(&format!("{f}:{l}:{c}: "));
    }
    if !rpt.msg.is_empty() {
        out.push_str(&rpt.msg);
    } else {
        out.push_str(&fallback);
    }

    if let Some(bt) = rpt.backtrace {
        let cleaned = clean_backtrace(&bt);
        if !cleaned.is_empty() {
            out.push_str("\nBacktrace:\n");
            out.push_str(&cleaned);
        }
    }

    out
}

// We'll use a RwLock to store a global lightclient instance,
// so we don't have to keep creating it. We need to store it here, in rust
// because we can't return such a complex structure back to JS
static LIGHTCLIENT: RwLock<Option<LightClient>> = RwLock::new(None);

// Live progress of the in-flight immediate Orchard->Ironwood drain, held in a
// side channel *outside* the LIGHTCLIENT lock. `drain_orchard_to_ironwood`
// holds LIGHTCLIENT.write() for its whole `block_on`, so a `drain_status` poll
// that read the lightclient would deadlock behind it. Instead the drain stashes
// a cloned `ImmediateMigrationProgressHandle` (an independent
// Arc<Mutex<Option<ImmediateMigrationStatus>>>) here; the poller reads only
// this global and never contends for the drain's wallet/lightclient lock.
// `None` between drains.
static DRAIN_PROGRESS: RwLock<
    Option<zingolib::lightclient::migrate::ImmediateMigrationProgressHandle>,
> = RwLock::new(None);

static PENDING_INDEXER_URI: RwLock<Option<http::Uri>> = RwLock::new(None);

lazy_static! {
    pub static ref RT: Runtime = tokio::runtime::Runtime::new().unwrap();
}

fn with_lightclient_write<F, R>(f: F) -> R
where
    F: FnOnce(&mut Option<LightClient>) -> R,
{
    let mut guard = match LIGHTCLIENT.write() {
        Ok(g) => g,
        Err(poisoned) => {
            log::warn!("LIGHTCLIENT RwLock poisoned; recovering and clearing poison");
            let g = poisoned.into_inner();
            LIGHTCLIENT.clear_poison();
            g
        }
    };
    f(&mut guard)
}

/// Ends the outgoing client's sync session before the client is dropped.
///
/// Dropping a `LightClient` does not end its sync engine: the engine runs as a
/// detached task on `RT` with its own handles on the wallet. Under continuous
/// sync it never ends on its own, so every client this slot replaced would keep
/// scanning, against the server it was opened with. Setting the mode is enough:
/// the engine reads it on its next batch and winds itself down.
fn retire_client(slot: &Option<LightClient>) {
    if let Some(outgoing) = slot {
        // `SyncNotRunning` is the ordinary case: a client that never synced,
        // or one whose engine has already ended.
        let _ = outgoing.stop_sync();
    }
}

fn reset_lightclient() {
    with_lightclient_write(|slot| {
        retire_client(slot);
        *slot = None;
    });
    if let Ok(mut pending) = PENDING_INDEXER_URI.write() {
        *pending = None;
    }
}

fn store_client(lightclient: LightClient) -> Result<(), ZingolibError> {
    with_lightclient_write(|slot| {
        retire_client(slot);
        *slot = Some(lightclient);
    });
    Ok(())
}

/// Runs `f` against the initialized global lightclient, under the panic
/// guard, with the two infrastructure failures mapped to their typed
/// variants: a poisoned lock is `LightclientLockPoisoned` (unlike
/// `with_lightclient_write`, which recovers), and an absent client is
/// `LightclientNotInitialized`.
fn with_initialized_lightclient<T, F>(f: F) -> Result<T, ZingolibError>
where
    F: FnOnce(&mut LightClient) -> Result<T, ZingolibError> + UnwindSafe,
{
    with_panic_guard(|| {
        let mut guard = LIGHTCLIENT
            .write()
            .map_err(|_| ZingolibError::LightclientLockPoisoned)?;
        match &mut *guard {
            Some(lightclient) => f(lightclient),
            None => Err(ZingolibError::LightclientNotInitialized),
        }
    })
}

/// Read-lock sibling of [`with_initialized_lightclient`], for functions that
/// must not block behind a long-held write lock (planning and status reads).
fn with_initialized_lightclient_read<T, F>(f: F) -> Result<T, ZingolibError>
where
    F: FnOnce(&LightClient) -> Result<T, ZingolibError> + UnwindSafe,
{
    with_panic_guard(|| {
        let guard = LIGHTCLIENT
            .read()
            .map_err(|_| ZingolibError::LightclientLockPoisoned)?;
        match &*guard {
            Some(lightclient) => f(lightclient),
            None => Err(ZingolibError::LightclientNotInitialized),
        }
    })
}

trait Report {
    fn report(self) -> Result<String, ZingolibError>;
}

macro_rules! wallet_access {
    ($name:ident, $reported:ident, $reported_with:ident, $locked:ident, $lock:ident, $($borrow:tt)+) => {
        wallet_access!($name, $reported, $locked, $lock, $($borrow)+);

        fn $reported_with<State: Report>(
            input: String,
            state: impl FnOnce($($borrow)+ wallet::LightWallet, &str) -> State + UnwindSafe,
        ) -> Result<String, ZingolibError> {
            $reported(move |wallet| state(wallet, &input))
        }
    };
    ($name:ident, $reported:ident, $locked:ident, $lock:ident, $($borrow:tt)+) => {
        /// - Takes the lightclient lock.
        /// - Blocks the calling thread on the runtime until it holds the wallet lock.
        fn $name<T>(
            operation: impl FnOnce($($borrow)+ wallet::LightWallet) -> T + UnwindSafe,
        ) -> Result<T, ZingolibError> {
            $locked(|lightclient| {
                Ok(operation($($borrow)+ *RT.block_on(lightclient.wallet().$lock())))
            })
        }

        fn $reported<State: Report>(
            state: impl FnOnce($($borrow)+ wallet::LightWallet) -> State + UnwindSafe,
        ) -> Result<String, ZingolibError> {
            $name(state)?.report()
        }
    };
}

macro_rules! wallet_report {
    (pub fn $export:ident($($input:ident: String)?) => $access:ident($state:path)) => {
        #[uniffi::export]
        pub fn $export($($input: String)?) -> Result<String, ZingolibError> {
            $access($($input,)? $state)
        }
    };
}

wallet_access!(
    with_wallet,
    report_wallet,
    with_initialized_lightclient_read,
    read,
    &
);
wallet_access!(
    with_wallet_mut,
    report_wallet_mut,
    report_wallet_mut_with,
    with_initialized_lightclient,
    write,
    &mut
);

#[cfg(test)]
mod lock_discipline_tests;
#[cfg(test)]
mod panic_hook_tests;
mod private_migration_drivers;

/// Parses the schedule suffix of a `regtest:<schedule>` chain hint into
/// activation heights.
///
/// The format is the harness convention (`regtest-launcher`, and the shape
/// of `REGTEST_FIXTURE_HEIGHTS_CLI_STRING`): comma-separated `key=height`
/// entries applied left to right over the bare-"regtest" default schedule,
/// where `height` is a block height or `off`, and `all` sets every upgrade
/// through NU6.3 at once. Unknown keys, malformed heights and a schedule out
/// of activation order (an upgrade below an earlier one, or above one that is
/// `off`) are errors, never silently dropped — a wrong schedule fails loudly
/// here instead of as a consensus-branch-id rejection at broadcast.
fn parse_regtest_activation_heights(spec: &str) -> Result<LocalNetwork, String> {
    const THROUGH_NU6_3: [NetworkUpgrade; 10] = [
        NetworkUpgrade::Overwinter,
        NetworkUpgrade::Sapling,
        NetworkUpgrade::Blossom,
        NetworkUpgrade::Heartwood,
        NetworkUpgrade::Canopy,
        NetworkUpgrade::Nu5,
        NetworkUpgrade::Nu6,
        NetworkUpgrade::Nu6_1,
        NetworkUpgrade::Nu6_2,
        NetworkUpgrade::Nu6_3,
    ];
    let mut schedule: Vec<(NetworkUpgrade, Option<BlockHeight>)> = UPGRADES_IN_ORDER
        .iter()
        .map(|&upgrade| {
            (
                upgrade,
                ChainType::DEFAULT_REGTEST_NETWORK.activation_height(upgrade),
            )
        })
        .collect();

    for entry in spec.split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let (key, value) = entry
            .split_once('=')
            .ok_or_else(|| format!("expected key=height, got \"{entry}\""))?;
        let height = match value.trim() {
            "off" => None,
            v => Some(BlockHeight::from_u32(v.parse::<u32>().map_err(|_| {
                format!("invalid height \"{v}\" for \"{}\"", key.trim())
            })?)),
        };
        let named: &[NetworkUpgrade] = match key.trim() {
            "all" => &THROUGH_NU6_3,
            "overwinter" => &[NetworkUpgrade::Overwinter],
            "sapling" => &[NetworkUpgrade::Sapling],
            "blossom" => &[NetworkUpgrade::Blossom],
            "heartwood" => &[NetworkUpgrade::Heartwood],
            "canopy" => &[NetworkUpgrade::Canopy],
            "nu5" => &[NetworkUpgrade::Nu5],
            "nu6" => &[NetworkUpgrade::Nu6],
            "nu6_1" => &[NetworkUpgrade::Nu6_1],
            "nu6_2" => &[NetworkUpgrade::Nu6_2],
            "nu6_3" => &[NetworkUpgrade::Nu6_3],
            "nu7" => &[NetworkUpgrade::Nu7],
            "nu8" => &[NetworkUpgrade::Nu8],
            other => return Err(format!("unknown network upgrade \"{other}\"")),
        };
        for (upgrade, scheduled) in &mut schedule {
            if named.contains(upgrade) {
                *scheduled = height;
            }
        }
    }

    // one step per scheduled upgrade (a step also activates every earlier upgrade still off,
    // so an upgrade scheduled above an `off` one is refused here)
    let mut steps = Vec::new();
    let mut first_off: Option<NetworkUpgrade> = None;
    for (upgrade, scheduled) in schedule {
        let Some(height) = scheduled else {
            first_off = first_off.or(Some(upgrade));
            continue;
        };
        if let Some(off) = first_off {
            return Err(format!(
                "{upgrade} is scheduled, but the earlier upgrade {off} is off"
            ));
        }
        steps.push((upgrade, height));
    }

    LocalNetwork::new(&steps).map_err(|error| error.to_string())
}

#[derive(Clone, uniffi::Record)]
pub struct SyncSettings {
    pub performance_level: String,
    pub min_confirmations: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum IndexerChoice {
    Offline,
    Default,
    Named { uri: String },
}

fn indexer_choice(choice: IndexerChoice) -> Result<config::IndexerChoice, ZingolibError> {
    Ok(match choice {
        IndexerChoice::Offline => config::IndexerChoice::Offline,
        IndexerChoice::Default => config::IndexerChoice::Default,
        IndexerChoice::Named { uri } => config::IndexerChoice::Named(
            construct_indexer_uri(uri)
                .map_err(in_context(FailureKind::InvalidInput, "invalid server uri"))?,
        ),
    })
}

#[derive(Clone, uniffi::Record)]
pub struct IndexerConnection {
    pub indexer: IndexerChoice,
    pub chain_hint: String,
    pub sync: SyncSettings,
    /// App-private directory for the Nym client's snapshot of the network
    /// (nodes and exits). It holds no key. `None` starts the Nym client cold
    /// every session.
    pub nym_cache_dir: Option<String>,
}

#[cfg(test)]
pub(crate) fn test_connection(
    server_uri: &str,
    chain_hint: &str,
    performance_level: &str,
) -> IndexerConnection {
    let indexer = if server_uri.is_empty() {
        IndexerChoice::Offline
    } else {
        IndexerChoice::Named {
            uri: server_uri.to_string(),
        }
    };
    IndexerConnection {
        indexer,
        chain_hint: chain_hint.to_string(),
        sync: SyncSettings {
            performance_level: performance_level.to_string(),
            min_confirmations: 1,
        },
        nym_cache_dir: None,
    }
}

const PERFORMANCE_LEVELS: [(PerformanceLevel, &str); 4] = [
    (PerformanceLevel::Low, "Low"),
    (PerformanceLevel::Medium, "Medium"),
    (PerformanceLevel::High, "High"),
    (PerformanceLevel::Maximum, "Maximum"),
];

fn performance_level_name(level: PerformanceLevel) -> Result<&'static str, ZingolibError> {
    PERFORMANCE_LEVELS
        .iter()
        .find(|(listed, _)| *listed == level)
        .map(|(_, name)| *name)
        .ok_or_else(|| FailureKind::Wallet.with(format!("performance level {level:?} has no name")))
}

fn performance_level(name: &str) -> Option<PerformanceLevel> {
    PERFORMANCE_LEVELS
        .iter()
        .find(|(_, listed)| *listed == name)
        .map(|(level, _)| *level)
}

#[cfg(test)]
mod performance_level_tests {
    use super::*;

    #[test]
    fn every_listed_level_round_trips_through_its_name() {
        for (level, name) in PERFORMANCE_LEVELS {
            assert_eq!(performance_level_name(level).unwrap(), name);
            assert_eq!(performance_level(name), Some(level));
        }
    }

    #[test]
    fn a_name_outside_the_table_is_rejected() {
        assert_eq!(performance_level("Ultra"), None);
    }
}

struct ConnectionParams {
    chain_type: ChainType,
    wallet_settings: WalletSettings,
    lightwalletd_uri: Option<http::Uri>,
    nym_cache_dir: Option<PathBuf>,
}

fn chain_type_from_hint(hint: &str) -> Result<ChainType, ZingolibError> {
    Ok(match hint {
        "main" => ChainType::Mainnet,
        "test" => ChainType::Testnet,
        "regtest" => ChainType::DEFAULT_REGTEST,
        hint => match hint.strip_prefix("regtest:") {
            // A regtest chain has no universal schedule: the node that was
            // launched is the only authority on its activation heights
            // (infrastructure ADR 0003), so the harness that launched it
            // passes the schedule through the hint. Bare "regtest" keeps
            // the historical all-at-height-1 default.
            Some(schedule) => {
                ChainType::Regtest(parse_regtest_activation_heights(schedule).map_err(|e| {
                    FailureKind::Initialization
                        .with(format!("Invalid regtest activation heights: {e}"))
                })?)
            }
            None => return Err(FailureKind::Initialization.with("Not a valid chain hint!")),
        },
    })
}

fn build_connection_params(
    connection: IndexerConnection,
) -> Result<ConnectionParams, ZingolibError> {
    let chain_type = chain_type_from_hint(&connection.chain_hint)?;

    // Offline → no Indexer is dialed; the client starts offline
    // (zingolib/0001), and `require_indexer()` gates sync/send with
    // `Offline`. Default resolves to the chain's Default Indexer, and a chain
    // without one (regtest) is a typed InitServer failure (zingolib/0063).
    let lightwalletd_uri = match connection.indexer {
        IndexerChoice::Offline => None,
        IndexerChoice::Default => {
            Some(config::default_indexer_for(&chain_type).ok_or_else(|| {
                FailureKind::InitServer
                    .with(config::NoDefaultIndexer { chain: chain_type }.to_string())
            })?)
        }
        IndexerChoice::Named { uri } => Some(construct_indexer_uri(uri).map_err(|e| {
            FailureKind::InitServer.with(format!("Invalid lightwalletd uri: {}", chain_text(&e)))
        })?),
    };
    let level = performance_level(&connection.sync.performance_level)
        .ok_or_else(|| FailureKind::Initialization.with("Not a valid performance level!"))?;
    let wallet_settings = WalletSettings {
        sync_config: SyncConfig {
            transparent_address_discovery: TransparentAddressDiscovery::default(),
            performance_level: level,
            shutdown_on_completion: false,
        },
        min_confirmations: NonZeroU32::try_from(connection.sync.min_confirmations).map_err(
            |_| FailureKind::Initialization.with("min_confirmations must be greater than 0"),
        )?,
    };

    Ok(ConnectionParams {
        chain_type,
        wallet_settings,
        lightwalletd_uri,
        nym_cache_dir: connection.nym_cache_dir.map(PathBuf::from),
    })
}

fn build_client_config(
    params: &ConnectionParams,
    wallet_config: WalletConfig,
) -> Result<ClientConfig, ZingolibError> {
    // Transmissions and price leave through Nym exits, never a fallback (ADR 0011)
    let nym = zingolib::netutils::NymConfig {
        cache: params.nym_cache_dir.clone(),
        request_timing: zingolib::netutils::RequestTiming::Hidden,
    };
    let builder = ClientConfig::builder()
        .set_chain_type(params.chain_type)
        .set_nym(nym)
        .set_wallet_dir(PathBuf::new())
        .set_wallet_config(wallet_config);
    // Offline (no uri) → leave the client Indexerless. Only configure the
    // Indexer when a real server was selected. Mirrors zingolib-cli.
    let builder = match params.lightwalletd_uri.clone() {
        Some(uri) => builder.set_indexer_uri(uri),
        None => builder,
    };
    builder
        .build()
        .map_err(chained(FailureKind::Initialization))
}

/// Builds the client, and when the server does not answer, builds it without
/// one and leaves the URI pending for `run_sync` to dial again: a server that
/// is down never stops a wallet from loading.
fn client_or_pending(
    mut params: ConnectionParams,
    wallet_config: WalletConfig,
    build: impl Fn(ClientConfig) -> Result<LightClient, LightClientError>,
    failed: fn(&LightClientError) -> ZingolibError,
) -> Result<(LightClient, ConnectionParams), ZingolibError> {
    let config = build_client_config(&params, wallet_config.clone())?;
    match build(config) {
        Ok(lightclient) => Ok((lightclient, params)),
        Err(LightClientError::ClientError(netutils::GetClientError::Transport(_))) => {
            let pending_uri = params.lightwalletd_uri.take();
            let config = build_client_config(&params, wallet_config)?;
            let lightclient = build(config).map_err(|error| failed(&error))?;
            leave_pending(pending_uri);
            Ok((lightclient, params))
        }
        Err(error) => Err(failed(&error)),
    }
}

fn leave_pending(uri: Option<http::Uri>) {
    if let Ok(mut pending) = PENDING_INDEXER_URI.write() {
        *pending = uri;
    }
}

/// The shared spine of the wallet-init FFI functions: tear down any live
/// client, resolve the connection parameters, build the wallet the caller
/// describes, store the new client, and report through `finish` (the seed
/// or the UFVK). Each `init_*` entry point supplies only its
/// `WalletConfig` and its report.
fn init_lightclient(
    connection: IndexerConnection,
    make_wallet_config: impl FnOnce(&mut ConnectionParams) -> Result<WalletConfig, ZingolibError>
    + UnwindSafe,
    finish: fn() -> Result<String, ZingolibError>,
) -> Result<String, ZingolibError> {
    with_panic_guard(|| {
        reset_lightclient();
        let mut params = build_connection_params(connection)?;
        let wallet_config = make_wallet_config(&mut params)?;
        let (lightclient, _) = client_or_pending(
            params,
            wallet_config,
            |config| RT.block_on(LightClient::new(config, false)),
            load_error,
        )?;
        let _ = store_client(lightclient);

        finish()
    })
}

#[uniffi::export]
pub fn init_logging() -> Result<String, ZingolibError> {
    with_panic_guard(|| {
        // this is only for Android
        #[cfg(target_os = "android")]
        android_logger::init_once(
            Config::default()
                .with_max_level(log::LevelFilter::Trace)
                .with_filter(
                    FilterBuilder::new()
                        .parse("debug,hello::crate=zingolib")
                        .build(),
                ),
        );
        Ok("OK".to_string())
    })
}

/// The server's chain tip, or nothing when the server does not answer it.
fn chain_tip(uri: http::Uri) -> Result<Option<u32>, ZingolibError> {
    RT.block_on(async move {
        let mut indexer = match dial_indexer(uri).await {
            Ok(indexer) => indexer,
            Err(netutils::GetClientError::Transport(_)) => return Ok(None),
            Err(error) => return Err(load_error(&LightClientError::ClientError(error))),
        };
        Ok(indexer
            .get_latest_block(INDEXER_REQUEST_TIMEOUT)
            .await
            .ok()
            .map(|block| block.height as u32))
    })
}

#[uniffi::export]
pub fn init_new(connection: IndexerConnection, birthday: u32) -> Result<String, ZingolibError> {
    init_lightclient(
        connection,
        |params| {
            // Online: ask the Indexer for the chain tip. Offline
            // (Indexerless), or with a server that does not answer: fall back
            // to zingolib's Library Birthday — a per-chain height already
            // mined when the linked zingolib release was cut, hence always a
            // safe floor for a newly-generated seed (see zingolib/0007). A
            // caller-supplied `birthday > 0` still wins as an explicit
            // override. Mirrors zingolib-cli's offline new-wallet path.
            let tip = match params.lightwalletd_uri.clone() {
                Some(uri) => chain_tip(uri)?,
                None => None,
            };
            let chain_height = match tip {
                Some(height) => height,
                None => {
                    // One failed dial is enough: the client skips its own.
                    leave_pending(params.lightwalletd_uri.take());
                    if birthday > 0 {
                        birthday
                    } else {
                        lib_birthday(params.chain_type)
                    }
                }
            };
            Ok(WalletConfig::NewSeed {
                no_of_accounts: NonZeroU32::try_from(1).expect("hard-coded integer"),
                chain_height,
                wallet_settings: params.wallet_settings.clone(),
            })
        },
        get_seed,
    )
}

// TODO: change `seed` to `seed_phrase` or `mnemonic_phrase`
#[uniffi::export]
pub fn init_from_seed(
    seed: String,
    birthday: u32,
    connection: IndexerConnection,
) -> Result<String, ZingolibError> {
    init_lightclient(
        connection,
        move |params| {
            Ok(WalletConfig::MnemonicPhrase {
                mnemonic_phrase: seed,
                no_of_accounts: NonZeroU32::try_from(1).expect("hard-coded integer"),
                birthday,
                wallet_settings: params.wallet_settings.clone(),
            })
        },
        get_seed,
    )
}

#[uniffi::export]
pub fn init_from_ufvk(
    ufvk: String,
    birthday: u32,
    connection: IndexerConnection,
) -> Result<String, ZingolibError> {
    init_lightclient(
        connection,
        move |params| {
            Ok(WalletConfig::Ufvk {
                ufvk,
                birthday,
                wallet_settings: params.wallet_settings.clone(),
            })
        },
        get_ufvk,
    )
}

#[uniffi::export]
pub fn init_from_bytes(
    wallet_bytes: Vec<u8>,
    connection: IndexerConnection,
) -> Result<String, ZingolibError> {
    with_panic_guard(|| {
        reset_lightclient();

        // Offline has no server, so the caller-supplied `chain_hint` is
        // meaningless, and the wallet stores its own chain: open under the
        // header's, whatever residual value settings hold. Online we honor
        // the hint strictly: a chain that disagrees with the selected server
        // is a genuine mismatch and must error.
        let chain_hint = if connection.indexer == IndexerChoice::Offline {
            let chain = wallet::LightWallet::read_chain(&wallet_bytes)
                .map_err(|io| open_error(&LightClientError::FileError(io)))?;
            chain_name_short(chain).to_string()
        } else {
            connection.chain_hint.clone()
        };
        let params = build_connection_params(IndexerConnection {
            chain_hint,
            ..connection
        })?;

        // `LightClient::from_bytes` deserializes the wallet straight from memory.
        // The native layer (Kotlin/Swift) owns all wallet persistence and ships
        // the bytes across the FFI; nothing here touches the filesystem. It reads
        // (and chain-validates) the wallet BEFORE building the indexer, so a chain
        // mismatch fails before any network is dialed.
        //
        // (This whole path replaced the previous staging-to-`std::env::temp_dir()`
        // workaround that satisfied v5's `WalletConfig::Read` variant, which failed
        // with `Permission denied (os error 13)` on Android where `TMPDIR` is unset
        // and the app UID cannot write to `/tmp`.)
        let (lightclient, params) = client_or_pending(
            params,
            WalletConfig::Read,
            |config| RT.block_on(LightClient::from_bytes(wallet_bytes.clone(), config)),
            open_error,
        )?;

        // Override the wallet's settings with the caller-supplied ones, since the
        // serialized wallet carries whatever settings it was last saved with.
        let has_seed = RT.block_on(async {
            let mut wallet = lightclient.wallet().write().await;
            wallet.wallet_settings = params.wallet_settings.clone();
            wallet.mnemonic_phrase().is_some()
        });

        let _ = store_client(lightclient);

        if has_seed { get_seed() } else { get_ufvk() }
    })
}

/// Maps a wallet-save result onto the FFI channels structurally: bytes are
/// the wallet export, an absent buffer means no save was needed and crosses
/// as null, and failure travels on the error channel. No shape of success
/// can resemble failure, so no boundary ever classifies content
/// (zingolabs/zingo-mobile#1151; audit Issue Q).
fn map_wallet_save(
    save_result: std::io::Result<Option<Vec<u8>>>,
) -> Result<Option<Vec<u8>>, ZingolibError> {
    save_result.map_err(chained(FailureKind::Save))
}

#[uniffi::export]
pub fn save_wallet_bytes() -> Result<Option<Vec<u8>>, ZingolibError> {
    map_wallet_save(with_wallet_mut(wallet::LightWallet::save)?)
}

/// The classification seam contract (#1229): the app routes send failures
/// by our own error variants' display prefixes, so each zingolib failure
/// must land in the variant whose routing verdict it deserves.
#[cfg(test)]
mod ffi_error_routing_tests {
    use super::*;

    #[test]
    fn a_refused_vault_address_is_invalid_input_not_a_send_failure() {
        let malformed = match ZcashAddress::try_from_encoded("not an address") {
            Err(parse_error) => parse_error,
            Ok(_) => unreachable!("the string holds no address encoding"),
        };
        for inner in [
            WalletError::ParseError(malformed),
            WalletError::OpReturnRecipientNotTransparent,
        ] {
            let mapped = ffi_error(LightClientError::SendError(SendError::OpReturn(inner)));
            assert!(
                failed_as(&mapped, FailureKind::InvalidInput),
                "a refused vault address is the caller's input, which the app never retries: {mapped:?}"
            );
            assert!(mapped.to_string().starts_with("Error: invalid input:"));
        }
    }
}

/// The cause-chain contract: a failure crossing the FFI carries every layer
/// that still says something, because the layer a user can report is the only
/// one we ever get. zingolabs/zingo-mobile#1424 arrived as "shard tree error"
/// and nothing else — no pool, no tree address — because the boundary
/// rendered only the outermost layer.
#[cfg(test)]
mod cause_chain_tests {
    use super::*;

    #[derive(Debug, thiserror::Error)]
    #[error("the leaf failed")]
    struct Leaf;

    #[test]
    fn a_save_failure_keeps_the_cause_its_wrapper_does_not_print() {
        let wrapped = std::io::Error::other(LightClientError::WalletError(
            zingolib::wallet::error::WalletError::MnemonicNotFound,
        ));
        let text = map_wallet_save(Err(wrapped))
            .expect_err("a failed save is an error")
            .to_string();
        assert!(
            text.contains("Mnemonic not found"),
            "the cause must survive the crossing: {text}"
        );
    }

    #[test]
    fn a_wallet_read_for_another_chain_opens_as_a_chain_mismatch() {
        let mismatch = LightClientError::FileError(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            zingolib::wallet::disk::ChainMismatch {
                saved: "mainnet".to_string(),
                expected: "testnet".to_string(),
            },
        ));
        let error = open_error(&mismatch);
        assert!(
            matches!(&error, ZingolibError::Failed { failure: FailureKind::WalletChainMismatch, detail: text }
                if text.contains("wallet chain name mainnet doesn't match expected testnet")),
            "{error:?}"
        );

        let other = LightClientError::FileError(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid account id",
        ));
        assert!(failed_as(&open_error(&other), FailureKind::InitWalletFile));
    }

    #[test]
    fn read_wallet_chain_names_the_chain_of_the_header() {
        let mut bytes = 41u64.to_le_bytes().to_vec();
        bytes.push(0);
        assert_eq!(read_wallet_chain(bytes).unwrap(), "main");

        let mut bytes = 41u64.to_le_bytes().to_vec();
        bytes.push(1);
        assert_eq!(read_wallet_chain(bytes).unwrap(), "test");

        assert!(
            read_wallet_chain(vec![1, 2, 3])
                .is_err_and(|error| failed_as(&error, FailureKind::Read))
        );
    }

    #[test]
    fn a_seed_that_fails_its_checksum_names_the_mnemonic_error_at_init() {
        let bad_checksum = vec!["abandon"; 24].join(" ");
        let error = init_from_seed(bad_checksum, 1, test_connection("", "main", "Low"))
            .expect_err("a seed with a bad checksum does not build a wallet");
        let text = error.to_string();
        // `LightClientError::WalletError` prints only "Wallet error."; the
        // mnemonic cause under it is what the user has to read.
        assert!(
            text.contains("Mnemonic error"),
            "the cause must survive the crossing: {text}"
        );
    }

    #[test]
    fn a_wrapper_that_prints_nothing_of_its_cause_gains_the_whole_chain() {
        let mapped = ffi_error(LightClientError::SyncError(
            zingolib::SyncError::ChainError(1, 2, 3),
        ));
        let text = mapped.to_string();
        // `LightClientError::SyncError` is declared `#[error("Sync error.")]`,
        // with no interpolation: before the chain walk this was the entire
        // message that crossed.
        assert!(
            text.contains("wallet height 1 is more than 2 blocks ahead"),
            "the cause must survive the crossing: {text}"
        );
        assert!(
            !text.contains(".:"),
            "a layer's sentence period must not collide with the separator: {text}"
        );
    }

    #[test]
    fn an_interpolating_wrapper_does_not_repeat_its_cause() {
        #[derive(Debug, thiserror::Error)]
        #[error("wallet error. {0}")]
        struct Interpolating(#[from] Leaf);

        #[derive(Debug, thiserror::Error)]
        #[error("outer")]
        struct Outer(#[from] Interpolating);

        let text = chain_text(&Outer(Interpolating(Leaf)));
        assert_eq!(
            text, "outer: wallet error. the leaf failed",
            "a variant that interpolates its source has already printed it"
        );
    }

    #[test]
    fn a_wrapper_that_prints_its_cause_before_other_text_does_not_repeat_it() {
        #[derive(Debug, thiserror::Error)]
        #[error("{source}; a second reading failed")]
        struct CauseFirst {
            source: Leaf,
        }

        let text = chain_text(&CauseFirst { source: Leaf });
        assert_eq!(
            text, "the leaf failed; a second reading failed",
            "a message that holds its source before other text has already printed it"
        );
    }
}

/// The save-path contract (zingolabs/zingo-mobile#1151; audit Issue Q), now
/// structural at the boundary: bytes are the export, null means no save was
/// needed, and failure is typed. The historical attack string — a base64
/// wallet export beginning with "error" — is no longer representable,
/// because no string crosses this boundary at all.
#[cfg(test)]
mod wallet_export_tests {
    use super::*;

    #[test]
    fn save_failure_travels_on_the_error_channel() {
        let error = map_wallet_save(Err(std::io::Error::other("disk full")))
            .expect_err("a failed save must be typed, not prose in the data channel");
        assert!(
            failed_as(&error, FailureKind::Save),
            "the failure must be the Save kind: {error}"
        );
    }

    #[test]
    fn wallet_bytes_cross_the_data_channel_verbatim() {
        let wallet_bytes = vec![0xde, 0xad, 0xbe, 0xef];
        let crossed = map_wallet_save(Ok(Some(wallet_bytes.clone())))
            .expect("wallet bytes travel on the data channel");
        assert_eq!(crossed, Some(wallet_bytes));
    }

    #[test]
    fn no_save_needed_crosses_as_null() {
        let crossed = map_wallet_save(Ok(None)).expect("no-save is not a failure");
        assert_eq!(crossed, None);
    }
}

/// The regtest schedule handoff: a `regtest:<schedule>` hint must carry
/// the launched node's activation heights into the wallet verbatim
/// (infrastructure ADR 0003 — the validator is the only heights
/// authority), and a malformed schedule must fail at parse time, never
/// surface later as a consensus-branch-id rejection at broadcast.
#[cfg(test)]
mod regtest_activation_heights_tests {
    use super::*;

    #[test]
    fn empty_schedule_matches_the_bare_regtest_default() {
        let parsed = parse_regtest_activation_heights("").expect("empty schedule is valid");
        assert_eq!(parsed, ChainType::DEFAULT_REGTEST_NETWORK);
    }

    #[test]
    fn fixture_schedule_parses_to_the_mixed_chain() {
        // The harness fixture shape: pre-NU5 upgrades at 1, NU5/NU6 at 2,
        // the NU6.x line at 5, NU7 unscheduled.
        let parsed =
            parse_regtest_activation_heights("all=1,nu5=2,nu6=2,nu6_1=5,nu6_2=5,nu6_3=5,nu7=off")
                .expect("the fixture schedule is valid");
        assert_eq!(
            parsed,
            LocalNetwork::new(&[
                (NetworkUpgrade::Canopy, BlockHeight::from_u32(1)),
                (NetworkUpgrade::Nu6, BlockHeight::from_u32(2)),
                (NetworkUpgrade::Nu6_3, BlockHeight::from_u32(5)),
            ])
            .expect("activation steps ascend")
        );
    }

    #[test]
    fn entries_apply_left_to_right_over_all() {
        let parsed = parse_regtest_activation_heights("all=3,nu6_3=7").expect("override is valid");
        assert_eq!(
            parsed,
            LocalNetwork::new(&[
                (NetworkUpgrade::Nu6_2, BlockHeight::from_u32(3)),
                (NetworkUpgrade::Nu6_3, BlockHeight::from_u32(7)),
            ])
            .expect("activation steps ascend")
        );
    }

    /// `all` stops at NU6.3: NU7 and NU8 are scheduled by their own keys.
    #[test]
    fn nu7_and_nu8_are_scheduled_by_their_own_keys() {
        let parsed =
            parse_regtest_activation_heights("all=1,nu7=4,nu8=9").expect("the schedule ascends");
        assert_eq!(
            parsed,
            LocalNetwork::new(&[
                (NetworkUpgrade::Nu6_3, BlockHeight::from_u32(1)),
                (NetworkUpgrade::Nu7, BlockHeight::from_u32(4)),
                (NetworkUpgrade::Nu8, BlockHeight::from_u32(9)),
            ])
            .expect("activation steps ascend")
        );
    }

    #[test]
    fn a_schedule_out_of_activation_order_is_an_error() {
        // NU5 above NU6, which the default leaves at height 1
        let below_earlier = parse_regtest_activation_heights("nu5=9")
            .expect_err("an upgrade below an earlier one must be rejected");
        assert!(below_earlier.contains("below"), "{below_earlier}");

        // NU7 scheduled above NU6.3 switched off
        let above_off = parse_regtest_activation_heights("nu6_3=off,nu7=4")
            .expect_err("an upgrade above one that is off must be rejected");
        assert!(above_off.contains("is off"), "{above_off}");
    }

    #[test]
    fn unknown_upgrade_is_an_error_not_a_silent_drop() {
        let error = parse_regtest_activation_heights("nu99=1")
            .expect_err("an unknown upgrade must be rejected");
        assert!(error.contains("nu99"), "error names the bad key: {error}");
    }

    #[test]
    fn malformed_height_is_an_error() {
        let error = parse_regtest_activation_heights("nu5=soon")
            .expect_err("a non-numeric height must be rejected");
        assert!(error.contains("soon"), "error names the bad value: {error}");
    }

    #[test]
    fn hint_without_schedule_prefix_still_fails_init() {
        let error = match build_connection_params(IndexerConnection {
            indexer: IndexerChoice::Offline,
            chain_hint: "shmegtest".to_string(),
            sync: SyncSettings {
                performance_level: "Medium".to_string(),
                min_confirmations: 1,
            },
            nym_cache_dir: None,
        }) {
            Err(error) => error,
            Ok(_) => panic!("an unknown chain hint must be rejected"),
        };
        assert!(failed_as(&error, FailureKind::Initialization));
    }
}

/// The init-path data/error channel contract (zingo-mobile#1151): domain
/// failures travel on the error channel as a typed `Failed`, never
/// as prose in the data channel. Every case here fails before any network
/// dial, so the tests run host-side with no infrastructure.
#[cfg(test)]
mod init_error_channel_tests {
    use super::*;

    #[test]
    fn invalid_server_uri_travels_on_the_error_channel() {
        let _serial = lock_discipline_tests::serialized();
        let error = init_new(
            test_connection("http://an invalid uri with spaces", "main", "Medium"),
            0,
        )
        .expect_err("an invalid lightwalletd uri must be typed, not prose in the data channel");
        assert!(
            failed_as(&error, FailureKind::InitServer),
            "the failure must be the InitServer kind: {error}"
        );
    }

    #[test]
    fn invalid_performance_level_travels_on_the_error_channel() {
        let error = init_from_seed(
            "unvalidated at this point".to_string(),
            1,
            test_connection("", "main", "NotALevel"),
        )
        .expect_err("an invalid performance level must be typed, not prose in the data channel");
        assert!(
            failed_as(&error, FailureKind::Initialization),
            "the failure must be the Initialization kind: {error}"
        );
    }

    #[test]
    fn ufvk_restore_failure_travels_on_the_error_channel() {
        let error = init_from_ufvk(
            "unvalidated at this point".to_string(),
            1,
            test_connection("", "main", "NotALevel"),
        )
        .expect_err("an invalid performance level must be typed, not prose in the data channel");
        assert!(
            failed_as(&error, FailureKind::Initialization),
            "the failure must be the Initialization kind: {error}"
        );
    }

    #[test]
    fn reset_clears_the_pending_indexer_uri() {
        if let Ok(mut pending) = PENDING_INDEXER_URI.write() {
            *pending = Some(http::Uri::from_static("https://example.com:9067"));
        }
        reset_lightclient();
        let pending = PENDING_INDEXER_URI.read().expect("pending uri lock");
        assert!(
            pending.is_none(),
            "a client teardown must not leave a stale pending URI behind"
        );
    }

    #[test]
    fn unreadable_wallet_bytes_travel_on_the_error_channel() {
        let _serial = lock_discipline_tests::serialized();
        let error = init_from_bytes(
            b"!!!not-a-wallet!!!".to_vec(),
            test_connection("", "main", "Medium"),
        )
        .expect_err("unreadable wallet bytes must be typed, not prose in the data channel");
        assert!(
            failed_as(&error, FailureKind::InitWalletFile),
            "the failure must be the InitWalletFile kind: {error}"
        );
        assert!(
            !error.to_string().contains("not-a-wallet"),
            "the failure must not embed the payload it could not read: {error}"
        );
    }
}

/// One contract for the four ways to load a wallet: the same circumstance
/// answers the same in each, and a server that does not answer never stops
/// one. Creating takes no key, and only opening reads wallet bytes.
#[cfg(test)]
mod load_contract_tests {
    use super::*;

    const SEED: &str = "abandon abandon abandon abandon abandon abandon abandon abandon \
                        abandon abandon abandon abandon abandon abandon abandon abandon \
                        abandon abandon abandon abandon abandon abandon abandon art";
    const CLOSED_PORT: &str = "http://127.0.0.1:1";

    fn offline_wallet(chain_hint: &str) {
        init_from_seed(
            SEED.to_string(),
            2_000_000,
            test_connection("", chain_hint, "Medium"),
        )
        .expect("offline init from seed");
    }

    fn saved_wallet() -> Vec<u8> {
        offline_wallet("main");
        save_wallet_bytes()
            .expect("save after init")
            .expect("an initialized wallet always yields bytes")
    }

    fn a_viewing_key(chain_hint: &str) -> String {
        offline_wallet(chain_hint);
        let report = json::parse(&get_ufvk().expect("the wallet has a viewing key"))
            .expect("the report is json");
        report["ufvk"].as_str().expect("a ufvk field").to_string()
    }

    fn the_four_loads(server: &str) -> [(&'static str, Result<String, ZingolibError>); 4] {
        let bytes = saved_wallet();
        let ufvk = a_viewing_key("main");
        let connection = || test_connection(server, "main", "Medium");
        [
            ("create", init_new(connection(), 0)),
            (
                "seed",
                init_from_seed(SEED.to_string(), 2_000_000, connection()),
            ),
            ("ufvk", init_from_ufvk(ufvk, 2_000_000, connection())),
            ("open", init_from_bytes(bytes, connection())),
        ]
    }

    fn pending_uri() -> Option<http::Uri> {
        PENDING_INDEXER_URI
            .read()
            .expect("pending uri lock")
            .clone()
    }

    #[test]
    fn a_server_that_is_down_never_stops_a_load() {
        let _serial = lock_discipline_tests::serialized();
        let bytes = saved_wallet();
        let ufvk = a_viewing_key("main");
        let connection = || test_connection(CLOSED_PORT, "main", "Medium");
        let pending = Some(http::Uri::from_static(CLOSED_PORT));

        init_new(connection(), 0).expect("create carries on");
        assert_eq!(pending_uri(), pending);
        init_from_seed(SEED.to_string(), 2_000_000, connection()).expect("seed carries on");
        assert_eq!(pending_uri(), pending);
        init_from_ufvk(ufvk, 2_000_000, connection()).expect("ufvk carries on");
        assert_eq!(pending_uri(), pending);
        init_from_bytes(bytes, connection()).expect("open carries on");
        assert_eq!(pending_uri(), pending);
    }

    #[test]
    fn a_create_with_the_server_down_starts_where_an_offline_create_does() {
        let _serial = lock_discipline_tests::serialized();
        let birthday = |server| {
            let report =
                init_new(test_connection(server, "main", "Medium"), 0).expect("create carries on");
            json::parse(&report).expect("the report is json")["birthday"].as_u32()
        };
        assert_eq!(birthday(CLOSED_PORT), birthday(""));
    }

    #[test]
    fn a_server_that_drops_the_connection_never_stops_a_create() {
        let _serial = lock_discipline_tests::serialized();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a local listener");
        let port = listener.local_addr().expect("a local address").port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                drop(stream);
            }
        });
        init_new(
            test_connection(&format!("http://127.0.0.1:{port}"), "main", "Medium"),
            0,
        )
        .expect("create carries on");
        assert!(pending_uri().is_some(), "the URI waits for the next sync");
    }

    #[test]
    fn a_server_address_that_cannot_work_is_a_server_failure_on_every_load() {
        let _serial = lock_discipline_tests::serialized();
        for server in ["http://an invalid uri with spaces", "httpx://127.0.0.1:1"] {
            for (load, result) in the_four_loads(server) {
                assert!(
                    matches!(&result, Err(error) if failed_as(error, FailureKind::InitServer)),
                    "{load} against {server} must be InitServer: {result:?}"
                );
            }
        }
    }

    #[test]
    fn a_key_that_cannot_be_used_is_a_key_failure_on_both_restores() {
        let _serial = lock_discipline_tests::serialized();
        let other_network = a_viewing_key("test");
        let connection = || test_connection("", "main", "Medium");
        let cases = [
            (
                "seed",
                init_from_seed("not a seed phrase".to_string(), 2_000_000, connection()),
            ),
            (
                "ufvk",
                init_from_ufvk("uview1notakey".to_string(), 2_000_000, connection()),
            ),
            (
                "ufvk of another network",
                init_from_ufvk(other_network, 2_000_000, connection()),
            ),
        ];
        for (load, result) in cases {
            assert!(
                matches!(&result, Err(error) if failed_as(error, FailureKind::InitKey)),
                "{load} must be InitKey: {result:?}"
            );
        }
    }

    #[test]
    fn a_derivation_failure_is_not_blamed_on_the_key() {
        use zingolib::wallet::error::KeyError;
        let error = load_error(&LightClientError::WalletError(WalletError::KeyError(
            KeyError::GapError,
        )));
        assert!(failed_as(&error, FailureKind::Initialization), "{error}");
    }

    #[test]
    fn an_offline_open_goes_by_the_header_whatever_the_hint() {
        let _serial = lock_discipline_tests::serialized();
        let bytes = saved_wallet();
        init_from_bytes(bytes, test_connection("", "test", "Medium"))
            .expect("the header names main, so a residual test hint does not matter offline");
    }

    #[test]
    fn a_truncated_wallet_is_a_file_failure_under_its_own_chain() {
        let _serial = lock_discipline_tests::serialized();
        let mut bytes = 41u64.to_le_bytes().to_vec();
        bytes.push(0);
        let error = init_from_bytes(bytes, test_connection("", "main", "Medium"))
            .expect_err("a truncated wallet does not open");
        assert!(failed_as(&error, FailureKind::InitWalletFile), "{error}");
    }

    #[test]
    fn an_online_open_under_another_chain_is_a_mismatch_before_any_dial() {
        let _serial = lock_discipline_tests::serialized();
        let bytes = saved_wallet();
        let error = init_from_bytes(bytes, test_connection(CLOSED_PORT, "test", "Medium"))
            .expect_err("the hint disagrees with the header");
        assert!(
            failed_as(&error, FailureKind::WalletChainMismatch),
            "{error}"
        );
        assert_eq!(pending_uri(), None);
    }
}

/// The sync/rescan data/error channel contract (zingo-mobile#1151): with no
/// initialized client, every call fails typed — never as prose in the data
/// channel. The domain arms (Sync, Rescan) need a live wallet and server, so
/// they are covered by the platform tests; these pin the one failure
/// reachable host-side. nextest runs each test in its own process, so the
/// LIGHTCLIENT global is reliably uninitialized.
#[cfg(test)]
mod sync_error_channel_tests {
    use super::*;

    fn assert_uninitialized(result: Result<String, ZingolibError>, ffi: &str) {
        let error = result.expect_err("an uninitialized client must fail typed");
        assert!(
            matches!(error, ZingolibError::LightclientNotInitialized),
            "{ffi} must fail with the typed uninitialized variant: {error}"
        );
    }

    type Launch = (fn() -> Result<String, ZingolibError>, &'static str);

    const LAUNCHES: [Launch; 2] = [(run_sync, "run_sync"), (run_rescan, "run_rescan")];

    #[test]
    fn a_launch_gives_offline_for_a_wallet_with_no_indexer() {
        let _serial = lock_discipline_tests::serialized();
        for (launch, ffi) in LAUNCHES {
            lock_discipline_tests::init_offline_wallet();
            let outcome = launch();
            reset_lightclient();
            let error =
                outcome.expect_err("a wallet with no indexer cannot launch a sync or a rescan");
            assert!(
                matches!(error, ZingolibError::Offline),
                "{ffi} must give the Offline variant for a wallet with no indexer: {error}"
            );
        }
    }

    #[test]
    fn run_sync_fails_typed_without_a_client() {
        assert_uninitialized(run_sync(), "run_sync");
    }

    #[test]
    fn pause_sync_fails_typed_without_a_client() {
        assert_uninitialized(pause_sync(), "pause_sync");
    }

    #[test]
    fn status_sync_fails_typed_without_a_client() {
        assert_uninitialized(status_sync(), "status_sync");
    }

    #[test]
    fn poll_sync_fails_typed_without_a_client() {
        assert_uninitialized(poll_sync(), "poll_sync");
    }

    #[test]
    fn run_rescan_fails_typed_without_a_client() {
        assert_uninitialized(run_rescan(), "run_rescan");
    }
}

/// The read-path data/error channel contract (zingo-mobile#1151): a read
/// getter's failure travels typed on the error channel — never as prose in
/// the data channel. The wallet-read domain arms need a live wallet, so the
/// platform tests cover them; these pin the failures reachable host-side:
/// the uninitialized client for every getter, and the pre-dial uri parse
/// for the server probe.
#[cfg(test)]
mod read_error_channel_tests {
    use super::*;

    fn assert_uninitialized(result: Result<String, ZingolibError>, ffi: &str) {
        let error = result.expect_err("an uninitialized client must fail typed");
        assert!(
            matches!(error, ZingolibError::LightclientNotInitialized),
            "{ffi} must fail with the typed uninitialized variant: {error}"
        );
    }

    #[test]
    fn get_balance_fails_typed_without_a_client() {
        assert_uninitialized(get_balance(), "get_balance");
    }

    #[test]
    fn get_spendable_balance_total_fails_typed_without_a_client() {
        assert_uninitialized(get_spendable_balance_total(), "get_spendable_balance_total");
    }

    #[test]
    fn get_value_transfers_fails_typed_without_a_client() {
        assert_uninitialized(get_value_transfers(), "get_value_transfers");
    }

    #[test]
    fn get_messages_fails_typed_without_a_client() {
        assert_uninitialized(get_messages(String::new()), "get_messages");
    }

    #[test]
    fn invalid_server_uri_travels_on_the_error_channel() {
        let error = get_latest_block_server("http://an invalid uri with spaces".to_string())
            .expect_err("an unparseable server uri must be typed, not prose in the data channel");
        assert!(
            failed_as(&error, FailureKind::Read),
            "the failure must be the Read kind: {error}"
        );
    }
}

/// Pins the behavior of [`ffi_error`], the one funnel from zingolib's error
/// taxonomy to the FFI's typed variants. The match itself is exhaustive, so
/// a new zingolib variant fails compilation; these tests pin which variant
/// each input maps to, so a remapping (or a regression to prose in the data
/// channel) turns the suite red rather than silently shifting the codes the
/// bridges and TypeScript branch on. Inputs are limited to variants
/// constructible without wallet or network state; the Shield and Indexer
/// arms carry deeply nested foreign payloads and stay guarded by
/// exhaustiveness alone.
#[cfg(test)]
mod error_funnel_tests {
    use super::*;
    use zcash_protocol::TxId;
    use zingolib::lightclient::error::{MigrationError, TransmissionError};
    use zingolib::wallet::error::WalletError;

    fn failed_transmission(reject: Option<netutils::SendRejection>) -> LightClientError {
        LightClientError::SendError(SendError::TransmissionError(
            TransmissionError::TransmissionFailed {
                detail: "node said no".to_string(),
                reject,
            },
        ))
    }

    /// (input, is-the-pinned-variant, the pinned variant's name).
    type FunnelCase = (LightClientError, fn(&ZingolibError) -> bool, &'static str);

    #[test]
    fn the_funnel_maps_each_constructible_input_to_its_pinned_variant() {
        let cases: Vec<FunnelCase> = vec![
            (
                LightClientError::SyncLaunchError,
                |e| failed_as(e, FailureKind::Sync),
                "Sync",
            ),
            (
                LightClientError::SyncNotRunning,
                |e| failed_as(e, FailureKind::Sync),
                "Sync",
            ),
            (
                LightClientError::SyncPanicked("the sync task panicked".to_string()),
                |e| failed_as(e, FailureKind::Panic),
                "Panic",
            ),
            (
                LightClientError::SendError(SendError::NoStoredProposal),
                |e| failed_as(e, FailureKind::Send),
                "Send",
            ),
            (
                failed_transmission(None),
                |e| matches!(e, ZingolibError::Transmission { reject: None, .. }),
                "Transmission",
            ),
            (
                LightClientError::SendError(SendError::TransmissionError(
                    TransmissionError::IncorrectTransactionStatus(TxId::from_bytes([0; 32])),
                )),
                |e| failed_as(e, FailureKind::Wallet),
                "Wallet",
            ),
            (
                LightClientError::SendError(SendError::TransmissionError(
                    TransmissionError::IncorrectTxidFromServer(
                        TxId::from_bytes([0; 32]),
                        TxId::from_bytes([1; 32]),
                    ),
                )),
                |e| failed_as(e, FailureKind::Indexer),
                "Indexer",
            ),
            (
                LightClientError::FileError(std::io::Error::other("disk full")),
                |e| failed_as(e, FailureKind::Save),
                "Save",
            ),
            (
                LightClientError::WalletError(WalletError::MnemonicNotFound),
                |e| failed_as(e, FailureKind::Wallet),
                "Wallet",
            ),
            (
                LightClientError::Offline,
                |e| matches!(e, ZingolibError::Offline),
                "Offline",
            ),
            (
                LightClientError::MigrationError(MigrationError::NoMigration),
                |e| matches!(e, ZingolibError::MigrationNotInProgress),
                "MigrationNotInProgress",
            ),
            (
                LightClientError::MigrationError(MigrationError::AlreadyInProgress),
                |e| matches!(e, ZingolibError::MigrationAlreadyInProgress),
                "MigrationAlreadyInProgress",
            ),
            (
                LightClientError::MigrationError(MigrationError::ConsentStale),
                |e| failed_as(e, FailureKind::MigrationConsentStale),
                "MigrationConsentStale",
            ),
            (
                LightClientError::MigrationError(MigrationError::CadenceFixed),
                |e| failed_as(e, FailureKind::MigrationCadenceFixed),
                "MigrationCadenceFixed",
            ),
            (
                LightClientError::MigrationError(MigrationError::PreSignedUnavailable),
                |e| failed_as(e, FailureKind::Migration),
                "Migration",
            ),
            (
                LightClientError::MigrationError(MigrationError::SplitDidNotConverge(3)),
                |e| failed_as(e, FailureKind::MigrationSplit),
                "MigrationSplit",
            ),
            (
                LightClientError::MigrationError(MigrationError::SplitTransactionFailed(
                    TxId::from_bytes([0u8; 32]),
                )),
                |e| failed_as(e, FailureKind::MigrationSplit),
                "MigrationSplit",
            ),
            (
                LightClientError::MigrationError(MigrationError::SplitConfirmationTimeout),
                |e| failed_as(e, FailureKind::MigrationSplit),
                "MigrationSplit",
            ),
        ];
        for (input, is_expected, expected_name) in cases {
            let input_text = input.to_string();
            let mapped = ffi_error(input);
            assert!(
                is_expected(&mapped),
                "{input_text:?} must map to the {expected_name} variant, got: {mapped}"
            );
        }
    }

    #[test]
    fn a_transmission_the_node_rejected_carries_the_reject_code() {
        const VERIFY_ERROR: i32 = -25;
        let rejection = netutils::SendRejection {
            code: VERIFY_ERROR,
            message: "failed to validate tx: bad-txns-inputs-missingorspent".to_string(),
        };
        let mapped = ffi_error(failed_transmission(Some(rejection.clone())));
        assert!(
            matches!(
                &mapped,
                ZingolibError::Transmission { reject: Some(crossed), .. }
                    if crossed.code == rejection.code && crossed.reason == rejection.message
            ),
            "the reject must cross whole: {mapped:?}"
        );
    }

    #[test]
    fn the_funnel_preserves_the_upstream_message_verbatim_in_the_variant() {
        // The bridges forward the Display text as the rejection message, so
        // the funnel must not paraphrase or truncate the upstream prose.
        let upstream = failed_transmission(None);
        let upstream_text = upstream.to_string();
        let mapped = ffi_error(upstream);
        assert!(
            mapped.to_string().contains(&upstream_text),
            "the mapped error must carry the upstream text \"{upstream_text}\": {mapped}"
        );
    }
}

/// The migration read-path contract: with no initialized client, the
/// read-lock entry points fail typed — never as prose in the data channel.
/// These pin `with_initialized_lightclient_read`, which the migration
/// getters introduced. nextest runs each test in its own process, so the
/// LIGHTCLIENT global is reliably uninitialized.
#[cfg(test)]
mod migration_error_channel_tests {
    use super::*;

    fn assert_uninitialized(result: Result<String, ZingolibError>, ffi: &str) {
        let error = result.expect_err("an uninitialized client must fail typed");
        assert!(
            matches!(error, ZingolibError::LightclientNotInitialized),
            "{ffi} must fail with the typed uninitialized variant: {error}"
        );
    }

    #[test]
    fn migration_status_fails_typed_without_a_client() {
        assert_uninitialized(migration_status(), "migration_status");
    }
}

/// The parse/stub data/error channel contract: input the caller got wrong
/// travels as the InvalidInput kind, and unimplemented endpoints
/// fail typed — never `Ok("Error: ...")` prose in the data channel, which
/// is exactly what these calls returned before the typed surface.
#[cfg(test)]
mod parse_and_stub_error_channel_tests {
    use super::*;

    #[test]
    fn empty_address_travels_on_the_error_channel() {
        let error = parse_address(String::new())
            .expect_err("an empty address must be typed, not prose in the data channel");
        assert!(
            failed_as(&error, FailureKind::InvalidInput),
            "the failure must be the InvalidInput kind: {error}"
        );
    }

    #[test]
    fn empty_ufvk_travels_on_the_error_channel() {
        let error = parse_ufvk(String::new())
            .expect_err("an empty viewkey must be typed, not prose in the data channel");
        assert!(
            failed_as(&error, FailureKind::InvalidInput),
            "the failure must be the InvalidInput kind: {error}"
        );
    }

    #[test]
    fn unimplemented_option_stubs_fail_typed() {
        for (result, ffi) in [
            (set_option_wallet(), "set_option_wallet"),
            (get_option_wallet(), "get_option_wallet"),
        ] {
            let error = result.expect_err("an unimplemented endpoint must fail typed");
            assert!(
                failed_as(&error, FailureKind::Wallet),
                "{ffi} must fail with the Wallet kind: {error}"
            );
        }
    }
}

#[uniffi::export]
pub fn get_developer_donation_address() -> Result<String, ZingolibError> {
    with_panic_guard(|| Ok(zingolib::DEVELOPER_DONATION_ADDRESS.to_string()))
}

#[uniffi::export]
pub fn get_zennies_for_zingo_donation_address() -> Result<String, ZingolibError> {
    with_panic_guard(|| Ok(zingolib::ZENNIES_FOR_ZINGO_DONATION_ADDRESS.to_string()))
}

#[uniffi::export]
pub fn get_latest_block_server(serveruri: String) -> Result<String, ZingolibError> {
    with_panic_guard(|| {
        let lightwalletd_uri: http::Uri = serveruri.parse().map_err(|e| {
            FailureKind::Read.with(format!("failed to parse uri. {}", chain_text(&e)))
        })?;
        RT.block_on(async move {
            let mut indexer = dial_indexer(lightwalletd_uri)
                .await
                .map_err(chained(FailureKind::Read))?;
            let block_id = indexer
                .get_latest_block(INDEXER_REQUEST_TIMEOUT)
                .await
                .map_err(chained(FailureKind::Read))?;
            Ok(block_id.height.to_string())
        })
    })
}

const PROBE_CONNECT_TIMEOUT: Duration = time::INDEXER_CONNECT_TIMEOUT;
const PROBE_REQUEST_TIMEOUT: Duration = time::UNARY_RPC_TIMEOUT;

struct ProbeTarget {
    host: String,
    port: u16,
    resolved: Vec<std::net::IpAddr>,
    literal: bool,
}

enum Probe {
    Verified {
        target: ProbeTarget,
        latency_ms: u64,
        info: Box<data::ServerInfo>,
    },
    Unresolved {
        host: String,
        port: u16,
        cause: String,
    },
    Unreachable {
        target: ProbeTarget,
        cause: String,
    },
    NoAnswer {
        target: ProbeTarget,
        after: Duration,
    },
    Refused {
        target: ProbeTarget,
        cause: String,
    },
}

/// Dial gave up at the connect timeout (connector's `Elapsed` / OS `TimedOut` in the chain)
fn dial_timed_out(error: &netutils::GetClientError) -> bool {
    let mut link = std::error::Error::source(error);
    while let Some(cause) = link {
        if cause.is::<tokio::time::error::Elapsed>()
            || cause
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::TimedOut)
        {
            return true;
        }
        link = cause.source();
    }
    false
}

async fn resolve(host: &str) -> Result<Vec<std::net::IpAddr>, String> {
    let addresses = tokio::time::timeout(PROBE_CONNECT_TIMEOUT, netutils::dns::lookup(host))
        .await
        .map_err(|elapsed| chain_text(&elapsed))?
        .map_err(|cause| chain_text(&cause))?;
    let mut resolved: Vec<std::net::IpAddr> = Vec::new();
    for address in addresses {
        if !resolved.contains(&address) {
            resolved.push(address);
        }
    }
    Ok(resolved)
}

impl Probe {
    async fn of(uri: http::Uri) -> Self {
        let host = uri.host().unwrap_or_default().to_string();
        let port = uri
            .port_u16()
            .unwrap_or(if uri.scheme_str() == Some("https") {
                443
            } else {
                80
            });
        let literal = host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>();
        let target = match literal {
            Ok(ip) => ProbeTarget {
                host,
                port,
                resolved: vec![ip],
                literal: true,
            },
            Err(_) => {
                let resolved = match resolve(&host).await {
                    Ok(resolved) => resolved,
                    Err(cause) => return Self::Unresolved { host, port, cause },
                };
                ProbeTarget {
                    host,
                    port,
                    resolved,
                    literal: false,
                }
            }
        };
        let mut indexer = match dial_indexer(uri.clone()).await {
            Ok(indexer) => indexer,
            Err(cause) if dial_timed_out(&cause) => {
                return Self::NoAnswer {
                    target,
                    after: PROBE_CONNECT_TIMEOUT,
                };
            }
            Err(cause) => {
                return Self::Unreachable {
                    target,
                    cause: chain_text(&cause),
                };
            }
        };
        let started = std::time::Instant::now();
        match indexer.get_lightd_info(PROBE_REQUEST_TIMEOUT).await {
            Ok(info) => Self::Verified {
                target,
                latency_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                info: Box::new(data::ServerInfo::from_lightd_info(info, uri)),
            },
            Err(netutils::IndexerError::Deadline(_)) => Self::NoAnswer {
                target,
                after: PROBE_REQUEST_TIMEOUT,
            },
            Err(
                failure @ (netutils::IndexerError::Unreached(_) | netutils::IndexerError::Lost(_)),
            ) => Self::Unreachable {
                target,
                cause: chain_text(&failure),
            },
            Err(failure @ netutils::IndexerError::Answered(_)) => Self::Refused {
                target,
                cause: chain_text(&failure),
            },
        }
    }
}

fn probe_target_json(target: ProbeTarget) -> json::JsonValue {
    object! {
        "host" => target.host,
        "port" => target.port,
        "resolved" => target.resolved.iter().map(|ip| ip.to_string()).collect::<Vec<_>>(),
        "literal" => target.literal,
    }
}

impl Report for Probe {
    fn report(self) -> Result<String, ZingolibError> {
        let report = match self {
            Self::Verified {
                target,
                latency_ms,
                info,
            } => {
                let mut report = probe_target_json(target);
                report["outcome"] = "verified".into();
                report["latency_ms"] = latency_ms.into();
                report["chain_name"] = info.chain_name.clone().into();
                report["block_height"] = info.latest_block_height.into();
                report["details"] = json::JsonValue::from(*info);
                report
            }
            Self::Unresolved { host, port, cause } => object! {
                "outcome" => "unresolved",
                "host" => host,
                "port" => port,
                "cause" => cause,
            },
            Self::Unreachable { target, cause } => {
                let mut report = probe_target_json(target);
                report["outcome"] = "unreachable".into();
                report["cause"] = cause.into();
                report
            }
            Self::NoAnswer { target, after } => {
                let mut report = probe_target_json(target);
                report["outcome"] = "noAnswer".into();
                report["after_seconds"] = after.as_secs().into();
                report
            }
            Self::Refused { target, cause } => {
                let mut report = probe_target_json(target);
                report["outcome"] = "refused".into();
                report["cause"] = cause.into();
                report
            }
        };
        Ok(report.pretty(2))
    }
}

#[uniffi::export]
pub fn probe_server(server_uri: String) -> Result<String, ZingolibError> {
    with_panic_guard(|| {
        let uri = construct_indexer_uri(server_uri).map_err(chained(FailureKind::InvalidInput))?;
        if uri.host().is_none_or(str::is_empty) {
            return Err(FailureKind::InvalidInput.with("the server address has no host"));
        }
        RT.block_on(Probe::of(uri)).report()
    })
}

#[cfg(test)]
mod probe_server_tests {
    use std::io::Read;
    use std::net::{TcpListener, TcpStream};
    use std::time::Instant;

    use zingolib::netutils::time::INDEXER_CONNECT_TIMEOUT;

    use super::*;

    const LOOPBACK_ANY_PORT: &str = "127.0.0.1:0";
    const BACKLOG_FULL_SIGNAL: Duration = Duration::from_millis(250);
    const TIMER_SLACK: Duration = Duration::from_secs(5);
    const H2_PREFACE_LEN: usize = 24;
    const H2_FRAME_HEADER_LEN: usize = 9;
    const H2_HEADERS_FRAME: u8 = 0x1;
    const READ_CHUNK: usize = 4096;

    fn outcome(server: &str) -> json::JsonValue {
        json::parse(&probe_server(server.to_string()).expect("a probe reports"))
            .expect("a probe reports json")
    }

    fn timed_outcome(server: &str) -> (json::JsonValue, Duration) {
        let started = Instant::now();
        let report = outcome(server);
        (report, started.elapsed())
    }

    fn local_listener() -> (TcpListener, u16) {
        let listener = TcpListener::bind(LOOPBACK_ANY_PORT).expect("a local listener");
        let port = listener.local_addr().expect("a local address").port();
        (listener, port)
    }

    fn free_port() -> u16 {
        local_listener().1
    }

    fn serve(handle: fn(TcpStream)) -> u16 {
        let (listener, port) = local_listener();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                handle(stream);
            }
        });
        port
    }

    fn blackhole() -> (TcpListener, Vec<TcpStream>, u16) {
        let (listener, port) = local_listener();
        let address = listener.local_addr().expect("a local address");
        let mut queued = Vec::new();
        while let Ok(stream) = TcpStream::connect_timeout(&address, BACKLOG_FULL_SIGNAL) {
            queued.push(stream);
        }
        (listener, queued, port)
    }

    fn read_until_headers_frame(stream: &mut TcpStream) {
        let mut received = Vec::new();
        let mut chunk = [0u8; READ_CHUNK];
        loop {
            let read = stream.read(&mut chunk).expect("the client keeps writing");
            assert!(read > 0, "the client closed before sending a request");
            received.extend_from_slice(&chunk[..read]);
            let mut cursor = H2_PREFACE_LEN;
            while received.len() >= cursor + H2_FRAME_HEADER_LEN {
                if received[cursor + 3] == H2_HEADERS_FRAME {
                    return;
                }
                let length = usize::from(received[cursor]) << 16
                    | usize::from(received[cursor + 1]) << 8
                    | usize::from(received[cursor + 2]);
                cursor += H2_FRAME_HEADER_LEN + length;
            }
        }
    }

    fn close_after_the_request(mut stream: TcpStream) {
        read_until_headers_frame(&mut stream);
    }

    fn never_answer(mut stream: TcpStream) {
        let mut sink = [0u8; READ_CHUNK];
        while matches!(stream.read(&mut sink), Ok(read) if read > 0) {}
    }

    fn assert_no_answer_after(report: &json::JsonValue, elapsed: Duration, bound: Duration) {
        assert_eq!(report["outcome"], "noAnswer", "{report:#}");
        assert_eq!(report["after_seconds"], bound.as_secs());
        assert!(
            elapsed >= bound,
            "gave up after {elapsed:?}, before {bound:?}"
        );
        assert!(
            elapsed < bound + TIMER_SLACK,
            "gave up after {elapsed:?}, long past {bound:?}"
        );
    }

    #[test]
    fn an_address_without_a_host_is_invalid_input() {
        for server in ["", "http://"] {
            assert!(
                probe_server(server.to_string())
                    .is_err_and(|error| failed_as(&error, FailureKind::InvalidInput)),
                "{server:?} has no host"
            );
        }
    }

    #[test]
    fn a_host_that_does_not_resolve_reports_unresolved() {
        let report = outcome("https://zingo-probe.invalid:9067");
        assert_eq!(report["outcome"], "unresolved");
        assert_eq!(report["host"], "zingo-probe.invalid");
        assert_eq!(report["port"], 9067);
    }

    #[test]
    fn a_closed_port_on_a_literal_address_reports_unreachable() {
        let report = outcome(&format!("http://127.0.0.1:{}", free_port()));
        assert_eq!(report["outcome"], "unreachable");
        assert_eq!(report["literal"], true);
        assert_eq!(report["resolved"][0], "127.0.0.1");
    }

    #[test]
    fn a_closed_port_on_a_resolved_name_reports_unreachable_with_its_addresses() {
        let report = outcome(&format!("http://localhost:{}", free_port()));
        assert_eq!(report["outcome"], "unreachable", "{report:#}");
        assert_eq!(report["literal"], false);
        assert!(
            report["resolved"]
                .members()
                .any(|address| address == "127.0.0.1" || address == "::1"),
            "{report:#}"
        );
    }

    #[test]
    fn a_target_that_drops_every_connection_reports_no_answer_after_the_connect_bound() {
        let (_listener, _queued, port) = blackhole();
        let (report, elapsed) = timed_outcome(&format!("http://127.0.0.1:{port}"));
        assert_no_answer_after(&report, elapsed, INDEXER_CONNECT_TIMEOUT);
    }

    #[test]
    fn a_server_that_never_answers_reports_no_answer_after_the_request_bound() {
        let port = serve(never_answer);
        let (report, elapsed) = timed_outcome(&format!("http://127.0.0.1:{port}"));
        assert_no_answer_after(&report, elapsed, PROBE_REQUEST_TIMEOUT);
    }

    #[test]
    fn a_connection_the_server_closes_mid_request_is_unreachable_not_refused() {
        let port = serve(close_after_the_request);
        let report = outcome(&format!("http://127.0.0.1:{port}"));
        assert_eq!(report["outcome"], "unreachable", "{report:#}");
    }

    #[test]
    fn a_verified_report_carries_the_server_info_as_fields() {
        let info = data::ServerInfo {
            version: "0.1.0".to_string(),
            git_commit: String::new(),
            server_uri: "http://127.0.0.1:9067".parse().expect("a server uri"),
            vendor: "zingo-test".to_string(),
            taddr_support: true,
            chain_name: "regtest".to_string(),
            sapling_activation_height: 1,
            consensus_branch_id: String::new(),
            latest_block_height: 7,
        };
        let probe = Probe::Verified {
            target: ProbeTarget {
                host: "127.0.0.1".to_string(),
                port: 9067,
                resolved: vec![std::net::Ipv4Addr::LOCALHOST.into()],
                literal: true,
            },
            latency_ms: 1,
            info: Box::new(info),
        };
        let report = json::parse(&probe.report().expect("a probe reports")).expect("json");
        assert_eq!(report["details"]["vendor"], "zingo-test", "{report:#}");
        assert_eq!(report["details"]["version"], "0.1.0");
        assert_eq!(report["details"]["chain_name"], "regtest");
        assert_eq!(report["details"]["latest_block_height"], 7);
    }
}

#[uniffi::export]
pub fn get_latest_block_wallet() -> Result<String, ZingolibError> {
    let height = with_wallet(|wallet| wallet.sync_state.last_known_chain_height())?;
    Ok(object! { "height" => json::JsonValue::from(height.map_or(0, u32::from)) }.pretty(2))
}

#[uniffi::export]
pub fn get_value_transfers() -> Result<String, ZingolibError> {
    let value_transfers = with_wallet(|wallet| RT.block_on(wallet.value_transfers(true)))?
        .map_err(chained(FailureKind::Read))?;
    Ok(json::JsonValue::from(value_transfers).pretty(2))
}

#[uniffi::export]
pub fn poll_sync() -> Result<String, ZingolibError> {
    with_initialized_lightclient(|lightclient| match lightclient.poll_sync() {
        PollOutcome::NoHandle => Ok("Sync task has not been launched.".to_string()),
        PollOutcome::NotReady => Ok("Sync task is not complete.".to_string()),
        PollOutcome::Panicked(text) => Err(FailureKind::Panic.with(text)),
        PollOutcome::Ready(result) => match result {
            Ok(sync_report) => {
                // A bucket boundary's tree state is witnessable only while its
                // checkpoint is retained, so the witness has to be taken on the
                // sync that crosses it. `await_sync` does this for its own
                // callers; we drive sync through the poll, so it falls here.
                // No-op without a scheduled migration.
                RT.block_on(lightclient.capture_migration_witnesses())
                    .map_err(ffi_error)?;
                Ok(json::object! {
                    "sync_complete" => json::JsonValue::from(sync_progress::SessionReport::from(sync_report))
                }
                .pretty(2))
            }
            Err(e) => Err(FailureKind::Sync.with(chain_text(&e))),
        },
    })
}

/// Redials the pending Indexerless-fallback URI off the LIGHTCLIENT lock,
/// attaching the Indexer under a brief write lock when the probe connects.
fn attach_pending_indexer() {
    let pending_uri = PENDING_INDEXER_URI
        .read()
        .ok()
        .and_then(|pending| pending.clone());
    let Some(uri) = pending_uri else { return };
    let reachable = RT.block_on(async {
        tokio::time::timeout(PENDING_INDEXER_DIAL_TIMEOUT, dial_indexer(uri.clone())).await
    });
    if !matches!(reachable, Ok(Ok(_))) {
        return;
    }
    let attached = with_initialized_lightclient(|lightclient| {
        let still_pending = PENDING_INDEXER_URI
            .read()
            .ok()
            .and_then(|pending| pending.clone())
            == Some(uri.clone());
        if !still_pending {
            return Ok(false);
        }
        // no outer timeout: connect already bounded, a cancelled sync restart = sync left stopped
        Ok(RT.block_on(lightclient.set_indexer_uri(uri)).is_ok())
    });
    if matches!(attached, Ok(true))
        && let Ok(mut pending) = PENDING_INDEXER_URI.write()
    {
        *pending = None;
    }
}

#[uniffi::export]
fn run_sync() -> Result<String, ZingolibError> {
    attach_pending_indexer();
    with_initialized_lightclient(|lightclient| {
        if lightclient.sync_mode() == SyncMode::Paused {
            // resume_sync can race: sync_mode() was Paused a moment ago but the
            // task may have advanced before we got here. Return the error typed
            // instead of `expect` — panicking would poison LIGHTCLIENT.
            match lightclient.resume_sync() {
                Ok(_) => Ok("Resuming sync task...".to_string()),
                Err(e) => Err(FailureKind::Sync.with(chain_text(&e))),
            }
        } else {
            RT.block_on(async {
                match lightclient.sync().await {
                    Ok(_) => Ok("Launching sync task...".to_string()),
                    // Launching is idempotent: a concurrent launch means the
                    // desired state — a running sync — already holds, so it
                    // reports as status, not failure. Before the typed-error
                    // migration this crossed as in-band prose every consumer
                    // ignored; throwing it broke the send integration test's
                    // (historically benign) second launch.
                    Err(LightClientError::SyncModeError(SyncModeError::SyncAlreadyRunning)) => {
                        Ok("Sync task already running.".to_string())
                    }
                    Err(e) => Err(ffi_error(e)),
                }
            })
        }
    })
}

#[uniffi::export]
pub fn pause_sync() -> Result<String, ZingolibError> {
    with_initialized_lightclient(|lightclient| match lightclient.pause_sync() {
        Ok(_) => Ok("Pausing sync task...".to_string()),
        Err(e) => Err(FailureKind::Sync.with(chain_text(&e))),
    })
}

/// Asks the sync session to stop after its next batch. It does not wait: poll
/// with `poll_sync` until it no longer answers "Sync task is not complete.".
/// Stopping when nothing runs is not a failure.
#[uniffi::export]
pub fn stop_sync() -> Result<String, ZingolibError> {
    with_initialized_lightclient_read(|lightclient| match lightclient.stop_sync() {
        Ok(_) => Ok("Stopping sync task...".to_string()),
        Err(SyncModeError::SyncNotRunning) => Ok("Sync already stopped.".to_string()),
        Err(e) => Err(FailureKind::Sync.with(chain_text(&e))),
    })
}

/// Whether the running session has scanned up to the chain tip it found, and
/// how far along it is, as `{ caught_up, percent }`.
///
/// Read from the engine's published status alone: false and a null percent
/// until it has published one. `status_sync` cannot answer this, because
/// before a session's first publish it falls back to the wallet's stored
/// state, which reads complete for a wallet that was at the tip when it was
/// last saved. A continuous session never ends on its own, so this is the
/// signal that it has reached the tip.
#[uniffi::export]
pub fn sync_caught_up() -> Result<String, ZingolibError> {
    with_initialized_lightclient_read(|lightclient| {
        let Some(status) = lightclient.latest_sync_status() else {
            return Ok(object! { "caught_up" => false, "percent" => json::Null }.pretty(2));
        };
        let caught_up = status.is_complete();
        let percent = sync_progress::SyncProgress::from(status).percentage_total_outputs_scanned;
        Ok(object! { "caught_up" => caught_up, "percent" => percent }.pretty(2))
    })
}

/// The status the sync engine last published, or the one computed from the
/// wallet when it has published none (a wallet just opened, or an engine not
/// running). The published one costs no wallet lock, which the engine would
/// otherwise contend for on every app poll.
#[uniffi::export]
fn status_sync() -> Result<String, ZingolibError> {
    with_initialized_lightclient_read(|lightclient| {
        if let Some(published) = lightclient.latest_sync_status() {
            return Ok(
                json::JsonValue::from(sync_progress::SyncProgress::from(published)).pretty(2),
            );
        }
        RT.block_on(async {
            match lightclient.sync_status().await {
                Ok(status) => {
                    Ok(json::JsonValue::from(sync_progress::SyncProgress::from(status)).pretty(2))
                }
                Err(e) => Err(FailureKind::Sync.with(chain_text(&e))),
            }
        })
    })
}

#[uniffi::export]
pub fn run_rescan() -> Result<String, ZingolibError> {
    with_initialized_lightclient(|lightclient| {
        RT.block_on(async move {
            match lightclient.rescan().await {
                Ok(_) => Ok("Launching rescan...".to_string()),
                Err(LightClientError::Offline) => Err(ZingolibError::Offline),
                Err(e) => Err(FailureKind::Rescan.with(chain_text(&e))),
            }
        })
    })
}

#[uniffi::export]
pub fn info_server() -> Result<String, ZingolibError> {
    with_initialized_lightclient(|lightclient| {
        RT.block_on(async move {
            let info = lightclient.info().await.map_err(ffi_error)?;
            // Read from the WALLET's chain rather than the server's, so it
            // agrees with `chain_name_short` and stays right when the two
            // disagree.
            let ironwood_activation = ironwood_activation_height(lightclient.chain_type());
            let mut val = json::JsonValue::from(info);
            val["ironwood_activation_height"] = match ironwood_activation {
                Some(height) => height.into(),
                None => json::JsonValue::Null,
            };
            Ok(val.pretty(2))
        })
    })
}

/// Ironwood (NU6.3) activation height for `chain`, straight from zingolib's
/// consensus parameters — mainnet and testnet delegate to `zcash_protocol`'s
/// table, and regtest reports whatever its `LocalNetwork` was built
/// with. Sourcing it here keeps the app on exactly the schedule the wallet
/// backend transacts against, instead of a copy that has to be kept in step by
/// hand.
fn ironwood_activation_height(chain: ChainType) -> Option<u32> {
    chain
        .activation_height(NetworkUpgrade::Nu6_3)
        .map(u32::from)
}

/// The loaded wallet's chain as the short token the JS layer uses
/// (`ChainNameEnum`: "main" / "test" / "regtest"). Read straight from the
/// wallet, so it is reliable even Offline (no server).
fn chain_name_short(chain: ChainType) -> &'static str {
    match chain {
        ChainType::Mainnet => "main",
        ChainType::Testnet => "test",
        ChainType::Regtest(_) => "regtest",
    }
}

// TODO: rename "get_seed_phrase" or "get_mnemonic_phrase"
// or if other recovery info is being used could rename "get_recovery_info" ?
enum Seed {
    Recoverable {
        recovery_info: wallet::RecoveryInfo,
        chain: ChainType,
    },
    LoadedFromKey,
}

impl Seed {
    fn of(wallet: &wallet::LightWallet) -> Self {
        match wallet.recovery_info() {
            Some(recovery_info) => Self::Recoverable {
                recovery_info,
                chain: wallet.chain_type(),
            },
            None => Self::LoadedFromKey,
        }
    }
}

impl Report for Seed {
    fn report(self) -> Result<String, ZingolibError> {
        match self {
            Self::LoadedFromKey => {
                Err(FailureKind::Read.with("get seed. no mnemonic found. wallet loaded from key."))
            }
            Self::Recoverable {
                recovery_info,
                chain,
            } => {
                // Surface the wallet's own chain alongside the recovery
                // info so the JS layer can track it even Offline.
                let mut val =
                    serde_json::to_value(&recovery_info).unwrap_or(serde_json::Value::Null);
                if let Some(obj) = val.as_object_mut() {
                    obj.insert(
                        "chain_name".to_string(),
                        serde_json::Value::String(chain_name_short(chain).to_string()),
                    );
                }
                serde_json::to_string_pretty(&val).map_err(in_context(
                    FailureKind::Read,
                    "get seed. failed to serialize",
                ))
            }
        }
    }
}

wallet_report!(pub fn get_seed() => report_wallet(Seed::of));

enum ViewingKey {
    Encoded {
        ufvk: String,
        birthday: u32,
        birthday_adjusted_from: Option<u32>,
        chain: ChainType,
    },
    Unavailable(wallet::error::KeyError),
}

impl ViewingKey {
    /// - Panics when the wallet holds no account zero.
    fn of(wallet: &wallet::LightWallet) -> Self {
        let converted: Result<UnifiedFullViewingKey, _> = wallet
            .unified_key_store
            .get(&AccountId::ZERO)
            .expect("account 0 must always exist")
            .try_into();
        match converted {
            Ok(ufvk) => Self::Encoded {
                ufvk: wallet::keys::unified::encode_ufvk(&ufvk, &wallet.chain_type()),
                birthday: u32::from(wallet.birthday()),
                birthday_adjusted_from: wallet.birthday_adjusted_from().map(u32::from),
                chain: wallet.chain_type(),
            },
            Err(unavailable) => Self::Unavailable(unavailable),
        }
    }
}

impl Report for ViewingKey {
    fn report(self) -> Result<String, ZingolibError> {
        match self {
            Self::Encoded {
                ufvk,
                birthday,
                birthday_adjusted_from,
                chain,
            } => {
                let mut val = object! {
                    "ufvk" => ufvk,
                    "birthday" => birthday,
                    "chain_name" => chain_name_short(chain)
                };
                if let Some(from) = birthday_adjusted_from {
                    val["birthday_adjusted_from"] = from.into();
                }
                Ok(val.pretty(2))
            }
            Self::Unavailable(unavailable) => Err(FailureKind::Read.with(chain_text(&unavailable))),
        }
    }
}

wallet_report!(pub fn get_ufvk() => report_wallet(ViewingKey::of));

/// The chain a wallet file was written for: `main`, `test` or `regtest`.
#[uniffi::export]
pub fn read_wallet_chain(wallet_bytes: Vec<u8>) -> Result<String, ZingolibError> {
    let chain = zingolib::wallet::LightWallet::read_chain(&wallet_bytes)
        .map_err(chained(FailureKind::Read))?;
    Ok(match chain {
        ChainType::Mainnet => "main",
        ChainType::Testnet => "test",
        ChainType::Regtest(_) => "regtest",
    }
    .to_string())
}

/// Salvages seed phrase, birthday, and account count from the stable prefix
/// of a wallet file that cannot open.
#[uniffi::export]
pub fn read_wallet_recovery_info(wallet_bytes: Vec<u8>) -> Result<String, ZingolibError> {
    let salvaged = zingolib::wallet::LightWallet::read_recovery_info(wallet_bytes.as_slice())
        .map_err(chained(FailureKind::Read))?;
    serde_json::to_string(&salvaged).map_err(chained(FailureKind::Read))
}

/// Confirms the bytes parse as a complete wallet under one of the supported
/// chains, reporting the failure whose parse reached the deepest byte.
#[uniffi::export]
pub fn validate_wallet_bytes(wallet_bytes: Vec<u8>) -> Result<(), ZingolibError> {
    let chains = [
        ChainType::Mainnet,
        ChainType::Testnet,
        ChainType::DEFAULT_REGTEST,
    ];
    let mut deepest = (0usize, String::from("empty wallet bytes"));
    for chain in chains {
        let mut remaining = wallet_bytes.as_slice();
        match zingolib::wallet::LightWallet::validate(&mut remaining, chain) {
            Ok(()) => return Ok(()),
            Err(e) => {
                let consumed = wallet_bytes.len() - remaining.len();
                if consumed >= deepest.0 {
                    deepest = (consumed, chain_text(&e));
                }
            }
        }
    }
    Err(FailureKind::Read.with(deepest.1))
}

/// The salvage contract: a wallet file cut anywhere past its stable prefix
/// still yields the seed and birthday, and unreadable bytes fail on the
/// typed Read channel.
#[cfg(test)]
mod wallet_salvage_tests {
    use super::*;

    fn stable_prefix() -> Vec<u8> {
        let mut bytes = 42u64.to_le_bytes().to_vec();
        bytes.push(0);
        bytes.push(32);
        bytes.extend([7u8; 32]);
        bytes.extend(2_000_000u32.to_le_bytes());
        bytes.push(1);
        bytes
    }

    #[test]
    fn a_truncated_wallet_salvages_seed_and_birthday() {
        let salvaged = read_wallet_recovery_info(stable_prefix()).unwrap();
        let val: serde_json::Value = serde_json::from_str(&salvaged).unwrap();
        assert_eq!(val["birthday"], 2_000_000);
        assert_eq!(val["no_of_accounts"], 1);
        assert_eq!(val["seed_phrase"].as_str().unwrap().split(' ').count(), 24);
    }

    #[test]
    fn the_cut_point_past_the_prefix_does_not_matter() {
        let mut bytes = stable_prefix();
        bytes.extend([0xAB; 100]);
        let with_tail = read_wallet_recovery_info(bytes).unwrap();
        assert_eq!(
            with_tail,
            read_wallet_recovery_info(stable_prefix()).unwrap()
        );
    }

    #[test]
    fn garbage_fails_on_the_read_channel() {
        for garbage in [vec![0x20; 47], vec![0x28; 40]] {
            assert!(
                read_wallet_recovery_info(garbage)
                    .is_err_and(|error| failed_as(&error, FailureKind::Read))
            );
        }
    }

    #[test]
    fn a_cut_inside_the_prefix_fails_on_the_read_channel() {
        let mut bytes = stable_prefix();
        bytes.truncate(20);
        assert!(
            read_wallet_recovery_info(bytes)
                .is_err_and(|error| failed_as(&error, FailureKind::Read))
        );
    }
}

/// The validation contract: only bytes the full deserializer opens count as
/// an intact wallet, regardless of which chain wrote them.
#[cfg(test)]
mod wallet_validation_tests {
    use super::*;

    fn saved_wallet(chain_hint: &str) -> Vec<u8> {
        init_from_seed(
            "hospital museum valve antique skate museum \
             unfold vocal weird milk scale social vessel identify \
             crowd hospital control album rib bulb path oven civil tank"
                .to_string(),
            2_000_000,
            test_connection("", chain_hint, "Medium"),
        )
        .expect("offline init from seed");
        save_wallet_bytes()
            .expect("save after init")
            .expect("an initialized wallet always yields bytes")
    }

    #[test]
    fn a_saved_wallet_validates_and_every_truncation_fails() {
        let _serial = lock_discipline_tests::serialized();
        let bytes = saved_wallet("main");
        validate_wallet_bytes(bytes.clone()).expect("the saved wallet must validate");

        for cut in [0, 8, bytes.len() / 2, bytes.len() - 1] {
            assert!(
                validate_wallet_bytes(bytes[..cut].to_vec())
                    .is_err_and(|error| failed_as(&error, FailureKind::Read)),
                "the wallet cut to {cut} of {} bytes must fail validation",
                bytes.len()
            );
        }

        validate_wallet_bytes(saved_wallet("test")).expect("the testnet wallet must validate");
    }

    #[test]
    fn bytes_that_pass_the_header_heuristic_still_fail_validation() {
        let mut bytes = 42u64.to_le_bytes().to_vec();
        bytes.extend([0x07; 400]);
        assert!(
            validate_wallet_bytes(bytes).is_err_and(|error| failed_as(&error, FailureKind::Read))
        );
    }
}

/// Switches the wallet to `choice`. On an error nothing changed.
///
/// A running or paused sync restarts, running, on the new indexer, and a stored proposal
/// is dropped (propose again): do not call `stop_sync` before it, nor `run_sync` after it
/// (that fails `SyncAlreadyRunning`).
#[uniffi::export]
pub fn change_server(choice: IndexerChoice) -> Result<String, ZingolibError> {
    with_initialized_lightclient(|lightclient| {
        let choice = indexer_choice(choice)?;
        RT.block_on(async move {
            lightclient
                .choose_indexer(choice)
                .await
                .map_err(|e| match e {
                    lightclient::ChooseIndexerError::NoDefaultIndexer(no_default) => {
                        FailureKind::InvalidInput.with(no_default.to_string())
                    }
                    lightclient::ChooseIndexerError::Connect(connect) => ffi_error(connect.into()),
                })?;
            // An explicit server choice supersedes any URI left pending by the
            // init fallback.
            if let Ok(mut pending) = PENDING_INDEXER_URI.write() {
                *pending = None;
            }
            Ok("server set".to_string())
        })
    })
}

#[uniffi::export]
pub fn default_indexer(chain_hint: String) -> Result<Option<String>, ZingolibError> {
    let chain_type = chain_type_from_hint(&chain_hint)?;
    Ok(config::default_indexer_for(&chain_type).map(|uri| {
        let text = uri.to_string();
        match text.strip_suffix('/') {
            Some(bare) => bare.to_string(),
            None => text,
        }
    }))
}

impl Report for keys::WalletKind {
    fn report(self) -> Result<String, ZingolibError> {
        let (kind, transparent, sapling, orchard) = match self {
            Self::Mnemonic => ("Loaded from seed or mnemonic phrase", true, true, true),
            Self::SpendingKey => ("Loaded from unified spending key", true, true, true),
            Self::ViewingKey {
                transparent,
                sapling,
                orchard,
            } => (
                "Loaded from unified full viewing key",
                transparent,
                sapling,
                orchard,
            ),
            Self::NoKeys => ("No keys found", false, false, false),
        };
        Ok(object! {
            "kind" => kind,
            "transparent" => transparent,
            "sapling" => sapling,
            "orchard" => orchard,
        }
        .pretty(2))
    }
}

#[uniffi::export]
pub fn wallet_kind() -> Result<String, ZingolibError> {
    with_wallet(|wallet| wallet.kind())?
        .map_err(chained(FailureKind::Read))?
        .report()
}

#[uniffi::export]
pub fn parse_address(address: String) -> Result<String, ZingolibError> {
    with_panic_guard(|| {
        if address.is_empty() {
            Err(FailureKind::InvalidInput.with("the address is empty"))
        } else {
            Ok(parse_address_json(&address).pretty(2))
        }
    })
}

#[uniffi::export]
pub fn parse_ufvk(ufvk: String) -> Result<String, ZingolibError> {
    with_panic_guard(|| {
        if ufvk.is_empty() {
            Err(FailureKind::InvalidInput.with("the ufvk is empty"))
        } else {
            Ok(json::stringify_pretty(
                match Ufvk::decode(&ufvk) {
                    Ok((network, _revision, ufvk)) => {
                        let mut pools_available = vec![];
                        for fvk in ufvk.items() {
                            match fvk {
                                zcash_address::unified::Fvk::Orchard(_) => {
                                    pools_available.push("orchard")
                                }
                                zcash_address::unified::Fvk::Sapling(_) => {
                                    pools_available.push("sapling")
                                }
                                zcash_address::unified::Fvk::P2pkh(_) | zcash_address::unified::Fvk::P2sh(_) => {
                                    pools_available.push("transparent")
                                }
                                zcash_address::unified::Fvk::Unknown { .. } => pools_available.push(
                                    "Error: Unknown future protocol. Perhaps you're using old software",
                                ),
                            }
                        }
                        object! {
                            "status" => "success",
                            "chain_name" => match network {
                                NetworkType::Main => "main",
                                NetworkType::Test => "test",
                                NetworkType::Regtest => "regtest",
                            },
                            "address_kind" => "ufvk",
                            "pools_available" => pools_available,
                        }
                    }
                    Err(_) => {
                        object! {
                            "status" => "Invalid viewkey",
                            "chain_name" => json::JsonValue::Null,
                            "address_kind" => json::JsonValue::Null
                        }
                    }
                },
                2,
            ))
        }
    })
}

#[uniffi::export]
pub fn get_version() -> Result<String, ZingolibError> {
    with_panic_guard(|| Ok(zingolib::git_description().to_string()))
}

#[uniffi::export]
pub fn get_messages(address: String) -> Result<String, ZingolibError> {
    with_initialized_lightclient_read(|lightclient| {
        RT.block_on(async move {
            match lightclient
                .messages_containing(Some(address.as_str()))
                .await
            {
                Ok(value_transfers) => Ok(json::JsonValue::from(value_transfers).pretty(2)),
                Err(e) => Err(FailureKind::Read.with(chain_text(&e))),
            }
        })
    })
}

#[uniffi::export]
pub fn get_balance() -> Result<String, ZingolibError> {
    with_initialized_lightclient_read(|lightclient| {
        RT.block_on(async move {
            match lightclient.account_balance(AccountId::ZERO).await {
                Ok(bal) => Ok(json::JsonValue::from(bal).pretty(2)),
                Err(e) => Err(FailureKind::Read.with(chain_text(&e))),
            }
        })
    })
}

#[uniffi::export]
pub fn get_total_memobytes_to_address() -> Result<String, ZingolibError> {
    with_initialized_lightclient_read(|lightclient| {
        RT.block_on(async move {
            match lightclient.do_total_memobytes_to_address().await {
                Ok(total_memo_bytes) => Ok(json::JsonValue::from(total_memo_bytes).pretty(2)),
                Err(e) => Err(FailureKind::Read.with(chain_text(&e))),
            }
        })
    })
}

#[uniffi::export]
pub fn get_total_value_to_address() -> Result<String, ZingolibError> {
    with_initialized_lightclient_read(|lightclient| {
        RT.block_on(async move {
            match lightclient.do_total_value_to_address().await {
                Ok(total_values) => Ok(json::JsonValue::from(total_values).pretty(2)),
                Err(e) => Err(FailureKind::Read.with(chain_text(&e))),
            }
        })
    })
}

#[uniffi::export]
pub fn get_total_spends_to_address() -> Result<String, ZingolibError> {
    with_initialized_lightclient_read(|lightclient| {
        RT.block_on(async move {
            match lightclient.do_total_spends_to_address().await {
                Ok(total_spends) => Ok(json::JsonValue::from(total_spends).pretty(2)),
                Err(e) => Err(FailureKind::Read.with(chain_text(&e))),
            }
        })
    })
}

#[uniffi::export]
pub fn zec_price() -> Result<String, ZingolibError> {
    let fetch = with_initialized_lightclient_read(|lightclient| {
        Ok(lightclient.update_current_price(PRICE_LIMITS))
    })?;
    // AssertUnwindSafe: future owns its state (no lock held, nothing shared left half-written)
    let fetch = std::panic::AssertUnwindSafe(fetch);
    let usd = with_panic_guard(|| RT.block_on(fetch).map(|fetch| fetch.usd).map_err(ffi_error))?;
    Ok(object! { "current_price" => usd }.pretty(2))
}

#[derive(Debug)]
enum Removal {
    Removed,
    InvalidTxid(utils::error::ConversionError),
    Refused(wallet::error::WalletError),
}

impl Removal {
    /// - Removes the transaction from `wallet` when the wallet holds it as failed.
    fn of(wallet: &mut wallet::LightWallet, txid: &str) -> Self {
        match txid_from_hex_encoded_str(txid) {
            Err(invalid) => Self::InvalidTxid(invalid),
            Ok(txid) => match wallet.remove_failed_transaction(txid) {
                Ok(()) => Self::Removed,
                Err(refusal) => Self::Refused(refusal),
            },
        }
    }
}

impl Report for Removal {
    fn report(self) -> Result<String, ZingolibError> {
        match self {
            Self::Removed => Ok("Successfully removed transaction.".to_string()),
            Self::InvalidTxid(invalid) => Err(FailureKind::InvalidInput.with(chain_text(&invalid))),
            Self::Refused(refusal) => Err(FailureKind::Wallet.with(chain_text(&refusal))),
        }
    }
}

wallet_report!(pub fn remove_transaction(txid: String) => report_wallet_mut_with(Removal::of));

/// The most the wallet can show as sendable to `address`. Display only:
/// zingolib sizes it with a send-max proposal, whose amount an ordinary
/// `send` request can still be refused for. A send of this amount travels
/// through `send_all_shielded_funds`, never through `send`.
///
/// A wallet whose sync has never run holds no scan range, so zingolib knows
/// no chain height and refuses to size anything (`ScanRequired`). That is a
/// wallet with nothing to send yet, not a failure: it reports zero, so the
/// Send screen shows a zero rather than an error that stands there for as
/// long as the server is down or the user stays offline.
#[uniffi::export]
pub fn get_spendable_balance_with_address(address: String) -> Result<String, ZingolibError> {
    with_initialized_lightclient_read(|lightclient| {
        let address = ZcashAddress::try_from_encoded(&address).map_err(in_context(
            FailureKind::InvalidInput,
            "unknown address format",
        ))?;
        RT.block_on(async move {
            let bal = match lightclient.max_send_value(address, AccountId::ZERO).await {
                Ok(bal) => bal,
                Err(ProposeSendError::Proposal(refusal))
                    if matches!(
                        *refusal,
                        zcash_client_backend::data_api::error::Error::ScanRequired
                    ) =>
                {
                    Zatoshis::ZERO
                }
                Err(e) => return Err(ffi_error(SendError::from(e).into())),
            };
            Ok(object! { "spendable_balance" => bal.into_u64() }.pretty(2))
        })
    })
}

#[uniffi::export]
pub fn get_spendable_balance_total() -> Result<String, ZingolibError> {
    let balance = with_wallet(|wallet| wallet.shielded_spendable_balance(AccountId::ZERO, false))?
        .map_err(chained(FailureKind::Read))?;
    Ok(object! {
        "spendable_balance" => balance.into_u64(),
    }
    .pretty(2))
}

fn unimplemented_option() -> Result<String, ZingolibError> {
    with_panic_guard(|| Err(FailureKind::Wallet.with("unimplemented")))
}

#[uniffi::export]
pub fn set_option_wallet() -> Result<String, ZingolibError> {
    unimplemented_option()
}

#[uniffi::export]
pub fn get_option_wallet() -> Result<String, ZingolibError> {
    unimplemented_option()
}

#[uniffi::export]
pub fn get_unified_addresses() -> Result<String, ZingolibError> {
    with_initialized_lightclient_read(|lightclient| {
        Ok(RT.block_on(async move { lightclient.unified_addresses_json().await.pretty(2) }))
    })
}

#[uniffi::export]
pub fn get_transparent_addresses() -> Result<String, ZingolibError> {
    with_initialized_lightclient_read(|lightclient| {
        Ok(RT.block_on(async move { lightclient.transparent_addresses_json().await.pretty(2) }))
    })
}

enum NewUnifiedAddress {
    Created {
        address_index: u32,
        has_orchard: bool,
        has_sapling: bool,
        has_transparent: bool,
        encoded_address: String,
    },
    Refused(wallet::error::KeyError),
}

impl NewUnifiedAddress {
    /// - Adds the generated address to `wallet`.
    fn of(wallet: &mut wallet::LightWallet, receivers: &str) -> Self {
        let network = wallet.chain_type();
        let receivers_available = ReceiverSelection {
            orchard: receivers.contains('o'),
            sapling: receivers.contains('z'),
        };
        match wallet.generate_unified_address(receivers_available, AccountId::ZERO) {
            Ok((id, unified_address)) => Self::Created {
                address_index: id.address_index,
                has_orchard: unified_address.has_orchard(),
                has_sapling: unified_address.has_sapling(),
                has_transparent: unified_address.has_transparent(),
                encoded_address: unified_address.encode(&network),
            },
            Err(refusal) => Self::Refused(refusal),
        }
    }
}

impl Report for NewUnifiedAddress {
    fn report(self) -> Result<String, ZingolibError> {
        match self {
            Self::Created {
                address_index,
                has_orchard,
                has_sapling,
                has_transparent,
                encoded_address,
            } => Ok(json::object! {
                "account" => u32::from(AccountId::ZERO),
                "address_index" => address_index,
                "has_orchard" => has_orchard,
                "has_sapling" => has_sapling,
                "has_transparent" => has_transparent,
                "encoded_address" => encoded_address,
            }
            .pretty(2)),
            Self::Refused(refusal) => Err(FailureKind::Wallet.with(chain_text(&refusal))),
        }
    }
}

wallet_report!(
    pub fn create_new_unified_address(receivers: String) => report_wallet_mut_with(NewUnifiedAddress::of)
);

enum NewTransparentAddress {
    Created {
        id: transparent::TransparentAddressId,
        encoded_address: String,
    },
    Refused(wallet::error::KeyError),
}

impl NewTransparentAddress {
    /// - Adds the generated address to `wallet`.
    fn of(wallet: &mut wallet::LightWallet) -> Self {
        Self::generated(wallet, |wallet| {
            wallet.generate_transparent_address(AccountId::ZERO, true)
        })
    }

    /// - Reserves the next refund address in `wallet`, the address a swap
    ///   provider refunds a deposit to.
    fn refund(wallet: &mut wallet::LightWallet) -> Self {
        Self::next_refund(wallet, wallet::LightWallet::generate_refund_addresses)
    }

    fn derived_refund(wallet: &mut wallet::LightWallet) -> Self {
        Self::next_refund(wallet, |wallet, n, account| {
            wallet.derive_refund_addresses(n, account)
        })
    }

    fn next_refund(
        wallet: &mut wallet::LightWallet,
        addresses: impl FnOnce(
            &mut wallet::LightWallet,
            usize,
            AccountId,
        ) -> Result<
            Vec<(transparent::TransparentAddressId, TransparentAddress)>,
            wallet::error::KeyError,
        >,
    ) -> Self {
        Self::generated(wallet, |wallet| {
            addresses(wallet, 1, AccountId::ZERO).map(|addresses| {
                addresses
                    .into_iter()
                    .next()
                    .expect("a request for one address yields one address")
            })
        })
    }

    fn generated(
        wallet: &mut wallet::LightWallet,
        generate: impl FnOnce(
            &mut wallet::LightWallet,
        ) -> Result<
            (transparent::TransparentAddressId, TransparentAddress),
            wallet::error::KeyError,
        >,
    ) -> Self {
        let network = wallet.chain_type();
        match generate(wallet) {
            Ok((id, transparent_address)) => Self::Created {
                id,
                encoded_address: transparent_address.encode(&network),
            },
            Err(refusal) => Self::Refused(refusal),
        }
    }
}

impl Report for NewTransparentAddress {
    fn report(self) -> Result<String, ZingolibError> {
        match self {
            Self::Created {
                id,
                encoded_address,
            } => Ok(json::object! {
                "account" => u32::from(id.account_id()),
                "address_index" => id.address_index().index(),
                "scope" => id.scope().to_string(),
                "encoded_address" => encoded_address,
            }
            .pretty(2)),
            Self::Refused(refusal) => Err(FailureKind::Wallet.with(chain_text(&refusal))),
        }
    }
}

wallet_report!(
    pub fn create_new_transparent_address() => report_wallet_mut(NewTransparentAddress::of)
);

wallet_report!(
    pub fn reserve_refund_address() => report_wallet_mut(NewTransparentAddress::refund)
);

wallet_report!(
    pub fn derive_refund_address() => report_wallet_mut(NewTransparentAddress::derived_refund)
);

#[cfg(test)]
mod refund_address_tests {
    use super::*;
    use zcash_keys::keys::transparent::NonHardenedChildIndex;

    #[test]
    fn a_reserved_refund_address_reports_the_refund_scope() {
        let id = transparent::TransparentAddressId::new(
            AccountId::ZERO,
            transparent::TransparentScope::Refund,
            NonHardenedChildIndex::ZERO,
        );
        let encoded_address = TransparentAddress::PublicKeyHash([7; 20])
            .encode(&zingolib::config::ChainType::Mainnet);
        let report = NewTransparentAddress::Created {
            id,
            encoded_address,
        }
        .report()
        .expect("a created address always reports");
        let parsed = json::parse(&report).expect("the report is JSON");
        assert_eq!(parsed["account"].as_u32(), Some(0));
        assert_eq!(parsed["address_index"].as_u32(), Some(0));
        assert_eq!(parsed["scope"].as_str(), Some("refund"));
        assert!(
            parsed["encoded_address"]
                .as_str()
                .is_some_and(|address| address.starts_with("t1"))
        );
    }
}

#[uniffi::export]
pub fn check_my_address(address: String) -> Result<String, ZingolibError> {
    let address = ZcashAddress::try_from_encoded(&address).map_err(in_context(
        FailureKind::InvalidInput,
        "unknown address format",
    ))?;
    let ownership = with_wallet(|wallet| wallet.address_ownership(&address))?
        .map_err(chained(FailureKind::Wallet))?;
    Ok(AddressOwnership::json(ownership.as_ref()).pretty(2))
}

#[uniffi::export]
pub fn get_wallet_save_required() -> Result<String, ZingolibError> {
    with_initialized_lightclient_read(|lightclient| {
        Ok(RT.block_on(async move {
            let save_required = lightclient.is_save_required().await;
            object! { "save_required" => save_required }.pretty(2)
        }))
    })
}

#[uniffi::export]
pub fn set_config_wallet_to_test() -> Result<String, ZingolibError> {
    with_panic_guard(|| {
        let mut guard = LIGHTCLIENT
            .write()
            .map_err(|_| ZingolibError::LightclientLockPoisoned)?;
        if let Some(lightclient) = &mut *guard {
            Ok(RT.block_on(async move {
                let mut wallet = lightclient.wallet().write().await;
                wallet.wallet_settings.min_confirmations = NonZeroU32::try_from(1).unwrap();
                wallet.wallet_settings.sync_config.performance_level = PerformanceLevel::Medium;
                wallet.mark_dirty();
                "Successfully set config wallet to test. (1 - Medium)".to_string()
            }))
        } else {
            Err(ZingolibError::LightclientNotInitialized)
        }
    })
}

#[uniffi::export]
pub fn set_config_wallet_to_prod(settings: SyncSettings) -> Result<String, ZingolibError> {
    with_initialized_lightclient(|lightclient| {
        let level = performance_level(&settings.performance_level)
            .ok_or_else(|| FailureKind::InvalidInput.with("not a valid performance level"))?;
        let min_confirmations = NonZeroU32::try_from(settings.min_confirmations).map_err(|_| {
            FailureKind::InvalidInput.with("min_confirmations must be greater than 0")
        })?;
        RT.block_on(async move {
            let mut wallet = lightclient.wallet().write().await;
            wallet.wallet_settings.min_confirmations = min_confirmations;
            wallet.wallet_settings.sync_config.performance_level = level;
            wallet.mark_dirty();
            Ok("Successfully set config wallet to prod.".to_string())
        })
    })
}

#[uniffi::export]
pub fn get_config_wallet_performance() -> Result<String, ZingolibError> {
    let performance_level = performance_level_name(with_wallet(|wallet| {
        wallet.wallet_settings.sync_config.performance_level
    })?)?;
    Ok(object! { "performance_level" => performance_level }.pretty(2))
}

#[uniffi::export]
pub fn get_wallet_version() -> Result<String, ZingolibError> {
    let (current_version, read_version) =
        with_wallet(|wallet| (wallet.current_version(), wallet.read_version()))?;
    Ok(object! {
        "current_version" => current_version,
        "read_version" => read_version
    }
    .pretty(2))
}

// internal use
fn interpret_memo_string(memo_str: String) -> Result<MemoBytes, String> {
    // If the string starts with an "0x", and contains only hex chars ([a-f0-9]+) then
    // interpret it as a hex
    let s_bytes = if memo_str.to_lowercase().starts_with("0x") {
        match hex::decode(&memo_str[2..memo_str.len()]) {
            Ok(data) => data,
            Err(_) => Vec::from(memo_str.as_bytes()),
        }
    } else {
        Vec::from(memo_str.as_bytes())
    };

    MemoBytes::from_bytes(&s_bytes)
        .map_err(|_| format!("creating output. Memo '{:?}' is too long", memo_str))
}

fn shielded_pool_name(pool: ShieldedPool) -> &'static str {
    match pool {
        ShieldedPool::Sapling => "sapling",
        ShieldedPool::Orchard => "orchard",
        ShieldedPool::Ironwood => "ironwood",
    }
}

fn pool_name(pool: PoolType) -> &'static str {
    match pool {
        PoolType::Transparent => "transparent",
        PoolType::Shielded(shielded) => shielded_pool_name(shielded),
    }
}

fn push_pool(pools: &mut Vec<&'static str>, pool: &'static str) {
    if !pools.contains(&pool) {
        pools.push(pool);
    }
}

fn proposal_source_pools<FeeRuleT, NoteRef>(
    proposal: &Proposal<FeeRuleT, NoteRef>,
) -> Vec<&'static str> {
    let mut pools = Vec::new();
    for step in proposal.steps() {
        if !step.transparent_inputs().is_empty() {
            push_pool(&mut pools, "transparent");
        }
        if let Some(inputs) = step.shielded_inputs() {
            for note in inputs.notes() {
                push_pool(&mut pools, shielded_pool_name(note.note().pool()));
            }
        }
    }
    pools
}

fn proposal_destination_pools<FeeRuleT, NoteRef>(
    proposal: &Proposal<FeeRuleT, NoteRef>,
) -> Vec<&'static str> {
    let mut pools = Vec::new();
    for step in proposal.steps() {
        for pool in step.payment_pools().values() {
            push_pool(&mut pools, pool_name(*pool));
        }
    }
    pools
}

/// The request `send` and `preview_send` take: a JSON list of
/// `{ address, amount, memo? }` receivers.
fn send_request_from_json(send_json: &str) -> Result<TransactionRequest, ZingolibError> {
    let json_args = json::parse(send_json).map_err(in_context(
        FailureKind::InvalidInput,
        "it is not a valid JSON",
    ))?;

    let mut receivers = Receivers::new();
    for j in json_args.members() {
        let recipient_address = match j["address"].as_str() {
            Some(addr) => ZcashAddress::try_from_encoded(addr)
                .map_err(in_context(FailureKind::InvalidInput, "invalid address"))?,
            None => {
                return Err(FailureKind::InvalidInput.with("missing address"));
            }
        };

        let amount = match j["amount"].as_u64() {
            Some(a) => Zatoshis::from_u64(a)
                .map_err(in_context(FailureKind::InvalidInput, "invalid amount"))?,
            None => {
                return Err(FailureKind::InvalidInput.with("missing amount"));
            }
        };

        let memo = match j["memo"].as_str() {
            Some(m) => Some(
                interpret_memo_string(m.to_string())
                    .map_err(|e| FailureKind::InvalidInput.with(format!("invalid memo: {e}")))?,
            ),
            None => None,
        };

        receivers.push(zingolib::data::receivers::Receiver {
            recipient_address,
            amount,
            memo,
        });
    }

    transaction_request_from_receivers(receivers)
        .map_err(in_context(FailureKind::InvalidInput, "request error"))
}

/// The arguments `send_all_shielded_funds` and `preview_send_all_shielded_funds` take: the recipient, and
/// a memo that is none for the empty string.
fn send_all_request(
    address: String,
    memo: String,
) -> Result<(ZcashAddress, Option<MemoBytes>), ZingolibError> {
    let address = ZcashAddress::try_from_encoded(&address)
        .map_err(in_context(FailureKind::InvalidInput, "invalid address"))?;
    let memo = if memo.is_empty() {
        None
    } else {
        Some(
            interpret_memo_string(memo)
                .map_err(|e| FailureKind::InvalidInput.with(format!("invalid memo: {e}")))?,
        )
    };
    Ok((address, memo))
}

/// The answer `send` and `preview_send` share: the fee and the pools the
/// proposal moves value between.
fn send_answer(
    proposed: Result<ProportionalFeeProposal, ProposeSendError>,
) -> Result<String, ZingolibError> {
    let proposal = proposed.map_err(|e| ffi_error(SendError::from(e).into()))?;
    let fee = total_fee(&proposal).map_err(chained(FailureKind::Send))?;
    Ok(object! {
        "fee" => fee.into_u64(),
        "source_pools" => proposal_source_pools(&proposal),
        "destination_pools" => proposal_destination_pools(&proposal),
    }
    .pretty(2))
}

/// The answer `send_all_shielded_funds` and `preview_send_all_shielded_funds` share: `send`'s, plus the
/// amount the recipient receives.
fn send_all_answer(
    proposed: Result<ProportionalFeeProposal, ProposeSendError>,
) -> Result<String, ZingolibError> {
    let proposal = proposed.map_err(|e| ffi_error(SendError::from(e).into()))?;
    let fee = total_fee(&proposal).map_err(chained(FailureKind::Send))?;
    let amount = proposal_recipient_amount(&proposal);
    Ok(object! {
        "amount" => amount.into_u64(),
        "fee" => fee.into_u64(),
        "source_pools" => proposal_source_pools(&proposal),
        "destination_pools" => proposal_destination_pools(&proposal),
    }
    .pretty(2))
}

/// The answer `shield` and `preview_shield` share: the value shielded and
/// the fee.
fn shield_answer(
    proposed: Result<ProportionalFeeShieldProposal, ProposeShieldError>,
) -> Result<String, ZingolibError> {
    let proposal = proposed.map_err(|e| ffi_error(SendError::from(e).into()))?;
    if proposal.steps().len() != 1 {
        return Err(FailureKind::InvalidInput
            .with("shielding transactions should not have multiple proposal steps"));
    }
    let step = proposal.steps().first();
    let value_to_shield = step
        .balance()
        .proposed_change()
        .iter()
        .try_fold(Zatoshis::ZERO, |acc, c| acc + c.value())
        .ok_or_else(|| {
            FailureKind::InvalidInput.with("shield amount outside valid range of zatoshis")
        })?;
    let fee = step.balance().fee_required();
    Ok(object! {
        "value_to_shield" => value_to_shield.into_u64(),
        "fee" => fee.into_u64(),
    }
    .pretty(2))
}

/// Proposes a transfer, for `confirm` to transmit. Answers the fee and the
/// pools, what `preview_send` answers without proposing.
///
/// The stored proposal holds sync paused until it is settled: `confirm`
/// transmits it, `decline` drops it. Nothing else resumes a continuous sync
/// session, so a caller that only wants the fee calls `preview_send`.
#[uniffi::export]
pub fn send(send_json: String) -> Result<String, ZingolibError> {
    let request = send_request_from_json(&send_json)?;
    with_initialized_lightclient(|lightclient| {
        send_answer(RT.block_on(lightclient.propose_send(request, AccountId::ZERO)))
    })
}

/// `send`'s answer for `send_json`, without storing a proposal or pausing
/// sync: the fee and pools to show while the user is still deciding. The
/// request is not sendable from here; `send` proposes it.
#[uniffi::export]
pub fn preview_send(send_json: String) -> Result<String, ZingolibError> {
    let request = send_request_from_json(&send_json)?;
    with_initialized_lightclient_read(|lightclient| {
        send_answer(RT.block_on(lightclient.preview_send(request, AccountId::ZERO)))
    })
}

/// Proposes a transfer of the shielded spendable balance, or of the most
/// valuable notes that fit one transaction, to `address`, for `confirm` to
/// transmit. The propose phase of a MAX send:
/// `send` cannot carry it, because the amount `get_spendable_balance_with_address`
/// reports is sized by a send-max proposal that an ordinary send request can
/// be refused for (zingolib's `max_send_value` is display-only).
///
/// Returns the same shape as `send`, plus `amount`: what the recipient
/// actually receives, which the caller writes back into the amount field so
/// the figure shown is the figure sent.
///
/// The stored proposal holds sync paused until `confirm` or `decline`
/// settles it, as `send`'s does; `preview_send_all_shielded_funds` shows the same figures
/// without proposing.
#[uniffi::export]
pub fn send_all_shielded_funds(address: String, memo: String) -> Result<String, ZingolibError> {
    let (address, memo) = send_all_request(address, memo)?;
    with_initialized_lightclient(|lightclient| {
        send_all_answer(RT.block_on(lightclient.propose_send_all_shielded_funds(
            address,
            memo,
            AccountId::ZERO,
        )))
    })
}

/// `send_all_shielded_funds`'s answer, without storing a proposal or pausing sync.
#[uniffi::export]
pub fn preview_send_all_shielded_funds(
    address: String,
    memo: String,
) -> Result<String, ZingolibError> {
    let (address, memo) = send_all_request(address, memo)?;
    with_initialized_lightclient_read(|lightclient| {
        send_all_answer(RT.block_on(lightclient.preview_send_all_shielded_funds(
            address,
            memo,
            AccountId::ZERO,
        )))
    })
}

/// The value the send-all recipient receives. A send to a TEX address travels
/// in two steps, and the recipient's payment rides the last one, so the
/// lookup reads that step rather than the first.
fn proposal_recipient_amount<FeeRuleT, NoteRef>(
    proposal: &Proposal<FeeRuleT, NoteRef>,
) -> Zatoshis {
    proposal
        .steps()
        .last()
        .transaction_request()
        .payments()
        .get(&0)
        .and_then(|payment| payment.amount())
        .unwrap_or(Zatoshis::ZERO)
}

/// Proposes a shield of the transparent balance, for `confirm` to transmit.
/// Answers the value shielded and the fee.
///
/// The stored proposal holds sync paused until `confirm` or `decline`
/// settles it, as `send`'s does. A caller that only wants the fee, such as
/// a screen that shows it whenever transparent funds confirm, calls
/// `preview_shield` instead (#3104).
#[uniffi::export]
pub fn shield() -> Result<String, ZingolibError> {
    with_initialized_lightclient(|lightclient| {
        shield_answer(RT.block_on(lightclient.propose_shield(AccountId::ZERO)))
    })
}

/// `shield`'s answer, without storing a proposal or pausing sync.
#[uniffi::export]
pub fn preview_shield() -> Result<String, ZingolibError> {
    with_initialized_lightclient_read(|lightclient| {
        shield_answer(RT.block_on(lightclient.preview_shield(AccountId::ZERO)))
    })
}

/// - Builds and transmits the stored proposal's transactions.
/// - Restores the sync engine to the mode it held before the proposal.
async fn transmit_stored_proposal(lightclient: &mut LightClient) -> Result<String, ZingolibError> {
    let txids = lightclient
        .send_stored_proposal(true)
        .await
        .map_err(ffi_error)?;
    Ok(
        object! { "txids" => txids.iter().map(|txid| txid.to_string()).collect::<Vec<_>>() }
            .pretty(2),
    )
}

/// Transmits the stored proposal, the go-ahead of the two-call send, and
/// lets sync resume. `decline` is the other way to settle it.
#[uniffi::export]
pub fn confirm() -> Result<String, ZingolibError> {
    with_initialized_lightclient(|lightclient| RT.block_on(transmit_stored_proposal(lightclient)))
}

/// Drops the proposal `send`, `send_all_shielded_funds` or `shield` stored, without
/// transmitting it, and lets sync resume. The counterpart of `confirm`.
/// Succeeds with no proposal stored.
#[uniffi::export]
pub fn decline() -> Result<String, ZingolibError> {
    with_initialized_lightclient(|lightclient| {
        RT.block_on(lightclient.clear_proposal());
        Ok("Proposal declined.".to_string())
    })
}

/// - Stores an OP_RETURN proposal in the wallet, pausing sync while it is built.
/// - Transmits the deshield, then the vault payment that carries the memo.
/// - Leaves the proposal stored, with the deshield's txid, when the vault
///   payment fails after the deshield was transmitted.
#[uniffi::export]
pub fn send_swap_deposit(
    vault_address: String,
    amount: u64,
    memo_hex: String,
) -> Result<String, ZingolibError> {
    with_initialized_lightclient(|lightclient| {
        RT.block_on(async move {
            let amount = Zatoshis::from_u64(amount)
                .map_err(in_context(FailureKind::InvalidInput, "invalid amount"))?;
            let memo = hex::decode(&memo_hex)
                .map_err(in_context(FailureKind::InvalidInput, "invalid memo hex"))?;
            let memo = wallet::transparent::OpReturnData::new(memo)
                .map_err(in_context(FailureKind::InvalidInput, "invalid memo"))?;
            let vault_address = ZcashAddress::try_from_encoded(&vault_address).map_err(
                in_context(FailureKind::InvalidInput, "unknown address format"),
            )?;
            lightclient
                .propose_send_with_op_return(vault_address, amount, memo, AccountId::ZERO)
                .await
                .map_err(ffi_error)?;
            transmit_stored_proposal(lightclient).await
        })
    })
}

/// Plans an immediate drain of the account's Orchard pool into Ironwood. Pure
/// and deterministic: nothing is signed or broadcast, so the plan can be shown
/// to the user for consent first. Mirror of `send`'s propose phase.
///
/// Returns, on success, the drain plan as JSON:
/// `{ transactions: [{ inputs: [u64], output: u64, fee: u64 }], migrated,
/// fee, residual }` (all zatoshis). Each transaction spends its `inputs`
/// Orchard notes into a single Ironwood `output`; the fee is `sum(inputs) -
/// output`. An empty `transactions` array means there is nothing worth
/// migrating.
#[uniffi::export]
pub fn plan_orchard_drain() -> Result<String, ZingolibError> {
    with_initialized_lightclient(|lightclient| {
        RT.block_on(async move {
            let plan = lightclient
                .plan_immediate_migration(AccountId::ZERO)
                .await
                .map_err(ffi_error)?;
            let transactions = plan
                .transactions
                .iter()
                .map(|tx| {
                    object! {
                        "inputs" => tx.inputs.clone(),
                        "output" => tx.output,
                        "fee" => tx.fee(),
                    }
                })
                .collect::<Vec<_>>();
            Ok(object! {
                "transactions" => transactions,
                "migrated" => plan.migrated,
                "fee" => plan.fee,
                "residual" => plan.residual,
            }
            .pretty(2))
        })
    })
}

/// Spends every spendable Orchard note in the account into the Ironwood pool in
/// one round of transactions, broadcasting them all at once. This is the
/// *migrate immediately* path (`plan_orchard_drain` executed): the amount
/// crossing the pool boundary is visible on-chain, so the caller must have
/// disclosed that. Mirror of `confirm`'s broadcast phase.
///
/// Uses zingolib's `quick_immediate_migration`, the send-shaped mobile entry
/// point. It pauses our continuous background sync internally, plans against
/// current wallet state, builds and transmits every drain transaction, then
/// restores sync before it returns (`resume_sync: true`). No self-sync, no
/// reconcile loop, matching `send`/`shield`. The older
/// `migrate_immediately_presynced` (guard parameter) is a Rust-internal form
/// and no longer crosses the FFI.
///
/// Returns, on success, `{ txids: [..], migrated, fee, residual }` (values in
/// zatoshis). Notes worth at most the sweep minimum are left behind and
/// reported as `residual`.
#[uniffi::export]
pub fn drain_orchard_to_ironwood() -> Result<String, ZingolibError> {
    with_initialized_lightclient(|lightclient| {
        // Publish this drain's progress handle to the DRAIN_PROGRESS side
        // channel *before* the block_on. We hold LIGHTCLIENT.write() for the
        // whole drain, so a concurrent `drain_status` poll must read this
        // handle (an independent Arc) rather than the lightclient. The handle
        // reads idle (`null`) until the drain arms it after planning.
        if let Ok(mut progress) = DRAIN_PROGRESS.write() {
            *progress = Some(lightclient.immediate_migration_progress_handle());
        }
        let out = RT.block_on(async move {
            // quick_immediate_migration holds the pause internally: it plans,
            // builds, and transmits under one stable wallet state, then resumes
            // sync on return. resume_sync: true is the normal case.
            let report = lightclient
                .quick_immediate_migration(AccountId::ZERO, true)
                .await
                .map_err(ffi_error)?;
            Ok(object! {
                "txids" => report.txids.iter().map(|txid| txid.to_string()).collect::<Vec<_>>(),
                "migrated" => report.migrated,
                "fee" => report.fee,
                "residual" => report.residual,
            }
            .pretty(2))
        });
        // Drop the stale handle. The drain's own scope guard already reset
        // the snapshot to idle on the way out, so a late poll reads `null`
        // whether or not this clear has landed yet.
        if let Ok(mut progress) = DRAIN_PROGRESS.write() {
            *progress = None;
        }
        out
    })
}

/// A snapshot of the in-flight immediate drain's progress, for rendering
/// "Building i/N" then "Broadcasting i/N" after the user presses Accept. Reads
/// the DRAIN_PROGRESS side channel only, never LIGHTCLIENT, so it stays
/// responsive while `drain_orchard_to_ironwood` holds the lightclient lock
/// across its whole build-and-broadcast loop.
///
/// Returns, while a drain runs:
/// `{ total, built, sent, phase }` where `phase` is `"building"` or
/// `"transmitting"` and the counts are `0..=total`. Returns JSON `null` when no
/// drain is in flight (before it starts, or once it has finished).
#[uniffi::export]
pub fn drain_status() -> Result<String, ZingolibError> {
    with_panic_guard(|| {
        // Snapshot under a brief read lock, then drop it: the drain only touches
        // DRAIN_PROGRESS at its very start and end, so this never blocks on the
        // long-running drain the way a LIGHTCLIENT read would.
        let status = {
            let progress = DRAIN_PROGRESS
                .read()
                .map_err(|_| ZingolibError::SideChannelPoisoned)?;
            progress.as_ref().and_then(|handle| handle.status())
        };
        Ok(match status {
            Some(s) => {
                use zingolib::lightclient::migrate::ImmediateMigrationPhase;
                object! {
                    "total" => s.total,
                    "built" => s.built,
                    "sent" => s.sent,
                    "phase" => match s.phase {
                        ImmediateMigrationPhase::Building => "building",
                        ImmediateMigrationPhase::Transmitting => "transmitting",
                    },
                }
                .pretty(2)
            }
            None => json::JsonValue::Null.pretty(2),
        })
    })
}

// ----- ZIP 318 private migration: what an older client left in flight -----

fn migration_phase_json(phase: &MigrationPhase) -> json::JsonValue {
    match phase {
        MigrationPhase::Planned => object! { "kind" => "planned" },
        MigrationPhase::NoteSplitting {
            round,
            pending_txids,
        } => object! {
            "kind" => "note_splitting",
            "round" => *round,
            "pending_txids" => pending_txids
                .iter()
                .map(|txid| txid.to_string())
                .collect::<Vec<_>>(),
        },
        MigrationPhase::PartsScheduled => object! { "kind" => "parts_scheduled" },
        MigrationPhase::Complete { residual } => object! {
            "kind" => "complete",
            "residual" => *residual,
        },
    }
}

/// The migration's progress, arranged for direct rendering. ZIP 318 requires
/// showing `orchard_confirmed_spendable` (the Orchard-pool figure
/// specifically) while a migration is in flight.
///
/// Returns `{ orchard_confirmed_spendable, phase, parts_total,
/// parts_confirmed, parts_broadcast, value_total, value_migrated,
/// per_bucket, bucket_modulus,
/// upcoming_windows: [{ bucket_index, boundary, part_ids, denominations,
/// window_opens_unix_time, latest_target_unix_time }], due_now }`.
/// `parts_broadcast` counts parts submitted but not yet mined (the sent,
/// in-flight batch); they sit outside `upcoming_windows` and `due_now` and
/// clear into the confirmed figures as parts mine. `phase` is `null`
/// when no migration is in progress, else `{ kind }` with per-kind fields
/// (`round`/`pending_txids` while note splitting, `residual` when complete).
/// `denominations` (zatoshis) mirror `part_ids` element-for-element, so a
/// schedule screen renders each window's batch without a second call.
/// `due_now` is the batch the client can broadcast this instant (`{ boundary,
/// part_ids, denominations }`) or `null` when a send would build nothing; it
/// carries the current window, which `upcoming_windows` (future windows only)
/// omits.
#[uniffi::export]
pub fn migration_status() -> Result<String, ZingolibError> {
    with_initialized_lightclient_read(|lightclient| {
        RT.block_on(async move {
            let status = lightclient.migration_status().await.map_err(ffi_error)?;
            // Join each window's part ids to their denominations (and
            // pick up the effective cadence) from the persisted
            // migration state; BroadcastWindow alone carries only ids.
            let (denoms_by_id, per_bucket, bucket_modulus, parts_broadcast) = {
                let wallet = lightclient.wallet().read().await;
                match &wallet.migration {
                    Some(state) => {
                        // Parts submitted to the network but not yet mined: the
                        // sent, in-flight batch. The confirmed figures gate on
                        // mining, so without this a client cannot tell "batch
                        // sent, confirming" from "batch never sent" (both leave
                        // due_now null and parts_confirmed unchanged).
                        let parts_broadcast = state
                            .parts
                            .iter()
                            .filter(|part| matches!(part.state, PartState::Broadcast))
                            .count() as u32;
                        (
                            state
                                .parts
                                .iter()
                                .map(|part| (part.id.0, part.denomination))
                                .collect::<std::collections::HashMap<_, _>>(),
                            Some(state.params.k_max),
                            state.params.bucket_modulus,
                            parts_broadcast,
                        )
                    }
                    None => (
                        std::collections::HashMap::new(),
                        None,
                        MigrationParams::provisional(wallet.chain_type()).bucket_modulus,
                        0,
                    ),
                }
            };
            let upcoming_windows = status
                .upcoming_windows
                .iter()
                .map(|window| {
                    object! {
                        "bucket_index" => window.bucket_index,
                        "boundary" => u32::from(window.boundary),
                        "part_ids" => window
                            .part_ids
                            .iter()
                            .map(|id| id.0)
                            .collect::<Vec<_>>(),
                        "denominations" => window
                            .part_ids
                            .iter()
                            .map(|id| denoms_by_id.get(&id.0).copied().unwrap_or(0))
                            .collect::<Vec<_>>(),
                        "window_opens_unix_time" => window.window_opens_unix_time,
                        "latest_target_unix_time" => window.latest_target_unix_time,
                    }
                })
                .collect::<Vec<_>>();
            // The window the chain is currently inside, which upcoming_windows
            // structurally omits (it lists future windows only). `null` when a
            // send this instant would build nothing, so the client's Send
            // action gates on it being present.
            let due_now = match &status.due_now {
                Some(batch) => object! {
                    "boundary" => u32::from(batch.boundary),
                    "part_ids" => batch
                        .part_ids
                        .iter()
                        .map(|id| id.0)
                        .collect::<Vec<_>>(),
                    "denominations" => batch.denominations.clone(),
                },
                None => json::JsonValue::Null,
            };
            Ok(object! {
                "orchard_confirmed_spendable" => status.orchard_confirmed_spendable,
                "phase" => match &status.phase {
                    Some(phase) => migration_phase_json(phase),
                    None => json::JsonValue::Null,
                },
                "parts_total" => status.parts_total,
                "parts_confirmed" => status.parts_confirmed,
                "parts_broadcast" => parts_broadcast,
                "value_total" => status.value_total,
                "value_migrated" => status.value_migrated,
                "per_bucket" => per_bucket,
                "bucket_modulus" => bucket_modulus,
                "upcoming_windows" => upcoming_windows,
                "due_now" => due_now,
            }
            .pretty(2))
        })
    })
}

/// Classifies every part against the local chain view, applies what is safe
/// unattended (promotions, expiries, rebuilds, completion) and returns what
/// needs the app. Call on every launch; never syncs, offline-safe.
///
/// Returns `{ actions: [{ action, ... }] }`. The app-facing ones:
/// `continue_note_splitting` / `retry_split { txid }` (drive the splitting
/// loop), `await_split_confirmation` (sync first), `prompt_catch_up { parts }`
/// (folded into the next execute tap in manual mode), `replan_remainder`
/// (fresh consent required). The rest report what was applied unattended.
#[uniffi::export]
pub fn reconcile_migration() -> Result<String, ZingolibError> {
    with_initialized_lightclient(|lightclient| {
        RT.block_on(async move {
            let report = lightclient.reconcile_migration().await.map_err(ffi_error)?;
            let actions = report
                .actions
                .iter()
                .map(|action| match action {
                    RecommendedAction::AwaitSplitConfirmation => {
                        object! { "action" => "await_split_confirmation" }
                    }
                    RecommendedAction::RetrySplit { txid } => object! {
                        "action" => "retry_split",
                        "txid" => txid.to_string(),
                    },
                    RecommendedAction::ContinueNoteSplitting => {
                        object! { "action" => "continue_note_splitting" }
                    }
                    RecommendedAction::PromoteConfirmed { part, .. } => object! {
                        "action" => "promote_confirmed",
                        "part" => part.0,
                    },
                    RecommendedAction::Rebuild { part } => object! {
                        "action" => "rebuild",
                        "part" => part.0,
                    },
                    RecommendedAction::MarkInvalidated { part } => object! {
                        "action" => "mark_invalidated",
                        "part" => part.0,
                    },
                    RecommendedAction::ReplanRemainder => {
                        object! { "action" => "replan_remainder" }
                    }
                    RecommendedAction::PromptCatchUp { parts, .. } => object! {
                        "action" => "prompt_catch_up",
                        "parts" => parts.iter().map(|id| id.0).collect::<Vec<_>>(),
                    },
                    RecommendedAction::MarkComplete { residual } => object! {
                        "action" => "mark_complete",
                        "residual" => *residual,
                    },
                })
                .collect::<Vec<_>>();
            Ok(object! { "actions" => actions }.pretty(2))
        })
    })
}

/// Abandons the in-progress migration: confirmed parts stand, pending ones
/// are dropped and their notes released. The wallet then offers a fresh plan
/// for whatever Orchard balance remains.
///
/// Returns `{ cancelled: true }`; failure throws typed.
#[uniffi::export]
pub fn cancel_ironwood_migration() -> Result<String, ZingolibError> {
    with_initialized_lightclient(|lightclient| {
        RT.block_on(async move {
            lightclient
                .cancel_ironwood_migration()
                .await
                .map_err(ffi_error)?;
            Ok(object! { "cancelled" => true }.pretty(2))
        })
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum UplinkStatus {
    Connecting,
    Fast,
    Connected,
    Degraded,
    Slow,
    ServerOverloaded,
    ServerOffline,
    NoConnection,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum UplinkSeverity {
    Good,
    Warn,
    Bad,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct UplinkSummary {
    pub status: UplinkStatus,
    pub label: String,
    pub severity: UplinkSeverity,
}

fn uplink_summary(status: zingolib::netutils::UplinkStatus) -> UplinkSummary {
    use zingolib::netutils::{Severity, UplinkStatus as Status};
    UplinkSummary {
        status: match status {
            Status::Connecting => UplinkStatus::Connecting,
            Status::Fast => UplinkStatus::Fast,
            Status::Connected => UplinkStatus::Connected,
            Status::Degraded => UplinkStatus::Degraded,
            Status::Slow => UplinkStatus::Slow,
            Status::ServerOverloaded => UplinkStatus::ServerOverloaded,
            Status::ServerOffline => UplinkStatus::ServerOffline,
            Status::NoConnection => UplinkStatus::NoConnection,
        },
        label: status.to_string(),
        severity: match status.severity() {
            Severity::Good => UplinkSeverity::Good,
            Severity::Warn => UplinkSeverity::Warn,
            Severity::Bad => UplinkSeverity::Bad,
        },
    }
}

/// The Nym client's state. A transmission or a price fetch goes out only
/// while it is `Ready` or `Stalled`; the client restarts itself from every
/// state but `Ready` and `Stopped`.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum NymStatus {
    Starting,
    /// A test message crossed the mixnet and came back within the last 30
    /// seconds.
    Ready,
    /// The last test message is overdue. Requests are still sent; the client
    /// restarts if the next one is missed too.
    Stalled,
    /// `attempt` consecutive starts have failed or lost their connection,
    /// the last one for `cause`. The next start follows a pause.
    Reconnecting {
        attempt: u32,
        cause: String,
    },
    Stopped,
}

fn nym_report(status: zingolib::netutils::NymStatus) -> NymStatus {
    use zingolib::netutils::NymStatus as Status;
    match status {
        Status::Starting => NymStatus::Starting,
        Status::Ready => NymStatus::Ready,
        Status::Stalled => NymStatus::Stalled,
        Status::Reconnecting { attempt, cause } => NymStatus::Reconnecting { attempt, cause },
        Status::Stopped => NymStatus::Stopped,
    }
}

/// The session's network state: `indexer` is the link to the indexer that
/// sync reads through, and `nym` is the Nym client that transmissions and
/// price fetches go through, `None` with the mixnet off.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct NetworkStatus {
    pub indexer: UplinkSummary,
    pub nym: Option<NymStatus>,
}

fn network_report(status: zingolib::netutils::NetworkStatus) -> NetworkStatus {
    NetworkStatus {
        indexer: uplink_summary(status.indexer),
        nym: status.nym.map(nym_report),
    }
}

/// The session's current network state, `None` while the client is offline.
/// Read under the read lock, so it answers while a sync or a save runs. Read it
/// again after `os_reported_change()` and on a timer. zingolib redials and
/// restarts the Nym client by itself: do not retry on a bad status.
#[uniffi::export]
pub fn network_status() -> Result<Option<NetworkStatus>, ZingolibError> {
    with_initialized_lightclient_read(|lightclient| {
        Ok(lightclient
            .network_status()
            .borrow()
            .clone()
            .map(network_report))
    })
}

/// Tells zingolib the network changed. On Android, call it from every
/// `ConnectivityManager` default-network callback (`onAvailable`, `onLost`,
/// `onCapabilitiesChanged`, `onLinkPropertiesChanged`): Android has no route
/// monitor, so without it a network move goes unnoticed. Other platforms need
/// no call. Does nothing while offline.
#[uniffi::export]
pub fn os_reported_change() -> Result<(), ZingolibError> {
    with_initialized_lightclient_read(|lightclient| {
        lightclient.os_reported_change();
        Ok(())
    })
}

/// Bounds of one `nym_http_get` or `nym_http_post`, taken as given: `timeout_ms`
/// covers the whole call and is never stretched on a slow link (a fetch at the
/// design floor takes 30 to 90 s); a longer body than `max_body` bytes fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Record)]
pub struct HttpLimits {
    pub timeout_ms: u64,
    pub max_headers: u64,
    pub max_body: u64,
}

/// The host's answer as sent: redirects are not followed.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<HttpHeader>,
    pub body: Vec<u8>,
}

#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct HttpHeader {
    pub name: String,
    pub value: String,
}

impl std::fmt::Debug for HttpHeader {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HttpHeader")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum HeaderFault {
    Name,
    Value,
    Count,
}

/// Why a request over Nym did not produce an answer. `Unreached` means nothing
/// was sent; `Lost` means the request left and the host may have acted on it;
/// `Deadline` means the caller's own bound ran out. Those three are worth a
/// retry by the caller. `GrpcStatus` is the server's own gRPC status code.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum NymRequestError {
    #[error("no network session: connect to an indexer first")]
    Offline,
    #[error("mixnet off: the host would see this device's IP")]
    MixnetOff,
    #[error("only https URLs are fetched")]
    NotHttps,
    #[error("invalid request: {detail}")]
    InvalidRequest { detail: String },
    #[error("request header {index} is invalid: {fault:?}")]
    InvalidHeader { index: u64, fault: HeaderFault },
    #[error("content-length header says {declared:?} bytes, the body has {actual}")]
    ContentLengthMismatch { declared: Option<u64>, actual: u64 },
    #[error("unknown method: {method}")]
    UnknownMethod { method: String },
    #[error("host not reached: {detail}")]
    Unreached { detail: String },
    #[error("connection lost mid-request: {detail}")]
    Lost { detail: String },
    #[error("response headers over {limit} bytes, status {status}")]
    HeadersTooLarge { limit: u64, status: u16 },
    #[error("response body over {limit} bytes, status {status}")]
    BodyTooLarge { limit: u64, status: u16 },
    #[error("no answer within {after_ms} ms")]
    Deadline { after_ms: u64 },
    // no field named `message`: Kotlin's `Throwable.message` collides with it
    #[error("server answered gRPC status {code}: {detail}")]
    GrpcStatus { code: i32, detail: String },
    #[error("internal: {detail}")]
    Internal { detail: String },
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn nym_request_error(error: LightClientError) -> NymRequestError {
    use zingolib::netutils::{HttpError, JsonCallError};
    let detail = chain_text(&error);
    match error {
        LightClientError::Offline => NymRequestError::Offline,
        LightClientError::HttpError(http) => match http {
            HttpError::NotHttps => NymRequestError::NotHttps,
            HttpError::SenderExposed => NymRequestError::MixnetOff,
            HttpError::ContentLengthMismatch { declared, actual } => {
                NymRequestError::ContentLengthMismatch {
                    declared,
                    actual: u64::try_from(actual).unwrap_or(u64::MAX),
                }
            }
            HttpError::Unreached(_) => NymRequestError::Unreached { detail },
            HttpError::Lost(_) => NymRequestError::Lost { detail },
            HttpError::HeadersTooLarge { limit, status } => NymRequestError::HeadersTooLarge {
                limit: u64::try_from(limit).unwrap_or(u64::MAX),
                status: status.as_u16(),
            },
            HttpError::BodyTooLarge { limit, status } => NymRequestError::BodyTooLarge {
                limit: u64::try_from(limit).unwrap_or(u64::MAX),
                status: status.as_u16(),
            },
            HttpError::Deadline(after) => NymRequestError::Deadline {
                after_ms: millis(after),
            },
        },
        LightClientError::JsonCallError(call) => match call {
            JsonCallError::SenderExposed => NymRequestError::MixnetOff,
            JsonCallError::UnknownMethod(method) => NymRequestError::UnknownMethod { method },
            JsonCallError::Streaming(_) | JsonCallError::Request(_) | JsonCallError::Server(_) => {
                NymRequestError::InvalidRequest { detail }
            }
            JsonCallError::Unreached(_) => NymRequestError::Unreached { detail },
            JsonCallError::Lost(_) => NymRequestError::Lost { detail },
            JsonCallError::Answered(status) => NymRequestError::GrpcStatus {
                code: i32::from(status.code()),
                detail: status.message().to_owned(),
            },
            JsonCallError::Deadline(after) => NymRequestError::Deadline {
                after_ms: millis(after),
            },
            JsonCallError::Answer(_) => NymRequestError::Internal { detail },
        },
        _ => NymRequestError::Internal { detail },
    }
}

/// Runs one request future taken from the session under the read lock, with the lock released
/// before the wait
fn nym_request<T, Request>(
    start: impl FnOnce(&LightClient) -> Request + UnwindSafe,
) -> Result<T, NymRequestError>
where
    Request: Future<Output = Result<T, LightClientError>>,
{
    let internal = |error: ZingolibError| NymRequestError::Internal {
        detail: error.to_string(),
    };
    let request = with_initialized_lightclient_read(|lightclient| Ok(start(lightclient)))
        .map_err(internal)?;
    // AssertUnwindSafe: future owns its state (no lock held, nothing shared left half-written)
    let request = std::panic::AssertUnwindSafe(request);
    with_panic_guard(|| Ok(RT.block_on(request)))
        .map_err(internal)?
        .map_err(nym_request_error)
}

fn http_limits(limits: HttpLimits) -> Result<zingolib::netutils::HttpLimits, NymRequestError> {
    let max_headers =
        usize::try_from(limits.max_headers).map_err(|_| NymRequestError::InvalidRequest {
            detail: format!(
                "max_headers {} does not fit this device",
                limits.max_headers
            ),
        })?;
    let max_body =
        usize::try_from(limits.max_body).map_err(|_| NymRequestError::InvalidRequest {
            detail: format!("max_body {} does not fit this device", limits.max_body),
        })?;
    Ok(zingolib::netutils::HttpLimits {
        timeout: Duration::from_millis(limits.timeout_ms),
        max_headers,
        max_body,
    })
}

fn request_uri(uri: &str) -> Result<http::Uri, NymRequestError> {
    uri.parse().map_err(
        |invalid: http::uri::InvalidUri| NymRequestError::InvalidRequest {
            detail: format!("{uri}: {invalid}"),
        },
    )
}

fn request_headers(headers: Vec<HttpHeader>) -> Result<http::HeaderMap, NymRequestError> {
    headers.into_iter().enumerate().try_fold(
        http::HeaderMap::new(),
        |mut parsed, (index, header)| {
            let invalid = |fault| NymRequestError::InvalidHeader {
                index: u64::try_from(index).unwrap_or(u64::MAX),
                fault,
            };
            let name = http::HeaderName::from_bytes(header.name.as_bytes())
                .map_err(|_| invalid(HeaderFault::Name))?;
            let value = http::HeaderValue::from_str(&header.value)
                .map_err(|_| invalid(HeaderFault::Value))?;
            parsed
                .try_append(name, value)
                .map_err(|_| invalid(HeaderFault::Count))?;
            Ok(parsed)
        },
    )
}

fn response_headers(headers: &http::HeaderMap) -> Vec<HttpHeader> {
    headers
        .iter()
        .map(|(name, value)| HttpHeader {
            name: name.as_str().to_owned(),
            value: String::from_utf8_lossy(value.as_bytes()).into_owned(),
        })
        .collect()
}

struct HttpCall {
    url: http::Uri,
    headers: http::HeaderMap,
    limits: zingolib::netutils::HttpLimits,
}

fn http_call(
    url: &str,
    headers: Vec<HttpHeader>,
    limits: HttpLimits,
) -> Result<HttpCall, NymRequestError> {
    Ok(HttpCall {
        url: request_uri(url)?,
        headers: request_headers(headers)?,
        limits: http_limits(limits)?,
    })
}

fn http_response(response: zingolib::netutils::HttpResponse) -> HttpResponse {
    HttpResponse {
        status: response.status.as_u16(),
        headers: response_headers(&response.headers),
        body: response.body.to_vec(),
    }
}

/// `GET url` over Nym through a fresh exit, so the host never sees this
/// device's IP. Waits by itself while the Nym client starts or restarts, within
/// `limits.timeout_ms`; no need to check `network_status()` first. Blocks: call
/// it off the UI thread. The caller owns retry.
#[uniffi::export]
pub fn nym_http_get(
    url: String,
    headers: Vec<HttpHeader>,
    limits: HttpLimits,
) -> Result<HttpResponse, NymRequestError> {
    let call = http_call(&url, headers, limits)?;
    nym_request(move |lightclient| lightclient.https_get(call.url, call.headers, call.limits))
        .map(http_response)
}

/// `POST url` with `body` over Nym, like `nym_http_get`. A `Lost` or `Deadline`
/// answer does not say whether the host acted on the request.
#[uniffi::export]
pub fn nym_http_post(
    url: String,
    headers: Vec<HttpHeader>,
    body: Vec<u8>,
    limits: HttpLimits,
) -> Result<HttpResponse, NymRequestError> {
    let call = http_call(&url, headers, limits)?;
    let body = zingolib::netutils::Bytes::from(body);
    nym_request(move |lightclient| {
        lightclient.https_post(call.url, call.headers, body, call.limits)
    })
    .map(http_response)
}

/// One unary lightwallet-protocol call to `server_uri` over Nym through a fresh
/// exit. `method` is the full gRPC path, for example
/// `/cash.z.wallet.sdk.rpc.CompactTxStreamer/GetLightdInfo`; a streaming method
/// is refused. `request_json` and the answer use the proto3 JSON mapping:
/// camelCase names, 64-bit integers as strings, bytes as base64; the answer
/// carries every field. `timeout_ms` covers the whole call and is taken as
/// given. Blocks: call it off the UI thread. The caller owns retry.
#[uniffi::export]
pub fn nym_grpc_call(
    server_uri: String,
    method: String,
    request_json: String,
    timeout_ms: u64,
) -> Result<String, NymRequestError> {
    let server = request_uri(&server_uri)?;
    let timeout = Duration::from_millis(timeout_ms);
    nym_request(move |lightclient| lightclient.grpc_json(server, method, request_json, timeout))
}

#[cfg(test)]
mod nym_request_tests {
    use super::*;
    use zingolib::netutils::{HttpError, JsonCallError, Status};

    fn header(name: &str, value: &str) -> HttpHeader {
        HttpHeader {
            name: name.to_string(),
            value: value.to_string(),
        }
    }

    #[test]
    fn request_headers_keep_every_name_value_and_repeat() {
        let parsed = request_headers(vec![
            header("X-Api-Key", "key"),
            header("accept", "application/json"),
            header("accept", "image/png"),
        ]);
        let mut expected = http::HeaderMap::new();
        expected.append("x-api-key", http::HeaderValue::from_static("key"));
        expected.append("accept", http::HeaderValue::from_static("application/json"));
        expected.append("accept", http::HeaderValue::from_static("image/png"));
        assert_eq!(parsed, Ok(expected));
    }

    #[test]
    fn an_invalid_header_is_reported_by_position_and_part() {
        assert_eq!(
            request_headers(vec![
                header("accept", "text/plain"),
                header("bad name", "v")
            ]),
            Err(NymRequestError::InvalidHeader {
                index: 1,
                fault: HeaderFault::Name,
            })
        );
        assert_eq!(
            request_headers(vec![header("x-api-key", "bad\nvalue")]),
            Err(NymRequestError::InvalidHeader {
                index: 0,
                fault: HeaderFault::Value,
            })
        );
    }

    #[test]
    fn an_invalid_header_error_does_not_depend_on_the_text_that_failed() {
        let failure_of = |name: &str, value: &str| request_headers(vec![header(name, value)]);
        assert_eq!(
            failure_of("x-api-key", "first\nsecret"),
            failure_of("x-api-key", "second\nsecret")
        );
        assert_eq!(
            failure_of("first secret", "v"),
            failure_of("second secret", "v")
        );
    }

    #[test]
    fn a_header_value_does_not_change_the_debug_output() {
        let debug_of = |value: &str| format!("{:?}", header("x-api-key", value));
        assert_eq!(debug_of("first-secret"), debug_of("second-secret"));
    }

    #[test]
    fn response_headers_cross_the_ffi_grouped_by_name_when_a_repeat_is_not_adjacent() {
        let mut answered = http::HeaderMap::new();
        answered.append("set-cookie", http::HeaderValue::from_static("a=1"));
        answered.append("retry-after", http::HeaderValue::from_static("30"));
        answered.append("set-cookie", http::HeaderValue::from_static("b=2"));
        assert_eq!(
            response_headers(&answered),
            vec![
                header("set-cookie", "a=1"),
                header("set-cookie", "b=2"),
                header("retry-after", "30"),
            ]
        );
    }

    #[test]
    fn response_headers_cross_the_ffi_in_order_with_repeats() {
        let mut answered = http::HeaderMap::new();
        answered.append("retry-after", http::HeaderValue::from_static("30"));
        answered.append("set-cookie", http::HeaderValue::from_static("a=1"));
        answered.append("set-cookie", http::HeaderValue::from_static("b=2"));
        assert_eq!(
            response_headers(&answered),
            vec![
                header("retry-after", "30"),
                header("set-cookie", "a=1"),
                header("set-cookie", "b=2"),
            ]
        );
    }

    #[test]
    fn a_response_header_value_that_is_not_utf8_crosses_the_ffi_lossily() {
        let latin1 = http::HeaderValue::from_bytes(b"caf\xe9")
            .expect("bytes above 0x7f are legal in a header value");
        let answered = http::HeaderMap::from_iter([(http::header::SERVER, latin1)]);
        assert_eq!(
            response_headers(&answered),
            vec![header("server", "caf\u{fffd}")]
        );
    }

    #[test]
    fn a_nym_request_failure_keeps_its_kind_and_its_numbers_across_the_ffi() {
        let cases: [(LightClientError, NymRequestError); 11] = [
            (LightClientError::Offline, NymRequestError::Offline),
            (HttpError::NotHttps.into(), NymRequestError::NotHttps),
            (HttpError::SenderExposed.into(), NymRequestError::MixnetOff),
            (
                HttpError::ContentLengthMismatch {
                    declared: Some(5),
                    actual: 3,
                }
                .into(),
                NymRequestError::ContentLengthMismatch {
                    declared: Some(5),
                    actual: 3,
                },
            ),
            (
                HttpError::HeadersTooLarge {
                    limit: 4096,
                    status: http::StatusCode::CREATED,
                }
                .into(),
                NymRequestError::HeadersTooLarge {
                    limit: 4096,
                    status: 201,
                },
            ),
            (
                HttpError::BodyTooLarge {
                    limit: 1024,
                    status: http::StatusCode::TOO_MANY_REQUESTS,
                }
                .into(),
                NymRequestError::BodyTooLarge {
                    limit: 1024,
                    status: 429,
                },
            ),
            (
                HttpError::Deadline(Duration::from_secs(90)).into(),
                NymRequestError::Deadline { after_ms: 90_000 },
            ),
            (
                JsonCallError::SenderExposed.into(),
                NymRequestError::MixnetOff,
            ),
            (
                JsonCallError::UnknownMethod("/a.B/C".to_string()).into(),
                NymRequestError::UnknownMethod {
                    method: "/a.B/C".to_string(),
                },
            ),
            (
                JsonCallError::Answered(Status::not_found("no such block")).into(),
                NymRequestError::GrpcStatus {
                    code: 5,
                    detail: "no such block".to_string(),
                },
            ),
            (
                JsonCallError::Deadline(Duration::from_millis(1500)).into(),
                NymRequestError::Deadline { after_ms: 1500 },
            ),
        ];
        for (failure, expected) in cases {
            assert_eq!(nym_request_error(failure), expected);
        }

        let streaming = JsonCallError::Streaming("/a.B/Stream".to_string());
        assert!(matches!(
            nym_request_error(streaming.into()),
            NymRequestError::InvalidRequest { .. }
        ));

        // refused before the session is touched
        let limits = HttpLimits {
            timeout_ms: 1000,
            max_headers: 4096,
            max_body: 1024,
        };
        assert!(matches!(
            nym_http_get("not a url".to_string(), vec![], limits),
            Err(NymRequestError::InvalidRequest { .. })
        ));
        assert_eq!(
            nym_http_post(
                "https://example.com/".to_string(),
                vec![header("content-type", "bad\ntype")],
                vec![],
                limits
            ),
            Err(NymRequestError::InvalidHeader {
                index: 0,
                fault: HeaderFault::Value,
            })
        );
        assert!(matches!(
            nym_grpc_call(
                "not a url".to_string(),
                "/a.B/C".to_string(),
                "{}".to_string(),
                1000
            ),
            Err(NymRequestError::InvalidRequest { .. })
        ));
    }
}

#[cfg(test)]
mod uplink_summary_tests {
    use super::*;

    #[test]
    fn a_network_status_carries_the_indexer_report_and_the_nym_state() {
        let reconnecting = zingolib::netutils::NetworkStatus {
            indexer: zingolib::netutils::UplinkStatus::Connected,
            nym: Some(zingolib::netutils::NymStatus::Reconnecting {
                attempt: 3,
                cause: "exit client stopped".to_string(),
            }),
        };
        assert_eq!(
            network_report(reconnecting),
            NetworkStatus {
                indexer: UplinkSummary {
                    status: UplinkStatus::Connected,
                    label: "Connected".to_string(),
                    severity: UplinkSeverity::Good,
                },
                nym: Some(NymStatus::Reconnecting {
                    attempt: 3,
                    cause: "exit client stopped".to_string(),
                }),
            }
        );

        let mixnet_off = zingolib::netutils::NetworkStatus {
            indexer: zingolib::netutils::UplinkStatus::Slow,
            nym: None,
        };
        assert_eq!(
            network_report(mixnet_off),
            NetworkStatus {
                indexer: UplinkSummary {
                    status: UplinkStatus::Slow,
                    label: "Slow".to_string(),
                    severity: UplinkSeverity::Warn,
                },
                nym: None,
            }
        );
    }

    #[test]
    fn a_report_carries_the_typed_status_its_label_and_its_severity() {
        assert_eq!(
            [
                zingolib::netutils::UplinkStatus::Connected,
                zingolib::netutils::UplinkStatus::Slow,
                zingolib::netutils::UplinkStatus::ServerOffline,
            ]
            .map(uplink_summary),
            [
                UplinkSummary {
                    status: UplinkStatus::Connected,
                    label: "Connected".to_string(),
                    severity: UplinkSeverity::Good,
                },
                UplinkSummary {
                    status: UplinkStatus::Slow,
                    label: "Slow".to_string(),
                    severity: UplinkSeverity::Warn,
                },
                UplinkSummary {
                    status: UplinkStatus::ServerOffline,
                    label: "Server Offline".to_string(),
                    severity: UplinkSeverity::Bad,
                },
            ]
        );
    }
}
