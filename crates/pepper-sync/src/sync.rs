//! Entrypoint for sync engine

use std::collections::{BTreeMap, HashMap};
use std::convert::Infallible;
use std::future::Future;
use std::ops::{Bound, Range};
use std::sync::Arc;
use std::sync::atomic::{self, AtomicU32};
use std::time::{Duration, Instant, SystemTime};

use shardtree::ShardTree;
use shardtree::store::memory::MemoryShardStore;
use tokio::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard, mpsc, watch};
use tokio_util::sync::CancellationToken;

use incrementalmerkletree::{Marking, Retention};
use orchard::tree::MerkleHashOrchard;
use shardtree::store::ShardStore;
use zcash_keys::keys::UnifiedFullViewingKey;
use zcash_primitives::transaction::{Transaction, TxId};
use zcash_protocol::consensus::{self, BlockHeight};
use zcash_protocol::{PoolType, ShieldedPool};
use zip32::AccountId;
use zl_netutils::{Indexer, TransparentIndexer};

use crate::protocol;

use zl_common::{chain, status::ConfirmationStatus};

use crate::client::{self, FetchRequest};
use crate::config::{PerformanceLevel, SyncConfig};
use crate::engine::{
    InitialSyncStateOps, ScanTargetOps, ShardTreesOps, SyncStateOps, TransactionRecordOps,
};
use crate::error::{
    ContinuityError, MempoolError, ScanError, ServerError, SyncError, SyncModeError,
    SyncStatusError,
};
use crate::keys::transparent::TransparentAddressId;
use crate::scan::ScanResults;
use crate::scan::task::{ScanLoad, Scanner, ScannerState, TaskId};
use crate::scan::transactions::scan_transaction;
use crate::shardtree_ext::{RollbackOutcome, ShardTreeExt};
use crate::sync::state::{ScanResultsStanding, VerifyEnd};
use crate::wallet::traits::{
    SyncBlocks, SyncNullifiers, SyncOutPoints, SyncShardTrees, SyncTransactions, SyncWallet,
};
use crate::wallet::{
    KeyIdInterface, NoteInterface, NullifierMap, OutputId, OutputInterface, PoolActivation,
    ScanTarget, SyncMode, SyncModeHandle, TransactionRecord, WalletBlock,
};
use crate::witness::{ANCHOR_RETENTION_INTERVALS, LocatedTreeData};

use crate::witness;

pub(crate) mod spend;
pub(crate) mod state;
pub(crate) mod transparent;
pub mod truncate;

pub(crate) use zl_common::engine::overlaps;
pub use zl_common::sync::{
    MAX_REORG_ALLOWANCE, SHARDTREE_CHECKPOINT_ROLLING_WINDOW_SIZE, ScanPriority, ScanRange,
    add_scan_targets,
};

// TODO: investigate a potential case where:
// - a wallet syncs, including the latest incomplete shard
// - the wallet is not opened for some time, the incomplete shard has completed since
// - on next sync, the shard roots *after* the incomplete shard are fetched
// - the wallet can't spend because the incomplete shard is not prioritized to be completed

/// The maximum total number of checkpoints a shard tree persists.
pub const MAX_SHARDTREE_CHECKPOINTS: u32 =
    SHARDTREE_CHECKPOINT_ROLLING_WINDOW_SIZE + ANCHOR_RETENTION_INTERVALS;

/// Interval in seconds at which continuous sync checks for newly mined blocks if the mempool stream has not signalled
/// one.
pub const CHECK_NEW_BLOCKS_INTERVAL: u64 = 10;

/// A snapshot of the current state of sync. Useful for displaying the status of sync to a user / consumer.
#[derive(Debug, Clone)]
pub struct SyncStatus {
    pub scan_ranges: Vec<ScanRange>,
    pub sync_start_height: BlockHeight,
    pub session_blocks_scanned: u32,
    pub total_blocks_scanned: u32,
    pub total_blocks: u32,
    pub session_sapling_outputs_scanned: u32,
    pub total_sapling_outputs_scanned: u32,
    pub session_orchard_outputs_scanned: u32,
    pub total_orchard_outputs_scanned: u32,
    pub session_ironwood_outputs_scanned: u32,
    pub total_ironwood_outputs_scanned: u32,
    /// Numerator of the exact scan-progress ratio: outputs scanned so far
    /// across every shielded pool. Never exceeds `total_outputs`: the sync
    /// engine extends the tree bounds to each newly mined block under the
    /// wallet lock before it scans that block.
    pub total_outputs_scanned: u64,
    /// Denominator of the exact scan-progress ratio: outputs in the chain
    /// between the wallet birthday and the last known chain height, across
    /// every shielded pool. Zero when sync has never started, and also when
    /// the range from birthday to chain height contains no shielded outputs.
    pub total_outputs: u64,
}

impl SyncStatus {
    /// Whether sync is complete: sync has started and every scan range is
    /// fully processed ([`ScanPriority::Scanned`]), so no range still awaits
    /// scanning, nullifier mapping, or nullifier refetching.
    ///
    /// This is the sync task's own terminal condition, so it holds even when
    /// the birthday-to-chain-height range contains no shielded outputs and
    /// the output ratio is vacuously 0 / 0.
    pub fn is_complete(&self) -> bool {
        self.sync_start_height != 0.into()
            && self
                .scan_ranges
                .iter()
                .all(|scan_range| scan_range.priority() == ScanPriority::Scanned)
    }

    /// ```
    /// use pepper_sync::sync::{ScanPriority, ScanRange, SyncStatus};
    /// use zcash_protocol::consensus::BlockHeight;
    ///
    /// let mut status = SyncStatus {
    ///     scan_ranges: vec![ScanRange::from_parts(
    ///         BlockHeight::from_u32(1)..BlockHeight::from_u32(2),
    ///         ScanPriority::ScannedWithoutMapping,
    ///     )],
    ///     sync_start_height: BlockHeight::from_u32(1),
    ///     session_blocks_scanned: 1,
    ///     total_blocks_scanned: 1,
    ///     total_blocks: 1,
    ///     session_sapling_outputs_scanned: 0,
    ///     total_sapling_outputs_scanned: 0,
    ///     session_orchard_outputs_scanned: 0,
    ///     total_orchard_outputs_scanned: 0,
    ///     session_ironwood_outputs_scanned: 0,
    ///     total_ironwood_outputs_scanned: 0,
    ///     total_outputs_scanned: 0,
    ///     total_outputs: 0,
    /// };
    /// assert!(status.nullifier_retrieval_pending());
    /// assert!(!status.is_complete());
    ///
    /// status.scan_ranges = vec![ScanRange::from_parts(
    ///     BlockHeight::from_u32(1)..BlockHeight::from_u32(2),
    ///     ScanPriority::Scanned,
    /// )];
    /// assert!(!status.nullifier_retrieval_pending());
    /// assert!(status.is_complete());
    /// ```
    pub fn nullifier_retrieval_pending(&self) -> bool {
        self.scan_ranges
            .iter()
            .map(ScanRange::priority)
            .any(ScanPriority::awaits_nullifier_retrieval)
    }
}

/// Returned when [`crate::sync::sync`] successfully completes.
#[derive(Debug, Clone)]
pub struct SyncResult {
    pub sync_start_height: BlockHeight,
    pub sync_end_height: BlockHeight,
    pub blocks_scanned: u32,
    pub sapling_outputs_scanned: u32,
    pub orchard_outputs_scanned: u32,
    pub ironwood_outputs_scanned: u32,
    pub total_outputs_scanned: u64,
    pub total_outputs: u64,
    pub nullifier_retrieval_pending: bool,
}

/// Returns the scan ranges the wallet holds at `priority`, in wallet order.
pub(crate) fn held_at(
    scan_ranges: &[ScanRange],
    priority: ScanPriority,
) -> impl Iterator<Item = &ScanRange> {
    scan_ranges
        .iter()
        .filter(move |scan_range| scan_range.priority() == priority)
}

enum MempoolMessage {
    Transaction(protocol::RawTransaction),
    NewBlockMined,
}

/// Awaits `request` unless `sync_mode` is set to `Shutdown` first, in which case `request` is dropped and `None` is
/// returned.
async fn unless_shutdown<F>(sync_mode: &SyncModeHandle, request: F) -> Option<F::Output>
where
    F: Future,
{
    let mut sync_mode = sync_mode.subscribe();
    tokio::select! {
        output = request => Some(output),
        _shutdown = sync_mode.wait_for(|mode| *mode == SyncMode::Shutdown) => None,
    }
}

const fn holds_wallet_writes(sync_mode: SyncMode) -> bool {
    match sync_mode {
        SyncMode::Paused => true,
        SyncMode::NotRunning | SyncMode::Running | SyncMode::Shutdown => false,
    }
}

/// - Takes the write lock of `wallet`.
/// - Releases the lock and waits for a change of `sync_mode` for as long as it is `Paused`.
async fn write_when_not_paused<'wallet, W>(
    wallet: &'wallet RwLock<W>,
    sync_mode: &SyncModeHandle,
) -> RwLockWriteGuard<'wallet, W> {
    let mut sync_mode_changes = sync_mode.subscribe();
    loop {
        let wallet_guard = wallet.write().await;
        if !holds_wallet_writes(sync_mode.get()) {
            return wallet_guard;
        }
        drop(wallet_guard);
        sync_mode_changes
            .wait_for(|mode| !holds_wallet_writes(*mode))
            .await
            .expect("the borrowed handle holds the sender, so the channel is open");
    }
}

pub(crate) struct PausableWallet<'engine, W> {
    pub(crate) wallet: &'engine RwLock<W>,
    pub(crate) sync_mode: &'engine SyncModeHandle,
}

impl<'engine, W> PausableWallet<'engine, W> {
    /// - Takes the read lock of the wallet.
    pub(crate) async fn read(&self) -> RwLockReadGuard<'engine, W> {
        self.wallet.read().await
    }

    /// - Takes the write lock of the wallet.
    /// - Releases the lock and waits for a change of the sync mode for as long as it is `Paused`.
    pub(crate) async fn write(&self) -> RwLockWriteGuard<'engine, W> {
        write_when_not_paused(self.wallet, self.sync_mode).await
    }
}

/// Syncs a wallet to the latest state of the blockchain.
///
/// `sync_mode` is a clone of the handle held by the struct that owns the wallet(s) (i.e. lightclient). The sync
/// engine will set the `sync_mode` to `Running` at the start of sync.
/// However, the consumer is required to set the `sync_mode` back to `NotRunning` when sync is succussful or returns an
/// error. This allows more flexibility and safety with sync task handles etc.
/// `sync_mode` may also be set to `Paused` externally to pause scanning so the wallet lock can be acquired multiple
/// times in quick sucession without the sync engine interrupting.
/// Set `sync_mode` back to `Running` to resume scanning.
/// Set `sync_mode` to `Shutdown` to stop the sync process.
/// With `shutdown_on_completion` set, a scan that reaches the chain tip moves a `Running` engine to `Shutdown` and
/// leaves a `Paused` engine paused, which then shuts down once it is resumed and completes again.
/// Wallet keys must not change while sync is running. Sync must be stoppped and run again after the key material has
/// been updated.
pub async fn sync<C, P, W>(
    client: C,
    consensus_parameters: &P,
    wallet: Arc<RwLock<W>>,
    sync_mode: SyncModeHandle,
    progress: watch::Sender<Option<SyncStatus>>,
    config: SyncConfig,
) -> Result<SyncResult, SyncError<W::Error>>
where
    C: Clone
        + Indexer<TreeState = chain::TreeStateReply>
        + TransparentIndexer
        + Sync
        + Send
        + 'static,
    P: consensus::Parameters + Sync + Send + 'static,
    W: SyncWallet
        + SyncBlocks
        + SyncTransactions
        + SyncNullifiers
        + SyncOutPoints
        + SyncShardTrees
        + Send,
{
    if sync_mode.transition(SyncMode::NotRunning, SyncMode::Running) != SyncMode::NotRunning {
        return Err(SyncModeError::SyncAlreadyRunning.into());
    }

    tracing::info!("Starting sync...");

    // transparent and ironwood data is required in compact blocks so the server must be checked before any tasks are
    // launched.
    let mut client_clone = client.clone();
    client::check_lightwallet_protocol_version(&mut client_clone).await?;

    // create channel for sending fetch requests and launch fetcher task
    let (fetch_request_sender, fetch_request_receiver) = mpsc::unbounded_channel();
    let fetcher_handle =
        tokio::spawn(
            async move { client::fetch::fetch(fetch_request_receiver, client_clone).await },
        );

    // create channel for receiving mempool transactions and launch mempool monitor
    let (mempool_transaction_sender, mut mempool_transaction_receiver) = mpsc::channel(100);
    let shutdown_mempool = CancellationToken::new();
    let _mempool_shutdown_guard = shutdown_mempool.clone().drop_guard();
    let shutdown_mempool_clone = shutdown_mempool.clone();
    let unprocessed_mempool_transactions_count = Arc::new(AtomicU32::new(0));
    let unprocessed_mempool_transactions_count_clone =
        unprocessed_mempool_transactions_count.clone();
    let (mempool_stream_connected_at_sender, mut mempool_stream_connected_at) =
        watch::channel(None);
    let mempool_handle = tokio::spawn(async move {
        mempool_monitor(
            client,
            mempool_transaction_sender,
            unprocessed_mempool_transactions_count_clone,
            mempool_stream_connected_at_sender,
            shutdown_mempool_clone,
        )
        .await
    });

    let ufvks = wallet
        .read()
        .await
        .get_unified_full_viewing_keys()
        .map_err(SyncError::WalletError)?;
    let (scan_results_sender, mut scan_results_receiver) = mpsc::unbounded_channel();
    let mut scanner = Scanner::new(
        consensus_parameters.clone(),
        scan_results_sender,
        fetch_request_sender.clone(),
        ufvks.clone(),
        config.transparent_address_discovery.gap_limit as u32,
    );
    scanner.launch(config.performance_level);

    let mut wallet_guard = wallet.write().await;
    wallet_guard
        .get_sync_state_mut()
        .map_err(SyncError::WalletError)?
        .reset_scan_ranges();
    rollback_unscanned_tree_states(&mut *wallet_guard)?;
    drop(wallet_guard);

    let mut check_for_new_blocks = false;
    let mut first_verification_complete = false;
    let mut mempool_shutdown_timer = None;
    let mut nullifier_map_limit_exceeded = false;
    let mut continuous_sync_interval =
        tokio::time::interval(Duration::from_secs(CHECK_NEW_BLOCKS_INTERVAL));
    continuous_sync_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut sync_mode_changes = sync_mode.subscribe();
    let session = SyncSession {
        consensus_parameters,
        wallet: &wallet,
        sync_mode: &sync_mode,
        fetch_request_sender: &fetch_request_sender,
        ufvks: &ufvks,
        config: &config,
    };
    'continuous_sync: loop {
        continuous_sync_interval.reset();
        scanner.state.reverify();
        let Some(ScanPass {
            last_known_chain_height,
            mut initial_reorg_detection_start_height_opt,
        }) = prepare_scan(
            &session,
            &mut scanner,
            first_verification_complete,
            &progress,
        )
        .await?
        else {
            break 'continuous_sync;
        };

        'scan: loop {
            let sync_mode_enum = *sync_mode_changes
                .wait_for(|mode| *mode != SyncMode::Paused)
                .await
                .expect("the engine holds a sync mode handle");
            match sync_mode_enum {
                SyncMode::Shutdown => {
                    let drain = settled_mempool_drain(
                        &shutdown_mempool,
                        &unprocessed_mempool_transactions_count,
                        *mempool_shutdown_timer.get_or_insert_with(Instant::now),
                        &mut mempool_stream_connected_at,
                    )
                    .await;
                    tracing::debug!("Sync stage: shutdown requested, mempool drain {drain:?}.");
                    match drain {
                        MempoolDrain::Complete => break 'continuous_sync,
                        MempoolDrain::Pending => (),
                    }
                }
                SyncMode::Running => {
                    match advance_scan(
                        &session,
                        &mut scanner,
                        check_for_new_blocks,
                        nullifier_map_limit_exceeded,
                    )
                    .await?
                    {
                        ScanStep::CheckForNewBlocks => {
                            check_for_new_blocks = false;
                            first_verification_complete = true;
                            continue 'continuous_sync;
                        }
                        ScanStep::ScanAgain => continue 'scan,
                        ScanStep::AwaitEvent => (),
                    }
                }
                SyncMode::NotRunning => {
                    panic!("sync mode should not be manually set to NotRunning!");
                }
                SyncMode::Paused => unreachable!("a pause is waited out above"),
            }

            tokio::select! {
                Some((load, scan_results)) = scan_results_receiver.recv() => {
                    for (load, scan_results) in scanner.admit_scan_results(load, scan_results) {
                        let mut wallet_guard = wallet.write().await;
                        let ProcessedScanResults {
                            new_transparent_inuse_addresses,
                            new_transparent_gap_addresses,
                            reorg_detection_start_height,
                        } = process_scan_results(
                            consensus_parameters,
                            &mut *wallet_guard,
                            fetch_request_sender.clone(),
                            &ufvks,
                            load,
                            scanner.in_flight_tasks(),
                            scan_results,
                            last_known_chain_height,
                            config.performance_level,
                            &mut nullifier_map_limit_exceeded,
                        )
                        .await?;
                        scanner.retire_finished_tasks(
                            wallet_guard
                                .get_sync_state()
                                .map_err(SyncError::WalletError)?
                                .scan_ranges(),
                        );
                        // only the changes to the gap addresses are applied. scan results without compact block
                        // transparent data, such as re-fetched nullifiers, carry no changes and leave the gap addresses
                        // as they are.
                        // NOTE: this is safe in the current architecture as the correct set of gap addressses will be
                        // determined before scanning begins and these changes will only come from the latest newly mined
                        // block(s). If the sync engine is modified so there are cases where compact blocks may be scanned
                        // for transparent data out-of-order, more checks must be applied here to ensure gap addresses are
                        // not lost and correctly follow on from the wallets current in-use address list.
                        scanner.update_transparent_gap_addresses(
                            &new_transparent_inuse_addresses,
                            new_transparent_gap_addresses,
                        );
                        if let Some(reorg_detection_start_height) = reorg_detection_start_height {
                            // the scanner only scans ranges with `Verify` priority while verifying, and a new continuous
                            // sync loop waits for it to finish.
                            scanner.state.reverify();
                            initial_reorg_detection_start_height_opt = Some(
                                initial_reorg_detection_start_height_opt
                                    .map_or(reorg_detection_start_height, |height| {
                                        height.min(reorg_detection_start_height)
                                    }),
                            );
                        }
                        expire_transactions(&mut *wallet_guard)?;
                        publish_sync_status(&*wallet_guard, &progress).await?;
                        wallet_guard.set_save_flag().map_err(SyncError::WalletError)?;
                        drop(wallet_guard);
                    }
                }

                Some(mempool_message) = mempool_transaction_receiver.recv() => {
                    match mempool_message {
                        MempoolMessage::Transaction(raw_transaction) => {
                            let mut wallet_guard = wallet.write().await;
                            process_mempool_transaction(
                                consensus_parameters,
                                &ufvks,
                                &mut *wallet_guard,
                                raw_transaction,
                            )
                            .await?;
                            unprocessed_mempool_transactions_count.fetch_sub(1, atomic::Ordering::Release);
                            wallet_guard.set_save_flag().map_err(SyncError::WalletError)?;
                            drop(wallet_guard);
                        }
                        MempoolMessage::NewBlockMined => {
                            tracing::debug!("Sync stage: the mempool monitor reported a new block.");
                            check_for_new_blocks = true;
                        }
                    }
                }

                loader_event = scanner.loader_event(), if scanner.loader_running() => {
                    scanner.apply_loader_event(loader_event)?;
                }

                changed = sync_mode_changes.changed() => {
                    changed.expect("the engine holds a sync mode handle");
                }

                _check_new_block_mined = continuous_sync_interval.tick() => {
                    // if the mempool has not triggered a new block within the time expected, force a new block check.
                    check_for_new_blocks = true;
                }
            }
        }
    }

    let sync_status = stop_scanner(&wallet, scanner, &progress).await?;
    drop(fetch_request_sender);

    // a session shut down before scanning began has not asked the mempool monitor to stop.
    shutdown_mempool.cancel();
    tracing::debug!("Sync stage: joining the mempool monitor.");
    match mempool_handle.await.expect("task panicked") {
        Ok(()) => (),
        Err(e @ MempoolError::ShutdownWithoutStream) => tracing::warn!("{e}"),
        Err(e) => return Err(e.into()),
    }
    // the fetcher is aborted rather than joined: the only request it can still be serving is one that a shutdown
    // abandoned, whose reply nobody awaits, and a slow server must not hold the shutdown for it.
    tracing::debug!("Sync stage: joining the fetcher.");
    fetcher_handle.abort();
    if let Err(join_error) = fetcher_handle.await
        && join_error.is_panic()
    {
        std::panic::resume_unwind(join_error.into_panic());
    }
    tracing::info!("Sync successfully shutdown.");

    // a session shut down before its first scan range was created ends where it started.
    let sync_end_height = sync_status
        .scan_ranges
        .last()
        .map_or(sync_status.sync_start_height, |scan_range| {
            scan_range.block_range().end - 1
        });

    Ok(SyncResult {
        sync_start_height: sync_status.sync_start_height,
        sync_end_height,
        blocks_scanned: sync_status.session_blocks_scanned,
        sapling_outputs_scanned: sync_status.session_sapling_outputs_scanned,
        orchard_outputs_scanned: sync_status.session_orchard_outputs_scanned,
        ironwood_outputs_scanned: sync_status.session_ironwood_outputs_scanned,
        total_outputs_scanned: sync_status.total_outputs_scanned,
        total_outputs: sync_status.total_outputs,
        nullifier_retrieval_pending: sync_status.nullifier_retrieval_pending(),
    })
}

struct SyncSession<'session, P, W> {
    consensus_parameters: &'session P,
    wallet: &'session Arc<RwLock<W>>,
    sync_mode: &'session SyncModeHandle,
    fetch_request_sender: &'session mpsc::UnboundedSender<FetchRequest>,
    ufvks: &'session HashMap<AccountId, UnifiedFullViewingKey>,
    config: &'session SyncConfig,
}

struct ScanPass {
    last_known_chain_height: BlockHeight,
    initial_reorg_detection_start_height_opt: Option<BlockHeight>,
}

impl<'session, P, W> SyncSession<'session, P, W> {
    /// - Takes the write lock of the wallet.
    /// - Releases the lock and waits for a change of the sync mode for as long as it is `Paused`.
    async fn write_when_not_paused(&self) -> RwLockWriteGuard<'session, W> {
        write_when_not_paused(self.wallet, self.sync_mode).await
    }
}

struct VerifyStart {
    initial_reorg_detection_start_height_opt: Option<BlockHeight>,
    reorg_occured: bool,
}

enum ScanStep {
    CheckForNewBlocks,
    ScanAgain,
    AwaitEvent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VerificationPlan {
    NothingToVerify,
    VerifyFrom(BlockHeight),
    CompareChainTip(BlockHeight),
}

fn verification_plan(
    first_verification_complete: bool,
    last_known_chain_height: BlockHeight,
    chain_height: BlockHeight,
    highest_scanned_height: Option<BlockHeight>,
) -> VerificationPlan {
    let new_blocks_mined = chain_height > last_known_chain_height;
    let reorg_detection_start_height = match (first_verification_complete, new_blocks_mined) {
        (true, true) => Some(last_known_chain_height + 1),
        (true, false) => None,
        (false, true | false) => highest_scanned_height.map(|height| height + 1),
    };
    match reorg_detection_start_height {
        None => VerificationPlan::NothingToVerify,
        Some(height) if height <= chain_height => VerificationPlan::VerifyFrom(height),
        Some(height) => VerificationPlan::CompareChainTip(height),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StagePlan {
    discovers_transparent_addresses: bool,
    refreshes_subtree_roots: bool,
    expires_transactions_and_repins_anchors: bool,
}

const fn stage_plan(
    first_verification_complete: bool,
    new_blocks_mined: bool,
    reorg_occured: bool,
) -> StagePlan {
    let chain_changed = new_blocks_mined || reorg_occured;
    StagePlan {
        discovers_transparent_addresses: !first_verification_complete,
        refreshes_subtree_roots: chain_changed || !first_verification_complete,
        expires_transactions_and_repins_anchors: chain_changed,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StepAfterUpdate {
    ScanAgain,
    RequestShutdown,
    AwaitEvent,
}

const fn new_block_check_is_due(check_for_new_blocks: bool, scanner_state: &ScannerState) -> bool {
    match scanner_state {
        ScannerState::Verification => false,
        ScannerState::Scan | ScannerState::Complete => check_for_new_blocks,
    }
}

const fn step_after_update(
    check_for_new_blocks: bool,
    scanner_state: &ScannerState,
    shutdown_on_completion: bool,
) -> StepAfterUpdate {
    if new_block_check_is_due(check_for_new_blocks, scanner_state) {
        return StepAfterUpdate::ScanAgain;
    }
    match scanner_state {
        ScannerState::Complete if shutdown_on_completion => StepAfterUpdate::RequestShutdown,
        ScannerState::Verification | ScannerState::Scan | ScannerState::Complete => {
            StepAfterUpdate::AwaitEvent
        }
    }
}

/// - Sends fetch requests for the chain height and for every request of the stages it calls.
/// - Takes the wallet's read and write locks.
/// - Writes scan ranges, tree bounds, subtree roots, frontiers and the save flag to the wallet.
/// - Sends the sync status on `progress`.
async fn prepare_scan<P, W>(
    session: &SyncSession<'_, P, W>,
    scanner: &mut Scanner<P>,
    first_verification_complete: bool,
    progress: &watch::Sender<Option<SyncStatus>>,
) -> Result<Option<ScanPass>, SyncError<W::Error>>
where
    P: consensus::Parameters + Sync + Send + 'static,
    W: SyncWallet
        + SyncBlocks
        + SyncTransactions
        + SyncNullifiers
        + SyncOutPoints
        + SyncShardTrees
        + Send,
{
    tracing::debug!("Sync stage: requesting the chain height.");
    // every server request made before scanning begins is abandoned when shutdown is requested, so a stop is
    // not held behind a slow server. the requests are made with the wallet lock released.
    let Some(chain_height) = unless_shutdown(
        session.sync_mode,
        client::get_chain_height(session.fetch_request_sender.clone()),
    )
    .await
    else {
        return Ok(None);
    };
    let chain_height = chain_height?;
    if chain_height == 0.into() {
        return Err(SyncError::ServerError(ServerError::GenesisBlockOnly));
    }

    let Some(last_known_chain_height) =
        extend_scan_ranges(session, chain_height, first_verification_complete).await?
    else {
        return Ok(None);
    };
    let new_blocks_mined = chain_height > last_known_chain_height;

    let Some(VerifyStart {
        initial_reorg_detection_start_height_opt,
        reorg_occured,
    }) = mark_blocks_to_verify(
        session,
        scanner,
        chain_height,
        last_known_chain_height,
        first_verification_complete,
    )
    .await?
    else {
        return Ok(None);
    };

    let stage_plan = stage_plan(first_verification_complete, new_blocks_mined, reorg_occured);

    if stage_plan.discovers_transparent_addresses {
        discover_transparent_addresses(session, scanner, last_known_chain_height, chain_height)
            .await?;
    }

    if stage_plan.refreshes_subtree_roots
        && refresh_subtree_roots(session, chain_height, first_verification_complete)
            .await?
            .is_none()
    {
        return Ok(None);
    }

    if stage_plan.expires_transactions_and_repins_anchors {
        expire_transactions(&mut *session.write_when_not_paused().await)?;

        repin_anchor_checkpoints(
            session.consensus_parameters,
            &mut *session.write_when_not_paused().await,
        )?;
    }

    // publish sync status prior to scanning
    publish_sync_status(&*session.wallet.read().await, progress).await?;
    tracing::debug!("Sync stage: scanning.");

    Ok(Some(ScanPass {
        last_known_chain_height,
        initial_reorg_detection_start_height_opt,
    }))
}

/// - Sends a fetch request for the tree bounds.
/// - Takes the wallet's write lock.
/// - Writes the new scan range, the tree bounds and the initial sync state to the wallet.
async fn extend_scan_ranges<P, W>(
    session: &SyncSession<'_, P, W>,
    chain_height: BlockHeight,
    first_verification_complete: bool,
) -> Result<Option<BlockHeight>, SyncError<W::Error>>
where
    P: consensus::Parameters + Sync + Send + 'static,
    W: SyncWallet
        + SyncBlocks
        + SyncTransactions
        + SyncNullifiers
        + SyncOutPoints
        + SyncShardTrees
        + Send,
{
    let mut wallet_guard = session.write_when_not_paused().await;
    let last_known_chain_height = checked_wallet_height(
        &mut *wallet_guard,
        chain_height,
        session.consensus_parameters,
    )?;
    let new_blocks_mined = chain_height > last_known_chain_height;
    wallet_guard
        .get_sync_state_mut()
        .map_err(SyncError::WalletError)?
        .create_scan_range(last_known_chain_height, chain_height);
    // the initial sync state is set on the first continuous sync loop. afterwards, the wallet tree bounds are
    // only extended when new blocks have been mined. the wallet lock is released while the tree bounds are
    // fetched: `sync_status` saturates, so an initial sync state that lags the new scan range for the length of
    // the request under-reports the session's progress and nothing more.
    let tree_bounds_source = (!first_verification_complete || new_blocks_mined)
        .then(|| state::TreeBoundsSource::read(&*wallet_guard, chain_height))
        .transpose()
        .map_err(SyncError::WalletError)?;
    drop(wallet_guard);
    if let Some(tree_bounds_source) = tree_bounds_source {
        tracing::debug!("Sync stage: requesting the tree bounds.");
        let Some(tree_bounds) = unless_shutdown(
            session.sync_mode,
            state::fetch_tree_bounds(
                session.consensus_parameters,
                session.fetch_request_sender.clone(),
                tree_bounds_source,
            ),
        )
        .await
        else {
            return Ok(None);
        };
        let tree_bounds = tree_bounds?;
        let mut wallet_guard = session.write_when_not_paused().await;
        if first_verification_complete {
            state::update_wallet_tree_bounds(&mut *wallet_guard, tree_bounds)?;
        } else {
            state::set_initial_state(&mut *wallet_guard, chain_height, tree_bounds)?;
        }
    }

    Ok(Some(last_known_chain_height))
}

/// - Sends a fetch request for the compact block at the chain height.
/// - Takes the wallet's read and write locks.
/// - Writes the scan range to verify to the wallet.
/// - Sets the scanner state to verified when no block needs verification.
async fn mark_blocks_to_verify<P, W>(
    session: &SyncSession<'_, P, W>,
    scanner: &mut Scanner<P>,
    chain_height: BlockHeight,
    last_known_chain_height: BlockHeight,
    first_verification_complete: bool,
) -> Result<Option<VerifyStart>, SyncError<W::Error>>
where
    P: consensus::Parameters + Sync + Send + 'static,
    W: SyncWallet
        + SyncBlocks
        + SyncTransactions
        + SyncNullifiers
        + SyncOutPoints
        + SyncShardTrees
        + Send,
{
    // on the first verification we verify the previous wallet state.
    // afterwards, we only verify the newly mined blocks if they exist.
    let highest_scanned_height = if first_verification_complete {
        None
    } else {
        session
            .wallet
            .read()
            .await
            .get_sync_state()
            .map_err(SyncError::WalletError)?
            .highest_scanned_height()
    };

    let verify_start = match verification_plan(
        first_verification_complete,
        last_known_chain_height,
        chain_height,
        highest_scanned_height,
    ) {
        VerificationPlan::NothingToVerify => {
            // first verification not complete: first time sync, there are no previously synced blocks to verify.
            // first verification complete: no newly mined blocks to verify.
            scanner.state.verified();
            VerifyStart {
                initial_reorg_detection_start_height_opt: None,
                reorg_occured: false,
            }
        }
        VerificationPlan::VerifyFrom(initial_reorg_detection_start_height) => {
            session
                .write_when_not_paused()
                .await
                .get_sync_state_mut()
                .map_err(SyncError::WalletError)?
                .set_verify_scan_range(
                    initial_reorg_detection_start_height,
                    VerifyEnd::VerifyLowest,
                );
            VerifyStart {
                initial_reorg_detection_start_height_opt: Some(
                    initial_reorg_detection_start_height,
                ),
                reorg_occured: false,
            }
        }
        VerificationPlan::CompareChainTip(initial_reorg_detection_start_height) => {
            // in this case, no blocks have been mined since last sync session but a re-org may have occured
            let Some(chain_height_server_block) = unless_shutdown(
                session.sync_mode,
                client::get_compact_block(session.fetch_request_sender.clone(), chain_height),
            )
            .await
            else {
                return Ok(None);
            };
            let chain_height_server_block = chain_height_server_block?;
            let chain_height_wallet_block = session
                .wallet
                .read()
                .await
                .get_wallet_block(chain_height)
                .map_err(SyncError::WalletError)?;
            if chain_height_wallet_block.block_hash().0.to_vec() != chain_height_server_block.hash {
                tracing::info!("Re-org detected.");
                let Some(reorg_detection_start_height) =
                    truncate_reorged_chain_tip(session, chain_height).await?
                else {
                    return Ok(None);
                };
                VerifyStart {
                    initial_reorg_detection_start_height_opt: Some(reorg_detection_start_height),
                    reorg_occured: true,
                }
            } else {
                // there are no new blocks to verify and no re-org has occured
                scanner.state.verified();
                VerifyStart {
                    initial_reorg_detection_start_height_opt: Some(
                        initial_reorg_detection_start_height,
                    ),
                    reorg_occured: false,
                }
            }
        }
    };

    Ok(Some(verify_start))
}

/// - Sends a fetch request for the tree bounds.
/// - Takes the wallet's write lock.
/// - Truncates the wallet data above the scan range to verify.
/// - Writes the scan range to verify and the initial sync state to the wallet.
async fn truncate_reorged_chain_tip<P, W>(
    session: &SyncSession<'_, P, W>,
    chain_height: BlockHeight,
) -> Result<Option<BlockHeight>, SyncError<W::Error>>
where
    P: consensus::Parameters + Sync + Send + 'static,
    W: SyncWallet
        + SyncBlocks
        + SyncTransactions
        + SyncNullifiers
        + SyncOutPoints
        + SyncShardTrees
        + Send,
{
    let mut wallet_guard = session.write_when_not_paused().await;
    let scan_range_to_verify = wallet_guard
        .get_sync_state_mut()
        .map_err(SyncError::WalletError)?
        .set_verify_scan_range(chain_height, VerifyEnd::VerifyHighest);
    let reorg_detection_start_height = scan_range_to_verify.block_range().start;
    truncate_wallet_data(&mut *wallet_guard, reorg_detection_start_height - 1)?;
    // the re-orged block at the chain height is truncated, so its tree sizes are fetched. the wallet
    // lock is released for the request as it is above.
    let tree_bounds_source = state::TreeBoundsSource::read(&*wallet_guard, chain_height)
        .map_err(SyncError::WalletError)?;
    drop(wallet_guard);
    let Some(tree_bounds) = unless_shutdown(
        session.sync_mode,
        state::fetch_tree_bounds(
            session.consensus_parameters,
            session.fetch_request_sender.clone(),
            tree_bounds_source,
        ),
    )
    .await
    else {
        return Ok(None);
    };
    state::set_initial_state(
        &mut *session.write_when_not_paused().await,
        chain_height,
        tree_bounds?,
    )?;

    Ok(Some(reorg_detection_start_height))
}

/// - Sends the fetch requests of transparent address discovery.
/// - Takes the wallet's write lock.
/// - Writes the transparent scan floor and the save flag to the wallet.
/// - Adds the discovered gap addresses to the scanner.
async fn discover_transparent_addresses<P, W>(
    session: &SyncSession<'_, P, W>,
    scanner: &mut Scanner<P>,
    last_known_chain_height: BlockHeight,
    chain_height: BlockHeight,
) -> Result<(), SyncError<W::Error>>
where
    P: consensus::Parameters + Sync + Send + 'static,
    W: SyncWallet
        + SyncBlocks
        + SyncTransactions
        + SyncNullifiers
        + SyncOutPoints
        + SyncShardTrees
        + Send,
{
    // only perform transparent address discovery on the first continuous sync loop.
    // transparent data in newly mined blocks during the sync session will be scanned in compact blocks.
    // address discovery is still necessary as scanning compact blocks non-linearly may lead to missing funds
    // or requiring rescanning multiple times.
    // this is performed even if no new blocks have been mined since the last sync session as blocks mined during
    // the previous sync session were not covered by transparent address discovery and may not have been
    // scanned. these blocks are above the transparent scan floor of the previous sync session, which
    // address discovery searches from.
    tracing::debug!("Sync stage: discovering transparent addresses.");
    scanner.transparent_gap_addresses.extend(
        transparent::address_discovery(
            session.consensus_parameters,
            &PausableWallet {
                wallet: session.wallet,
                sync_mode: session.sync_mode,
            },
            session.fetch_request_sender.clone(),
            session.ufvks,
            last_known_chain_height,
            chain_height,
            session.config.transparent_address_discovery.clone(),
        )
        .await?,
    );

    // transparent address discovery has located all relevant transactions up to the chain height. only the
    // compact block transparent data of blocks mined after this is scanned.
    let mut wallet_guard = session.write_when_not_paused().await;
    wallet_guard
        .get_sync_state_mut()
        .map_err(SyncError::WalletError)?
        .set_transparent_scan_floor(chain_height);
    wallet_guard
        .set_save_flag()
        .map_err(SyncError::WalletError)?;
    drop(wallet_guard);

    Ok(())
}

/// - Sends fetch requests for the subtree roots and the frontiers.
/// - Takes the wallet's read and write locks.
/// - Writes subtree roots, the initial frontier, scan range priorities and the save flag to the wallet.
async fn refresh_subtree_roots<P, W>(
    session: &SyncSession<'_, P, W>,
    chain_height: BlockHeight,
    first_verification_complete: bool,
) -> Result<Option<()>, SyncError<W::Error>>
where
    P: consensus::Parameters + Sync + Send + 'static,
    W: SyncWallet
        + SyncBlocks
        + SyncTransactions
        + SyncNullifiers
        + SyncOutPoints
        + SyncShardTrees
        + Send,
{
    // subtree roots are always updated on the first continuous sync loop, even if no new blocks have been mined,
    // so they are added before any note commitments are inserted into the shard trees by scanning.
    // the shard store fills every shard below an inserted shard with an empty shard, and the shard tree resumes
    // fetching from the number of stored shards, so the subtree roots of these empty shards would never be
    // fetched. for example, a pool rescan (see `truncate_to_pool_activation_height`) clears the pool's shard
    // tree and ends the sync session, relying on the next sync session to fetch the pool's subtree roots.
    tracing::debug!("Sync stage: requesting the subtree roots.");
    let fetch_start = subtree_root_fetch_start(&*session.wallet.read().await)?;
    let Some(subtree_roots) = unless_shutdown(
        session.sync_mode,
        fetch_subtree_roots(session.fetch_request_sender.clone(), fetch_start),
    )
    .await
    else {
        return Ok(None);
    };
    let subtree_roots = subtree_roots?;
    add_fetched_subtree_roots(
        session.consensus_parameters,
        &mut *session.write_when_not_paused().await,
        subtree_roots,
    )?;

    if !first_verification_complete {
        // frontier is added after subtree roots to retain subtree roots below birthday.
        // the height is bound first: a wallet guard in an `if let` scrutinee lives through the body, and
        // the body takes the write lock.
        let initial_frontier_height =
            initial_frontier_height(session.consensus_parameters, &*session.wallet.read().await)?;
        if let Some(birthday) = initial_frontier_height {
            let Some(frontiers) = unless_shutdown(
                session.sync_mode,
                client::get_frontiers(
                    session.fetch_request_sender.clone(),
                    session.consensus_parameters,
                    birthday,
                ),
            )
            .await
            else {
                return Ok(None);
            };
            let frontiers = frontiers?;
            insert_initial_frontier(
                &mut *session.write_when_not_paused().await,
                birthday,
                &frontiers,
            )?;
        }
    }

    // now any new transparent scan targets and subtree roots have been added, set ranges to be prioritized
    // for scanning.
    state::prioritize_scan_ranges(
        session.consensus_parameters,
        chain_height,
        &mut *session.write_when_not_paused().await,
    )
    .map_err(SyncError::WalletError)?;

    Ok(Some(()))
}

/// - Takes the wallet's write lock.
/// - Dispatches scan tasks through the scanner.
/// - Moves the sync mode on completion when the session shuts down on completion.
async fn advance_scan<P, W>(
    session: &SyncSession<'_, P, W>,
    scanner: &mut Scanner<P>,
    check_for_new_blocks: bool,
    nullifier_map_limit_exceeded: bool,
) -> Result<ScanStep, SyncError<W::Error>>
where
    P: consensus::Parameters + Sync + Send + 'static,
    W: SyncWallet
        + SyncBlocks
        + SyncTransactions
        + SyncNullifiers
        + SyncOutPoints
        + SyncShardTrees
        + Send,
{
    if new_block_check_is_due(check_for_new_blocks, &scanner.state) {
        tracing::debug!("Sync stage: leaving the scan to check for new blocks.");
        return Ok(ScanStep::CheckForNewBlocks);
    }

    scanner
        .update(
            &mut *session.wallet.write().await,
            nullifier_map_limit_exceeded,
        )
        .await?;

    match step_after_update(
        check_for_new_blocks,
        &scanner.state,
        session.config.shutdown_on_completion,
    ) {
        StepAfterUpdate::ScanAgain => Ok(ScanStep::ScanAgain),
        StepAfterUpdate::RequestShutdown => {
            tracing::debug!("Sync stage: the scan is complete, requesting shutdown.");
            let _ignore_mode_before_completion = session.sync_mode.apply(SyncMode::on_completion);
            Ok(ScanStep::AwaitEvent)
        }
        StepAfterUpdate::AwaitEvent => Ok(ScanStep::AwaitEvent),
    }
}

/// - Takes the wallet's write lock.
/// - Expires transactions and writes the save flag to the wallet.
/// - Shuts down every scan worker and the loader.
/// - Sends the final sync status on `progress`.
/// - Panics when the wallet holds no sync data.
async fn stop_scanner<P, W>(
    wallet: &Arc<RwLock<W>>,
    mut scanner: Scanner<P>,
    progress: &watch::Sender<Option<SyncStatus>>,
) -> Result<SyncStatus, SyncError<W::Error>>
where
    P: consensus::Parameters + Sync + Send + 'static,
    W: SyncWallet
        + SyncBlocks
        + SyncTransactions
        + SyncNullifiers
        + SyncOutPoints
        + SyncShardTrees
        + Send,
{
    expire_transactions(&mut *wallet.write().await)?;

    tracing::debug!("Sync stage: the scan loop ended, stopping the workers.");
    // shutdown workers and loader
    while let Some(worker) = scanner.workers.first() {
        let worker_id = worker.id();
        scanner.shutdown_worker(worker_id).await;
    }
    tracing::debug!("Sync stage: stopping the loader.");
    scanner.shutdown_loader().await?;
    tracing::debug!("Sync stage: publishing the final sync status.");

    let mut wallet_guard = wallet.write().await;
    wallet_guard
        .set_save_flag()
        .map_err(SyncError::WalletError)?;
    let sync_status = match sync_status(&*wallet_guard).await {
        Ok(status) => status,
        Err(SyncStatusError::WalletError(e)) => {
            return Err(SyncError::WalletError(e));
        }
        Err(SyncStatusError::NoSyncData) => {
            panic!("sync data must exist!");
        }
        Err(SyncStatusError::SyncProgressChannelClosed) => {
            panic!("unreachable. outside of the context of progress channel.");
        }
    };
    // error is ignored as correct sync status data will be returned in the SyncResult return
    let _ignore_error = progress.send(Some(sync_status.clone()));
    drop(wallet_guard);

    Ok(sync_status)
}

/// This ensures that the wallet height used to calculate the lower bound for scan range creation is valid.
/// The comparison takes two input heights and uses several constants to select the correct height.
///
/// The input parameter heights are:
///
///   (1) chain_height:
///       * the best block-height reported by the indexer
///   (2) last_known_chain_height
///       * the last max height the wallet recorded from earlier scans
///
/// The constants are:
///   (1) MAX_REORG_ALLOWANCE:
///       * the maximum number of blocks the wallet can truncate during re-org detection
///   (2) Sapling Activation Height:
///       * the lower bound on the wallet birthday
fn checked_wallet_height<W, P>(
    wallet: &mut W,
    chain_height: BlockHeight,
    consensus_parameters: &P,
) -> Result<BlockHeight, SyncError<W::Error>>
where
    W: SyncBlocks + SyncTransactions + SyncNullifiers + SyncOutPoints + SyncShardTrees,
    P: zcash_protocol::consensus::Parameters,
{
    let sync_state = wallet.get_sync_state().map_err(SyncError::WalletError)?;
    if let Some(last_known_chain_height) = sync_state.last_known_chain_height() {
        if last_known_chain_height > chain_height {
            if last_known_chain_height - chain_height >= MAX_REORG_ALLOWANCE {
                // There's a human attention requiring problem, the wallet supplied
                // last_known_chain_height is more than MAX_REORG_ALLOWANCE **above**
                // the proxy's reported height.
                return Err(SyncError::ChainError(
                    u32::from(last_known_chain_height),
                    MAX_REORG_ALLOWANCE,
                    u32::from(chain_height),
                ));
            }
            // The wallet reported height is above the current proxy height
            // reset to the proxy height.
            truncate_wallet_data(wallet, chain_height)?;
            let sync_state = wallet
                .get_sync_state_mut()
                .map_err(SyncError::WalletError)?;
            sync_state.truncate_scan_ranges(chain_height);
            // the truncated blocks are scanned again when the chain extends. transparent address discovery is only
            // performed at the start of the sync session so the compact block transparent data of these blocks must
            // be scanned.
            sync_state.lower_transparent_scan_floor(chain_height);
            wallet.set_save_flag().map_err(SyncError::WalletError)?;
            return Ok(chain_height);
        }
        // The last wallet reported height is equal or below the proxy height.
        Ok(last_known_chain_height)
    } else {
        // This is the wallet's first sync. Use [birthday - 1] as wallet height.
        let sapling_activation_height = consensus_parameters
            .activation_height(consensus::NetworkUpgrade::Sapling)
            .expect("sapling activation height should always return Some");
        let birthday = wallet.get_birthday().map_err(SyncError::WalletError)?;
        if birthday > chain_height {
            // Human attention requiring error, a birthday *above* the proxy reported
            // chain height has been provided.
            return Err(SyncError::ChainError(
                u32::from(birthday),
                MAX_REORG_ALLOWANCE,
                u32::from(chain_height),
            ));
        } else if birthday < sapling_activation_height {
            return Err(SyncError::BirthdayBelowSapling(
                u32::from(birthday),
                u32::from(sapling_activation_height),
            ));
        }

        Ok(birthday - 1)
    }
}

/// Creates a [`self::SyncStatus`] from the wallet's current [`crate::wallet::SyncState`].
///
/// Intended to be called while [`self::sync`] is running in a separate task.
pub async fn sync_status<W>(wallet: &W) -> Result<SyncStatus, SyncStatusError<W::Error>>
where
    W: SyncWallet + SyncBlocks,
{
    /// Sums one per-pool trio of output counts into the pool-agnostic
    /// total. Pure and total: this is the single definition of which
    /// pools participate in scan-progress accounting, so every
    /// consumer (the per-pool counts and the exact u64 ratio) agrees by
    /// construction, and adding a pool touches exactly this function.
    fn output_pool_total(sapling: u32, orchard: u32, ironwood: u32) -> u64 {
        u64::from(sapling) + u64::from(orchard) + u64::from(ironwood)
    }

    /// The block a span's own first height contributes to the span's inclusive length.
    const INCLUSIVE_SPAN_ADJUSTMENT: u32 = 1;

    let (
        total_sapling_outputs_scanned,
        total_orchard_outputs_scanned,
        total_ironwood_outputs_scanned,
    ) = state::calculate_scanned_outputs(wallet).map_err(SyncStatusError::WalletError)?;
    let total_outputs_scanned = output_pool_total(
        total_sapling_outputs_scanned,
        total_orchard_outputs_scanned,
        total_ironwood_outputs_scanned,
    );

    let sync_state = wallet
        .get_sync_state()
        .map_err(SyncStatusError::WalletError)?;
    if sync_state.initial_sync_state().sync_start_height() == 0.into() {
        return Ok(SyncStatus {
            scan_ranges: sync_state.scan_ranges().to_vec(),
            sync_start_height: 0.into(),
            session_blocks_scanned: 0,
            total_blocks_scanned: 0,
            total_blocks: 0,
            session_sapling_outputs_scanned: 0,
            session_orchard_outputs_scanned: 0,
            session_ironwood_outputs_scanned: 0,
            total_sapling_outputs_scanned: 0,
            total_orchard_outputs_scanned: 0,
            total_ironwood_outputs_scanned: 0,
            total_outputs_scanned: 0,
            total_outputs: 0,
        });
    }
    let total_blocks_scanned = sync_state.calculate_scanned_blocks();

    let birthday = sync_state
        .wallet_birthday()
        .ok_or(SyncStatusError::NoSyncData)?;
    let last_known_chain_height = sync_state
        .last_known_chain_height()
        .ok_or(SyncStatusError::NoSyncData)?;
    let total_blocks = u32::from(last_known_chain_height)
        .saturating_sub(u32::from(birthday))
        .saturating_add(INCLUSIVE_SPAN_ADJUSTMENT);
    let total_sapling_outputs = sync_state
        .initial_sync_state()
        .wallet_tree_bounds()
        .sapling_final_tree_size
        .saturating_sub(
            sync_state
                .initial_sync_state()
                .wallet_tree_bounds()
                .sapling_initial_tree_size,
        );
    let total_orchard_outputs = sync_state
        .initial_sync_state()
        .wallet_tree_bounds()
        .orchard_final_tree_size
        .saturating_sub(
            sync_state
                .initial_sync_state()
                .wallet_tree_bounds()
                .orchard_initial_tree_size,
        );
    let total_ironwood_outputs = sync_state
        .initial_sync_state()
        .wallet_tree_bounds()
        .ironwood_final_tree_size
        .saturating_sub(
            sync_state
                .initial_sync_state()
                .wallet_tree_bounds()
                .ironwood_initial_tree_size,
        );
    let total_outputs = output_pool_total(
        total_sapling_outputs,
        total_orchard_outputs,
        total_ironwood_outputs,
    );

    let session_blocks_scanned = total_blocks_scanned
        .saturating_sub(sync_state.initial_sync_state().previously_scanned_blocks());

    let session_sapling_outputs_scanned = total_sapling_outputs_scanned.saturating_sub(
        sync_state
            .initial_sync_state()
            .previously_scanned_sapling_outputs(),
    );
    let session_orchard_outputs_scanned = total_orchard_outputs_scanned.saturating_sub(
        sync_state
            .initial_sync_state()
            .previously_scanned_orchard_outputs(),
    );
    let session_ironwood_outputs_scanned = total_ironwood_outputs_scanned.saturating_sub(
        sync_state
            .initial_sync_state()
            .previously_scanned_ironwood_outputs(),
    );
    Ok(SyncStatus {
        scan_ranges: sync_state.scan_ranges().to_vec(),
        sync_start_height: sync_state.initial_sync_state().sync_start_height(),
        session_blocks_scanned,
        total_blocks_scanned,
        total_blocks,
        session_sapling_outputs_scanned,
        total_sapling_outputs_scanned,
        session_orchard_outputs_scanned,
        total_orchard_outputs_scanned,
        session_ironwood_outputs_scanned,
        total_ironwood_outputs_scanned,
        total_outputs_scanned,
        total_outputs,
    })
}

/// Publishes the wallet's current sync status to the progress channel.
async fn publish_sync_status<W>(
    wallet: &W,
    progress: &watch::Sender<Option<SyncStatus>>,
) -> Result<(), SyncStatusError<W::Error>>
where
    W: SyncWallet + SyncBlocks,
{
    match sync_status(wallet).await {
        Ok(status) => {
            progress
                .send(Some(status))
                .map_err(|_| SyncStatusError::SyncProgressChannelClosed)?;
        }
        Err(e) => {
            return Err(e);
        }
    }

    Ok(())
}

/// Scans a pending `transaction` of a given `status`, adding to the wallet and updating output spend statuses.
///
/// Used both internally for scanning mempool transactions and externally for scanning calculated and transmitted
/// transactions during send.
///
/// Panics if `status` is of `Confirmed` variant.
pub fn scan_pending_transaction<W>(
    consensus_parameters: &impl consensus::Parameters,
    ufvks: &HashMap<AccountId, UnifiedFullViewingKey>,
    wallet: &mut W,
    transaction: Transaction,
    status: ConfirmationStatus,
    datetime: u32,
) -> Result<(), SyncError<W::Error>>
where
    W: SyncWallet + SyncBlocks + SyncTransactions + SyncNullifiers + SyncOutPoints + SyncShardTrees,
{
    if matches!(status, ConfirmationStatus::Confirmed(_)) {
        panic!("this fn is for unconfirmed transactions only");
    }

    let transparent_addresses: HashMap<String, TransparentAddressId> = wallet
        .get_transparent_addresses()
        .map_err(SyncError::WalletError)?
        .iter()
        .map(|(id, address)| (address.clone(), *id))
        .collect();
    let mut pending_transaction_nullifiers = NullifierMap::new();
    let mut pending_transaction_outpoints = BTreeMap::new();
    let pending_transaction = scan_transaction(
        consensus_parameters,
        ufvks,
        transaction.txid(),
        transaction,
        status,
        None,
        &mut pending_transaction_nullifiers,
        &mut pending_transaction_outpoints,
        &transparent_addresses,
        datetime,
    )?;

    let wallet_transactions = wallet
        .get_wallet_transactions()
        .map_err(SyncError::WalletError)?;

    // return if transaction is not relevant to the wallet
    let spends_wallet_outputs =
        !spend::collect_transaction_spends(&pending_transaction, wallet_transactions).is_empty();
    if pending_transaction.transparent_coins().is_empty()
        && pending_transaction.sapling_notes().is_empty()
        && pending_transaction.orchard_notes().is_empty()
        && pending_transaction.ironwood_notes().is_empty()
        && pending_transaction.outgoing_sapling_notes().is_empty()
        && pending_transaction.outgoing_orchard_notes().is_empty()
        && pending_transaction.outgoing_ironwood_notes().is_empty()
        && !spends_wallet_outputs
    {
        return Ok(());
    }

    wallet
        .insert_wallet_transaction(pending_transaction)
        .map_err(SyncError::WalletError)?;

    Ok(())
}

/// Resets the spending transaction field of all outputs that were previously spent but became unspent due to a
/// spending transactions becoming invalid.
///
/// `invalid_txids` are the id's of the invalidated spending transactions. Any outputs in the `wallet_transactions`
/// matching these spending transactions will be reset back to `None`.
pub fn reset_spends(
    wallet_transactions: &mut HashMap<TxId, TransactionRecord>,
    invalid_txids: Vec<TxId>,
) {
    for transaction in wallet_transactions.values_mut() {
        reset_invalid_spends(transaction.ironwood_notes_mut(), &invalid_txids);
        reset_invalid_spends(transaction.orchard_notes_mut(), &invalid_txids);
        reset_invalid_spends(transaction.sapling_notes_mut(), &invalid_txids);
        reset_invalid_spends(transaction.transparent_coins_mut(), &invalid_txids);
    }
}

/// - Sets the spending transaction of each of `outputs` spent by one of `invalid_txids` to `None`.
fn reset_invalid_spends<O: OutputInterface>(outputs: Vec<&mut O>, invalid_txids: &[TxId]) {
    for output in outputs {
        if output
            .spending_transaction()
            .is_some_and(|spending_txid| invalid_txids.contains(&spending_txid))
        {
            output.set_spending_transaction(None);
        }
    }
}

/// Sets transactions associated with list of `failed_txids` in `wallet_transactions` to `Failed` status.
///
/// Transactions with `Confirmed` status are skipped with a warning. A mined transaction
/// cannot fail, since only a reorg can un-mine it, and reorgs are handled by truncation, which
/// reopens the affected scan ranges. For a confirmed transaction the note's
/// `spending_transaction` field is the wallet's only durable record of the on-chain spend
/// (the nullifier-map entry is pruned once the fully scanned height passes the spending
/// block), so resetting it here would create a permanent phantom unspent note that no
/// forward sync can correct.
pub fn set_transactions_failed(
    wallet_transactions: &mut HashMap<TxId, TransactionRecord>,
    failed_txids: Vec<TxId>,
) {
    let (confirmed_txids, failable_txids): (Vec<TxId>, Vec<TxId>) =
        failed_txids.into_iter().partition(|txid| {
            wallet_transactions
                .get(txid)
                .is_some_and(|transaction| transaction.status().is_confirmed())
        });
    for confirmed_txid in confirmed_txids {
        tracing::warn!(
            "refusing to fail transaction {confirmed_txid} with `Confirmed` status! \
             a mined transaction can only be invalidated by truncation."
        );
    }
    set_transactions_failed_unchecked(wallet_transactions, failable_txids);
}

/// As [`set_transactions_failed`], without the guard against failing `Confirmed`
/// transactions.
///
/// Only truncation may take this path: it fails transactions in reorged-away blocks and
/// simultaneously reopens the affected scan ranges, so re-scanning is guaranteed to
/// re-detect any spends that are still on the best chain.
pub(crate) fn set_transactions_failed_unchecked(
    wallet_transactions: &mut HashMap<TxId, TransactionRecord>,
    failed_txids: Vec<TxId>,
) {
    for failed_txid in failed_txids.iter() {
        if let Some(transaction) = wallet_transactions.get_mut(failed_txid) {
            let height = transaction.status().get_height();
            transaction.update_status(
                ConfirmationStatus::Failed(height),
                SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .expect("infalliable for such long time periods")
                    .as_secs() as u32,
                true,
            );
        }
    }
    reset_spends(wallet_transactions, failed_txids);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MempoolDrainVerdict {
    ///  The mempool stream has been connected for sufficient duration to be shutdown and all recieved mempool
    /// transactions are processed.
    ShutdownAndDrainComplete,
    ///  The mempool stream has been connected for sufficient duration to be shutdown but not all recieved mempool
    /// transactions have been processed.
    ShutdownNotDrained,
    /// The mempool stream has not been connected for sufficient duration to be shutdown.
    NotShutdown,
}

async fn mempool_drain_verdict(
    shutdown_mempool: &CancellationToken,
    unprocessed_mempool_transactions_count: &AtomicU32,
    mempool_shutdown_timer: Duration,
    mempool_stream_connection_timer: Option<Duration>,
) -> MempoolDrainVerdict {
    use zl_netutils::time::{MEMPOOL_DRAIN_CEILING, MEMPOOL_DRAIN_SETTLE};

    if mempool_shutdown_timer < MEMPOOL_DRAIN_CEILING {
        let Some(mempool_elapsed) = mempool_stream_connection_timer else {
            // if mempool stream has not connected yet, continue scanning unless its timed out
            return MempoolDrainVerdict::NotShutdown;
        };
        // wait if the mempool stream has not been connected for sufficient time to receive mempool transactions
        if let Some(mempool_startup_remaining) = MEMPOOL_DRAIN_SETTLE.checked_sub(mempool_elapsed) {
            tokio::time::sleep(mempool_startup_remaining).await;
        }
    }

    // shutdown mempool monitor
    shutdown_mempool.cancel();

    // continue scanning if mempool transaction have been received but haven't finished being preocessed
    if unprocessed_mempool_transactions_count.load(atomic::Ordering::Acquire) > 0 {
        return MempoolDrainVerdict::ShutdownNotDrained;
    }

    MempoolDrainVerdict::ShutdownAndDrainComplete
}

/// The state of the mempool drain after a shutdown request is evaluated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MempoolDrain {
    /// The mempool monitor is shut down and every received mempool transaction is processed.
    Complete,
    /// The mempool monitor is shut down and received mempool transactions remain to process.
    Pending,
}

/// Evaluates the mempool drain for a shutdown request. While the mempool stream has not connected and the drain
/// ceiling has not passed, waits for either and evaluates again.
async fn settled_mempool_drain(
    shutdown_mempool: &CancellationToken,
    unprocessed_mempool_transactions_count: &AtomicU32,
    mempool_shutdown_timer: Instant,
    mempool_stream_connected_at: &mut watch::Receiver<Option<Instant>>,
) -> MempoolDrain {
    use zl_netutils::time::MEMPOOL_DRAIN_CEILING;

    loop {
        let mempool_stream_connection_timer =
            mempool_stream_connected_at.borrow().map(|at| at.elapsed());
        match mempool_drain_verdict(
            shutdown_mempool,
            unprocessed_mempool_transactions_count,
            mempool_shutdown_timer.elapsed(),
            mempool_stream_connection_timer,
        )
        .await
        {
            MempoolDrainVerdict::ShutdownAndDrainComplete => return MempoolDrain::Complete,
            MempoolDrainVerdict::ShutdownNotDrained => return MempoolDrain::Pending,
            MempoolDrainVerdict::NotShutdown => (),
        }
        let ceiling_remaining =
            MEMPOOL_DRAIN_CEILING.saturating_sub(mempool_shutdown_timer.elapsed());
        let monitor_exited = matches!(
            tokio::time::timeout(
                ceiling_remaining,
                mempool_stream_connected_at.wait_for(Option::is_some),
            )
            .await,
            Ok(Err(_))
        );
        if monitor_exited {
            tokio::time::sleep(ceiling_remaining).await;
        }
    }
}

/// Wallet updates from [`process_scan_results`] that must also be applied to the [`Scanner`].
#[derive(Debug, Default)]
struct ProcessedScanResults {
    /// Transparent gap addresses found in use by scanning.
    new_transparent_inuse_addresses: HashMap<String, TransparentAddressId>,
    /// Transparent gap addresses derived to replace the gap addresses found in use.
    new_transparent_gap_addresses: HashMap<String, TransparentAddressId>,
    /// The height of the first block of a scan range that failed the continuity check with the block below it. The
    /// first blocks of the scan range have been set to `Verify`, so the scanner must return to verifying, and a
    /// re-org they detect is measured from this height.
    reorg_detection_start_height: Option<BlockHeight>,
}

/// Applies the scan results of one load to the wallet and returns the transparent addresses the scan found, after a
/// re-org recovery truncates the wallet, and after stale results are discarded with their part of the scan range
/// reset.
///
/// `previous_chain_height` is the chain height the wallet's scanned state was formed against: the chain tip of
/// the previous session, or the one before the blocks a continuous session found newly mined. The validator
/// finalizes every block more than the re-org allowance below its tip, so a hash that disagrees that far below
/// it is a different chain and clears the wallet with the chain error, as a re-org deeper than the allowance
/// does.
#[allow(clippy::too_many_arguments)]
async fn process_scan_results<W>(
    consensus_parameters: &(impl consensus::Parameters + Sync),
    wallet: &mut W,
    fetch_request_sender: mpsc::UnboundedSender<FetchRequest>,
    ufvks: &HashMap<AccountId, UnifiedFullViewingKey>,
    load: ScanLoad,
    in_flight_tasks: &BTreeMap<TaskId, ScanRange>,
    scan_results: Result<ScanResults, ScanError>,
    previous_chain_height: BlockHeight,
    performance_level: PerformanceLevel,
    nullifier_map_limit_exceeded: &mut bool,
) -> Result<ProcessedScanResults, SyncError<W::Error>>
where
    W: SyncWallet
        + SyncBlocks
        + SyncTransactions
        + SyncNullifiers
        + SyncOutPoints
        + SyncShardTrees
        + Send,
{
    let ScanLoad {
        task_id,
        scan_range,
        chain_height,
        highest_scanned_height,
    } = load;
    let task = in_flight_tasks
        .get(&task_id)
        .expect("a task stays in flight until its last load is processed");
    let later_tasks = in_flight_tasks
        .range((Bound::Excluded(task_id), Bound::Unbounded))
        .map(|(_, task)| task.block_range().clone())
        .collect::<Vec<_>>();
    let sync_state = wallet
        .get_sync_state_mut()
        .map_err(SyncError::WalletError)?;
    match state::scan_results_standing(
        sync_state.scan_ranges(),
        &later_tasks,
        task,
        scan_range.block_range(),
    ) {
        ScanResultsStanding::Current => {}
        ScanResultsStanding::Stale { cause, reset } => {
            sync_state.reset_stale_load(task.priority(), &reset);
            tracing::info!("Stale scan results of {scan_range} discarded: {cause:?}.");

            return Ok(ProcessedScanResults::default());
        }
    }

    match scan_results {
        Ok(results) => {
            let ScanResults {
                mut nullifiers,
                mut outpoints,
                scanned_blocks,
                mut wallet_transactions,
                dropped_scan_targets,
                sapling_located_trees,
                orchard_located_trees,
                ironwood_located_trees,
                new_transparent_inuse_addresses,
                new_transparent_gap_addresses,
            } = results;

            wallet
                .get_sync_state_mut()
                .map_err(SyncError::WalletError)?
                .retain_scan_targets(|scan_target| !dropped_scan_targets.contains(scan_target));

            if scan_range.priority() == ScanPriority::ScannedWithoutMapping {
                let first_unscanned_range = wallet
                    .get_sync_state()
                    .map_err(SyncError::WalletError)?
                    .scan_ranges()
                    .iter()
                    .find(|scan_range| scan_range.priority() != ScanPriority::Scanned)
                    .expect("the scan range being processed is not yet set to scanned so at least one unscanned range must exist");
                if !first_unscanned_range.encloses(scan_range.block_range()) {
                    // in this rare edge case, a scanned `ScannedWithoutMapping` range was the highest priority yet it was not the first unscanned range so it must be discarded to avoid missing spends

                    // reset scan range from `RefetchingNullifiers` to `ScannedWithoutMapping`
                    wallet
                        .get_sync_state_mut()
                        .map_err(SyncError::WalletError)?
                        .reset_refetching_nullifiers_scan_range(scan_range.block_range().clone());
                    tracing::debug!(
                        "Nullifiers discarded and will be re-fetched to avoid missing spends."
                    );

                    return Ok(ProcessedScanResults {
                        new_transparent_inuse_addresses,
                        new_transparent_gap_addresses,
                        reorg_detection_start_height: None,
                    });
                }

                // the server requests are made before the wallet is updated, so a failed request leaves the wallet
                // as it was before the scan results were processed.
                //
                // fetch missing block bounds in the case that the load's nullifier budget was reached and the fetch nullifier
                // scan range was split.
                let mut missing_block_bounds = BTreeMap::new();
                let full_refetching_nullifiers_range = wallet
                    .get_sync_state()
                    .map_err(SyncError::WalletError)?
                    .scan_ranges()
                    .iter()
                    .find(|&wallet_scan_range| wallet_scan_range.encloses(scan_range.block_range()))
                    .expect("wallet scan range containing scan range should exist!");
                if scan_range.block_range().start
                    != full_refetching_nullifiers_range.block_range().start
                    || scan_range.block_range().end
                        != full_refetching_nullifiers_range.block_range().end
                {
                    for block_bound in [
                        scan_range.block_range().start - 1,
                        scan_range.block_range().start,
                        scan_range.block_range().end - 1,
                        scan_range.block_range().end,
                    ] {
                        if block_bound < full_refetching_nullifiers_range.block_range().start
                            || block_bound >= full_refetching_nullifiers_range.block_range().end
                        {
                            continue;
                        }
                        if wallet.get_wallet_block(block_bound).is_err() {
                            missing_block_bounds.insert(
                                block_bound,
                                crate::wallet::wallet_block_from_compact_block(
                                    consensus_parameters,
                                    fetch_request_sender.clone(),
                                    &client::get_compact_block(
                                        fetch_request_sender.clone(),
                                        block_bound,
                                    )
                                    .await?,
                                )
                                .await?,
                            );
                        }
                    }
                }
                let shielded_spend_scan_targets = spend::locate_shielded_spends(
                    consensus_parameters,
                    &*wallet,
                    fetch_request_sender.clone(),
                    ufvks,
                    &missing_block_bounds,
                    &mut wallet_transactions,
                    &nullifiers,
                )
                .await?;

                if !missing_block_bounds.is_empty() {
                    wallet
                        .append_wallet_blocks(missing_block_bounds)
                        .map_err(SyncError::WalletError)?;
                }
                wallet
                    .extend_wallet_transactions(wallet_transactions)
                    .map_err(SyncError::WalletError)?;
                spend::apply_shielded_spends(
                    consensus_parameters,
                    wallet,
                    shielded_spend_scan_targets,
                )
                .map_err(SyncError::WalletError)?;

                wallet
                    .get_sync_state_mut()
                    .map_err(SyncError::WalletError)?
                    .set_scanned_scan_range(
                        scan_range.block_range().clone(),
                        true, // NOTE: although nullifiers are not actually added to the wallet's nullifier map for efficiency, there is effectively no difference as spends are still updated using the re-fetched nullifiers and would be removed on the following cleanup (`remove_irrelevant_data`) due to `ScannedWithoutMapping` ranges always being the first non-scanned range and therefore always raise the wallet's fully scanned height after processing.
                    );
            } else {
                // nullifiers are not mapped if nullifier map size limit will be exceeded
                if !*nullifier_map_limit_exceeded {
                    let nullifier_map = wallet.get_nullifiers().map_err(SyncError::WalletError)?;
                    if max_nullifier_map_size(performance_level).is_some_and(|max| {
                        nullifier_map.orchard.len()
                            + nullifier_map.sapling.len()
                            + nullifier_map.ironwood.len()
                            + nullifiers.orchard.len()
                            + nullifiers.sapling.len()
                            + nullifiers.ironwood.len()
                            > max
                    }) {
                        *nullifier_map_limit_exceeded = true;
                    }
                }
                let mut map_nullifiers = !*nullifier_map_limit_exceeded;

                // always map nullifiers if scanning the lowest range to be scanned for final spend detection.
                // this will set the range to `Scanned` (as oppose to `ScannedWithoutMapping`) and prevent immediate
                // re-fetching of the nullifiers in this range. these will be immediately cleared after cleanup so will not
                // have an impact on memory or wallet file size.
                // the selected range is not the lowest range to be scanned unless all ranges before it are scanned or
                // scanning.
                for query_scan_range in wallet
                    .get_sync_state()
                    .map_err(SyncError::WalletError)?
                    .scan_ranges()
                {
                    let scan_priority = query_scan_range.priority();
                    if scan_priority != ScanPriority::Scanned
                        && scan_priority != ScanPriority::Scanning
                        && scan_priority != ScanPriority::RefetchingNullifiers
                    {
                        break;
                    }

                    if scan_priority == ScanPriority::Scanning
                        && query_scan_range.encloses(scan_range.block_range())
                    {
                        map_nullifiers = true;
                        break;
                    }
                }

                // the server requests that spend detection depends on are made before the wallet is updated, so a
                // failed request leaves the wallet as it was before the scan results were processed. the spends are
                // located with the wallet only read and the scanned data passed in beside it, and the spending
                // transactions that are fetched join the scanned transactions.
                let transparent_spend_scan_targets = spend::locate_transparent_spends(
                    consensus_parameters,
                    &*wallet,
                    fetch_request_sender.clone(),
                    ufvks,
                    &scanned_blocks,
                    &mut wallet_transactions,
                    &outpoints,
                )
                .await?;
                let shielded_spend_scan_targets = spend::locate_shielded_spends(
                    consensus_parameters,
                    &*wallet,
                    fetch_request_sender.clone(),
                    ufvks,
                    &scanned_blocks,
                    &mut wallet_transactions,
                    &nullifiers,
                )
                .await?;

                update_wallet_data(
                    consensus_parameters,
                    wallet,
                    fetch_request_sender,
                    ufvks,
                    &scan_range,
                    chain_height,
                    highest_scanned_height,
                    if map_nullifiers {
                        Some(&mut nullifiers)
                    } else {
                        None
                    },
                    // compact block transparent inputs at or below the transparent scan floor are not collected
                    // during scanning so all outpoints are mapped.
                    &mut outpoints,
                    wallet_transactions,
                    sapling_located_trees,
                    orchard_located_trees,
                    ironwood_located_trees,
                    &new_transparent_inuse_addresses,
                )
                .await?;
                spend::apply_transparent_spends(wallet, transparent_spend_scan_targets)
                    .map_err(SyncError::WalletError)?;
                spend::apply_shielded_spends(
                    consensus_parameters,
                    wallet,
                    shielded_spend_scan_targets,
                )
                .map_err(SyncError::WalletError)?;
                add_scanned_blocks(wallet, scanned_blocks, &scan_range)
                    .map_err(SyncError::WalletError)?;

                wallet
                    .get_sync_state_mut()
                    .map_err(SyncError::WalletError)?
                    .set_scanned_scan_range(scan_range.block_range().clone(), map_nullifiers);
                wallet
                    .get_sync_state_mut()
                    .map_err(SyncError::WalletError)?
                    .merge_scan_ranges(ScanPriority::ScannedWithoutMapping);
            }

            wallet
                .get_sync_state_mut()
                .map_err(SyncError::WalletError)?
                .merge_scan_ranges(ScanPriority::Scanned);
            remove_irrelevant_data(wallet).map_err(SyncError::WalletError)?;
            tracing::debug!("Scan results processed.");

            Ok(ProcessedScanResults {
                new_transparent_inuse_addresses,
                new_transparent_gap_addresses,
                reorg_detection_start_height: None,
            })
        }
        Err(ScanError::ContinuityError(ContinuityError::HashDiscontinuity { height, .. })) => {
            tracing::warn!("Hash discontinuity detected before block {height}.");
            if height == scan_range.block_range().start
                && scan_range.priority() == ScanPriority::Verify
            {
                tracing::info!("Re-org detected.");
                let sync_state = wallet
                    .get_sync_state_mut()
                    .map_err(SyncError::WalletError)?;
                let last_known_chain_height = sync_state
                    .last_known_chain_height()
                    .expect("scan ranges should be non-empty in this scope");

                sync_state.reset_verify_scan_range(scan_range.block_range());

                // extend verification range to VERIFY_BLOCK_RANGE_SIZE blocks below current verification range
                let current_reorg_detection_start_height = sync_state
                    .set_verify_scan_range(height - 1, state::VerifyEnd::VerifyHighest)
                    .block_range()
                    .start;
                sync_state.merge_scan_ranges(ScanPriority::Verify);

                // a block more than the allowance below the chain height the wallet's state was formed against is
                // final on the wallet's chain, whatever its highest scanned block, so a disagreement there is a
                // different chain rather than a re-org to truncate
                if previous_chain_height - current_reorg_detection_start_height
                    > MAX_REORG_ALLOWANCE
                {
                    clear_wallet_data(wallet)?;

                    return Err(ServerError::ChainVerificationError.into());
                }

                let reorg_truncate_height = current_reorg_detection_start_height - 1;
                truncate_wallet_data(wallet, reorg_truncate_height)?;
                let sync_state = wallet
                    .get_sync_state_mut()
                    .map_err(SyncError::WalletError)?;
                // truncation removes the wallet data of every block above the truncation height. the verification
                // range is scanned again, and so is any scanned range above it.
                sync_state.reopen_scan_ranges_inner(current_reorg_detection_start_height);
                // transparent address discovery is not performed again during this sync session so the compact block
                // transparent data of the re-orged blocks must be scanned.
                sync_state.lower_transparent_scan_floor(reorg_truncate_height);

                // the truncated wallet with its scan ranges reopened is complete as it is. the requests made here
                // only feed the initial sync state, which reports the progress of this session and is calculated
                // again at the start of the next one, so a failed request costs nothing that lasts.
                let tree_bounds_source =
                    state::TreeBoundsSource::read(&*wallet, last_known_chain_height)
                        .map_err(SyncError::WalletError)?;
                let tree_bounds = state::fetch_tree_bounds(
                    consensus_parameters,
                    fetch_request_sender.clone(),
                    tree_bounds_source,
                )
                .await?;
                state::set_initial_state(wallet, last_known_chain_height, tree_bounds)?;

                Ok(ProcessedScanResults::default())
            } else if height == scan_range.block_range().start {
                // the first block of the scan range does not follow the block below it, which is held by the wallet
                // or was kept by the loader from an earlier scan. a re-org has replaced that block since.
                // the scan range is scanned again with its first blocks set to `Verify`. if the wallet holds the
                // block below, the continuity check fails again and is then handled as a re-org.
                tracing::info!("Verifying {scan_range} again.");
                let sync_state = wallet
                    .get_sync_state_mut()
                    .map_err(SyncError::WalletError)?;
                sync_state.reset_stale_load(
                    task.priority(),
                    std::slice::from_ref(scan_range.block_range()),
                );
                sync_state.set_verify_scan_range(height, state::VerifyEnd::VerifyLowest);
                sync_state.merge_scan_ranges(ScanPriority::Verify);

                Ok(ProcessedScanResults {
                    reorg_detection_start_height: Some(height),
                    ..Default::default()
                })
            } else {
                Err(scan_results
                    .expect_err("must be error variant in this scope")
                    .into())
            }
        }
        Err(ScanError::IncorrectTreeSize {
            shielded_protocol: PoolType::Shielded(pool),
            height,
            block_metadata_size,
            calculated_size,
        }) => {
            tracing::error!(
                "RESCAN TRIGGERED: at height {height}, {pool:?} history recorded a commitment \
                 tree of {calculated_size} where the chain reports {block_metadata_size}; the \
                 wallet's {pool:?} records are being cleared back to the pool activation height \
                 and the next sync rescans from there."
            );
            Err(truncate_to_pool_activation_height(
                consensus_parameters,
                fetch_request_sender.clone(),
                wallet,
                pool,
                height,
                block_metadata_size,
                calculated_size,
            )
            .await?)
        }
        Err(e) => Err(e.into()),
    }
}

/// Truncates the wallet back to the `target_pool` activation height.
///
/// Wallet blocks, transactions, nullifiers and outpoints are all cleared at or above the target pool's activation
/// height.
///
/// The target pool and any pool that came in a later network upgrade have their shard trees cleared. Any earlier
/// pool's will truncate back to the earliest checkpoint above the target pool's acitvation height. This means that
/// some shard tree data above the target pool's activation height may be retained in the wallet. However, in the
/// case of an older version of the sync engine scanning blocks from a new incompatible pool epoch, all shard tree data
/// for earlier pool's will be correct. Re-insertion of this shard tree data on rescan will not cause any issues.
async fn truncate_to_pool_activation_height<W>(
    consensus_parameters: &impl consensus::Parameters,
    fetch_request_sender: mpsc::UnboundedSender<FetchRequest>,
    wallet: &mut W,
    target_pool: ShieldedPool,
    disagreed_at: BlockHeight,
    block_metadata_size: u32,
    calculated_size: u32,
) -> Result<SyncError<W::Error>, SyncError<W::Error>>
where
    W: SyncWallet + SyncBlocks + SyncTransactions + SyncNullifiers + SyncOutPoints + SyncShardTrees,
{
    let birthday = wallet.get_birthday().map_err(SyncError::WalletError)?;
    let Some(activation) = PoolActivation::of(consensus_parameters, target_pool) else {
        // A pool the chain never activates cannot have been served, so it
        // cannot be the one that disagreed.
        panic!("{target_pool:?} reported a tree size on a chain that never activates it");
    };
    let rescan_from = activation.max_with(birthday);
    // the wallet's records of the pool are wrong, not the chain's: these transactions were served and are
    // targeted as the sync engine's own, so one the server no longer serves is reported as an inconsistency.
    let rescan_targets = wallet
        .get_wallet_transactions()
        .map_err(SyncError::WalletError)?
        .values()
        .filter(|&transaction| transaction.status().is_confirmed_after_or_at(&rescan_from))
        .map(|transaction| {
            ScanTarget::internal(transaction.status().get_height(), transaction.txid())
        })
        .collect::<Vec<_>>();

    // the server requests are made before the wallet is updated, so a failed request leaves the wallet as it was
    // and the next sync session finds the same disagreement.
    let frontiers =
        client::get_frontiers(fetch_request_sender.clone(), consensus_parameters, birthday).await?;
    let missing_block_bound = state::fetch_reopened_block_bound(
        consensus_parameters,
        fetch_request_sender,
        &*wallet,
        rescan_from,
    )
    .await?;

    // the shard trees of the pools that are kept are rolled back to the rescan height before the records are
    // truncated, as the rollback is the only step of the wallet update that can fail. a failed rollback leaves the
    // records as they were.
    let shard_trees = wallet
        .get_shard_trees_mut()
        .map_err(SyncError::WalletError)?;
    for pool in [
        ShieldedPool::Sapling,
        ShieldedPool::Orchard,
        ShieldedPool::Ironwood,
    ] {
        if pool < target_pool {
            match pool {
                ShieldedPool::Sapling => {
                    truncate_tree_to_next_checkpoint(rescan_from - 1, &mut shard_trees.sapling)?;
                }
                ShieldedPool::Orchard => {
                    truncate_tree_to_next_checkpoint(rescan_from - 1, &mut shard_trees.orchard)?;
                }
                ShieldedPool::Ironwood => {
                    truncate_tree_to_next_checkpoint(rescan_from - 1, &mut shard_trees.ironwood)?;
                }
            }
        }
    }

    truncate_stores(wallet, rescan_from - 1, false)?;

    // the shard trees of the cleared pools are rebuilt from the frontier at the wallet birthday and the subtree roots
    // fetched in the next sync session, so the shard ranges of these pools must also be rebuilt from those subtree
    // roots.
    let sync_state = wallet
        .get_sync_state_mut()
        .map_err(SyncError::WalletError)?;
    for pool in [
        ShieldedPool::Sapling,
        ShieldedPool::Orchard,
        ShieldedPool::Ironwood,
    ] {
        if pool >= target_pool {
            sync_state.clear_shard_ranges(pool);
        }
    }

    let retention = Retention::Checkpoint {
        id: birthday,
        marking: Marking::None,
    };
    let shard_trees = wallet
        .get_shard_trees_mut()
        .map_err(SyncError::WalletError)?;
    for pool in [
        ShieldedPool::Sapling,
        ShieldedPool::Orchard,
        ShieldedPool::Ironwood,
    ] {
        if pool >= target_pool {
            shard_trees.clear_pool(pool);
            match pool {
                ShieldedPool::Sapling => shard_trees
                    .sapling
                    .insert_frontier(frontiers.final_sapling_tree().clone(), retention),
                ShieldedPool::Orchard => shard_trees
                    .orchard
                    .insert_frontier(frontiers.final_orchard_tree().clone(), retention),
                ShieldedPool::Ironwood => shard_trees
                    .ironwood
                    .insert_frontier(frontiers.final_ironwood_tree().clone(), retention),
            }
            .expect("infallible");
        }
    }

    state::reopen_scan_ranges_from(wallet, rescan_from, missing_block_bound)
        .map_err(SyncError::WalletError)?;
    let sync_state = wallet
        .get_sync_state_mut()
        .map_err(SyncError::WalletError)?;
    for rescan_target in rescan_targets {
        sync_state.insert_scan_target(rescan_target);
    }
    wallet.set_save_flag().map_err(SyncError::WalletError)?;

    Ok(SyncError::PoolHistoryReopened {
        pool: PoolType::Shielded(target_pool),
        rescan_from,
        disagreed_at,
        block_metadata_size,
        calculated_size,
    })
}

/// Truncate the shard tree to the lowest checkpoint equal to or above the `target_height`.
///
/// If all checkpoints are below target height, do not truncate. Shard tree data at the target height is
/// never removed, only data above the target height.
fn truncate_tree_to_next_checkpoint<H, const DEPTH: u8, const SHARD_HEIGHT: u8>(
    target_height: BlockHeight,
    tree: &mut ShardTree<MemoryShardStore<H, BlockHeight>, DEPTH, SHARD_HEIGHT>,
) -> Result<(), shardtree::error::ShardTreeError<Infallible>>
where
    H: incrementalmerkletree::Hashable + Clone + PartialEq,
{
    let mut truncation_height = None;
    let checkpoint_count = tree.store().checkpoint_count().expect("infallible");
    tree.store()
        .for_each_checkpoint(checkpoint_count, |height, _| {
            if truncation_height.is_some() {
                return Ok(());
            }

            if *height >= target_height {
                truncation_height = Some(*height);
            }

            Ok(())
        })
        .expect("infallible");
    if let Some(h) = truncation_height {
        match tree.rollback_to_checkpoint(h)? {
            RollbackOutcome::RolledBack => (),
            RollbackOutcome::NoSuchCheckpoint => panic!("checkpoint must exist in this scope"),
        }
    }

    Ok(())
}

/// Rolls the shard trees back to the wallet's highest scanned height where they hold state from blocks above it.
///
/// A sync session that ends partway through a wallet update leaves the note commitments and checkpoints of blocks
/// in the shard trees while the scan ranges of these blocks are still to be scanned. Scanning the blocks again
/// inserts the same note commitments, unless a re-org has replaced the blocks since. The note commitments of the
/// replacing blocks then conflict with the stale ones on every sync session, as re-org handling only truncates
/// blocks the wallet records as scanned.
///
/// A rollback also removes the pool's subtree roots above the highest scanned height. [`fetch_subtree_roots`]
/// fetches them again in the same sync session.
fn rollback_unscanned_tree_states<W>(wallet: &mut W) -> Result<(), SyncError<W::Error>>
where
    W: SyncWallet + SyncShardTrees,
{
    let Some(highest_scanned_height) = wallet
        .get_sync_state()
        .map_err(SyncError::WalletError)?
        .highest_scanned_height()
    else {
        return Ok(());
    };

    for pool in [
        ShieldedPool::Sapling,
        ShieldedPool::Orchard,
        ShieldedPool::Ironwood,
    ] {
        let shard_trees = wallet
            .get_shard_trees_mut()
            .map_err(SyncError::WalletError)?;
        let rolled_back = match pool {
            ShieldedPool::Sapling => {
                rollback_unscanned_tree_state(highest_scanned_height, &mut shard_trees.sapling)
            }
            ShieldedPool::Orchard => {
                rollback_unscanned_tree_state(highest_scanned_height, &mut shard_trees.orchard)
            }
            ShieldedPool::Ironwood => {
                rollback_unscanned_tree_state(highest_scanned_height, &mut shard_trees.ironwood)
            }
        }?;
        if rolled_back {
            tracing::warn!(
                "{pool:?} shard tree held state above the highest scanned height \
                 {highest_scanned_height} and was rolled back to its checkpoint at this height."
            );
            wallet.set_save_flag().map_err(SyncError::WalletError)?;
        }
    }

    Ok(())
}

/// Rolls `tree` back to its checkpoint at `highest_scanned_height` where [`truncate::plan_unscanned_state_rollback`]
/// finds state above this height. Returns whether the tree was rolled back.
///
/// shardtree refuses to roll back to a checkpoint whose note commitment the tree is yet to hold or has pruned into
/// a larger subtree. Such a tree is left as it is.
fn rollback_unscanned_tree_state<H, const DEPTH: u8, const SHARD_HEIGHT: u8>(
    highest_scanned_height: BlockHeight,
    tree: &mut ShardTree<MemoryShardStore<H, BlockHeight>, DEPTH, SHARD_HEIGHT>,
) -> Result<bool, shardtree::error::ShardTreeError<Infallible>>
where
    H: incrementalmerkletree::Hashable + Clone + PartialEq,
{
    let Some(checkpoint) = truncate::plan_unscanned_state_rollback(
        truncate::tree_facts(tree, highest_scanned_height),
        highest_scanned_height,
    ) else {
        return Ok(false);
    };

    match tree.rollback_to_checkpoint(checkpoint) {
        Ok(RollbackOutcome::RolledBack) => Ok(true),
        Ok(RollbackOutcome::NoSuchCheckpoint) => panic!("checkpoint must exist in this scope"),
        Err(shardtree::error::ShardTreeError::Query(
            shardtree::error::QueryError::CheckpointPruned,
        )) => {
            tracing::warn!(
                "shard tree holds state above the highest scanned height {highest_scanned_height} \
                 and cannot roll back to its checkpoint at this height."
            );
            Ok(false)
        }
        Err(e) => Err(e),
    }
}

/// Processes mempool transaction.
///
/// Scan the transaction and add to the wallet if relevant.
async fn process_mempool_transaction<W>(
    consensus_parameters: &impl consensus::Parameters,
    ufvks: &HashMap<AccountId, UnifiedFullViewingKey>,
    wallet: &mut W,
    raw_transaction: protocol::RawTransaction,
) -> Result<(), SyncError<W::Error>>
where
    W: SyncWallet + SyncBlocks + SyncTransactions + SyncNullifiers + SyncOutPoints + SyncShardTrees,
{
    // does not use raw transaction height due to a legacy-indexer off-by-one bug and potential to be zero
    let mempool_height = wallet
        .get_sync_state()
        .map_err(SyncError::WalletError)?
        .last_known_chain_height()
        .expect("wallet height must exist after sync is initialised")
        + 1;

    let transaction = zcash_primitives::transaction::Transaction::read(
        &raw_transaction.data[..],
        consensus::BranchId::for_height(consensus_parameters, mempool_height),
    )
    .map_err(ServerError::InvalidTransaction)?;

    tracing::debug!(
        "mempool received txid {} at height {}",
        transaction.txid(),
        mempool_height
    );

    if let Some(tx) = wallet
        .get_wallet_transactions_mut()
        .map_err(SyncError::WalletError)?
        .get_mut(&transaction.txid())
    {
        // a `Failed` transaction observed in the mempool is demonstrably not failed. fall through
        // to re-scan it, restoring its status.
        if !tx.status().is_failed() {
            tx.update_status(
                ConfirmationStatus::Mempool(mempool_height),
                SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .expect("infalliable for such long time periods")
                    .as_secs() as u32,
                false,
            );

            return Ok(());
        }
    }

    scan_pending_transaction(
        consensus_parameters,
        ufvks,
        wallet,
        transaction,
        ConfirmationStatus::Mempool(mempool_height),
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .expect("infalliable for such long time periods")
            .as_secs() as u32,
    )?;

    Ok(())
}

/// Removes wallet blocks, transactions, nullifiers, outpoints and shard tree data above the given `truncate_height`.
///
/// The decision of what a correct truncation does is made purely by
/// [`truncate::plan_truncation`] from the wallet state, the shard-tree
/// state, and the truncation target. This function only applies the
/// returned plan.
fn truncate_wallet_data<W>(
    wallet: &mut W,
    truncate_height: BlockHeight,
) -> Result<(), SyncError<W::Error>>
where
    W: SyncWallet + SyncBlocks + SyncTransactions + SyncNullifiers + SyncOutPoints + SyncShardTrees,
{
    let sync_state = wallet
        .get_sync_state_mut()
        .map_err(SyncError::WalletError)?;
    let wallet_state = truncate::WalletTruncationState {
        birthday: sync_state
            .wallet_birthday()
            .expect("should be non-empty in this scope"),
        highest_scanned_height: sync_state
            .highest_scanned_height()
            .expect("should be non-empty in this scope"),
    };
    match truncate::plan_truncation(wallet_state, truncate_height) {
        truncate::TruncationPlan::NoOp => Ok(()),
        truncate::TruncationPlan::ClearAll => {
            truncate_stores(wallet, consensus::H0, false)?;
            wallet.clear_shard_trees()
        }
        truncate::TruncationPlan::Truncate { height } => {
            truncate_stores(wallet, height, true)?;
            match wallet.truncate_shard_trees(height) {
                Ok(()) => Ok(()),
                Err(SyncError::TruncationError(height, pooltype)) => {
                    clear_wallet_data(wallet)?;

                    Err(SyncError::TruncationError(height, pooltype))
                }
                Err(e) => Err(e),
            }
        }
    }
}

/// Removes wallet blocks, transactions, nullifiers, outpoints and scan targets above the
/// given `truncate_height`.
///
/// If `set_truncated_transactions_failed` is set, transactions will not be removed from the wallet but their status
/// will be updated to `Failed`.
fn truncate_stores<W>(
    wallet: &mut W,
    truncate_height: BlockHeight,
    set_truncated_transactions_failed: bool,
) -> Result<(), SyncError<W::Error>>
where
    W: SyncWallet + SyncBlocks + SyncTransactions + SyncNullifiers + SyncOutPoints,
{
    wallet
        .truncate_wallet_blocks(truncate_height)
        .map_err(SyncError::WalletError)?;
    wallet
        .truncate_wallet_transactions(truncate_height, set_truncated_transactions_failed)
        .map_err(SyncError::WalletError)?;
    wallet
        .truncate_nullifiers(truncate_height)
        .map_err(SyncError::WalletError)?;
    wallet
        .truncate_outpoints(truncate_height)
        .map_err(SyncError::WalletError)?;
    // a target above the truncation names a transaction in a block the wallet no longer holds. scanning the
    // replacing blocks finds the transaction again where the chain still holds it.
    wallet
        .get_sync_state_mut()
        .map_err(SyncError::WalletError)?
        .retain_scan_targets(|scan_target| scan_target.block_height() <= truncate_height);

    Ok(())
}

fn clear_wallet_data<W>(wallet: &mut W) -> Result<(), SyncError<W::Error>>
where
    W: SyncWallet + SyncBlocks + SyncTransactions + SyncNullifiers + SyncOutPoints + SyncShardTrees,
{
    let scan_targets = wallet
        .get_wallet_transactions()
        .map_err(SyncError::WalletError)?
        .values()
        .filter_map(|transaction| {
            transaction
                .status()
                .get_confirmed_height()
                .map(|height| ScanTarget::new(height, Some(transaction.txid())))
        })
        .collect::<Vec<_>>();
    truncate_wallet_data(wallet, consensus::H0)?;
    wallet
        .get_sync_state_mut()
        .map_err(SyncError::WalletError)?
        .truncate_scan_ranges(consensus::H0);
    wallet
        .get_wallet_transactions_mut()
        .map_err(SyncError::WalletError)?
        .clear();
    let sync_state = wallet
        .get_sync_state_mut()
        .map_err(SyncError::WalletError)?;
    add_scan_targets(sync_state, &scan_targets);
    wallet.set_save_flag().map_err(SyncError::WalletError)?;

    Ok(())
}

/// Updates the wallet with data from `scan_results`
#[allow(clippy::too_many_arguments)]
async fn update_wallet_data<W>(
    consensus_parameters: &(impl consensus::Parameters + Sync),
    wallet: &mut W,
    fetch_request_sender: mpsc::UnboundedSender<FetchRequest>,
    ufvks: &HashMap<AccountId, UnifiedFullViewingKey>,
    scan_range: &ScanRange,
    chain_height: BlockHeight,
    highest_scanned_height: BlockHeight,
    nullifiers: Option<&mut NullifierMap>,
    outpoints: &mut BTreeMap<OutputId, ScanTarget>,
    mut transactions: HashMap<TxId, TransactionRecord>,
    sapling_located_trees: Vec<LocatedTreeData<sapling_crypto::Node>>,
    orchard_located_trees: Vec<LocatedTreeData<MerkleHashOrchard>>,
    ironwood_located_trees: Vec<LocatedTreeData<MerkleHashOrchard>>,
    new_transparent_inuse_addresses: &HashMap<String, TransparentAddressId>,
) -> Result<(), SyncError<W::Error>>
where
    W: SyncWallet
        + SyncBlocks
        + SyncTransactions
        + SyncNullifiers
        + SyncOutPoints
        + SyncShardTrees
        + Send,
{
    // the updates that may fail are applied before any other, so a failure leaves the wallet without the rest of
    // the scan results. address discovery only adds addresses of the wallet's own keys, and the shard trees fetch
    // every checkpoint they are missing before they are updated.
    for transaction in transactions.values() {
        discover_unified_addresses(wallet, ufvks, transaction).map_err(SyncError::WalletError)?;
    }
    wallet
        .update_shard_trees(
            consensus_parameters,
            fetch_request_sender,
            scan_range,
            chain_height,
            highest_scanned_height,
            witness::anchor_retention_policy(consensus_parameters),
            sapling_located_trees,
            orchard_located_trees,
            ironwood_located_trees,
        )
        .await?;

    let sync_state = wallet
        .get_sync_state_mut()
        .map_err(SyncError::WalletError)?;
    for transaction in transactions.values() {
        sync_state.update_found_note_shard_priority(
            consensus_parameters,
            ShieldedPool::Sapling,
            transaction,
        );
        sync_state.update_found_note_shard_priority(
            consensus_parameters,
            ShieldedPool::Orchard,
            transaction,
        );
        sync_state.update_found_note_shard_priority(
            consensus_parameters,
            ShieldedPool::Ironwood,
            transaction,
        );
    }
    // add all block ranges of scan ranges with `ScannedWithoutMapping` or `RefetchingNullifiers` priority above the
    // current scan range to each note to track which ranges need the nullifiers to be re-fetched before the note is
    // known to be unspent (in addition to all other ranges above the notes height being `Scanned`,
    // `ScannedWithoutMapping` or `RefetchingNullifiers` priority). this information is necessary as these ranges have been scanned but the
    // nullifiers have been discarded so must be re-fetched. if ranges are scanned but the nullifiers are discarded
    // (set to `ScannedWithoutMapping` priority) *after* this note has been added to the wallet, this is sufficient to
    // know this note has not been spent, even if this range is not set to `Scanned` priority.
    let refetch_nullifier_ranges = {
        let block_ranges: Vec<Range<BlockHeight>> = sync_state
            .scan_ranges()
            .iter()
            .filter(|&scan_range| {
                scan_range.priority() == ScanPriority::ScannedWithoutMapping
                    || scan_range.priority() == ScanPriority::RefetchingNullifiers
            })
            .map(|scan_range| scan_range.block_range().clone())
            .collect();

        block_ranges
            [block_ranges.partition_point(|range| range.start < scan_range.block_range().end)..]
            .to_vec()
    };
    for transaction in transactions.values_mut() {
        transaction.set_refetch_nullifier_ranges(&refetch_nullifier_ranges);
    }

    wallet
        .extend_wallet_transactions(transactions)
        .map_err(SyncError::WalletError)?;
    if let Some(nullifiers) = nullifiers {
        wallet
            .append_nullifiers(nullifiers)
            .map_err(SyncError::WalletError)?;
    }
    wallet
        .append_outpoints(outpoints)
        .map_err(SyncError::WalletError)?;
    let wallet_transparent_addresses = wallet
        .get_transparent_addresses_mut()
        .map_err(SyncError::WalletError)?;
    for (address, id) in new_transparent_inuse_addresses {
        wallet_transparent_addresses.insert(*id, address.clone());
    }

    Ok(())
}

fn discover_unified_addresses<W>(
    wallet: &mut W,
    ufvks: &HashMap<AccountId, UnifiedFullViewingKey>,
    transaction: &TransactionRecord,
) -> Result<(), W::Error>
where
    W: SyncWallet,
{
    for note in transaction
        .orchard_notes()
        .iter()
        .filter(|&note| note.key_id().scope == zip32::Scope::External)
    {
        let ivk = ufvks
            .get(&note.key_id().account_id())
            .expect("ufvk must exist to decrypt this note")
            .orchard()
            .expect("fvk must exist to decrypt this note")
            .to_ivk(zip32::Scope::External);

        wallet.add_orchard_address(
            note.key_id().account_id(),
            note.note().recipient(),
            ivk.diversifier_index(&note.note().recipient())
                .expect("must be key used to create this address"),
        )?;
    }
    // Ironwood recipients are orchard receivers, discovered the same way.
    for note in transaction
        .ironwood_notes()
        .iter()
        .filter(|&note| note.key_id().scope == zip32::Scope::External)
    {
        let ivk = ufvks
            .get(&note.key_id().account_id())
            .expect("ufvk must exist to decrypt this note")
            .orchard()
            .expect("fvk must exist to decrypt this note")
            .to_ivk(zip32::Scope::External);

        wallet.add_orchard_address(
            note.key_id().account_id(),
            note.note().recipient(),
            ivk.diversifier_index(&note.note().recipient())
                .expect("must be key used to create this address"),
        )?;
    }
    for note in transaction
        .sapling_notes()
        .iter()
        .filter(|&note| note.key_id().scope == zip32::Scope::External)
    {
        let ivk = ufvks
            .get(&note.key_id().account_id())
            .expect("ufvk must exist to decrypt this note")
            .sapling()
            .expect("fvk must exist to decrypt this note")
            .to_external_ivk();

        wallet.add_sapling_address(
            note.key_id().account_id(),
            note.note().recipient(),
            ivk.decrypt_diversifier(&note.note().recipient())
                .expect("must be key used to create this address"),
        )?;
    }

    Ok(())
}

fn remove_irrelevant_data<W>(wallet: &mut W) -> Result<(), W::Error>
where
    W: SyncWallet + SyncBlocks + SyncOutPoints + SyncNullifiers + SyncTransactions,
{
    let fully_scanned_height = wallet
        .get_sync_state()?
        .fully_scanned_height()
        .expect("scan ranges must be non-empty");

    wallet
        .get_outpoints_mut()?
        .retain(|_, scan_target| scan_target.block_height() > fully_scanned_height);
    wallet
        .get_nullifiers_mut()?
        .sapling
        .retain(|_, scan_target| scan_target.block_height() > fully_scanned_height);
    wallet
        .get_nullifiers_mut()?
        .orchard
        .retain(|_, scan_target| scan_target.block_height() > fully_scanned_height);
    wallet
        .get_nullifiers_mut()?
        .ironwood
        .retain(|_, scan_target| scan_target.block_height() > fully_scanned_height);
    wallet
        .get_sync_state_mut()?
        .drop_settled_scan_targets(fully_scanned_height);
    remove_irrelevant_blocks(wallet)?;

    Ok(())
}

fn remove_irrelevant_blocks<W>(wallet: &mut W) -> Result<(), W::Error>
where
    W: SyncWallet + SyncBlocks + SyncTransactions,
{
    let sync_state = wallet.get_sync_state()?;
    let highest_scanned_height = sync_state
        .highest_scanned_height()
        .expect("should be non-empty");
    let scanned_range_bounds = sync_state
        .scan_ranges()
        .iter()
        .filter(|scan_range| scan_range.priority().is_scanned())
        .flat_map(|scanned_range| {
            vec![
                scanned_range.block_range().start,
                scanned_range.block_range().end - 1,
            ]
        })
        .collect::<Vec<_>>();
    let wallet_transaction_heights = wallet
        .get_wallet_transactions()?
        .values()
        .filter_map(|tx| tx.status().get_confirmed_height())
        .collect::<Vec<_>>();

    wallet.get_wallet_blocks_mut()?.retain(|height, _| {
        *height >= highest_scanned_height.saturating_sub(MAX_REORG_ALLOWANCE)
            || scanned_range_bounds.contains(height)
            || wallet_transaction_heights.contains(height)
    });

    Ok(())
}

fn add_scanned_blocks<W>(
    wallet: &mut W,
    mut scanned_blocks: BTreeMap<BlockHeight, WalletBlock>,
    scan_range: &ScanRange,
) -> Result<(), W::Error>
where
    W: SyncWallet + SyncBlocks + SyncTransactions,
{
    let sync_state = wallet.get_sync_state()?;
    let highest_scanned_height = sync_state
        .highest_scanned_height()
        .expect("scan ranges must be non-empty");

    let wallet_transaction_heights = wallet
        .get_wallet_transactions()?
        .values()
        .filter_map(|tx| tx.status().get_confirmed_height())
        .collect::<Vec<_>>();

    scanned_blocks.retain(|height, _| {
        *height >= highest_scanned_height.saturating_sub(MAX_REORG_ALLOWANCE)
            || *height == scan_range.block_range().start
            || *height == scan_range.block_range().end - 1
            || wallet_transaction_heights.contains(height)
    });

    wallet.append_wallet_blocks(scanned_blocks)?;

    Ok(())
}

/// Where each pool's subtree root fetch resumes, read from the shard trees and the recorded shard ranges.
#[derive(Debug, Clone, Copy)]
struct SubtreeRootFetchStart {
    sapling_start_index: u32,
    orchard_start_index: u32,
    ironwood_start_index: u32,
}

/// The subtree roots fetched from the server, with the fetch start they resume from.
#[derive(Debug)]
struct FetchedSubtreeRoots {
    fetch_start: SubtreeRootFetchStart,
    sapling: Vec<protocol::SubtreeRoot>,
    orchard: Vec<protocol::SubtreeRoot>,
    ironwood: Vec<protocol::SubtreeRoot>,
}

fn subtree_root_fetch_start<W>(wallet: &W) -> Result<SubtreeRootFetchStart, SyncError<W::Error>>
where
    W: SyncWallet + SyncShardTrees,
{
    let shard_trees = wallet.get_shard_trees().map_err(SyncError::WalletError)?;
    let sync_state = wallet.get_sync_state().map_err(SyncError::WalletError)?;
    Ok(SubtreeRootFetchStart {
        sapling_start_index: subtree_root_fetch_index(
            &shard_trees.sapling,
            sync_state.sapling_shard_ranges(),
        ),
        orchard_start_index: subtree_root_fetch_index(
            &shard_trees.orchard,
            sync_state.orchard_shard_ranges(),
        ),
        ironwood_start_index: subtree_root_fetch_index(
            &shard_trees.ironwood,
            sync_state.ironwood_shard_ranges(),
        ),
    })
}

async fn fetch_subtree_roots(
    fetch_request_sender: mpsc::UnboundedSender<FetchRequest>,
    fetch_start: SubtreeRootFetchStart,
) -> Result<FetchedSubtreeRoots, ServerError> {
    let (sapling_subtree_roots, orchard_subtree_roots, ironwood_subtree_roots) = futures::join!(
        client::get_subtree_roots(
            fetch_request_sender.clone(),
            fetch_start.sapling_start_index,
            0,
            0
        ),
        client::get_subtree_roots(
            fetch_request_sender.clone(),
            fetch_start.orchard_start_index,
            1,
            0
        ),
        client::get_subtree_roots(fetch_request_sender, fetch_start.ironwood_start_index, 2, 0)
    );

    Ok(FetchedSubtreeRoots {
        fetch_start,
        sapling: sapling_subtree_roots?,
        orchard: orchard_subtree_roots?,
        ironwood: ironwood_subtree_roots?,
    })
}

fn add_fetched_subtree_roots<W>(
    consensus_parameters: &impl consensus::Parameters,
    wallet: &mut W,
    subtree_roots: FetchedSubtreeRoots,
) -> Result<(), SyncError<W::Error>>
where
    W: SyncWallet + SyncShardTrees,
{
    let FetchedSubtreeRoots {
        fetch_start:
            SubtreeRootFetchStart {
                sapling_start_index,
                orchard_start_index,
                ironwood_start_index,
            },
        sapling: sapling_subtree_roots,
        orchard: orchard_subtree_roots,
        ironwood: ironwood_subtree_roots,
    } = subtree_roots;

    let sync_state = wallet
        .get_sync_state_mut()
        .map_err(SyncError::WalletError)?;
    for (pool, start_index, subtree_roots) in [
        (
            ShieldedPool::Sapling,
            sapling_start_index,
            &sapling_subtree_roots,
        ),
        (
            ShieldedPool::Orchard,
            orchard_start_index,
            &orchard_subtree_roots,
        ),
        (
            ShieldedPool::Ironwood,
            ironwood_start_index,
            &ironwood_subtree_roots,
        ),
    ] {
        state::add_shard_ranges(
            consensus_parameters,
            pool,
            sync_state,
            start_index,
            subtree_roots,
        );
    }

    let shard_trees = wallet
        .get_shard_trees_mut()
        .map_err(SyncError::WalletError)?;
    witness::add_subtree_roots(
        sapling_start_index as usize,
        sapling_subtree_roots,
        &mut shard_trees.sapling,
    )?;
    witness::add_subtree_roots(
        orchard_start_index as usize,
        orchard_subtree_roots,
        &mut shard_trees.orchard,
    )?;
    witness::add_subtree_roots(
        ironwood_start_index as usize,
        ironwood_subtree_roots,
        &mut shard_trees.ironwood,
    )?;
    wallet.set_save_flag().map_err(SyncError::WalletError)?;

    Ok(())
}

fn subtree_root_fetch_index<H, const DEPTH: u8, const SHARD_HEIGHT: u8>(
    shard_tree: &ShardTree<MemoryShardStore<H, BlockHeight>, DEPTH, SHARD_HEIGHT>,
    shard_ranges: &[Range<BlockHeight>],
) -> u32
where
    H: incrementalmerkletree::Hashable + Clone + PartialEq,
{
    // The shard tree resumes from its stored shard count, which scanning advances past the roots the server
    // holds, so the shard ranges resume from their own count instead: the newest recorded root is fetched again
    // every session, which corrects a range whose completing block a re-org moved. The lower index serves both.
    // The ranges are rebuilt from it (see `state::add_shard_ranges`) and the tree replaces only the shards that
    // scanning has not populated (see `witness::add_subtree_roots`).
    let newest_recorded_root = shard_ranges.len().saturating_sub(1) as u32;
    witness::subtree_fetch_start_index(shard_tree).min(newest_recorded_root)
}

/// Re-derives the pinned anchor-checkpoint set of each shard tree from the retention policy in
/// force for `consensus_parameters`, as of the wallet's newest scanned block.
fn repin_anchor_checkpoints<W>(
    consensus_parameters: &impl consensus::Parameters,
    wallet: &mut W,
) -> Result<(), SyncError<W::Error>>
where
    W: SyncWallet + SyncShardTrees,
{
    let Some(policy) = witness::anchor_retention_policy(consensus_parameters) else {
        return Ok(());
    };
    let Some(highest_scanned_height) = wallet
        .get_sync_state()
        .map_err(SyncError::WalletError)?
        .highest_scanned_height()
    else {
        return Ok(());
    };
    let window = witness::anchor_retention_window(&policy, highest_scanned_height);
    let shard_trees = wallet
        .get_shard_trees_mut()
        .map_err(SyncError::WalletError)?;
    witness::repin_anchor_checkpoints(&policy, &window, shard_trees.sapling.store_mut());
    witness::repin_anchor_checkpoints(&policy, &window, shard_trees.orchard.store_mut());
    witness::repin_anchor_checkpoints(&policy, &window, shard_trees.ironwood.store_mut());

    Ok(())
}

/// The birthday whose frontiers complete the shard trees, where the shard store only holds the first checkpoint
/// added on initialisation and the birthday is above sapling activation.
fn initial_frontier_height<W>(
    consensus_parameters: &impl consensus::Parameters,
    wallet: &W,
) -> Result<Option<BlockHeight>, SyncError<W::Error>>
where
    W: SyncWallet + SyncShardTrees,
{
    let birthday = wallet.get_birthday().map_err(SyncError::WalletError)?;
    if birthday
        == consensus_parameters
            .activation_height(consensus::NetworkUpgrade::Sapling)
            .expect("sapling activation height should always return Some")
    {
        return Ok(None);
    }

    let shard_trees = wallet.get_shard_trees().map_err(SyncError::WalletError)?;
    Ok((shard_trees
        .sapling
        .store()
        .checkpoint_count()
        .expect("infallible")
        == 1)
        .then_some(birthday))
}

fn insert_initial_frontier<W>(
    wallet: &mut W,
    birthday: BlockHeight,
    frontiers: &witness::Frontiers,
) -> Result<(), SyncError<W::Error>>
where
    W: SyncWallet + SyncShardTrees,
{
    let shard_trees = wallet
        .get_shard_trees_mut()
        .map_err(SyncError::WalletError)?;
    shard_trees
        .sapling
        .insert_frontier(
            frontiers.final_sapling_tree().clone(),
            Retention::Checkpoint {
                id: birthday,
                marking: Marking::None,
            },
        )
        .expect("infallible");
    shard_trees
        .orchard
        .insert_frontier(
            frontiers.final_orchard_tree().clone(),
            Retention::Checkpoint {
                id: birthday,
                marking: Marking::None,
            },
        )
        .expect("infallible");
    shard_trees
        .ironwood
        .insert_frontier(
            frontiers.final_ironwood_tree().clone(),
            Retention::Checkpoint {
                id: birthday,
                marking: Marking::None,
            },
        )
        .expect("infallible");
    wallet.set_save_flag().map_err(SyncError::WalletError)?;

    Ok(())
}

/// Sets up mempool stream.
///
/// If there is some raw transaction, send to be scanned.
/// If the mempool stream message is `None` (a block was mined) or the request failed, setup a new mempool stream.
/// Returns once `shutdown_mempool` is cancelled. The cancellation ends a pending stream request, a wait on the
/// stream and a retry back-off.
async fn mempool_monitor<C>(
    mut client: C,
    mempool_transaction_sender: mpsc::Sender<MempoolMessage>,
    unprocessed_transactions_count: Arc<AtomicU32>,
    stream_connected_at: watch::Sender<Option<Instant>>,
    shutdown_mempool: CancellationToken,
) -> Result<(), MempoolError>
where
    C: Clone + Indexer + TransparentIndexer + Sync + Send + 'static,
{
    'main: loop {
        // checked before every stream request so a refused request is only retried while the sync session is running.
        if shutdown_mempool.is_cancelled() {
            break 'main;
        }

        let response = client::get_mempool_transaction_stream(&mut client, &shutdown_mempool).await;

        match response {
            Ok(mut mempool_stream) => {
                // First successful subscription: the drain policy's
                // grace window keys on this instant. Deliberately not
                // reset on reconnect, since any successful connect
                // proves the indexer serves the stream.
                stream_connected_at.send_if_modified(|connected_at| {
                    if connected_at.is_some() {
                        return false;
                    }
                    *connected_at = Some(Instant::now());
                    true
                });
                tracing::debug!("Mempool monitor: the stream is connected.");
                loop {
                    tokio::select! {
                        mempool_stream_message = mempool_stream.message() => {
                            match mempool_stream_message {
                                Ok(Some(raw_transaction)) => {
                                     // counted before sending so the drain verdict never observes a zero count
                                     // while a transaction is queued in the channel.
                                     unprocessed_transactions_count.fetch_add(1, atomic::Ordering::Release);
                                     match mempool_transaction_sender
                                        .send(MempoolMessage::Transaction(raw_transaction))
                                        .await {
                                            Ok(_) => (),
                                            Err(_) => {
                                                unprocessed_transactions_count.store(0, atomic::Ordering::Release);
                                                shutdown_mempool.cancel();
                                                break 'main;
                                            }
                                        }
                                }
                                Ok(None) => {
                                     tracing::debug!("Mempool monitor: the stream ended, reporting a new block.");
                                     match mempool_transaction_sender
                                        .send(MempoolMessage::NewBlockMined)
                                        .await {
                                            Ok(_) => {
                                                continue 'main;
                                            }
                                            Err(_) => {
                                                unprocessed_transactions_count.store(0, atomic::Ordering::Release);
                                                shutdown_mempool.cancel();
                                                break 'main;
                                            }
                                        }
                                }
                                Err(e) => {
                                    tracing::warn!("Mempool error: {e}");
                                    continue 'main;
                                }
                            }

                        }

                        () = shutdown_mempool.cancelled() => break 'main,
                    }
                }
            }
            Err(e @ MempoolError::ShutdownWithoutStream) => return Err(e),
            Err(MempoolError::ServerError(e)) => {
                tracing::warn!(
                    "Mempool stream request failed! Status: {}.\nRetrying...",
                    crate::error::cause_chain_text(&e)
                );
                tokio::select! {
                    () = tokio::time::sleep(Duration::from_secs(3)) => (),
                    () = shutdown_mempool.cancelled() => break 'main,
                }
            }
        }
    }

    tracing::debug!("Mempool monitor: stopped.");
    Ok(())
}

/// Transaction status will be set to `Failed` if it's still unconfirmed when the wallet's fully scanned height
/// reaches its expiry height.
///
/// Transactions with an expiry height of 0 never expire (ZIP-203).
///
/// A transaction mined in a block that is not yet scanned is never marked `Failed`, so this is safe to call at any
/// point of a sync session.
fn expire_transactions<W>(wallet: &mut W) -> Result<(), SyncError<W::Error>>
where
    W: SyncWallet + SyncTransactions,
{
    let Some(fully_scanned_height) = wallet
        .get_sync_state()
        .map_err(SyncError::WalletError)?
        .fully_scanned_height()
    else {
        return Ok(());
    };
    let wallet_transactions = wallet
        .get_wallet_transactions_mut()
        .map_err(SyncError::WalletError)?;

    let expired_txids = wallet_transactions
        .values()
        .filter(|transaction| {
            let expiry_height = transaction.transaction().expiry_height();
            transaction.status().is_pending()
                && expiry_height > BlockHeight::from_u32(0)
                && fully_scanned_height >= expiry_height
        })
        .map(super::wallet::TransactionRecord::txid)
        .collect::<Vec<_>>();
    set_transactions_failed(wallet_transactions, expired_txids);
    wallet.set_save_flag().map_err(SyncError::WalletError)?;

    Ok(())
}

fn max_nullifier_map_size(performance_level: PerformanceLevel) -> Option<usize> {
    match performance_level {
        PerformanceLevel::Low => Some(0),
        PerformanceLevel::Medium => Some(125_000),
        PerformanceLevel::High => Some(2_000_000),
        PerformanceLevel::Maximum => None,
    }
}

#[cfg(test)]
mod test {
    use zcash_protocol::consensus::BlockHeight;
    use zcash_protocol::local_consensus::LocalNetwork;

    /// A local network with every upgrade active from `height`.
    const fn activated_at(height: u32) -> LocalNetwork {
        let activation = Some(BlockHeight::from_u32(height));
        LocalNetwork {
            overwinter: activation,
            sapling: activation,
            blossom: activation,
            heartwood: activation,
            canopy: activation,
            nu5: activation,
            nu6: activation,
            nu6_1: activation,
            nu6_2: activation,
            nu6_3: activation,
            nu7: activation,
        }
    }

    /// A local network with every upgrade active from block 1.
    const NETWORK: LocalNetwork = activated_at(1);

    /// The completion contract of [`crate::sync::SyncStatus::is_complete`]:
    /// completion is the sync task's own terminal condition (sync has
    /// started and every scan range is `Scanned`), independent of the
    /// output ratio, so an output-free birthday-to-chain-height range can
    /// complete and a stale `total_outputs` cannot fake completion.
    mod sync_status_completion {
        use zcash_protocol::consensus::BlockHeight;

        use crate::sync::{ScanPriority, ScanRange, SyncStatus};

        /// Builds a status with the given start height and scan-range
        /// priorities. Every counter stays zero: completion must be
        /// decided by the scan ranges alone, never by the output ratio.
        fn status(sync_start_height: u32, priorities: &[ScanPriority]) -> SyncStatus {
            let scan_ranges = priorities
                .iter()
                .enumerate()
                .map(|(index, priority)| {
                    let start = 1_000 + 10 * index as u32;
                    ScanRange::from_parts(
                        BlockHeight::from(start)..BlockHeight::from(start + 10),
                        *priority,
                    )
                })
                .collect();
            SyncStatus {
                scan_ranges,
                sync_start_height: sync_start_height.into(),
                session_blocks_scanned: 0,
                total_blocks_scanned: 0,
                total_blocks: 0,
                session_sapling_outputs_scanned: 0,
                total_sapling_outputs_scanned: 0,
                session_orchard_outputs_scanned: 0,
                total_orchard_outputs_scanned: 0,
                session_ironwood_outputs_scanned: 0,
                total_ironwood_outputs_scanned: 0,
                total_outputs_scanned: 0,
                total_outputs: 0,
            }
        }

        #[test]
        fn never_started_is_not_complete() {
            assert!(!status(0, &[]).is_complete());
        }

        /// A started sync with no scan ranges left in the state is
        /// vacuously complete: nothing remains tracked, so nothing
        /// awaits scanning or nullifier work.
        #[test]
        fn started_with_no_scan_ranges_is_complete() {
            assert!(status(1_000, &[]).is_complete());
        }

        #[test]
        fn all_ranges_scanned_is_complete() {
            assert!(status(1_000, &[ScanPriority::Scanned, ScanPriority::Scanned]).is_complete());
        }

        /// The empty-range edge: zero shielded outputs from birthday to
        /// chain height must not read as incomplete once the sync task
        /// has run to its terminal state.
        #[test]
        fn output_free_range_is_complete() {
            let status = status(1_000, &[ScanPriority::Scanned]);
            assert_eq!(status.total_outputs, 0);
            assert!(status.is_complete());
        }

        #[test]
        fn nullifier_retrieval_pending_is_not_complete() {
            for pending in [
                ScanPriority::ScannedWithoutMapping,
                ScanPriority::RefetchingNullifiers,
            ] {
                assert!(!status(1_000, &[ScanPriority::Scanned, pending]).is_complete());
            }
        }

        /// The stale-denominator edge: an unscanned range keeps the
        /// status incomplete even if the output counters claim the
        /// initially-computed target was reached.
        #[test]
        fn unscanned_range_is_not_complete() {
            let mut status = status(1_000, &[ScanPriority::Scanned, ScanPriority::Historic]);
            status.total_outputs_scanned = 10_000;
            status.total_outputs = 10_000;
            assert!(!status.is_complete());
        }
    }

    /// The truncation contract of [`crate::sync::truncate_wallet_data`]:
    /// a reorg truncation rolls every store back to the truncate height,
    /// and a shard tree that records nothing above that height (such as
    /// the empty ironwood tree a pre-ironwood (v0) wallet blob migrates
    /// to) is untouched, never classified broken. Only a tree that
    /// holds state above the height and cannot roll back to it forces
    /// the clear-and-rescan path.
    mod truncation {
        use crate::engine::{ScanTargetOps, SyncStateOps, WalletBlockOps, WalletBlockParts};
        use std::collections::BTreeMap;

        use zcash_primitives::{block::BlockHash, transaction::TxId};
        use zcash_protocol::consensus::BlockHeight;

        use crate::mocks::MockWalletBuilder;
        use crate::shardtree_ext::{CheckpointAppendOutcome, ShardTreeExt};
        use crate::sync::{ScanPriority, ScanRange, truncate_wallet_data};
        use crate::wallet::{
            ScanTarget, ShardTrees, SyncState, TreeBounds, WalletBlock,
            traits::{SyncBlocks, SyncWallet},
        };

        /// A wallet block carrying only what truncation reads: its height.
        fn block(height: u32) -> WalletBlock {
            WalletBlock::from_parts(WalletBlockParts {
                block_height: BlockHeight::from_u32(height),
                block_hash: BlockHash([0; 32]),
                prev_hash: BlockHash([0; 32]),
                time: 0,
                txids: Vec::new(),
                tree_bounds: TreeBounds {
                    sapling_initial_tree_size: 0,
                    sapling_final_tree_size: 0,
                    orchard_initial_tree_size: 0,
                    orchard_final_tree_size: 0,
                    ironwood_initial_tree_size: 0,
                    ironwood_final_tree_size: 0,
                },
            })
        }

        /// A wallet synced through height 10 with a birthday of 6: one
        /// fully scanned range, one wallet block per scanned height, and
        /// the given shard trees.
        fn synced_wallet(shard_trees: ShardTrees) -> crate::mocks::MockWallet {
            let wallet_blocks: BTreeMap<_, _> = (6..=10u32)
                .map(|height| (BlockHeight::from_u32(height), block(height)))
                .collect();
            let sync_state = SyncState::new_for_test(vec![ScanRange::from_parts(
                BlockHeight::from_u32(6)..BlockHeight::from_u32(11),
                ScanPriority::Scanned,
            )]);
            MockWalletBuilder::new()
                .birthday(BlockHeight::from_u32(6))
                .sync_state(sync_state)
                .wallet_blocks(wallet_blocks)
                .shard_trees(shard_trees)
                .create_mock_wallet()
        }

        /// A pre-ironwood (v0) wallet blob deserializes to an ironwood
        /// tree holding only the initialization checkpoint at height
        /// zero (`ShardTrees::read`), while sapling and orchard carry
        /// the checkpoints of past scanning. The first routine reorg
        /// truncation after the upgrade must roll sapling and orchard
        /// back and leave the empty ironwood tree untouched, not
        /// classify it broken and wipe the wallet.
        #[test]
        fn migrated_wallet_survives_reorg_truncation() {
            // Sapling and orchard hold checkpoints for the scanned
            // heights; the ironwood tree stays exactly as
            // `ShardTrees::new` built it (its height-zero initialization
            // checkpoint and nothing else), which is also the state
            // `ShardTrees::read` produces for a pre-ironwood blob.
            let mut shard_trees = ShardTrees::new();
            for height in 6..=10u32 {
                assert_eq!(
                    shard_trees
                        .sapling
                        .append_checkpoint(BlockHeight::from_u32(height))
                        .unwrap(),
                    CheckpointAppendOutcome::Appended
                );
                assert_eq!(
                    shard_trees
                        .orchard
                        .append_checkpoint(BlockHeight::from_u32(height))
                        .unwrap(),
                    CheckpointAppendOutcome::Appended
                );
            }
            let mut wallet = synced_wallet(shard_trees);
            let kept_target =
                ScanTarget::internal(BlockHeight::from_u32(7), TxId::from_bytes([7; 32]));
            let evicted_target =
                ScanTarget::internal(BlockHeight::from_u32(9), TxId::from_bytes([9; 32]));
            for scan_target in [kept_target, evicted_target] {
                wallet
                    .get_sync_state_mut()
                    .unwrap()
                    .insert_scan_target(scan_target);
            }

            // A routine two-block reorg rolls the wallet back to height 8.
            let result = truncate_wallet_data(&mut wallet, BlockHeight::from_u32(8));

            assert!(
                result.is_ok(),
                "reorg truncation wiped a healthy migrated wallet: {result:?}"
            );
            // The blocks at and below the truncate height survive; the
            // clear-and-rescan path leaves none.
            assert!(wallet.get_wallet_block(BlockHeight::from_u32(6)).is_ok());
            // A target above the truncation names a transaction in an evicted block and goes with it.
            assert_eq!(
                wallet
                    .get_sync_state()
                    .unwrap()
                    .scan_targets()
                    .iter()
                    .copied()
                    .collect::<Vec<_>>(),
                [kept_target]
            );
            assert!(wallet.get_wallet_block(BlockHeight::from_u32(8)).is_ok());
            assert!(wallet.get_wallet_block(BlockHeight::from_u32(9)).is_err());
        }

        /// A tree that records state above the truncate height but holds
        /// no checkpoint at it cannot roll back. The established recovery
        /// (clear all wallet data and rescan) is preserved for it.
        #[test]
        fn unrecoverable_tree_still_clears_wallet_data() {
            // Orchard scanned past the target but its checkpoint at the
            // target height is gone (e.g. pruned): checkpoints exist only
            // above it.
            let mut shard_trees = ShardTrees::new();
            for height in 6..=10u32 {
                assert_eq!(
                    shard_trees
                        .sapling
                        .append_checkpoint(BlockHeight::from_u32(height))
                        .unwrap(),
                    CheckpointAppendOutcome::Appended
                );
            }
            for height in 9..=10u32 {
                assert_eq!(
                    shard_trees
                        .orchard
                        .append_checkpoint(BlockHeight::from_u32(height))
                        .unwrap(),
                    CheckpointAppendOutcome::Appended
                );
            }
            let mut wallet = synced_wallet(shard_trees);

            let result = truncate_wallet_data(&mut wallet, BlockHeight::from_u32(8));

            assert!(matches!(
                result,
                Err(crate::error::SyncError::TruncationError(_, _))
            ));
            // The wallet was cleared for rescan.
            assert!(wallet.get_wallet_block(BlockHeight::from_u32(6)).is_err());
        }

        /// The balance path reads the newest sapling checkpoint as the anchor.
        fn assert_every_tree_holds_a_checkpoint(wallet: &mut crate::mocks::MockWallet) {
            use crate::wallet::traits::SyncShardTrees;
            use shardtree::store::ShardStore as _;

            let shard_trees = wallet.get_shard_trees_mut().unwrap();
            let sapling = shard_trees.sapling.store().max_checkpoint_id().unwrap();
            let orchard = shard_trees.orchard.store().max_checkpoint_id().unwrap();
            let ironwood = shard_trees.ironwood.store().max_checkpoint_id().unwrap();
            assert!(
                sapling.is_some() && orchard.is_some() && ironwood.is_some(),
                "a shard tree lost its last checkpoint: sapling {sapling:?}, orchard {orchard:?}, ironwood {ironwood:?}"
            );
        }

        /// A target below the birthday clears every store but keeps a checkpoint.
        #[test]
        fn clear_all_truncation_leaves_a_checkpoint_in_every_tree() {
            let mut shard_trees = ShardTrees::new();
            for height in 6..=10u32 {
                shard_trees
                    .sapling
                    .append_checkpoint(BlockHeight::from_u32(height))
                    .unwrap();
            }
            let mut wallet = synced_wallet(shard_trees);

            truncate_wallet_data(&mut wallet, BlockHeight::from_u32(3)).unwrap();

            assert!(wallet.get_wallet_block(BlockHeight::from_u32(6)).is_err());
            assert_every_tree_holds_a_checkpoint(&mut wallet);
        }

        /// The rescan recovery must also leave a checkpoint in every tree.
        #[test]
        fn rescan_recovery_leaves_a_checkpoint_in_every_tree() {
            let mut shard_trees = ShardTrees::new();
            for height in 9..=10u32 {
                shard_trees
                    .orchard
                    .append_checkpoint(BlockHeight::from_u32(height))
                    .unwrap();
            }
            let mut wallet = synced_wallet(shard_trees);

            let result = truncate_wallet_data(&mut wallet, BlockHeight::from_u32(8));

            assert!(matches!(
                result,
                Err(crate::error::SyncError::TruncationError(_, _))
            ));
            assert_every_tree_holds_a_checkpoint(&mut wallet);
        }
    }

    /// The repair [`crate::sync::rollback_unscanned_tree_states`] applies at the start of a sync session: a shard
    /// tree holding state from blocks above the highest scanned height rolls back to its checkpoint at this height,
    /// and every other tree is left as it is.
    mod unscanned_shard_tree_state {
        use std::convert::Infallible;

        use crate::protocol;
        use incrementalmerkletree::{Marking, Position, Retention};
        use orchard::tree::MerkleHashOrchard;
        use shardtree::error::ShardTreeError;
        use shardtree::store::{Checkpoint, ShardStore as _};
        use zcash_protocol::consensus::BlockHeight;

        use crate::mocks::{MockWallet, MockWalletBuilder};
        use crate::sync::{ScanPriority, ScanRange, rollback_unscanned_tree_states};
        use crate::wallet::{ShardTrees, SyncState, traits::SyncShardTrees};
        use crate::witness;

        const BIRTHDAY: u32 = 6;
        const HIGHEST_SCANNED: u32 = 10;
        const NEXT_BLOCK: u32 = HIGHEST_SCANNED + 1;
        /// Each block holds one orchard note commitment, so the block above the highest scanned height inserts here.
        const NEXT_BLOCK_POSITION: u64 = (NEXT_BLOCK - BIRTHDAY) as u64;

        const SCANNED_CHAIN: u8 = 1;
        const STALE_BLOCK: u8 = 2;
        const REPLACING_BLOCK: u8 = 3;

        /// A note commitment that differs for each `chain_tag`.
        fn note_commitment(chain_tag: u8) -> MerkleHashOrchard {
            let mut bytes = [0; 32];
            bytes[0] = chain_tag;
            MerkleHashOrchard::from_bytes(&bytes).expect("a small value is a valid note commitment")
        }

        /// The note commitment of the block at `height` with the checkpoint scanning gives the last note commitment
        /// of a block.
        fn block_leaf(chain_tag: u8, height: u32) -> (MerkleHashOrchard, Retention<BlockHeight>) {
            (
                note_commitment(chain_tag),
                Retention::Checkpoint {
                    id: BlockHeight::from_u32(height),
                    marking: Marking::None,
                },
            )
        }

        /// Shard trees with the orchard note commitments of every block from the birthday to the highest scanned
        /// height.
        fn scanned_shard_trees() -> ShardTrees {
            let mut shard_trees = ShardTrees::new();
            for height in BIRTHDAY..=HIGHEST_SCANNED {
                let (leaf, retention) = block_leaf(SCANNED_CHAIN, height);
                shard_trees.orchard.append(leaf, retention).unwrap();
            }

            shard_trees
        }

        /// Inserts the orchard note commitment of the block above the highest scanned height as scan results do.
        fn insert_next_block(
            shard_trees: &mut ShardTrees,
            chain_tag: u8,
        ) -> Result<(), ShardTreeError<Infallible>> {
            const LOCATED_TREE_SIZE: usize = 1;
            for located_tree in witness::build_located_trees(
                Position::from(NEXT_BLOCK_POSITION),
                vec![block_leaf(chain_tag, NEXT_BLOCK)],
                LOCATED_TREE_SIZE,
            ) {
                shard_trees
                    .orchard
                    .insert_tree(located_tree.subtree, located_tree.checkpoints)?;
            }

            Ok(())
        }

        /// A wallet scanned from the birthday to the highest scanned height with the block above still to be
        /// scanned.
        fn wallet(shard_trees: ShardTrees) -> MockWallet {
            let sync_state = SyncState::new_for_test(vec![
                ScanRange::from_parts(
                    BlockHeight::from_u32(BIRTHDAY)..BlockHeight::from_u32(NEXT_BLOCK),
                    ScanPriority::Scanned,
                ),
                ScanRange::from_parts(
                    BlockHeight::from_u32(NEXT_BLOCK)..BlockHeight::from_u32(NEXT_BLOCK + 1),
                    ScanPriority::Verify,
                ),
            ]);
            MockWalletBuilder::new()
                .birthday(BlockHeight::from_u32(BIRTHDAY))
                .sync_state(sync_state)
                .shard_trees(shard_trees)
                .create_mock_wallet()
        }

        /// A sync session ended after it inserted the note commitments of the block above the highest scanned
        /// height and before it recorded the block as scanned. A re-org then replaced the block, so scanning it
        /// again conflicts with the stale note commitment. The rollback removes the stale note commitment and its
        /// checkpoint, and the replacing block inserts.
        #[test]
        fn stale_block_is_rolled_back_and_its_replacement_inserts() {
            let mut shard_trees = scanned_shard_trees();
            insert_next_block(&mut shard_trees, STALE_BLOCK).unwrap();
            assert!(
                insert_next_block(&mut shard_trees, REPLACING_BLOCK).is_err(),
                "the replacing block must conflict with the stale block for this test to hold"
            );
            let mut wallet = wallet(shard_trees);

            rollback_unscanned_tree_states(&mut wallet).unwrap();

            let shard_trees = wallet.get_shard_trees_mut().unwrap();
            assert_eq!(
                shard_trees.orchard.max_leaf_position(None).unwrap(),
                Some(Position::from(NEXT_BLOCK_POSITION - 1)),
                "only the note commitments of scanned blocks are kept"
            );
            assert_eq!(
                shard_trees.orchard.store().max_checkpoint_id().unwrap(),
                Some(BlockHeight::from_u32(HIGHEST_SCANNED))
            );
            insert_next_block(shard_trees, REPLACING_BLOCK)
                .expect("the replacing block inserts into the rolled back tree");
        }

        /// A wallet whose shard trees hold only scanned blocks keeps the subtree roots above its highest scanned
        /// height, which a wallet that is behind the chain tip holds.
        #[test]
        fn scanned_shard_trees_are_left_as_they_are() {
            const SUBTREE_ABOVE_HIGHEST_SCANNED: usize = 1;
            let mut shard_trees = scanned_shard_trees();
            witness::add_subtree_roots(
                SUBTREE_ABOVE_HIGHEST_SCANNED,
                vec![protocol::SubtreeRoot {
                    root_hash: note_commitment(SCANNED_CHAIN).to_bytes().to_vec(),
                    ..Default::default()
                }],
                &mut shard_trees.orchard,
            )
            .unwrap();
            let mut wallet = wallet(shard_trees);

            rollback_unscanned_tree_states(&mut wallet).unwrap();

            assert_eq!(
                witness::stored_subtree_root_count(&wallet.get_shard_trees_mut().unwrap().orchard),
                SUBTREE_ABOVE_HIGHEST_SCANNED + 1
            );
        }

        /// The orchard pool has no note commitments in the scanned blocks or in the block above them, so the
        /// checkpoints of these blocks point to the last note commitment of a block below the scanned range, which
        /// the tree is yet to hold. shardtree refuses to roll back to such a checkpoint, so the session starts with
        /// the tree as it is.
        #[test]
        fn shard_tree_that_cannot_roll_back_is_left_as_it_is() {
            let mut shard_trees = ShardTrees::new();
            for height in [HIGHEST_SCANNED, NEXT_BLOCK] {
                shard_trees
                    .orchard
                    .store_mut()
                    .add_checkpoint(
                        BlockHeight::from_u32(height),
                        Checkpoint::at_position(Position::from(NEXT_BLOCK_POSITION - 1)),
                    )
                    .unwrap();
            }
            let mut wallet = wallet(shard_trees);

            rollback_unscanned_tree_states(&mut wallet).unwrap();

            let shard_trees = wallet.get_shard_trees_mut().unwrap();
            assert_eq!(
                shard_trees.orchard.store().max_checkpoint_id().unwrap(),
                Some(BlockHeight::from_u32(NEXT_BLOCK))
            );
        }
    }

    /// The pool-accounting contract of [`crate::sync::sync_status`]:
    /// every output total on the status (the per-pool u32 fields and
    /// the u64 exact-ratio pair) describes the same per-pool trio,
    /// summed once through `output_pool_total`. Regression for the
    /// skew where the u64 fields re-summed only sapling and orchard
    /// while the percentages, then derived here, included ironwood.
    /// Each pool contributes a distinct count, so dropping any pool
    /// from any consumer changes an asserted value.
    mod sync_status_pool_accounting {
        use crate::engine::{
            InitialSyncStateOps, InitialSyncStateParts, SyncStateOps, WalletBlockOps,
            WalletBlockParts,
        };
        use std::collections::BTreeMap;

        use zcash_primitives::block::BlockHash;
        use zcash_protocol::consensus::BlockHeight;

        use crate::mocks::MockWalletBuilder;
        use crate::sync::{ScanPriority, ScanRange, sync_status};
        use crate::wallet::{InitialSyncState, SyncState, TreeBounds, WalletBlock};

        const NOTHING_PREVIOUSLY_SCANNED: u32 = 0;

        /// A wallet block carrying only what tree-bounds accounting
        /// reads: its height and tree sizes.
        fn block(height: u32, tree_bounds: TreeBounds) -> WalletBlock {
            WalletBlock::from_parts(WalletBlockParts {
                block_height: BlockHeight::from_u32(height),
                block_hash: BlockHash([0; 32]),
                prev_hash: BlockHash([0; 32]),
                time: 0,
                txids: Vec::new(),
                tree_bounds,
            })
        }

        /// Tree bounds whose initial and final sizes coincide, for
        /// blocks that only mark a boundary of a scanned range.
        fn flat_bounds(sapling: u32, orchard: u32, ironwood: u32) -> TreeBounds {
            TreeBounds {
                sapling_initial_tree_size: sapling,
                sapling_final_tree_size: sapling,
                orchard_initial_tree_size: orchard,
                orchard_final_tree_size: orchard,
                ironwood_initial_tree_size: ironwood,
                ironwood_final_tree_size: ironwood,
            }
        }

        #[tokio::test]
        async fn exact_ratio_fields_agree_with_per_pool_totals() {
            // One fully scanned range whose boundary blocks yield a
            // distinct scanned count per pool: sapling 3, orchard 5,
            // ironwood 7.
            let mut sync_state = SyncState::new_for_test(vec![ScanRange::from_parts(
                BlockHeight::from_u32(1_000)..BlockHeight::from_u32(1_010),
                ScanPriority::Scanned,
            )]);
            // Session denominators: 10 sapling + 20 orchard + 40
            // ironwood outputs between the wallet bounds, 70 in all.
            sync_state.set_initial_sync_state(InitialSyncState::from_parts(
                InitialSyncStateParts {
                    sync_start_height: BlockHeight::from_u32(1_000),
                    wallet_tree_bounds: TreeBounds {
                        sapling_initial_tree_size: 100,
                        sapling_final_tree_size: 110,
                        orchard_initial_tree_size: 200,
                        orchard_final_tree_size: 220,
                        ironwood_initial_tree_size: 300,
                        ironwood_final_tree_size: 340,
                    },
                    previously_scanned_blocks: NOTHING_PREVIOUSLY_SCANNED,
                    previously_scanned_sapling_outputs: 1,
                    previously_scanned_orchard_outputs: 2,
                    previously_scanned_ironwood_outputs: 3,
                },
            ));

            let wallet_blocks = BTreeMap::from([
                (
                    BlockHeight::from_u32(1_000),
                    block(1_000, flat_bounds(100, 200, 300)),
                ),
                (
                    BlockHeight::from_u32(1_009),
                    block(1_009, flat_bounds(103, 205, 307)),
                ),
            ]);

            let wallet = MockWalletBuilder::new()
                .sync_state(sync_state)
                .wallet_blocks(wallet_blocks)
                .create_mock_wallet();

            let status = sync_status(&wallet).await.unwrap();

            assert_eq!(status.total_sapling_outputs_scanned, 3);
            assert_eq!(status.total_orchard_outputs_scanned, 5);
            assert_eq!(status.total_ironwood_outputs_scanned, 7);

            // The regression proper: the u64 exact-ratio fields must
            // equal the sum of the per-pool fields reported beside
            // them. Under the skew, total_outputs_scanned was 8 (no
            // ironwood) and total_outputs was 30.
            assert_eq!(
                status.total_outputs_scanned,
                u64::from(status.total_sapling_outputs_scanned)
                    + u64::from(status.total_orchard_outputs_scanned)
                    + u64::from(status.total_ironwood_outputs_scanned),
            );
            assert_eq!(status.total_outputs_scanned, 15);
            assert_eq!(status.total_outputs, 70);
        }

        /// HYPOTHESIS: `sync_status` reports a hand-built state whose
        /// session baseline exceeds its span, with the ratio unreduced and
        /// the session count saturated, instead of taking its caller down.
        /// Falsified while a session percentage divided by that span.
        #[tokio::test]
        async fn status_survives_a_baseline_above_the_span() {
            let mut sync_state = SyncState::new_for_test(vec![ScanRange::from_parts(
                BlockHeight::from_u32(1_000)..BlockHeight::from_u32(1_010),
                ScanPriority::Scanned,
            )]);
            // The span: ten orchard outputs between the recorded tree bounds.
            // A baseline above that span, which the engine never records.
            sync_state.set_initial_sync_state(InitialSyncState::from_parts(
                InitialSyncStateParts {
                    sync_start_height: BlockHeight::from_u32(1_000),
                    wallet_tree_bounds: TreeBounds {
                        sapling_initial_tree_size: 100,
                        sapling_final_tree_size: 100,
                        orchard_initial_tree_size: 200,
                        orchard_final_tree_size: 210,
                        ironwood_initial_tree_size: 300,
                        ironwood_final_tree_size: 300,
                    },
                    previously_scanned_blocks: NOTHING_PREVIOUSLY_SCANNED,
                    previously_scanned_sapling_outputs: NOTHING_PREVIOUSLY_SCANNED,
                    previously_scanned_orchard_outputs: 70,
                    previously_scanned_ironwood_outputs: NOTHING_PREVIOUSLY_SCANNED,
                },
            ));

            let wallet_blocks = BTreeMap::from([
                (
                    BlockHeight::from_u32(1_000),
                    block(1_000, flat_bounds(100, 200, 300)),
                ),
                (
                    BlockHeight::from_u32(1_009),
                    block(1_009, flat_bounds(100, 275, 300)),
                ),
            ]);
            let wallet = MockWalletBuilder::new()
                .sync_state(sync_state)
                .wallet_blocks(wallet_blocks)
                .create_mock_wallet();

            let status = sync_status(&wallet)
                .await
                .expect("an inconsistent state is a reading, not a failure");

            // The exact ratio is reported unreduced.
            assert_eq!(status.total_outputs_scanned, 75);
            assert_eq!(status.total_outputs, 10);
            // The session count saturates rather than underflowing.
            assert_eq!(status.session_orchard_outputs_scanned, 5);
        }
    }

    /// The progress contract of [`crate::sync::sync_status`] under a
    /// stale initial sync state, whose recorded previously-scanned
    /// counts stand at or above the whole span the wallet can scan:
    /// the total counts report the scanned span, untouched by the
    /// stale session baseline.
    mod sync_status_stale_initial_state {
        use crate::engine::{
            InitialSyncStateOps, InitialSyncStateParts, SyncStateOps, WalletBlockOps,
            WalletBlockParts,
        };
        use std::collections::BTreeMap;

        use zcash_primitives::block::BlockHash;
        use zcash_protocol::consensus::BlockHeight;

        use crate::mocks::MockWalletBuilder;
        use crate::sync::{ScanPriority, ScanRange, sync_status};
        use crate::wallet::{InitialSyncState, SyncState, TreeBounds, WalletBlock};

        /// The wallet birthday, and so the first height of the span.
        const BIRTHDAY_HEIGHT: u32 = 1_000;
        /// The number of blocks between the birthday and the chain tip.
        const TOTAL_BLOCKS: u32 = 10;
        /// The number of those blocks this wallet has scanned.
        const SCANNED_BLOCKS: u32 = 5;
        /// The height of the chain tip the wallet last knew.
        const CHAIN_TIP_HEIGHT: u32 = BIRTHDAY_HEIGHT + TOTAL_BLOCKS - 1;
        /// The first height beyond the scanned range.
        const SCANNED_RANGE_END: u32 = BIRTHDAY_HEIGHT + SCANNED_BLOCKS;
        /// The factor by which a stale count exceeds the true span.
        const STALENESS_FACTOR: u32 = 500;
        /// A previously-scanned count left over from a wider span.
        const STALE_PREVIOUSLY_SCANNED_BLOCKS: u32 = TOTAL_BLOCKS * STALENESS_FACTOR;

        /// The sapling tree size at the start of the wallet's span.
        const SAPLING_INITIAL_TREE_SIZE: u32 = 100;
        /// The sapling outputs the whole span holds.
        const SAPLING_TOTAL_OUTPUTS: u32 = 10;
        /// The sapling outputs the wallet has scanned.
        const SAPLING_SCANNED_OUTPUTS: u32 = 3;
        /// The orchard tree size at the start of the wallet's span.
        const ORCHARD_INITIAL_TREE_SIZE: u32 = 200;
        /// The orchard outputs the whole span holds.
        const ORCHARD_TOTAL_OUTPUTS: u32 = 20;
        /// The orchard outputs the wallet has scanned.
        const ORCHARD_SCANNED_OUTPUTS: u32 = 5;
        /// The ironwood tree size at the start of the wallet's span.
        const IRONWOOD_INITIAL_TREE_SIZE: u32 = 300;
        /// The ironwood outputs the whole span holds.
        const IRONWOOD_TOTAL_OUTPUTS: u32 = 40;
        /// The ironwood outputs the wallet has scanned.
        const IRONWOOD_SCANNED_OUTPUTS: u32 = 7;
        /// The outputs the whole span holds, across every pool.
        const TOTAL_OUTPUTS: u32 =
            SAPLING_TOTAL_OUTPUTS + ORCHARD_TOTAL_OUTPUTS + IRONWOOD_TOTAL_OUTPUTS;
        /// The outputs the wallet has scanned, across every pool.
        const SCANNED_OUTPUTS: u32 =
            SAPLING_SCANNED_OUTPUTS + ORCHARD_SCANNED_OUTPUTS + IRONWOOD_SCANNED_OUTPUTS;
        /// A previously-scanned output count left over from a wider span.
        const STALE_PREVIOUSLY_SCANNED_OUTPUTS: u32 = TOTAL_OUTPUTS * STALENESS_FACTOR;

        /// A wallet block carrying only what tree-bounds accounting
        /// reads: its height and tree sizes.
        fn block(height: u32, tree_bounds: TreeBounds) -> WalletBlock {
            WalletBlock::from_parts(WalletBlockParts {
                block_height: BlockHeight::from_u32(height),
                block_hash: BlockHash([0; 32]),
                prev_hash: BlockHash([0; 32]),
                time: 0,
                txids: Vec::new(),
                tree_bounds,
            })
        }

        /// Tree bounds whose initial and final sizes coincide, for
        /// blocks that only mark a boundary of a scanned range.
        fn flat_bounds(sapling: u32, orchard: u32, ironwood: u32) -> TreeBounds {
            TreeBounds {
                sapling_initial_tree_size: sapling,
                sapling_final_tree_size: sapling,
                orchard_initial_tree_size: orchard,
                orchard_final_tree_size: orchard,
                ironwood_initial_tree_size: ironwood,
                ironwood_final_tree_size: ironwood,
            }
        }

        /// A wallet holding a half-scanned span whose initial sync
        /// state records previously-scanned counts far above that
        /// span, the shape a truncated or rewound wallet leaves
        /// behind.
        fn stale_state_wallet() -> crate::mocks::MockWallet {
            let mut sync_state = SyncState::new_for_test(vec![
                ScanRange::from_parts(
                    BlockHeight::from_u32(BIRTHDAY_HEIGHT)
                        ..BlockHeight::from_u32(SCANNED_RANGE_END),
                    ScanPriority::Scanned,
                ),
                ScanRange::from_parts(
                    BlockHeight::from_u32(SCANNED_RANGE_END)
                        ..BlockHeight::from_u32(CHAIN_TIP_HEIGHT + 1),
                    ScanPriority::Historic,
                ),
            ]);
            sync_state.set_initial_sync_state(InitialSyncState::from_parts(
                InitialSyncStateParts {
                    sync_start_height: BlockHeight::from_u32(BIRTHDAY_HEIGHT),
                    wallet_tree_bounds: TreeBounds {
                        sapling_initial_tree_size: SAPLING_INITIAL_TREE_SIZE,
                        sapling_final_tree_size: SAPLING_INITIAL_TREE_SIZE + SAPLING_TOTAL_OUTPUTS,
                        orchard_initial_tree_size: ORCHARD_INITIAL_TREE_SIZE,
                        orchard_final_tree_size: ORCHARD_INITIAL_TREE_SIZE + ORCHARD_TOTAL_OUTPUTS,
                        ironwood_initial_tree_size: IRONWOOD_INITIAL_TREE_SIZE,
                        ironwood_final_tree_size: IRONWOOD_INITIAL_TREE_SIZE
                            + IRONWOOD_TOTAL_OUTPUTS,
                    },
                    previously_scanned_blocks: STALE_PREVIOUSLY_SCANNED_BLOCKS,
                    previously_scanned_sapling_outputs: STALE_PREVIOUSLY_SCANNED_OUTPUTS,
                    previously_scanned_orchard_outputs: STALE_PREVIOUSLY_SCANNED_OUTPUTS,
                    previously_scanned_ironwood_outputs: STALE_PREVIOUSLY_SCANNED_OUTPUTS,
                },
            ));

            let wallet_blocks = BTreeMap::from([
                (
                    BlockHeight::from_u32(BIRTHDAY_HEIGHT),
                    block(
                        BIRTHDAY_HEIGHT,
                        flat_bounds(
                            SAPLING_INITIAL_TREE_SIZE,
                            ORCHARD_INITIAL_TREE_SIZE,
                            IRONWOOD_INITIAL_TREE_SIZE,
                        ),
                    ),
                ),
                (
                    BlockHeight::from_u32(SCANNED_RANGE_END - 1),
                    block(
                        SCANNED_RANGE_END - 1,
                        flat_bounds(
                            SAPLING_INITIAL_TREE_SIZE + SAPLING_SCANNED_OUTPUTS,
                            ORCHARD_INITIAL_TREE_SIZE + ORCHARD_SCANNED_OUTPUTS,
                            IRONWOOD_INITIAL_TREE_SIZE + IRONWOOD_SCANNED_OUTPUTS,
                        ),
                    ),
                ),
            ]);

            MockWalletBuilder::new()
                .sync_state(sync_state)
                .wallet_blocks(wallet_blocks)
                .create_mock_wallet()
        }

        /// HYPOTHESIS: a stale session baseline leaves the total block
        /// counts at the scanned span, so the falsifier is a status whose
        /// total block counts disagree with it while half the span is
        /// unscanned.
        #[tokio::test]
        async fn stale_block_state_reports_total_progress() {
            let wallet = stale_state_wallet();

            let status = sync_status(&wallet).await.unwrap();

            assert_eq!(status.total_blocks_scanned, SCANNED_BLOCKS);
            assert_eq!(status.total_blocks, TOTAL_BLOCKS);
        }

        /// HYPOTHESIS: the total output counts obey the same rule as the
        /// total block counts, so the falsifier is a status whose total
        /// output counts disagree with the scanned span while most of the
        /// span's outputs are unscanned.
        #[tokio::test]
        async fn stale_output_state_reports_total_progress() {
            let wallet = stale_state_wallet();

            let status = sync_status(&wallet).await.unwrap();

            assert_eq!(status.total_outputs_scanned, u64::from(SCANNED_OUTPUTS));
            assert_eq!(status.total_outputs, u64::from(TOTAL_OUTPUTS));
        }
    }

    /// The mode a completed scan leaves behind, exercised as a table on the pure step and once through the handle.
    mod on_completion {
        use crate::wallet::{SyncMode, SyncModeHandle};

        #[test]
        fn running_sync_is_shutdown() {
            assert_eq!(SyncMode::Running.on_completion(), SyncMode::Shutdown);
        }

        #[test]
        fn paused_sync_stays_paused() {
            assert_eq!(SyncMode::Paused.on_completion(), SyncMode::Paused);
        }

        #[test]
        fn shutdown_requested_by_the_consumer_is_kept() {
            assert_eq!(SyncMode::Shutdown.on_completion(), SyncMode::Shutdown);
        }

        #[test]
        fn sync_that_is_not_running_is_left_alone() {
            assert_eq!(SyncMode::NotRunning.on_completion(), SyncMode::NotRunning);
        }

        #[test]
        fn apply_stores_the_step_and_returns_the_mode_it_replaced() {
            let sync_mode = SyncModeHandle::new(SyncMode::Running);

            let before = sync_mode.apply(SyncMode::on_completion);

            assert_eq!(before, SyncMode::Running);
            assert_eq!(sync_mode.get(), SyncMode::Shutdown);
        }

        #[test]
        fn transition_leaves_another_mode_in_place_and_reports_it() {
            let sync_mode = SyncModeHandle::new(SyncMode::Paused);

            let before = sync_mode.transition(SyncMode::Running, SyncMode::Shutdown);

            assert_eq!(before, SyncMode::Paused);
            assert_eq!(sync_mode.get(), SyncMode::Paused);
        }

        /// A change of mode notifies a subscriber. A step that leaves the mode in place does not.
        #[tokio::test]
        async fn a_subscriber_is_woken_by_a_change_alone() {
            use futures::FutureExt as _;

            let sync_mode = SyncModeHandle::new(SyncMode::Paused);
            let mut changes = sync_mode.subscribe();

            sync_mode.apply(SyncMode::on_completion);
            assert!(changes.changed().now_or_never().is_none());

            sync_mode.set(SyncMode::Running);
            assert!(changes.changed().now_or_never().is_some());
        }
    }

    /// The drain policy for scanner shutdown, exercised as a table:
    /// pure inputs, no runtime, no clocks.
    mod verification_plan {
        use zcash_protocol::consensus::BlockHeight;

        use crate::sync::{VerificationPlan, verification_plan};

        const LAST_KNOWN: BlockHeight = BlockHeight::from_u32(100);
        const SCANNED_BELOW_LAST_KNOWN: BlockHeight = BlockHeight::from_u32(90);
        const NEW_BLOCKS: u32 = 3;
        const NEXT_BLOCK: u32 = 1;

        #[test]
        fn a_verified_session_with_new_blocks_verifies_from_the_first_new_block() {
            assert_eq!(
                verification_plan(true, LAST_KNOWN, LAST_KNOWN + NEW_BLOCKS, None),
                VerificationPlan::VerifyFrom(LAST_KNOWN + NEXT_BLOCK)
            );
        }

        #[test]
        fn a_verified_session_does_not_read_the_highest_scanned_height() {
            assert_eq!(
                verification_plan(
                    true,
                    LAST_KNOWN,
                    LAST_KNOWN + NEW_BLOCKS,
                    Some(SCANNED_BELOW_LAST_KNOWN)
                ),
                VerificationPlan::VerifyFrom(LAST_KNOWN + NEXT_BLOCK)
            );
        }

        #[test]
        fn a_verified_session_without_new_blocks_verifies_nothing() {
            assert_eq!(
                verification_plan(true, LAST_KNOWN, LAST_KNOWN, Some(SCANNED_BELOW_LAST_KNOWN)),
                VerificationPlan::NothingToVerify
            );
        }

        #[test]
        fn a_first_pass_with_no_scanned_block_verifies_nothing() {
            assert_eq!(
                verification_plan(false, LAST_KNOWN, LAST_KNOWN + NEW_BLOCKS, None),
                VerificationPlan::NothingToVerify
            );
        }

        #[test]
        fn a_first_pass_verifies_from_the_block_above_the_highest_scanned() {
            assert_eq!(
                verification_plan(
                    false,
                    LAST_KNOWN,
                    LAST_KNOWN + NEW_BLOCKS,
                    Some(SCANNED_BELOW_LAST_KNOWN)
                ),
                VerificationPlan::VerifyFrom(SCANNED_BELOW_LAST_KNOWN + NEXT_BLOCK)
            );
        }

        #[test]
        fn a_first_pass_scanned_to_the_chain_height_compares_the_chain_tip() {
            assert_eq!(
                verification_plan(false, LAST_KNOWN, LAST_KNOWN, Some(LAST_KNOWN)),
                VerificationPlan::CompareChainTip(LAST_KNOWN + NEXT_BLOCK)
            );
        }
    }

    mod stage_plan {
        use crate::sync::{StagePlan, stage_plan};

        type StageCase = (bool, bool, bool, StagePlan);

        const fn plan(
            discovers_transparent_addresses: bool,
            refreshes_subtree_roots: bool,
            expires_transactions_and_repins_anchors: bool,
        ) -> StagePlan {
            StagePlan {
                discovers_transparent_addresses,
                refreshes_subtree_roots,
                expires_transactions_and_repins_anchors,
            }
        }

        #[test]
        fn table() {
            let cases: [StageCase; 8] = [
                (false, false, false, plan(true, true, false)),
                (false, false, true, plan(true, true, true)),
                (false, true, false, plan(true, true, true)),
                (false, true, true, plan(true, true, true)),
                (true, false, false, plan(false, false, false)),
                (true, false, true, plan(false, true, true)),
                (true, true, false, plan(false, true, true)),
                (true, true, true, plan(false, true, true)),
            ];
            for (first_verification_complete, new_blocks_mined, reorg_occured, expected) in cases {
                assert_eq!(
                    stage_plan(first_verification_complete, new_blocks_mined, reorg_occured),
                    expected
                );
            }
        }
    }

    mod step_after_update {
        use crate::scan::task::ScannerState;
        use crate::sync::{StepAfterUpdate, new_block_check_is_due, step_after_update};

        type DueCase = (bool, ScannerState, bool);

        type StepCase = (bool, ScannerState, bool, StepAfterUpdate);

        #[test]
        fn new_block_check_table() {
            let cases: [DueCase; 6] = [
                (false, ScannerState::Verification, false),
                (false, ScannerState::Scan, false),
                (false, ScannerState::Complete, false),
                (true, ScannerState::Verification, false),
                (true, ScannerState::Scan, true),
                (true, ScannerState::Complete, true),
            ];
            for (check_for_new_blocks, scanner_state, expected) in cases {
                assert_eq!(
                    new_block_check_is_due(check_for_new_blocks, &scanner_state),
                    expected
                );
            }
        }

        #[test]
        fn step_table() {
            let cases: [StepCase; 12] = [
                (
                    false,
                    ScannerState::Verification,
                    false,
                    StepAfterUpdate::AwaitEvent,
                ),
                (
                    false,
                    ScannerState::Verification,
                    true,
                    StepAfterUpdate::AwaitEvent,
                ),
                (
                    false,
                    ScannerState::Scan,
                    false,
                    StepAfterUpdate::AwaitEvent,
                ),
                (false, ScannerState::Scan, true, StepAfterUpdate::AwaitEvent),
                (
                    false,
                    ScannerState::Complete,
                    false,
                    StepAfterUpdate::AwaitEvent,
                ),
                (
                    false,
                    ScannerState::Complete,
                    true,
                    StepAfterUpdate::RequestShutdown,
                ),
                (
                    true,
                    ScannerState::Verification,
                    false,
                    StepAfterUpdate::AwaitEvent,
                ),
                (
                    true,
                    ScannerState::Verification,
                    true,
                    StepAfterUpdate::AwaitEvent,
                ),
                (true, ScannerState::Scan, false, StepAfterUpdate::ScanAgain),
                (true, ScannerState::Scan, true, StepAfterUpdate::ScanAgain),
                (
                    true,
                    ScannerState::Complete,
                    false,
                    StepAfterUpdate::ScanAgain,
                ),
                (
                    true,
                    ScannerState::Complete,
                    true,
                    StepAfterUpdate::ScanAgain,
                ),
            ];
            for (check_for_new_blocks, scanner_state, shutdown_on_completion, expected) in cases {
                assert_eq!(
                    step_after_update(check_for_new_blocks, &scanner_state, shutdown_on_completion),
                    expected
                );
            }
        }
    }

    mod drain_verdict {
        use std::{sync::atomic::AtomicU32, time::Duration};

        use tokio_util::sync::CancellationToken;
        use zl_netutils::time::MEMPOOL_DRAIN_CEILING;

        use crate::sync::{MempoolDrainVerdict, mempool_drain_verdict};

        /// One row of the drain-policy table:
        /// (workers, unprocessed, connected_for, poll_elapsed, verdict, label).
        type DrainCase = (
            CancellationToken,
            AtomicU32,
            Duration,
            Option<Duration>,
            MempoolDrainVerdict,
            &'static str,
        );

        #[tokio::test]
        async fn table() {
            let cases: &[DrainCase] = &[
                // The reported bug: first-loop shutdown on a fully
                // synced chain, stream not yet connected. Hold the
                // session open instead of closing it instantly.
                (
                    CancellationToken::new(),
                    AtomicU32::new(0),
                    Duration::from_millis(0),
                    None,
                    MempoolDrainVerdict::NotShutdown,
                    "no stream yet",
                ),
                // Connected but inside the settle window: waits before checking whether there is work to process.
                (
                    CancellationToken::new(),
                    AtomicU32::new(0),
                    Duration::from_millis(100),
                    Some(Duration::from_millis(50)),
                    MempoolDrainVerdict::ShutdownAndDrainComplete,
                    "settling",
                ),
                // The typical session: stream connected long ago,
                // scanner drained. Immediate shutdown, no added cost.
                (
                    CancellationToken::new(),
                    AtomicU32::new(0),
                    Duration::from_millis(0),
                    Some(Duration::from_millis(1_400)),
                    MempoolDrainVerdict::ShutdownAndDrainComplete,
                    "settled and drained",
                ),
                // Unprocessed work always re-enters the processing
                // loop, whatever the stream state. No deadline caps
                // the processing itself.
                (
                    CancellationToken::new(),
                    AtomicU32::new(3),
                    Duration::from_millis(3_000),
                    Some(Duration::from_millis(1_400)),
                    MempoolDrainVerdict::ShutdownNotDrained,
                    "unprocessed work",
                ),
                // Ceiling with a stream that never connected: the
                // pre-c90f8d309 semantics. A dead stream must not
                // hold the session open.
                // Written as the ceiling itself: a literal chosen against
                // one value of it stops testing the ceiling the moment the
                // constant moves.
                (
                    CancellationToken::new(),
                    AtomicU32::new(0),
                    MEMPOOL_DRAIN_CEILING,
                    None,
                    MempoolDrainVerdict::ShutdownAndDrainComplete,
                    "ceiling without stream",
                ),
            ];
            for (shutdown_mempool, unprocessed, connected_ms, elapsed_ms, expected, name) in cases {
                assert_eq!(
                    mempool_drain_verdict(
                        shutdown_mempool,
                        unprocessed,
                        *connected_ms,
                        *elapsed_ms,
                    )
                    .await,
                    *expected,
                    "{name}"
                );

                // TODO: assert shutdown_mempool is true is cases where mempool should be shutdown
            }
        }
    }

    /// The lifecycle of a note's spend mark across spend detection and `reset_spends`.
    ///
    /// The wallet remembers an on-chain spend observation in exactly one durable place: the
    /// note's `spending_transaction` field. The nullifier map is a transient rendezvous
    /// buffer: detection only reads it, and its entries are pruned behind the
    /// fully-scanned frontier (`remove_irrelevant_data`). These tests pin the
    /// consequences for `set_transactions_failed`, whose `reset_spends` call erases that
    /// one durable place.
    mod spend_reset_lifecycle {
        use crate::engine::ScanTargetOps;
        use std::collections::HashMap;

        use sapling_crypto::value::NoteValue;
        use zcash_keys::keys::UnifiedSpendingKey;
        use zcash_primitives::transaction::TxId;
        use zcash_protocol::{
            consensus::{BlockHeight, MAIN_NETWORK},
            memo::Memo,
        };
        use zl_common::status::ConfirmationStatus;

        use crate::{
            mocks::{MockWallet, MockWalletBuilder},
            sync::{set_transactions_failed, spend},
            wallet::{
                NullifierMap, OutputId, OutputInterface as _, ScanTarget, TransactionRecord,
                WalletNote,
                traits::{SyncNullifiers, SyncTransactions},
            },
        };

        pub(super) const FUNDING_HEIGHT: BlockHeight = BlockHeight::from_u32(10);
        pub(super) const SPEND_HEIGHT: BlockHeight = BlockHeight::from_u32(100);
        pub(super) const FUNDING_TXID: TxId = TxId::from_bytes([1; 32]);
        pub(super) const SPENDING_TXID: TxId = TxId::from_bytes([2; 32]);
        pub(super) const NOTE_NULLIFIER: sapling_crypto::Nullifier =
            sapling_crypto::Nullifier([42; 32]);

        /// The spending transaction's wallet record in the given lifecycle state.
        fn spending_record(status: ConfirmationStatus) -> TransactionRecord {
            TransactionRecord::new_for_test(SPENDING_TXID, status)
        }

        /// A confirmed funding transaction holding one sapling note with a derived
        /// nullifier, optionally already marked spent.
        ///
        /// The crypto-note construction duplicates `zingolib::mocks::SaplingCryptoNoteBuilder`,
        /// which cannot be used here (zingolib depends on this crate). Relocating the note
        /// builders down into this crate is a deferred follow-up.
        /// The spending key of the wallet's only account, which received the funding note.
        pub(super) fn spending_key() -> UnifiedSpendingKey {
            UnifiedSpendingKey::from_seed(&MAIN_NETWORK, &[0; 32], zip32::AccountId::ZERO).unwrap()
        }

        pub(super) fn funding_transaction(spending_transaction: Option<TxId>) -> TransactionRecord {
            let (_, recipient) = spending_key().sapling().default_address();
            let crypto_note = sapling_crypto::Note::from_parts(
                recipient,
                NoteValue::from_raw(100_000),
                sapling_crypto::Rseed::AfterZip212([0; 32]),
            );
            let mut note = WalletNote::new_for_test(
                OutputId::new(FUNDING_TXID, 0),
                zip32::AccountId::ZERO,
                zip32::Scope::External,
                crypto_note,
                Memo::Empty,
                None,
            )
            .with_nullifier_for_test(NOTE_NULLIFIER);
            note.set_spending_transaction(spending_transaction);

            TransactionRecord::new_for_test(
                FUNDING_TXID,
                ConfirmationStatus::Confirmed(FUNDING_HEIGHT),
            )
            .with_sapling_notes_for_test(vec![note])
        }

        fn get_spending_txid(wallet: &MockWallet) -> Option<TxId> {
            wallet
                .get_wallet_transactions()
                .unwrap()
                .get(&FUNDING_TXID)
                .unwrap()
                .sapling_notes()
                .first()
                .unwrap()
                .spending_transaction()
        }

        /// The detection pass `locate_shielded_spends` and `apply_shielded_spends` perform,
        /// minus the network round trips and the scan prioritisation: match derived note
        /// nullifiers against the wallet's nullifier map and mark the matches spent.
        fn run_spend_detection(wallet: &mut MockWallet) {
            let (sapling_nullifiers, orchard_nullifiers, ironwood_nullifiers) =
                spend::collect_derived_nullifiers(
                    wallet.get_wallet_transactions().unwrap().values(),
                );
            let spend_scan_targets = spend::detect_shielded_spends(
                wallet.get_nullifiers().unwrap(),
                &sapling_nullifiers,
                &orchard_nullifiers,
                &ironwood_nullifiers,
            );
            spend::update_spent_notes(wallet, spend_scan_targets, true).unwrap();
        }

        /// A spend reset *before* the spending transaction's block is scanned heals.
        /// When the scanner later reaches the block, `collect_nullifiers` maps the spend
        /// and detection re-marks the note.
        #[test]
        fn reset_before_scan_heals_on_spend_detection() {
            let mut wallet_transactions = HashMap::new();
            wallet_transactions.insert(FUNDING_TXID, funding_transaction(None));
            wallet_transactions.insert(
                SPENDING_TXID,
                spending_record(ConfirmationStatus::Failed(SPEND_HEIGHT)),
            );
            let mut nullifier_map = NullifierMap::new();
            nullifier_map.sapling.insert(
                NOTE_NULLIFIER,
                ScanTarget::internal(SPEND_HEIGHT, SPENDING_TXID),
            );
            let mut wallet = MockWalletBuilder::new()
                .wallet_transactions(wallet_transactions)
                .nullifier_map(nullifier_map)
                .create_mock_wallet();

            run_spend_detection(&mut wallet);

            assert_eq!(get_spending_txid(&wallet), Some(SPENDING_TXID));
            // Detection only reads the map: the entry stays until cleanup prunes it, so a
            // detection pass that fails part way through is repeated on the next scan.
            assert!(
                wallet
                    .get_nullifiers()
                    .unwrap()
                    .sapling
                    .contains_key(&NOTE_NULLIFIER)
            );
        }

        /// Failure-marking a transaction that is `Confirmed` on chain must not
        /// destroy the wallet's knowledge of the spend.
        ///
        /// Once cleanup has pruned the nullifier-map entry behind the fully-scanned
        /// frontier, the note's `spending_transaction` field is the wallet's only durable
        /// record of the on-chain spend. If `set_transactions_failed` erased it, the note
        /// would become a permanent phantom unspent note: every future proposal selects it
        /// and is rejected as a double-spend, and no forward sync can correct it.
        ///
        /// The damage is permanent once the spending block has been scanned and the
        /// fully-scanned frontier has passed it, and the record is `Confirmed` from scan
        /// time on. If the reset lands while the entry is still mapped, the next detection
        /// pass re-observes the nullifier and heals the wallet
        /// (see [`reset_before_scan_heals_on_spend_detection`]). A `Confirmed` record is
        /// therefore the earliest point at which the harm can occur, which is why the
        /// failure path is guarded on `Confirmed` status.
        ///
        /// `set_transactions_failed` therefore refuses to fail a `Confirmed` transaction:
        /// the record keeps its status and the spend mark survives. Only truncation may
        /// invalidate mined transactions (via `set_transactions_failed_unchecked`),
        /// because it simultaneously reopens the affected scan ranges.
        #[test]
        fn failing_a_confirmed_transaction_must_not_destroy_the_spend_observation() {
            let mut wallet_transactions = HashMap::new();
            wallet_transactions.insert(FUNDING_TXID, funding_transaction(Some(SPENDING_TXID)));
            wallet_transactions.insert(
                SPENDING_TXID,
                spending_record(ConfirmationStatus::Confirmed(SPEND_HEIGHT)),
            );
            // The map entry was pruned by cleanup behind the fully-scanned frontier: empty map.
            let mut wallet = MockWalletBuilder::new()
                .wallet_transactions(wallet_transactions)
                .create_mock_wallet();

            // A late failure marking (e.g. an expiry decision racing the scanner) targets
            // a transaction that is confirmed on chain.
            set_transactions_failed(
                wallet.get_wallet_transactions_mut().unwrap(),
                vec![SPENDING_TXID],
            );

            // A mined transaction cannot fail: the record keeps its `Confirmed` status.
            assert_eq!(
                wallet
                    .get_wallet_transactions()
                    .unwrap()
                    .get(&SPENDING_TXID)
                    .unwrap()
                    .status(),
                ConfirmationStatus::Confirmed(SPEND_HEIGHT)
            );

            // The spend must remain detectable: after a detection pass the note is still
            // marked spent.
            run_spend_detection(&mut wallet);
            assert_eq!(
                get_spending_txid(&wallet),
                Some(SPENDING_TXID),
                "the on-chain spend observation was destroyed: \
                 the note is now a permanent phantom unspent note"
            );
        }

        /// A scanned transaction record replaces an existing `Failed` record
        /// wholesale, because `extend_wallet_transactions` merges via `HashMap::extend`.
        /// This is why the reset-before-scan sequence heals completely.
        #[test]
        fn scanned_transaction_overwrites_failed_record() {
            let mut wallet_transactions = HashMap::new();
            wallet_transactions.insert(
                SPENDING_TXID,
                spending_record(ConfirmationStatus::Failed(SPEND_HEIGHT)),
            );
            let mut wallet = MockWalletBuilder::new()
                .wallet_transactions(wallet_transactions)
                .create_mock_wallet();

            wallet
                .extend_wallet_transactions(HashMap::from([(
                    SPENDING_TXID,
                    spending_record(ConfirmationStatus::Confirmed(SPEND_HEIGHT)),
                )]))
                .unwrap();

            assert_eq!(
                wallet
                    .get_wallet_transactions()
                    .unwrap()
                    .get(&SPENDING_TXID)
                    .unwrap()
                    .status(),
                ConfirmationStatus::Confirmed(SPEND_HEIGHT)
            );
        }
    }

    /// Transparent spend detection must leave the spending transaction confirmed in the wallet.
    ///
    /// Compact block scanning maps the transparent inputs of every transaction above the transparent scan floor but
    /// only targets a transaction for a full scan when one of its outputs pays the wallet. A transaction that spends
    /// a coin in full to an external recipient is therefore known to the wallet only as the pending record created
    /// when it was sent.
    mod transparent_spend_without_change {
        use crate::engine::{ScanTargetOps, TransparentCoinOps, WalletBlockOps, WalletBlockParts};
        use std::collections::{BTreeMap, HashMap};

        use crate::protocol;
        use tokio::sync::mpsc;
        use zcash_primitives::{block::BlockHash, transaction::TxId};
        use zcash_protocol::{consensus::BlockHeight, value::Zatoshis};
        use zcash_transparent::{address::Script, keys::NonHardenedChildIndex};
        use zl_common::status::ConfirmationStatus;

        use crate::{
            client::FetchRequest,
            error::SyncError,
            keys::transparent::{TransparentAddressId, TransparentScope},
            mocks::{self, MockWallet, MockWalletBuilder, MockWalletError},
            sync::spend,
            wallet::{
                OutputId, OutputInterface as _, ScanTarget, TransactionRecord, TransparentCoin,
                TreeBounds, WalletBlock,
                traits::{SyncOutPoints, SyncTransactions},
            },
        };

        use super::NETWORK;
        const FUNDING_HEIGHT: BlockHeight = BlockHeight::from_u32(10);
        const SPEND_HEIGHT: BlockHeight = BlockHeight::from_u32(100);
        const FUNDING_TXID: TxId = TxId::from_bytes([1; 32]);

        /// The spending transaction's wallet record in the given lifecycle state, keyed by the txid the server
        /// returns it under.
        fn spending_record(status: ConfirmationStatus) -> TransactionRecord {
            let txid = TransactionRecord::new_for_test(TxId::from_bytes([0; 32]), status)
                .transaction()
                .txid();
            TransactionRecord::new_for_test(txid, status)
        }

        /// A wallet holding a confirmed coin, the given record of the transaction that spends it, and the spend's
        /// outpoint as mapped from the compact block at `SPEND_HEIGHT`.
        fn wallet_with_mapped_spend(spending_record: TransactionRecord) -> MockWallet {
            let coin_id = OutputId::new(FUNDING_TXID, 0);
            let coin = TransparentCoin::from_parts(
                coin_id,
                TransparentAddressId::new(
                    zip32::AccountId::ZERO,
                    TransparentScope::External,
                    NonHardenedChildIndex::ZERO,
                ),
                String::new(),
                Script::default(),
                Zatoshis::const_from_u64(100_000),
            );
            let funding_transaction = TransactionRecord::new_for_test(
                FUNDING_TXID,
                ConfirmationStatus::Confirmed(FUNDING_HEIGHT),
            )
            .with_transparent_coins_for_test(vec![coin]);
            let spend_scan_target = ScanTarget::internal(SPEND_HEIGHT, spending_record.txid());

            MockWalletBuilder::new()
                .wallet_transactions(HashMap::from([
                    (FUNDING_TXID, funding_transaction),
                    (spending_record.txid(), spending_record),
                ]))
                .outpoint_map(BTreeMap::from([(coin_id, spend_scan_target)]))
                .create_mock_wallet()
        }

        fn scanned_blocks() -> BTreeMap<BlockHeight, WalletBlock> {
            BTreeMap::from([(
                SPEND_HEIGHT,
                WalletBlock::from_parts(WalletBlockParts {
                    block_height: SPEND_HEIGHT,
                    block_hash: BlockHash([0; 32]),
                    prev_hash: BlockHash([0; 32]),
                    time: 0,
                    txids: Vec::new(),
                    tree_bounds: TreeBounds {
                        sapling_initial_tree_size: 0,
                        sapling_final_tree_size: 0,
                        orchard_initial_tree_size: 0,
                        orchard_final_tree_size: 0,
                        ironwood_initial_tree_size: 0,
                        ironwood_final_tree_size: 0,
                    },
                }),
            )])
        }

        /// Answers transaction requests with `transaction` mined at `SPEND_HEIGHT`.
        fn spawn_fetcher(transaction: &TransactionRecord) -> mpsc::UnboundedSender<FetchRequest> {
            let mut data = Vec::new();
            transaction.transaction().write(&mut data).unwrap();
            mocks::spawn_transaction_fetcher(move |_txid| {
                Some(Ok(protocol::RawTransaction {
                    data: data.clone(),
                    height: u64::from(SPEND_HEIGHT),
                }))
            })
        }

        fn get_coin_spending_txid(wallet: &MockWallet) -> Option<TxId> {
            wallet
                .get_wallet_transactions()
                .unwrap()
                .get(&FUNDING_TXID)
                .unwrap()
                .transparent_coins()
                .first()
                .unwrap()
                .spending_transaction()
        }

        /// Locates the transparent spends of the wallet's coins and records them in the wallet, as scan results with
        /// no transactions or outpoints of their own are processed.
        async fn update_transparent_spends(
            wallet: &mut MockWallet,
            fetch_request_sender: mpsc::UnboundedSender<FetchRequest>,
        ) -> Result<(), SyncError<MockWalletError>> {
            let mut scanned_transactions = HashMap::new();
            let transparent_spend_scan_targets = spend::locate_transparent_spends(
                &NETWORK,
                &*wallet,
                fetch_request_sender,
                &HashMap::new(),
                &scanned_blocks(),
                &mut scanned_transactions,
                &BTreeMap::new(),
            )
            .await?;
            wallet
                .extend_wallet_transactions(scanned_transactions)
                .unwrap();
            spend::apply_transparent_spends(wallet, transparent_spend_scan_targets).unwrap();

            Ok(())
        }

        #[tokio::test]
        async fn pending_spending_transaction_is_fetched_and_confirmed() {
            let spending_record = spending_record(ConfirmationStatus::Mempool(SPEND_HEIGHT));
            let spending_txid = spending_record.txid();
            let fetch_request_sender = spawn_fetcher(&spending_record);
            let mut wallet = wallet_with_mapped_spend(spending_record);

            update_transparent_spends(&mut wallet, fetch_request_sender)
                .await
                .unwrap();

            assert_eq!(
                wallet
                    .get_wallet_transactions()
                    .unwrap()
                    .get(&spending_txid)
                    .unwrap()
                    .status(),
                ConfirmationStatus::Confirmed(SPEND_HEIGHT)
            );
            assert_eq!(get_coin_spending_txid(&wallet), Some(spending_txid));
            // the spend stays mapped until cleanup prunes it behind the fully scanned height
            assert!(
                wallet
                    .get_outpoints()
                    .unwrap()
                    .contains_key(&OutputId::new(FUNDING_TXID, 0))
            );
        }

        /// A spending transaction the scanner already confirmed is marked on the coin without fetching the transaction
        /// from the server again.
        #[tokio::test]
        async fn confirmed_spending_transaction_is_not_fetched() {
            let spending_record = spending_record(ConfirmationStatus::Confirmed(SPEND_HEIGHT));
            let spending_txid = spending_record.txid();
            let mut wallet = wallet_with_mapped_spend(spending_record);
            let (fetch_request_sender, fetch_request_receiver) = mpsc::unbounded_channel();
            // drop receiver so the test fails if the wallet attempts to fetch the transaction again unnecessarily
            drop(fetch_request_receiver);

            update_transparent_spends(&mut wallet, fetch_request_sender)
                .await
                .unwrap();

            assert_eq!(get_coin_spending_txid(&wallet), Some(spending_txid));
        }

        /// The request for the spending transaction fails. The wallet's outpoint map keeps the spend, so the next
        /// sync session detects it again, and the coin is not yet marked as spent.
        #[tokio::test]
        async fn failed_fetch_keeps_the_mapped_spend() {
            let spending_record = spending_record(ConfirmationStatus::Mempool(SPEND_HEIGHT));
            let mut wallet = wallet_with_mapped_spend(spending_record);
            let (fetch_request_sender, fetch_request_receiver) = mpsc::unbounded_channel();
            drop(fetch_request_receiver);

            let result = update_transparent_spends(&mut wallet, fetch_request_sender).await;

            assert!(result.is_err());
            assert!(
                wallet
                    .get_outpoints_mut()
                    .unwrap()
                    .contains_key(&OutputId::new(FUNDING_TXID, 0)),
                "the spend must stay mapped until it is recorded on the coin"
            );
            assert_eq!(get_coin_spending_txid(&wallet), None);
        }
    }

    mod checked_height_validation {
        use zcash_protocol::consensus::BlockHeight;
        use zcash_protocol::local_consensus::LocalNetwork;
        /// Sapling activates above the first block, so a birthday can fall below it.
        const LOCAL_NETWORK: LocalNetwork = LocalNetwork {
            overwinter: Some(BlockHeight::from_u32(1)),
            ..super::activated_at(3)
        };
        use crate::{error::SyncError, mocks::MockWalletError, sync::checked_wallet_height};
        // It's possible an error from an implementor's get_sync_state could bubble up to checked_wallet_height
        // this test shows that such an error is raies wrapped in a WalletError and return as the Err variant
        #[tokio::test]
        async fn get_sync_state_error() {
            let builder = crate::mocks::MockWalletBuilder::new();
            let test_error = "get_sync_state_error";
            let mut test_wallet = builder
                .get_sync_state_patch(Box::new(|_| {
                    Err(MockWalletError::AnErrorVariant(test_error.to_string()))
                }))
                .create_mock_wallet();
            let res =
                checked_wallet_height(&mut test_wallet, BlockHeight::from_u32(1), &LOCAL_NETWORK);
            assert!(matches!(
                res,
                Err(SyncError::WalletError(
                    crate::mocks::MockWalletError::AnErrorVariant(ref s)
                )) if s == test_error
            ));
        }

        mod last_known_chain_height {
            use crate::engine::SyncStateOps;
            use crate::{
                sync::{MAX_REORG_ALLOWANCE, ScanRange},
                wallet::{SyncState, traits::SyncWallet as _},
            };
            const DEFAULT_START_HEIGHT: BlockHeight = BlockHeight::from_u32(1);
            const _DEFAULT_LAST_KNOWN_HEIGHT: BlockHeight = BlockHeight::from_u32(102);
            const DEFAULT_CHAIN_HEIGHT: BlockHeight = BlockHeight::from_u32(110);

            use super::*;
            #[tokio::test]
            async fn above_allowance() {
                // the scan range ends one above the last known chain height, which sits the whole allowance
                // above the chain height
                let last_known_height = DEFAULT_CHAIN_HEIGHT + MAX_REORG_ALLOWANCE + 1;
                let lkch = vec![ScanRange::from_parts(
                    DEFAULT_START_HEIGHT..last_known_height,
                    crate::sync::ScanPriority::Scanned,
                )];
                let state = SyncState::new_for_test(lkch);
                let builder = crate::mocks::MockWalletBuilder::new();
                let mut test_wallet = builder.sync_state(state).create_mock_wallet();
                let res =
                    checked_wallet_height(&mut test_wallet, DEFAULT_CHAIN_HEIGHT, &LOCAL_NETWORK);
                if let Err(e) = res {
                    assert_eq!(
                        e.to_string(),
                        format!(
                            "wallet height {} is more than {} blocks ahead of best chain height {}",
                            last_known_height - 1,
                            MAX_REORG_ALLOWANCE,
                            DEFAULT_CHAIN_HEIGHT
                        )
                    );
                } else {
                    panic!()
                }
            }
            #[tokio::test]
            async fn above_chain_height_below_allowance() {
                // The hain_height is received from the proxy
                // truncate uses the wallet scan start height
                // as a
                let lkch = vec![ScanRange::from_parts(
                    BlockHeight::from_u32(6)..BlockHeight::from_u32(10),
                    crate::sync::ScanPriority::Scanned,
                )];
                let state = SyncState::new_for_test(lkch);
                let builder = crate::mocks::MockWalletBuilder::new();
                let mut test_wallet = builder.sync_state(state).create_mock_wallet();
                let chain_height = BlockHeight::from_u32(4);
                // This will trigger a call to truncate_wallet_data with
                // chain_height and start_height inferred from the wallet.
                // chain must be greater than by this time which hits the Greater cmp
                // match
                let res = checked_wallet_height(&mut test_wallet, chain_height, &LOCAL_NETWORK);
                assert_eq!(res.unwrap(), BlockHeight::from_u32(4));
            }
            /// Blocks above the chain height are truncated and scanned again when the chain extends. Transparent
            /// address discovery only covers the blocks at or below the transparent scan floor, and is not performed
            /// again during the sync session, so a floor above the chain height is lowered to it for the compact block
            /// transparent data of the truncated blocks to be scanned. A floor at or below the chain height still
            /// covers every block the wallet keeps.
            #[tokio::test]
            async fn above_chain_height_lowers_transparent_scan_floor() {
                const LAST_KNOWN_HEIGHT: BlockHeight = BlockHeight::from_u32(110);
                const CHAIN_HEIGHT: BlockHeight = BlockHeight::from_u32(105);
                const FLOOR_ABOVE_CHAIN_HEIGHT: BlockHeight = BlockHeight::from_u32(108);
                const FLOOR_BELOW_CHAIN_HEIGHT: BlockHeight = BlockHeight::from_u32(100);

                for (floor, expected_floor) in [
                    (FLOOR_ABOVE_CHAIN_HEIGHT, CHAIN_HEIGHT),
                    (CHAIN_HEIGHT, CHAIN_HEIGHT),
                    (FLOOR_BELOW_CHAIN_HEIGHT, FLOOR_BELOW_CHAIN_HEIGHT),
                ] {
                    let mut state = SyncState::new_for_test(vec![ScanRange::from_parts(
                        DEFAULT_START_HEIGHT..LAST_KNOWN_HEIGHT + 1,
                        crate::sync::ScanPriority::Scanned,
                    )]);
                    state.set_transparent_scan_floor(floor);
                    let mut test_wallet = crate::mocks::MockWalletBuilder::new()
                        .sync_state(state)
                        .create_mock_wallet();

                    let last_known_chain_height =
                        checked_wallet_height(&mut test_wallet, CHAIN_HEIGHT, &LOCAL_NETWORK)
                            .unwrap();

                    assert_eq!(last_known_chain_height, CHAIN_HEIGHT);
                    assert_eq!(
                        test_wallet
                            .get_sync_state()
                            .expect("the mock wallet holds a sync state")
                            .transparent_scan_floor(),
                        Some(expected_floor),
                        "floor {floor}"
                    );
                }
            }
            #[ignore = "in progress"]
            #[tokio::test]
            async fn equal_or_below_chain_height_and_above_sapling() {
                let lkch = vec![ScanRange::from_parts(
                    BlockHeight::from_u32(1)..BlockHeight::from_u32(10),
                    crate::sync::ScanPriority::Scanned,
                )];
                let state = SyncState::new_for_test(lkch);
                let builder = crate::mocks::MockWalletBuilder::new();
                let mut _test_wallet = builder.sync_state(state).create_mock_wallet();
            }
            #[ignore = "in progress"]
            #[tokio::test]
            async fn equal_or_below_chain_height_and_below_sapling() {
                // This case requires that the wallet have a scan_start_below sapling
                // which is an unexpected state.
                let lkch = vec![ScanRange::from_parts(
                    BlockHeight::from_u32(1)..BlockHeight::from_u32(10),
                    crate::sync::ScanPriority::Scanned,
                )];
                let state = SyncState::new_for_test(lkch);
                let builder = crate::mocks::MockWalletBuilder::new();
                let mut _test_wallet = builder.sync_state(state).create_mock_wallet();
            }
            #[ignore = "in progress"]
            #[tokio::test]
            async fn below_sapling() {
                let lkch = vec![ScanRange::from_parts(
                    BlockHeight::from_u32(1)..BlockHeight::from_u32(10),
                    crate::sync::ScanPriority::Scanned,
                )];
                let state = SyncState::new_for_test(lkch);
                let builder = crate::mocks::MockWalletBuilder::new();
                let mut _test_wallet = builder.sync_state(state).create_mock_wallet();
            }
        }
        mod no_last_known_chain_height {
            use super::*;
            // If there are know scan_ranges in the SyncState
            #[tokio::test]
            async fn get_bday_error() {
                let test_error = "get_bday_error";
                let builder = crate::mocks::MockWalletBuilder::new();
                let mut test_wallet = builder
                    .get_birthday_patch(Box::new(|_| {
                        Err(crate::mocks::MockWalletError::AnErrorVariant(
                            test_error.to_string(),
                        ))
                    }))
                    .create_mock_wallet();
                let res = checked_wallet_height(
                    &mut test_wallet,
                    BlockHeight::from_u32(1),
                    &LOCAL_NETWORK,
                );
                assert!(matches!(
                    res,
                    Err(SyncError::WalletError(
                        crate::mocks::MockWalletError::AnErrorVariant(ref s)
                    )) if s == test_error
                ));
            }
            #[ignore = "in progress"]
            #[tokio::test]
            async fn raw_bday_above_chain_height() {
                let builder = crate::mocks::MockWalletBuilder::new();
                let mut test_wallet = builder
                    .birthday(BlockHeight::from_u32(15))
                    .create_mock_wallet();
                let res = checked_wallet_height(
                    &mut test_wallet,
                    BlockHeight::from_u32(1),
                    &LOCAL_NETWORK,
                );
                if let Err(e) = res {
                    assert_eq!(
                        e.to_string(),
                        format!(
                            "wallet height is more than {} blocks ahead of best chain height",
                            15 - 1
                        )
                    );
                } else {
                    panic!()
                }
            }
            mod sapling_height {
                use super::*;
                #[tokio::test]
                async fn raw_bday_above() {
                    let builder = crate::mocks::MockWalletBuilder::new();
                    let mut test_wallet = builder
                        .birthday(BlockHeight::from_u32(4))
                        .create_mock_wallet();
                    let res = checked_wallet_height(
                        &mut test_wallet,
                        BlockHeight::from_u32(5),
                        &LOCAL_NETWORK,
                    );
                    assert_eq!(res.unwrap(), BlockHeight::from_u32(4 - 1));
                }
                #[tokio::test]
                async fn raw_bday_equal() {
                    let builder = crate::mocks::MockWalletBuilder::new();
                    let mut test_wallet = builder
                        .birthday(BlockHeight::from_u32(3))
                        .create_mock_wallet();
                    let res = checked_wallet_height(
                        &mut test_wallet,
                        BlockHeight::from_u32(5),
                        &LOCAL_NETWORK,
                    );
                    assert_eq!(res.unwrap(), BlockHeight::from_u32(3 - 1));
                }
                #[tokio::test]
                async fn raw_bday_below() {
                    let builder = crate::mocks::MockWalletBuilder::new();
                    let mut test_wallet = builder
                        .birthday(BlockHeight::from_u32(1))
                        .create_mock_wallet();
                    let res = checked_wallet_height(
                        &mut test_wallet,
                        BlockHeight::from_u32(5),
                        &LOCAL_NETWORK,
                    );
                    assert!(matches!(res, Err(SyncError::BirthdayBelowSapling(1, 3))));
                }
            }
        }
    }

    mod expire_transactions {
        use std::collections::HashMap;

        use zcash_protocol::TxId;
        use zcash_protocol::consensus::BlockHeight;
        use zl_common::status::ConfirmationStatus;

        use crate::mocks::{MockWallet, MockWalletBuilder};
        use crate::sync::{ScanPriority, ScanRange, expire_transactions};
        use crate::wallet::{SyncState, TransactionRecord};

        const UNSCANNED_START: u32 = 51;
        const UNSCANNED_END: u32 = 91;
        const CHAIN_HEIGHT: u32 = 200;

        /// Creates a mock wallet with all blocks scanned up to `chain_height`.
        fn wallet_at_height(chain_height: u32, transactions: Vec<TransactionRecord>) -> MockWallet {
            wallet_with_scan_ranges(
                vec![ScanRange::from_parts(
                    BlockHeight::from_u32(1)..BlockHeight::from_u32(chain_height + 1),
                    ScanPriority::Scanned,
                )],
                transactions,
            )
        }

        /// Creates a mock wallet whose blocks up to [`CHAIN_HEIGHT`] are scanned, except for the range from
        /// [`UNSCANNED_START`] to [`UNSCANNED_END`].
        fn wallet_with_unscanned_range(transactions: Vec<TransactionRecord>) -> MockWallet {
            wallet_with_scan_ranges(
                vec![
                    ScanRange::from_parts(
                        BlockHeight::from_u32(1)..BlockHeight::from_u32(UNSCANNED_START),
                        ScanPriority::Scanned,
                    ),
                    ScanRange::from_parts(
                        BlockHeight::from_u32(UNSCANNED_START)
                            ..BlockHeight::from_u32(UNSCANNED_END),
                        ScanPriority::Historic,
                    ),
                    ScanRange::from_parts(
                        BlockHeight::from_u32(UNSCANNED_END)
                            ..BlockHeight::from_u32(CHAIN_HEIGHT + 1),
                        ScanPriority::Scanned,
                    ),
                ],
                transactions,
            )
        }

        fn wallet_with_scan_ranges(
            scan_ranges: Vec<ScanRange>,
            transactions: Vec<TransactionRecord>,
        ) -> MockWallet {
            let sync_state = SyncState::new_for_test(scan_ranges);
            let wallet_transactions: HashMap<TxId, TransactionRecord> = transactions
                .into_iter()
                .map(|transaction| (transaction.txid(), transaction))
                .collect();

            MockWalletBuilder::new()
                .sync_state(sync_state)
                .wallet_transactions(wallet_transactions)
                .create_mock_wallet()
        }

        fn transaction_status(wallet: &MockWallet, txid: TxId) -> ConfirmationStatus {
            crate::wallet::traits::SyncTransactions::get_wallet_transactions(wallet)
                .unwrap()
                .get(&txid)
                .unwrap()
                .status()
        }

        #[test]
        fn pending_transaction_past_expiry_is_failed() {
            let txid = TxId::from_bytes([1; 32]);
            let transaction = TransactionRecord::new_for_test_with_expiry(
                txid,
                ConfirmationStatus::Mempool(BlockHeight::from_u32(61)),
                BlockHeight::from_u32(100),
            );
            let mut wallet = wallet_at_height(100, vec![transaction]);

            expire_transactions(&mut wallet).unwrap();

            assert!(matches!(
                transaction_status(&wallet, txid),
                ConfirmationStatus::Failed(_)
            ));
        }

        #[test]
        fn pending_transaction_before_expiry_is_untouched() {
            let txid = TxId::from_bytes([1; 32]);
            let transaction = TransactionRecord::new_for_test_with_expiry(
                txid,
                ConfirmationStatus::Mempool(BlockHeight::from_u32(61)),
                BlockHeight::from_u32(101),
            );
            let mut wallet = wallet_at_height(100, vec![transaction]);

            expire_transactions(&mut wallet).unwrap();

            assert!(matches!(
                transaction_status(&wallet, txid),
                ConfirmationStatus::Mempool(_)
            ));
        }

        #[test]
        fn zero_expiry_transaction_never_expires() {
            // ZIP-203: an expiry height of 0 means the transaction never expires.
            let txid = TxId::from_bytes([1; 32]);
            let transaction = TransactionRecord::new_for_test_with_expiry(
                txid,
                ConfirmationStatus::Mempool(BlockHeight::from_u32(61)),
                BlockHeight::from_u32(0),
            );
            let mut wallet = wallet_at_height(1_000_000, vec![transaction]);

            expire_transactions(&mut wallet).unwrap();

            assert!(matches!(
                transaction_status(&wallet, txid),
                ConfirmationStatus::Mempool(_)
            ));
        }

        #[test]
        fn pending_transaction_with_expiry_above_an_unscanned_range_is_untouched() {
            let txid = TxId::from_bytes([1; 32]);
            let transaction = TransactionRecord::new_for_test_with_expiry(
                txid,
                ConfirmationStatus::Mempool(BlockHeight::from_u32(UNSCANNED_START - 1)),
                BlockHeight::from_u32(UNSCANNED_END),
            );
            let mut wallet = wallet_with_unscanned_range(vec![transaction]);

            expire_transactions(&mut wallet).unwrap();

            assert!(matches!(
                transaction_status(&wallet, txid),
                ConfirmationStatus::Mempool(_)
            ));
        }

        #[test]
        fn pending_transaction_with_expiry_below_an_unscanned_range_is_failed() {
            let txid = TxId::from_bytes([1; 32]);
            let transaction = TransactionRecord::new_for_test_with_expiry(
                txid,
                ConfirmationStatus::Mempool(BlockHeight::from_u32(1)),
                BlockHeight::from_u32(UNSCANNED_START - 1),
            );
            let mut wallet = wallet_with_unscanned_range(vec![transaction]);

            expire_transactions(&mut wallet).unwrap();

            assert!(matches!(
                transaction_status(&wallet, txid),
                ConfirmationStatus::Failed(_)
            ));
        }

        #[test]
        fn confirmed_transaction_is_untouched() {
            let txid = TxId::from_bytes([1; 32]);
            let transaction = TransactionRecord::new_for_test_with_expiry(
                txid,
                ConfirmationStatus::Confirmed(BlockHeight::from_u32(61)),
                BlockHeight::from_u32(100),
            );
            let mut wallet = wallet_at_height(100, vec![transaction]);

            expire_transactions(&mut wallet).unwrap();

            assert!(matches!(
                transaction_status(&wallet, txid),
                ConfirmationStatus::Confirmed(_)
            ));
        }
    }

    /// Stale scan results, whether a scan succeeded or failed, are discarded before they are processed.
    mod stale_scan_results {
        use std::collections::{BTreeMap, BTreeSet, HashMap};

        use tokio::sync::mpsc;
        use zcash_primitives::block::BlockHash;
        use zcash_protocol::consensus::BlockHeight;
        use zcash_transparent::keys::NonHardenedChildIndex;

        use crate::{
            config::PerformanceLevel,
            error::{ContinuityError, ScanError},
            keys::transparent::{TransparentAddressId, TransparentScope},
            mocks::{MockWallet, MockWalletBuilder},
            scan::{
                ScanResults,
                task::{ScanLoad, TaskId},
            },
            sync::{ProcessedScanResults, ScanPriority, ScanRange, process_scan_results},
            wallet::{NullifierMap, SyncState, traits::SyncWallet as _},
        };

        use super::NETWORK;
        const BIRTHDAY: u32 = 1;
        /// The chain height the server reported when the scan range was selected.
        const CHAIN_HEIGHT: u32 = 40;

        fn wallet_with_scan_ranges(scan_ranges: Vec<ScanRange>) -> MockWallet {
            MockWalletBuilder::new()
                .sync_state(SyncState::new_for_test(scan_ranges))
                .create_mock_wallet()
        }

        async fn process(
            wallet: &mut MockWallet,
            scan_range: ScanRange,
            scan_results: Result<ScanResults, ScanError>,
        ) -> ProcessedScanResults {
            let (fetch_request_sender, _) = mpsc::unbounded_channel();
            let task_id = TaskId::first();
            let in_flight_tasks = BTreeMap::from([(task_id, scan_range.clone())]);
            let previous_chain_height = scan_range.block_range().end - 1;

            process_scan_results(
                &NETWORK,
                wallet,
                fetch_request_sender,
                &HashMap::new(),
                ScanLoad {
                    task_id,
                    chain_height: scan_range.block_range().end - 1,
                    highest_scanned_height: scan_range.block_range().start - 1,
                    scan_range,
                },
                &in_flight_tasks,
                scan_results,
                previous_chain_height,
                PerformanceLevel::High,
                &mut false,
            )
            .await
            .expect("stale scan results are discarded")
        }

        /// The chain height dropped by one block while the wallet's whole range was being scanned. The scan results
        /// hold a block that has left the chain, so they are discarded with the transparent gap addresses derived
        /// from them, and the range the wallet still holds is set back to the priority it was selected with.
        #[tokio::test]
        async fn truncated_scan_range_is_reset_and_its_scan_results_discarded() {
            let mut wallet = wallet_with_scan_ranges(vec![ScanRange::from_parts(
                BlockHeight::from_u32(BIRTHDAY)..BlockHeight::from_u32(CHAIN_HEIGHT),
                ScanPriority::Scanning,
            )]);
            let gap_address = (
                "gap address".to_string(),
                TransparentAddressId::new(
                    zip32::AccountId::ZERO,
                    TransparentScope::External,
                    NonHardenedChildIndex::ZERO,
                ),
            );

            let processed = process(
                &mut wallet,
                ScanRange::from_parts(
                    BlockHeight::from_u32(BIRTHDAY)..BlockHeight::from_u32(CHAIN_HEIGHT + 1),
                    ScanPriority::ChainTip,
                ),
                Ok(ScanResults {
                    nullifiers: NullifierMap::new(),
                    outpoints: BTreeMap::new(),
                    scanned_blocks: BTreeMap::new(),
                    dropped_scan_targets: BTreeSet::new(),
                    wallet_transactions: HashMap::new(),
                    sapling_located_trees: Vec::new(),
                    orchard_located_trees: Vec::new(),
                    ironwood_located_trees: Vec::new(),
                    new_transparent_inuse_addresses: HashMap::from([gap_address.clone()]),
                    new_transparent_gap_addresses: HashMap::from([gap_address]),
                }),
            )
            .await;

            assert!(processed.new_transparent_inuse_addresses.is_empty());
            assert!(processed.new_transparent_gap_addresses.is_empty());
            assert_eq!(
                wallet.get_sync_state().unwrap().scan_ranges(),
                [ScanRange::from_parts(
                    BlockHeight::from_u32(BIRTHDAY)..BlockHeight::from_u32(CHAIN_HEIGHT),
                    ScanPriority::ChainTip,
                )]
            );
        }

        /// The chain height dropped below a newly mined block while it was being verified, so the wallet holds none
        /// of its scan range. Its scan failed the continuity check, which is handled as a re-org of the scan range.
        /// The error is discarded as the scan range it would reset has left the wallet.
        #[tokio::test]
        async fn error_of_a_removed_scan_range_is_discarded() {
            let scan_ranges = vec![ScanRange::from_parts(
                BlockHeight::from_u32(BIRTHDAY)..BlockHeight::from_u32(CHAIN_HEIGHT),
                ScanPriority::Scanned,
            )];
            let mut wallet = wallet_with_scan_ranges(scan_ranges.clone());

            process(
                &mut wallet,
                ScanRange::from_parts(
                    BlockHeight::from_u32(CHAIN_HEIGHT)..BlockHeight::from_u32(CHAIN_HEIGHT + 1),
                    ScanPriority::Verify,
                ),
                Err(ScanError::ContinuityError(
                    ContinuityError::HashDiscontinuity {
                        height: BlockHeight::from_u32(CHAIN_HEIGHT),
                        prev_hash: BlockHash([1; 32]),
                        previous_block_hash: BlockHash([2; 32]),
                    },
                )),
            )
            .await;

            assert_eq!(wallet.get_sync_state().unwrap().scan_ranges(), scan_ranges);
        }
    }

    /// The checkpoints [`crate::wallet::traits::SyncShardTrees::update_shard_trees`] adds for the blocks of a scan
    /// range in a pool that has no note commitments in these blocks. The pool's commitment tree is unchanged as of
    /// such a block, so its checkpoint copies the tree state of the checkpoint of the block below, which is
    /// fetched from the server where the shard tree is missing it.
    mod shard_tree_checkpoints {
        use std::sync::Arc;
        use std::sync::atomic::{self, AtomicUsize};

        use crate::protocol;
        use incrementalmerkletree::frontier::CommitmentTree;
        use incrementalmerkletree::{Hashable as _, Marking, Position, Retention};
        use orchard::tree::MerkleHashOrchard;
        use shardtree::store::{self, ShardStore as _};
        use tokio::sync::mpsc;
        use zcash_primitives::merkle_tree::write_commitment_tree;
        use zcash_protocol::consensus::BlockHeight;

        use crate::{
            client::FetchRequest,
            error::SyncError,
            mocks::{self, MockWallet, MockWalletBuilder, MockWalletError},
            shardtree_ext::ShardTreeExt,
            sync::{SHARDTREE_CHECKPOINT_ROLLING_WINDOW_SIZE, ScanPriority, ScanRange},
            wallet::{ShardTrees, traits::SyncShardTrees},
        };

        use super::NETWORK;
        const HIGHEST_SCANNED: u32 = 10;
        /// A chain height whose rolling window lies above the scanned blocks.
        const CHAIN_HEIGHT_ABOVE_THE_WINDOW: u32 =
            SECOND_SCANNED_BLOCK + 2 * SHARDTREE_CHECKPOINT_ROLLING_WINDOW_SIZE;
        const FIRST_SCANNED_BLOCK: u32 = HIGHEST_SCANNED + 1;
        const SECOND_SCANNED_BLOCK: u32 = FIRST_SCANNED_BLOCK + 1;
        const SHIELDED_POOLS: usize = 3;
        /// The orchard note commitments the chain holds as of the scanned blocks.
        const ORCHARD_TREE_SIZE: u64 = 3;

        /// Updates the wallet's shard trees with the scan of the two blocks above the highest scanned height, which
        /// hold no note commitments of any pool. The chain height is the second block.
        async fn update_shard_trees(
            wallet: &mut MockWallet,
            fetch_request_sender: mpsc::UnboundedSender<FetchRequest>,
        ) -> Result<(), SyncError<MockWalletError>> {
            wallet
                .update_shard_trees(
                    &NETWORK,
                    fetch_request_sender,
                    &ScanRange::from_parts(
                        BlockHeight::from_u32(FIRST_SCANNED_BLOCK)
                            ..BlockHeight::from_u32(SECOND_SCANNED_BLOCK + 1),
                        ScanPriority::ChainTip,
                    ),
                    BlockHeight::from_u32(SECOND_SCANNED_BLOCK),
                    BlockHeight::from_u32(HIGHEST_SCANNED),
                    None,
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                )
                .await
        }

        fn wallet(shard_trees: ShardTrees) -> MockWallet {
            MockWalletBuilder::new()
                .shard_trees(shard_trees)
                .create_mock_wallet()
        }

        /// A fetcher whose every request fails.
        fn failing_fetcher() -> mpsc::UnboundedSender<FetchRequest> {
            let (fetch_request_sender, fetch_request_receiver) = mpsc::unbounded_channel();
            drop(fetch_request_receiver);

            fetch_request_sender
        }

        /// Answers tree state requests with an orchard commitment tree of `ORCHARD_TREE_SIZE` note commitments and
        /// empty sapling and ironwood commitment trees, counting the requests.
        fn spawn_counting_fetcher() -> (mpsc::UnboundedSender<FetchRequest>, Arc<AtomicUsize>) {
            let mut orchard_tree = CommitmentTree::<
                MerkleHashOrchard,
                { orchard::NOTE_COMMITMENT_TREE_DEPTH as u8 },
            >::empty();
            for _ in 0..ORCHARD_TREE_SIZE {
                orchard_tree
                    .append(MerkleHashOrchard::empty_leaf())
                    .unwrap();
            }
            let mut orchard_tree_bytes = Vec::new();
            write_commitment_tree(&orchard_tree, &mut orchard_tree_bytes).unwrap();
            let orchard_tree = hex::encode(orchard_tree_bytes);

            let request_count = Arc::new(AtomicUsize::new(0));
            let counted_requests = request_count.clone();
            let fetch_request_sender = mocks::spawn_tree_state_fetcher(move |block_height| {
                counted_requests.fetch_add(1, atomic::Ordering::Release);
                protocol::TreeState {
                    orchard_tree: orchard_tree.clone(),
                    ..mocks::empty_trees(block_height)
                }
            });

            (fetch_request_sender, request_count)
        }

        /// The tree states of the sapling, orchard and ironwood checkpoints at `height`.
        fn checkpoint_tree_states(
            wallet: &mut MockWallet,
            height: u32,
        ) -> [Option<store::TreeState>; SHIELDED_POOLS] {
            let height = BlockHeight::from_u32(height);
            let shard_trees = wallet.get_shard_trees_mut().unwrap();
            [
                shard_trees.sapling.store().get_checkpoint(&height).unwrap(),
                shard_trees.orchard.store().get_checkpoint(&height).unwrap(),
                shard_trees
                    .ironwood
                    .store()
                    .get_checkpoint(&height)
                    .unwrap(),
            ]
            .map(|checkpoint| checkpoint.map(|checkpoint| checkpoint.tree_state()))
        }

        /// A load below the chain's rolling window places a checkpoint on its last block and on no other, in every
        /// pool. The block below holds no checkpoint, so each pool fetches the tree state once, and a session
        /// stopped after the load anchors a spend there.
        #[tokio::test]
        async fn a_load_below_the_window_checkpoints_its_last_block_in_every_pool() {
            let mut wallet = wallet(ShardTrees::new());
            let (fetch_request_sender, request_count) = spawn_counting_fetcher();
            wallet
                .update_shard_trees(
                    &NETWORK,
                    fetch_request_sender,
                    &ScanRange::from_parts(
                        BlockHeight::from_u32(FIRST_SCANNED_BLOCK)
                            ..BlockHeight::from_u32(SECOND_SCANNED_BLOCK + 1),
                        ScanPriority::Historic,
                    ),
                    BlockHeight::from_u32(CHAIN_HEIGHT_ABOVE_THE_WINDOW),
                    BlockHeight::from_u32(HIGHEST_SCANNED),
                    None,
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                )
                .await
                .unwrap();
            assert_eq!(
                checkpoint_tree_states(&mut wallet, FIRST_SCANNED_BLOCK),
                [None, None, None]
            );
            assert_eq!(
                checkpoint_tree_states(&mut wallet, SECOND_SCANNED_BLOCK),
                [
                    Some(store::TreeState::Empty),
                    Some(store::TreeState::AtPosition(Position::from(
                        ORCHARD_TREE_SIZE - 1,
                    ))),
                    Some(store::TreeState::Empty),
                ]
            );
            assert_eq!(
                request_count.load(atomic::Ordering::Acquire),
                SHIELDED_POOLS
            );
        }

        /// Every shard tree holds the checkpoint of the highest scanned block, so the checkpoints of the scanned
        /// blocks copy its tree state with no request to the server.
        #[tokio::test]
        async fn checkpoints_copy_the_block_below() {
            let mut shard_trees = ShardTrees::new();
            let highest_scanned_height = BlockHeight::from_u32(HIGHEST_SCANNED);
            shard_trees
                .sapling
                .append_checkpoint(highest_scanned_height)
                .unwrap();
            shard_trees
                .orchard
                .append(
                    MerkleHashOrchard::empty_leaf(),
                    Retention::Checkpoint {
                        id: highest_scanned_height,
                        marking: Marking::None,
                    },
                )
                .unwrap();
            shard_trees
                .ironwood
                .append_checkpoint(highest_scanned_height)
                .unwrap();
            let mut wallet = wallet(shard_trees);

            update_shard_trees(&mut wallet, failing_fetcher())
                .await
                .unwrap();

            let highest_scanned_tree_states = [
                Some(store::TreeState::Empty),
                Some(store::TreeState::AtPosition(Position::from(0))),
                Some(store::TreeState::Empty),
            ];
            assert_eq!(
                checkpoint_tree_states(&mut wallet, FIRST_SCANNED_BLOCK),
                highest_scanned_tree_states
            );
            assert_eq!(
                checkpoint_tree_states(&mut wallet, SECOND_SCANNED_BLOCK),
                highest_scanned_tree_states
            );
        }

        /// The shard trees are missing the checkpoint of the highest scanned block, so the tree state of the first
        /// scanned block is fetched for each pool. The checkpoint of the second scanned block copies it with no
        /// further request.
        #[tokio::test]
        async fn missing_checkpoint_below_is_fetched_once_for_each_pool() {
            let mut wallet = wallet(ShardTrees::new());
            let (fetch_request_sender, request_count) = spawn_counting_fetcher();

            update_shard_trees(&mut wallet, fetch_request_sender)
                .await
                .unwrap();

            let fetched_tree_states = [
                Some(store::TreeState::Empty),
                Some(store::TreeState::AtPosition(Position::from(
                    ORCHARD_TREE_SIZE - 1,
                ))),
                Some(store::TreeState::Empty),
            ];
            assert_eq!(
                checkpoint_tree_states(&mut wallet, FIRST_SCANNED_BLOCK),
                fetched_tree_states
            );
            assert_eq!(
                checkpoint_tree_states(&mut wallet, SECOND_SCANNED_BLOCK),
                fetched_tree_states
            );
            assert_eq!(
                request_count.load(atomic::Ordering::Acquire),
                SHIELDED_POOLS
            );
        }

        /// The sapling tree holds the checkpoint of the highest scanned block and the orchard tree is missing it.
        /// The request for the orchard tree state fails, so the sapling checkpoint that was determined before the
        /// request is left out of the sapling tree.
        #[tokio::test]
        async fn failed_request_leaves_the_shard_trees_as_they_were() {
            let mut shard_trees = ShardTrees::new();
            shard_trees
                .sapling
                .append_checkpoint(BlockHeight::from_u32(HIGHEST_SCANNED))
                .unwrap();
            let mut wallet = wallet(shard_trees);

            let result = update_shard_trees(&mut wallet, failing_fetcher()).await;

            assert!(result.is_err());
            assert_eq!(
                checkpoint_tree_states(&mut wallet, FIRST_SCANNED_BLOCK),
                [None; SHIELDED_POOLS]
            );
        }
    }

    /// Scan results are added to the wallet together, once every server request the update depends on is answered.
    mod scan_results_wallet_update {
        use crate::engine::{ScanTargetOps, WalletBlockOps, WalletBlockParts};
        use std::collections::{BTreeMap, BTreeSet, HashMap};

        use crate::protocol;
        use incrementalmerkletree::{Hashable as _, Marking, Position, Retention};
        use orchard::tree::MerkleHashOrchard;
        use shardtree::store::ShardStore as _;
        use tokio::sync::mpsc;
        use zcash_primitives::{block::BlockHash, transaction::TxId};
        use zcash_protocol::consensus::BlockHeight;
        use zl_common::status::ConfirmationStatus;

        use super::spend_reset_lifecycle::{
            FUNDING_HEIGHT, FUNDING_TXID, NOTE_NULLIFIER, SPEND_HEIGHT, funding_transaction,
            spending_key,
        };
        use crate::{
            client::FetchRequest,
            config::PerformanceLevel,
            error::SyncError,
            mocks::{self, MockWallet, MockWalletBuilder, MockWalletError},
            scan::{
                ScanResults,
                task::{ScanLoad, TaskId},
            },
            sync::{ProcessedScanResults, ScanPriority, ScanRange, process_scan_results},
            wallet::{
                NullifierMap, OutputId, OutputInterface as _, ScanTarget, SyncState,
                TransactionRecord, TreeBounds, WalletBlock,
                traits::{
                    SyncBlocks, SyncNullifiers, SyncOutPoints, SyncShardTrees, SyncTransactions,
                    SyncWallet,
                },
            },
            witness,
        };

        use super::NETWORK;
        const BIRTHDAY: u32 = 1;
        /// A transaction of the wallet that the scan of the block at `SPEND_HEIGHT` found by trial decryption.
        const SCANNED_TXID: TxId = TxId::from_bytes([3; 32]);

        /// The transaction that spends the wallet's note with no change, under the txid the server returns it with.
        fn spending_transaction() -> TransactionRecord {
            let status = ConfirmationStatus::Confirmed(SPEND_HEIGHT);
            let txid = TransactionRecord::new_for_test(TxId::from_bytes([0; 32]), status)
                .transaction()
                .txid();
            TransactionRecord::new_for_test(txid, status)
        }

        /// Answers tree state requests with empty note commitment trees, and transaction requests with
        /// `spending_transaction` mined at `SPEND_HEIGHT`. With no spending transaction, transaction requests fail.
        fn spawn_fetcher(
            spending_transaction: Option<&TransactionRecord>,
        ) -> mpsc::UnboundedSender<FetchRequest> {
            let spending_transaction_data = spending_transaction.map(|spending_transaction| {
                let mut data = Vec::new();
                spending_transaction.transaction().write(&mut data).unwrap();
                data
            });
            let reply_when_a_spend_exists = move |_txid: TxId| {
                spending_transaction_data.as_ref().map(|data| {
                    Ok(protocol::RawTransaction {
                        data: data.clone(),
                        height: u64::from(SPEND_HEIGHT),
                    })
                })
            };
            mocks::spawn_tree_state_and_transaction_fetcher(
                mocks::empty_trees,
                reply_when_a_spend_exists,
            )
        }

        /// The block at `SPEND_HEIGHT`, which holds the first orchard note commitment of the chain.
        fn block_at_spend_height() -> WalletBlock {
            WalletBlock::from_parts(WalletBlockParts {
                block_height: SPEND_HEIGHT,
                block_hash: BlockHash([0; 32]),
                prev_hash: BlockHash([0; 32]),
                time: 0,
                txids: Vec::new(),
                tree_bounds: TreeBounds {
                    sapling_initial_tree_size: 0,
                    sapling_final_tree_size: 0,
                    orchard_initial_tree_size: 0,
                    orchard_final_tree_size: 1,
                    ironwood_initial_tree_size: 0,
                    ironwood_final_tree_size: 0,
                },
            })
        }

        /// The scan ranges of a wallet scanned up to `SPEND_HEIGHT`, with the block at `SPEND_HEIGHT` in the given
        /// priority.
        fn scan_ranges(spend_height_priority: ScanPriority) -> Vec<ScanRange> {
            vec![
                ScanRange::from_parts(
                    BlockHeight::from_u32(BIRTHDAY)..SPEND_HEIGHT,
                    ScanPriority::Scanned,
                ),
                ScanRange::from_parts(SPEND_HEIGHT..SPEND_HEIGHT + 1, spend_height_priority),
            ]
        }

        /// The scan ranges once the block at `SPEND_HEIGHT` is scanned.
        fn scanned_scan_ranges() -> Vec<ScanRange> {
            vec![ScanRange::from_parts(
                BlockHeight::from_u32(BIRTHDAY)..SPEND_HEIGHT + 1,
                ScanPriority::Scanned,
            )]
        }

        /// A wallet holding one unspent sapling note, with the block at `SPEND_HEIGHT` in the given priority.
        fn wallet_builder(spend_height_priority: ScanPriority) -> MockWalletBuilder {
            MockWalletBuilder::new()
                .birthday(BlockHeight::from_u32(BIRTHDAY))
                .sync_state(SyncState::new_for_test(scan_ranges(spend_height_priority)))
                .wallet_transactions(HashMap::from([(FUNDING_TXID, funding_transaction(None))]))
        }

        /// The block at `FUNDING_HEIGHT`, which adds no note commitments.
        fn block_at_funding_height() -> WalletBlock {
            WalletBlock::from_parts(WalletBlockParts {
                block_height: FUNDING_HEIGHT,
                block_hash: BlockHash([0; 32]),
                prev_hash: BlockHash([0; 32]),
                time: 0,
                txids: Vec::new(),
                tree_bounds: TreeBounds {
                    sapling_initial_tree_size: 0,
                    sapling_final_tree_size: 0,
                    orchard_initial_tree_size: 0,
                    orchard_final_tree_size: 0,
                    ironwood_initial_tree_size: 0,
                    ironwood_final_tree_size: 0,
                },
            })
        }

        /// The scan ranges of a wallet scanned up to `SPEND_HEIGHT` except for the block at `FUNDING_HEIGHT`, which
        /// is in the given priority.
        fn funding_scan_ranges(funding_height_priority: ScanPriority) -> Vec<ScanRange> {
            vec![
                ScanRange::from_parts(
                    BlockHeight::from_u32(BIRTHDAY)..FUNDING_HEIGHT,
                    ScanPriority::Scanned,
                ),
                ScanRange::from_parts(FUNDING_HEIGHT..FUNDING_HEIGHT + 1, funding_height_priority),
                ScanRange::from_parts(FUNDING_HEIGHT + 1..SPEND_HEIGHT + 1, ScanPriority::Scanned),
            ]
        }

        /// A wallet that scanned the block at `SPEND_HEIGHT` before the block at `FUNDING_HEIGHT`, so it holds the
        /// nullifier of a note it has not yet received, as mapped from the block at `SPEND_HEIGHT`, where
        /// `spending_txid` spends the note.
        fn wallet_with_mapped_spend(spending_txid: TxId) -> MockWallet {
            MockWalletBuilder::new()
                .birthday(BlockHeight::from_u32(BIRTHDAY))
                .sync_state(SyncState::new_for_test(funding_scan_ranges(
                    ScanPriority::Scanning,
                )))
                .nullifier_map(mapped_spend(spending_txid))
                .wallet_blocks(BTreeMap::from([(SPEND_HEIGHT, block_at_spend_height())]))
                .create_mock_wallet()
        }

        /// The scan results of the block at `FUNDING_HEIGHT`, which holds the transaction funding the wallet's
        /// note and nothing else.
        fn funding_scan_results() -> ScanResults {
            ScanResults {
                nullifiers: NullifierMap::new(),
                outpoints: BTreeMap::new(),
                scanned_blocks: BTreeMap::from([(FUNDING_HEIGHT, block_at_funding_height())]),
                dropped_scan_targets: BTreeSet::new(),
                wallet_transactions: HashMap::from([(FUNDING_TXID, funding_transaction(None))]),
                sapling_located_trees: Vec::new(),
                orchard_located_trees: Vec::new(),
                ironwood_located_trees: Vec::new(),
                new_transparent_inuse_addresses: HashMap::new(),
                new_transparent_gap_addresses: HashMap::new(),
            }
        }

        /// The nullifier of the wallet's note as mapped from the block at `SPEND_HEIGHT`, where `spending_txid`
        /// spends the note.
        fn mapped_spend(spending_txid: TxId) -> NullifierMap {
            let mut nullifiers = NullifierMap::new();
            nullifiers.sapling.insert(
                NOTE_NULLIFIER,
                ScanTarget::internal(SPEND_HEIGHT, spending_txid),
            );

            nullifiers
        }

        /// The scan results of the block at `SPEND_HEIGHT`. The block holds a transaction of the wallet, one
        /// orchard note commitment, a transparent input and the spend of the wallet's note by `spending_txid`,
        /// which paid no change and so is missing from the scanned transactions.
        fn scan_results(spending_txid: TxId) -> ScanResults {
            const LOCATED_TREE_SIZE: usize = 1;
            ScanResults {
                nullifiers: mapped_spend(spending_txid),
                outpoints: BTreeMap::from([(
                    OutputId::new(SCANNED_TXID, 0),
                    ScanTarget::internal(SPEND_HEIGHT, spending_txid),
                )]),
                scanned_blocks: BTreeMap::from([(SPEND_HEIGHT, block_at_spend_height())]),
                dropped_scan_targets: BTreeSet::new(),
                wallet_transactions: HashMap::from([(
                    SCANNED_TXID,
                    TransactionRecord::new_for_test(
                        SCANNED_TXID,
                        ConfirmationStatus::Confirmed(SPEND_HEIGHT),
                    ),
                )]),
                sapling_located_trees: Vec::new(),
                orchard_located_trees: witness::build_located_trees(
                    Position::from(0),
                    vec![(
                        MerkleHashOrchard::empty_leaf(),
                        Retention::Checkpoint {
                            id: SPEND_HEIGHT,
                            marking: Marking::None,
                        },
                    )],
                    LOCATED_TREE_SIZE,
                ),
                ironwood_located_trees: Vec::new(),
                new_transparent_inuse_addresses: HashMap::new(),
                new_transparent_gap_addresses: HashMap::new(),
            }
        }

        /// Processes the scan results of the block at `SPEND_HEIGHT`, selected for scanning with
        /// `selected_priority`.
        async fn process(
            wallet: &mut MockWallet,
            fetch_request_sender: mpsc::UnboundedSender<FetchRequest>,
            selected_priority: ScanPriority,
            scan_results: ScanResults,
        ) -> Result<ProcessedScanResults, SyncError<MockWalletError>> {
            process_block(
                wallet,
                fetch_request_sender,
                SPEND_HEIGHT,
                selected_priority,
                scan_results,
            )
            .await
        }

        /// Processes the scan results of the block at `block_height`, selected for scanning with
        /// `selected_priority`, for the wallet's only account.
        async fn process_block(
            wallet: &mut MockWallet,
            fetch_request_sender: mpsc::UnboundedSender<FetchRequest>,
            block_height: BlockHeight,
            selected_priority: ScanPriority,
            scan_results: ScanResults,
        ) -> Result<ProcessedScanResults, SyncError<MockWalletError>> {
            let ufvks = HashMap::from([(
                zip32::AccountId::ZERO,
                spending_key().to_unified_full_viewing_key(),
            )]);
            let task_id = TaskId::first();
            let scan_range =
                ScanRange::from_parts(block_height..block_height + 1, selected_priority);
            let in_flight_tasks = BTreeMap::from([(task_id, scan_range.clone())]);

            process_scan_results(
                &NETWORK,
                wallet,
                fetch_request_sender,
                &ufvks,
                ScanLoad {
                    task_id,
                    chain_height: scan_range.block_range().end - 1,
                    highest_scanned_height: scan_range.block_range().start - 1,
                    scan_range,
                },
                &in_flight_tasks,
                Ok(scan_results),
                block_height,
                PerformanceLevel::High,
                &mut false,
            )
            .await
        }

        fn note_spending_txid(wallet: &MockWallet) -> Option<TxId> {
            wallet.get_wallet_transactions().unwrap()[&FUNDING_TXID].sapling_notes()[0]
                .spending_transaction()
        }

        fn orchard_tree_size(wallet: &mut MockWallet) -> Option<Position> {
            wallet
                .get_shard_trees_mut()
                .unwrap()
                .orchard
                .max_leaf_position(None)
                .unwrap()
        }

        /// The scan of the block at `SPEND_HEIGHT` maps the nullifier of the wallet's note, which a transaction with
        /// no change spent. Every part of the scan results is added to the wallet: the scanned transaction, the
        /// note commitment with a checkpoint in each shard tree, the spend with its fetched spending transaction,
        /// the block and the scanned scan range.
        #[tokio::test]
        async fn scan_results_are_added_to_the_wallet() {
            let spending_transaction = spending_transaction();
            let spending_txid = spending_transaction.txid();
            let mut wallet = wallet_builder(ScanPriority::Scanning).create_mock_wallet();

            let result = process(
                &mut wallet,
                spawn_fetcher(Some(&spending_transaction)),
                ScanPriority::ChainTip,
                scan_results(spending_txid),
            )
            .await;

            assert!(result.is_ok());
            assert_eq!(note_spending_txid(&wallet), Some(spending_txid));
            let wallet_transactions = wallet.get_wallet_transactions().unwrap();
            assert!(wallet_transactions.contains_key(&SCANNED_TXID));
            assert_eq!(
                wallet_transactions[&spending_txid].status(),
                ConfirmationStatus::Confirmed(SPEND_HEIGHT)
            );
            assert_eq!(orchard_tree_size(&mut wallet), Some(Position::from(0)));
            let shard_trees = wallet.get_shard_trees_mut().unwrap();
            let sapling_checkpoint = shard_trees
                .sapling
                .store()
                .get_checkpoint(&SPEND_HEIGHT)
                .unwrap();
            let orchard_checkpoint = shard_trees
                .orchard
                .store()
                .get_checkpoint(&SPEND_HEIGHT)
                .unwrap();
            let ironwood_checkpoint = shard_trees
                .ironwood
                .store()
                .get_checkpoint(&SPEND_HEIGHT)
                .unwrap();
            assert!(
                sapling_checkpoint.is_some()
                    && orchard_checkpoint.is_some()
                    && ironwood_checkpoint.is_some(),
                "every shard tree must hold a checkpoint at the scanned block"
            );
            assert!(wallet.get_wallet_block(SPEND_HEIGHT).is_ok());
            assert_eq!(
                wallet.get_sync_state().unwrap().scan_ranges(),
                scanned_scan_ranges()
            );
            // the wallet is fully scanned, so the mapped nullifiers and outpoints are all removed.
            assert!(wallet.get_nullifiers().unwrap().sapling.is_empty());
            assert!(wallet.get_outpoints().unwrap().is_empty());
        }

        /// The request for the spending transaction fails, so the wallet is left as it was before the scan results
        /// were processed. The scan range is scanned again in the next sync session, where the spend is detected
        /// again.
        #[tokio::test]
        async fn failed_spending_transaction_request_leaves_the_wallet_as_it_was() {
            let mut wallet = wallet_builder(ScanPriority::Scanning).create_mock_wallet();

            let result = process(
                &mut wallet,
                spawn_fetcher(None),
                ScanPriority::ChainTip,
                scan_results(spending_transaction().txid()),
            )
            .await;

            assert!(result.is_err());
            assert!(wallet.get_nullifiers().unwrap().sapling.is_empty());
            assert!(wallet.get_outpoints().unwrap().is_empty());
            assert_eq!(orchard_tree_size(&mut wallet), None);
            assert!(wallet.get_wallet_block(SPEND_HEIGHT).is_err());
            assert_eq!(wallet.get_wallet_transactions().unwrap().len(), 1);
            assert_eq!(note_spending_txid(&wallet), None);
            assert_eq!(
                wallet.get_sync_state().unwrap().scan_ranges(),
                scan_ranges(ScanPriority::Scanning)
            );
        }

        /// The block at `SPEND_HEIGHT` was scanned with its nullifiers discarded, and the nullifiers were then
        /// fetched again. The spend they map is recorded on the wallet's note with its fetched spending
        /// transaction, and the scan range is scanned. The shard trees already hold the block and are left as they
        /// are.
        #[tokio::test]
        async fn refetched_nullifiers_record_the_spend() {
            let spending_transaction = spending_transaction();
            let spending_txid = spending_transaction.txid();
            let mut wallet = wallet_builder(ScanPriority::RefetchingNullifiers)
                .wallet_blocks(BTreeMap::from([(SPEND_HEIGHT, block_at_spend_height())]))
                .create_mock_wallet();
            let scan_results = ScanResults {
                nullifiers: mapped_spend(spending_txid),
                outpoints: BTreeMap::new(),
                scanned_blocks: BTreeMap::new(),
                wallet_transactions: HashMap::new(),
                dropped_scan_targets: BTreeSet::new(),
                sapling_located_trees: Vec::new(),
                orchard_located_trees: Vec::new(),
                ironwood_located_trees: Vec::new(),
                new_transparent_inuse_addresses: HashMap::new(),
                new_transparent_gap_addresses: HashMap::new(),
            };

            let result = process(
                &mut wallet,
                spawn_fetcher(Some(&spending_transaction)),
                ScanPriority::ScannedWithoutMapping,
                scan_results,
            )
            .await;

            assert!(result.is_ok());
            assert_eq!(note_spending_txid(&wallet), Some(spending_txid));
            assert_eq!(
                wallet.get_wallet_transactions().unwrap()[&spending_txid].status(),
                ConfirmationStatus::Confirmed(SPEND_HEIGHT)
            );
            assert_eq!(orchard_tree_size(&mut wallet), None);
            assert_eq!(
                wallet.get_sync_state().unwrap().scan_ranges(),
                scanned_scan_ranges()
            );
        }

        /// The request for the spending transaction fails while the re-fetched nullifiers are processed, so the
        /// wallet is left as it was and the nullifiers are fetched again in the next sync session.
        #[tokio::test]
        async fn failed_request_for_refetched_nullifiers_leaves_the_wallet_as_it_was() {
            let mut wallet = wallet_builder(ScanPriority::RefetchingNullifiers)
                .wallet_blocks(BTreeMap::from([(SPEND_HEIGHT, block_at_spend_height())]))
                .create_mock_wallet();
            let scan_results = ScanResults {
                nullifiers: mapped_spend(spending_transaction().txid()),
                outpoints: BTreeMap::new(),
                scanned_blocks: BTreeMap::new(),
                wallet_transactions: HashMap::new(),
                dropped_scan_targets: BTreeSet::new(),
                sapling_located_trees: Vec::new(),
                orchard_located_trees: Vec::new(),
                ironwood_located_trees: Vec::new(),
                new_transparent_inuse_addresses: HashMap::new(),
                new_transparent_gap_addresses: HashMap::new(),
            };

            let result = process(
                &mut wallet,
                spawn_fetcher(None),
                ScanPriority::ScannedWithoutMapping,
                scan_results,
            )
            .await;

            assert!(result.is_err());
            assert_eq!(wallet.get_wallet_transactions().unwrap().len(), 1);
            assert_eq!(note_spending_txid(&wallet), None);
            assert_eq!(
                wallet.get_sync_state().unwrap().scan_ranges(),
                scan_ranges(ScanPriority::RefetchingNullifiers)
            );
        }

        /// The block at `SPEND_HEIGHT` was scanned before the block at `FUNDING_HEIGHT`, so the wallet's nullifier
        /// map holds the spend of a note the wallet has not yet received. Scanning the funding block adds the note
        /// and locates its spend in the wallet's map. The spend is recorded on the note with its fetched spending
        /// transaction, and the wallet is fully scanned, so the cleanup drops the spend from the map.
        #[tokio::test]
        async fn mapped_spend_is_recorded_when_the_funding_block_is_scanned() {
            let spending_transaction = spending_transaction();
            let spending_txid = spending_transaction.txid();
            let mut wallet = wallet_with_mapped_spend(spending_txid);

            let result = process_block(
                &mut wallet,
                spawn_fetcher(Some(&spending_transaction)),
                FUNDING_HEIGHT,
                ScanPriority::Historic,
                funding_scan_results(),
            )
            .await;

            assert!(result.is_ok());
            assert_eq!(note_spending_txid(&wallet), Some(spending_txid));
            assert_eq!(
                wallet.get_wallet_transactions().unwrap()[&spending_txid].status(),
                ConfirmationStatus::Confirmed(SPEND_HEIGHT)
            );
            assert!(wallet.get_wallet_block(FUNDING_HEIGHT).is_ok());
            assert_eq!(
                wallet.get_sync_state().unwrap().scan_ranges(),
                scanned_scan_ranges()
            );
            assert!(wallet.get_nullifiers().unwrap().sapling.is_empty());
        }

        /// The shielded counterpart of `transparent_spend_without_change::failed_fetch_keeps_the_mapped_spend`.
        ///
        /// The wallet's nullifier map holds the spend of the note the funding block adds, and the request for the
        /// spending transaction fails. The spend must stay in the wallet's map with the note not yet received, so
        /// the next sync session scans the funding block and locates the spend again. Spend detection used to
        /// remove the spend from the map before the request was made, and the note was then left unspent for good.
        #[tokio::test]
        async fn failed_request_keeps_the_mapped_spend() {
            let spending_txid = spending_transaction().txid();
            let mut wallet = wallet_with_mapped_spend(spending_txid);

            let result = process_block(
                &mut wallet,
                spawn_fetcher(None),
                FUNDING_HEIGHT,
                ScanPriority::Historic,
                funding_scan_results(),
            )
            .await;

            assert!(result.is_err());
            assert_eq!(
                wallet
                    .get_nullifiers()
                    .unwrap()
                    .sapling
                    .get(&NOTE_NULLIFIER)
                    .and_then(ScanTarget::txid),
                Some(spending_txid),
                "the spend must stay mapped until it is recorded on the note"
            );
            assert!(wallet.get_wallet_transactions().unwrap().is_empty());
            assert!(wallet.get_wallet_block(FUNDING_HEIGHT).is_err());
            assert_eq!(
                wallet.get_sync_state().unwrap().scan_ranges(),
                funding_scan_ranges(ScanPriority::Scanning)
            );
        }
    }

    /// A scan fails the continuity check when the first block of its scan range does not follow the block below it.
    mod hash_discontinuity {
        use crate::engine::{WalletBlockOps, WalletBlockParts};
        use std::collections::{BTreeMap, HashMap};

        use zcash_primitives::block::BlockHash;
        use zcash_protocol::consensus::BlockHeight;

        use crate::{
            config::PerformanceLevel,
            error::{ContinuityError, ScanError, SyncError},
            mocks::{self, MockWallet, MockWalletBuilder, MockWalletError},
            scan::task::{ScanLoad, TaskId},
            sync::{ProcessedScanResults, ScanPriority, ScanRange, process_scan_results},
            wallet::{SyncState, TreeBounds, WalletBlock, traits::SyncWallet as _},
        };

        use super::NETWORK;
        const BIRTHDAY: u32 = 1;
        /// The first block of the scan range that fails the continuity check.
        const SCAN_RANGE_START: u32 = 21;
        const SCAN_RANGE_END: u32 = 41;
        const VERIFY_BLOCK_RANGE_SIZE: u32 = zl_common::engine::VERIFY_BLOCK_RANGE_SIZE;

        fn scan_range(start: u32, end: u32, priority: ScanPriority) -> ScanRange {
            ScanRange::from_parts(
                BlockHeight::from_u32(start)..BlockHeight::from_u32(end),
                priority,
            )
        }

        fn block(height: u32) -> (BlockHeight, WalletBlock) {
            (
                BlockHeight::from_u32(height),
                WalletBlock::from_parts(WalletBlockParts {
                    block_height: BlockHeight::from_u32(height),
                    block_hash: BlockHash([0; 32]),
                    prev_hash: BlockHash([0; 32]),
                    time: 0,
                    txids: Vec::new(),
                    tree_bounds: TreeBounds {
                        sapling_initial_tree_size: 0,
                        sapling_final_tree_size: 0,
                        orchard_initial_tree_size: 0,
                        orchard_final_tree_size: 0,
                        ironwood_initial_tree_size: 0,
                        ironwood_final_tree_size: 0,
                    },
                }),
            )
        }

        fn wallet(scan_ranges: Vec<ScanRange>, blocks: Vec<u32>) -> MockWallet {
            MockWalletBuilder::new()
                .birthday(BlockHeight::from_u32(BIRTHDAY))
                .sync_state(SyncState::new_for_test(scan_ranges))
                .wallet_blocks(blocks.into_iter().map(block).collect::<BTreeMap<_, _>>())
                .create_mock_wallet()
        }

        /// Processes the failed scan of `scan_range`, with the continuity check failing at `height`.
        async fn process_hash_discontinuity(
            wallet: &mut MockWallet,
            scan_range: ScanRange,
            height: u32,
            previous_chain_height: BlockHeight,
        ) -> Result<ProcessedScanResults, SyncError<MockWalletError>> {
            let task_id = TaskId::first();
            let in_flight_tasks = BTreeMap::from([(task_id, scan_range.clone())]);

            process_scan_results(
                &NETWORK,
                wallet,
                mocks::spawn_tree_state_fetcher(mocks::empty_trees),
                &HashMap::new(),
                ScanLoad {
                    task_id,
                    chain_height: scan_range.block_range().end - 1,
                    highest_scanned_height: scan_range.block_range().start - 1,
                    scan_range,
                },
                &in_flight_tasks,
                Err(ScanError::ContinuityError(
                    ContinuityError::HashDiscontinuity {
                        height: BlockHeight::from_u32(height),
                        prev_hash: BlockHash([1; 32]),
                        previous_block_hash: BlockHash([2; 32]),
                    },
                )),
                previous_chain_height,
                PerformanceLevel::High,
                &mut false,
            )
            .await
        }

        /// A scan range selected with a priority other than `Verify` is set back to that priority with its first
        /// blocks set to `Verify`, and the height to detect a re-org from is returned for the scanner to verify them.
        #[tokio::test]
        async fn first_blocks_of_a_scan_range_are_verified_again() {
            let mut wallet = wallet(
                vec![
                    scan_range(BIRTHDAY, SCAN_RANGE_START, ScanPriority::Scanned),
                    scan_range(SCAN_RANGE_START, SCAN_RANGE_END, ScanPriority::Scanning),
                ],
                Vec::new(),
            );

            let processed = process_hash_discontinuity(
                &mut wallet,
                scan_range(SCAN_RANGE_START, SCAN_RANGE_END, ScanPriority::ChainTip),
                SCAN_RANGE_START,
                BlockHeight::from_u32(SCAN_RANGE_END - 1),
            )
            .await
            .unwrap();

            assert_eq!(
                processed.reorg_detection_start_height,
                Some(BlockHeight::from_u32(SCAN_RANGE_START))
            );
            assert_eq!(
                wallet.get_sync_state().unwrap().scan_ranges(),
                [
                    scan_range(BIRTHDAY, SCAN_RANGE_START, ScanPriority::Scanned),
                    scan_range(
                        SCAN_RANGE_START,
                        SCAN_RANGE_START + VERIFY_BLOCK_RANGE_SIZE,
                        ScanPriority::Verify
                    ),
                    scan_range(
                        SCAN_RANGE_START + VERIFY_BLOCK_RANGE_SIZE,
                        SCAN_RANGE_END,
                        ScanPriority::ChainTip
                    ),
                ]
            );
        }

        /// A hash discontinuity above the first block of the scan range is between blocks the server served together,
        /// or with a scanned block above the scan range. It ends the sync session.
        #[tokio::test]
        async fn hash_discontinuity_above_the_first_block_is_an_error() {
            let scan_ranges = vec![
                scan_range(BIRTHDAY, SCAN_RANGE_START, ScanPriority::Scanned),
                scan_range(SCAN_RANGE_START, SCAN_RANGE_END, ScanPriority::Scanning),
            ];
            let mut wallet = wallet(scan_ranges.clone(), Vec::new());

            let result = process_hash_discontinuity(
                &mut wallet,
                scan_range(SCAN_RANGE_START, SCAN_RANGE_END, ScanPriority::ChainTip),
                SCAN_RANGE_START + 1,
                BlockHeight::from_u32(SCAN_RANGE_END - 1),
            )
            .await;

            assert!(matches!(
                result,
                Err(SyncError::ScanError(ScanError::ContinuityError(
                    ContinuityError::HashDiscontinuity { .. }
                )))
            ));
            assert_eq!(wallet.get_sync_state().unwrap().scan_ranges(), scan_ranges);
        }

        /// A re-org detected by a `Verify` scan range truncates the wallet to below the extended verification range,
        /// which removes the wallet data of every block above it. A scanned range above the verification range is
        /// reopened to be scanned again.
        #[tokio::test]
        async fn reorg_reopens_scanned_ranges_above_the_verification_range() {
            const VERIFY_END: u32 = SCAN_RANGE_START + VERIFY_BLOCK_RANGE_SIZE;
            const TRUNCATE_HEIGHT: u32 = SCAN_RANGE_START - VERIFY_BLOCK_RANGE_SIZE - 1;

            let mut wallet = wallet(
                vec![
                    scan_range(BIRTHDAY, SCAN_RANGE_START, ScanPriority::Scanned),
                    scan_range(SCAN_RANGE_START, VERIFY_END, ScanPriority::Scanning),
                    scan_range(VERIFY_END, SCAN_RANGE_END, ScanPriority::Scanned),
                ],
                // the bounds of the range that is still scanned after truncation
                vec![BIRTHDAY, TRUNCATE_HEIGHT],
            );

            let processed = process_hash_discontinuity(
                &mut wallet,
                scan_range(SCAN_RANGE_START, VERIFY_END, ScanPriority::Verify),
                SCAN_RANGE_START,
                BlockHeight::from_u32(SCAN_RANGE_END - 1),
            )
            .await
            .unwrap();

            assert_eq!(processed.reorg_detection_start_height, None);
            assert_eq!(
                wallet.get_sync_state().unwrap().scan_ranges(),
                [
                    scan_range(BIRTHDAY, TRUNCATE_HEIGHT + 1, ScanPriority::Scanned),
                    scan_range(TRUNCATE_HEIGHT + 1, VERIFY_END, ScanPriority::Verify),
                    scan_range(VERIFY_END, SCAN_RANGE_END, ScanPriority::Historic),
                ]
            );
        }

        /// A discontinuity more than the re-org allowance below the chain height the wallet's state was formed
        /// against is on a different chain: the block is final on the wallet's chain, so the wallet is cleared
        /// and the chain error returned, with no truncation attempted. A wallet stopped between the loads of a
        /// task meets this when the next session's server disagrees below where it stopped.
        #[tokio::test]
        async fn a_discontinuity_below_the_allowance_of_the_previous_chain_height_is_the_chain_error()
         {
            const PREVIOUS_CHAIN_HEIGHT: u32 =
                SCAN_RANGE_START + crate::sync::MAX_REORG_ALLOWANCE + VERIFY_BLOCK_RANGE_SIZE;
            let mut wallet = wallet(
                vec![
                    scan_range(BIRTHDAY, SCAN_RANGE_START, ScanPriority::Scanned),
                    scan_range(
                        SCAN_RANGE_START,
                        PREVIOUS_CHAIN_HEIGHT + 1,
                        ScanPriority::Scanning,
                    ),
                ],
                vec![BIRTHDAY, SCAN_RANGE_START - 1],
            );

            let result = process_hash_discontinuity(
                &mut wallet,
                scan_range(SCAN_RANGE_START, SCAN_RANGE_END, ScanPriority::Verify),
                SCAN_RANGE_START,
                BlockHeight::from_u32(PREVIOUS_CHAIN_HEIGHT),
            )
            .await;

            assert!(matches!(
                result,
                Err(SyncError::ServerError(
                    crate::error::ServerError::ChainVerificationError
                ))
            ));
            assert!(
                wallet.get_sync_state().unwrap().scan_ranges().is_empty(),
                "the wallet is cleared"
            );
        }
    }

    mod subtree_root_fetch {
        use std::ops::Range;

        use orchard::tree::MerkleHashOrchard;
        use zcash_protocol::consensus::BlockHeight;

        use crate::mocks::orchard_tree_scanned_past_the_fetched_roots;
        use crate::protocol;
        use crate::sync::subtree_root_fetch_index;
        use crate::wallet::ShardTrees;
        use crate::witness;

        fn shard_ranges(count: u32) -> Vec<Range<BlockHeight>> {
            (0..count)
                .map(|index| {
                    let start = if index == 0 { 1 } else { index * 100 };
                    BlockHeight::from_u32(start)..BlockHeight::from_u32((index + 1) * 100 + 1)
                })
                .collect()
        }

        // Scanning carried the tree into shard 4 while the ranges record three roots. The tree would resume
        // from index 5 and never fetch root 3, so the fetch resumes from the newest recorded root instead.
        #[test]
        fn resumes_from_the_newest_recorded_root_when_scanning_carried_the_tree_ahead() {
            let shard_trees = orchard_tree_scanned_past_the_fetched_roots();
            assert_eq!(witness::subtree_fetch_start_index(&shard_trees.orchard), 5);

            assert_eq!(
                subtree_root_fetch_index(&shard_trees.orchard, &shard_ranges(3)),
                2
            );
        }

        // A rollback dropped the tree's bare roots while the ranges still record them, so the fetch resumes
        // from the tree's newest, still bare, root.
        #[test]
        fn resumes_from_the_tree_when_a_rollback_dropped_its_bare_roots() {
            let mut shard_trees = ShardTrees::new();
            let bare_root = protocol::SubtreeRoot {
                root_hash: <MerkleHashOrchard as incrementalmerkletree::Hashable>::empty_root(
                    incrementalmerkletree::Level::from(witness::SHARD_HEIGHT),
                )
                .to_bytes()
                .to_vec(),
                ..Default::default()
            };
            witness::add_subtree_roots(0, vec![bare_root; 2], &mut shard_trees.orchard).unwrap();

            assert_eq!(
                subtree_root_fetch_index(&shard_trees.orchard, &shard_ranges(3)),
                1
            );
        }

        #[test]
        fn a_fresh_or_cleared_pool_fetches_from_the_first_root() {
            let shard_trees = ShardTrees::new();

            assert_eq!(subtree_root_fetch_index(&shard_trees.orchard, &[]), 0);
        }
    }

    mod pool_rescan {
        use crate::engine::{ScanTargetOps, SyncStateOps, WalletBlockOps, WalletBlockParts};
        use std::collections::{BTreeMap, HashMap};

        use crate::protocol;
        use incrementalmerkletree::{Hashable as _, Marking, Position, Retention};
        use orchard::tree::MerkleHashOrchard;
        use tokio::sync::mpsc;
        use zcash_primitives::block::BlockHash;
        use zcash_primitives::transaction::TxId;
        use zcash_protocol::consensus::{self, BlockHeight, Parameters as _};
        use zcash_protocol::local_consensus::LocalNetwork;
        use zcash_protocol::{PoolType, ShieldedPool};
        use zl_common::status::ConfirmationStatus;

        use crate::client::FetchRequest;
        use crate::error::SyncError;
        use crate::mocks::{self, MockWalletBuilder, subtree_root};
        use crate::sync::{ScanPriority, ScanRange, state, truncate_to_pool_activation_height};
        use crate::wallet::{
            ScanTarget, ScanTargetOrigin, ShardTrees, SyncState, TransactionRecord, TreeBounds,
            WalletBlock,
            traits::{SyncShardTrees, SyncTransactions, SyncWallet},
        };

        /// NU6.3 activates at block 100, so a rescan can straddle the Ironwood boundary.
        const NETWORK: LocalNetwork = LocalNetwork {
            nu6_3: Some(BlockHeight::from_u32(100)),
            ..super::NETWORK
        };

        fn block(height: u32) -> WalletBlock {
            WalletBlock::from_parts(WalletBlockParts {
                block_height: BlockHeight::from_u32(height),
                block_hash: BlockHash([0; 32]),
                prev_hash: BlockHash([0; 32]),
                time: 0,
                txids: Vec::new(),
                tree_bounds: TreeBounds {
                    sapling_initial_tree_size: 0,
                    sapling_final_tree_size: 0,
                    orchard_initial_tree_size: 0,
                    orchard_final_tree_size: 0,
                    ironwood_initial_tree_size: 0,
                    ironwood_final_tree_size: 0,
                },
            })
        }

        /// Answers tree state requests with empty note commitment trees, omitting the ironwood tree state below the
        /// ironwood activation height.
        fn spawn_fetcher() -> mpsc::UnboundedSender<FetchRequest> {
            mocks::spawn_tree_state_fetcher(|block_height| {
                let ironwood_tree =
                    if NETWORK.is_nu_active(consensus::NetworkUpgrade::Nu6_3, block_height) {
                        mocks::EMPTY_TREE_HEX
                    } else {
                        mocks::OMITTED_TREE_HEX
                    };
                protocol::TreeState {
                    ironwood_tree: ironwood_tree.to_string(),
                    ..mocks::empty_trees(block_height)
                }
            })
        }

        /// A pool rescan clears the pool's shard tree, so the pool's shard ranges are cleared with it and both are
        /// rebuilt from the subtree roots fetched from index 0 in the next sync session, so the ranges keep mirroring
        /// the roots the tree holds. The shard trees and shard ranges of pools activated before the rescanned pool
        /// are kept, as their data below the rescanned pool's activation height is not rescanned.
        #[tokio::test]
        async fn rescan_clears_pool_shard_ranges() {
            let mut sync_state = SyncState::new_for_test(vec![ScanRange::from_parts(
                BlockHeight::from_u32(1)..BlockHeight::from_u32(301),
                ScanPriority::Scanned,
            )]);
            let orchard_shard_ranges = vec![BlockHeight::from_u32(1)..BlockHeight::from_u32(51)];
            sync_state
                .set_shard_ranges_for_test(ShieldedPool::Orchard, orchard_shard_ranges.clone());
            sync_state.set_shard_ranges_for_test(
                ShieldedPool::Ironwood,
                vec![
                    BlockHeight::from_u32(100)..BlockHeight::from_u32(251),
                    BlockHeight::from_u32(250)..BlockHeight::from_u32(281),
                ],
            );
            let mut shard_trees = ShardTrees::new();
            shard_trees
                .orchard
                .append(
                    MerkleHashOrchard::empty_leaf(),
                    Retention::Checkpoint {
                        id: BlockHeight::from_u32(50),
                        marking: Marking::Marked,
                    },
                )
                .unwrap();
            let mut wallet = MockWalletBuilder::new()
                .birthday(BlockHeight::from_u32(1))
                .sync_state(sync_state)
                .wallet_blocks(BTreeMap::from([(BlockHeight::from_u32(99), block(99))]))
                .shard_trees(shard_trees)
                .create_mock_wallet();

            let result = truncate_to_pool_activation_height(
                &NETWORK,
                spawn_fetcher(),
                &mut wallet,
                ShieldedPool::Ironwood,
                BlockHeight::from_u32(200),
                10,
                5,
            )
            .await;
            assert!(matches!(
                result,
                Ok(SyncError::PoolHistoryReopened {
                    pool: PoolType::Shielded(ShieldedPool::Ironwood),
                    ..
                })
            ));

            assert_eq!(
                wallet
                    .get_shard_trees_mut()
                    .unwrap()
                    .orchard
                    .max_leaf_position(None)
                    .unwrap(),
                Some(Position::from(0)),
                "orchard note commitments below the ironwood activation height must be kept"
            );

            let sync_state = wallet.get_sync_state_mut().unwrap();
            assert!(sync_state.ironwood_shard_ranges().is_empty());
            assert_eq!(sync_state.orchard_shard_ranges(), orchard_shard_ranges);

            // the subtree roots fetched from index 0 in the next sync session rebuild the shard ranges
            state::add_shard_ranges(
                &NETWORK,
                ShieldedPool::Ironwood,
                sync_state,
                0,
                &[subtree_root(150), subtree_root(250)],
            );
            assert_eq!(
                sync_state.ironwood_shard_ranges(),
                vec![
                    BlockHeight::from_u32(100)..BlockHeight::from_u32(151),
                    BlockHeight::from_u32(150)..BlockHeight::from_u32(251),
                ]
            );
        }

        /// The request for the frontier the cleared pool is rebuilt from fails. The wallet keeps the transactions,
        /// shard ranges and scan ranges of the pool's history, so the next sync session finds the same disagreement
        /// and rescans the pool.
        #[tokio::test]
        async fn failed_frontier_request_leaves_the_wallet_as_it_was() {
            const TRANSACTION_HEIGHT: u32 = 200;
            let txid = TxId::from_bytes([1; 32]);
            let scan_ranges = vec![ScanRange::from_parts(
                BlockHeight::from_u32(1)..BlockHeight::from_u32(301),
                ScanPriority::Scanned,
            )];
            let mut sync_state = SyncState::new_for_test(scan_ranges.clone());
            let ironwood_shard_ranges =
                vec![BlockHeight::from_u32(100)..BlockHeight::from_u32(251)];
            sync_state
                .set_shard_ranges_for_test(ShieldedPool::Ironwood, ironwood_shard_ranges.clone());
            let mut wallet = MockWalletBuilder::new()
                .birthday(BlockHeight::from_u32(1))
                .sync_state(sync_state)
                .wallet_transactions(HashMap::from([(
                    txid,
                    TransactionRecord::new_for_test(
                        txid,
                        ConfirmationStatus::Confirmed(BlockHeight::from_u32(TRANSACTION_HEIGHT)),
                    ),
                )]))
                .create_mock_wallet();
            let (fetch_request_sender, fetch_request_receiver) = mpsc::unbounded_channel();
            drop(fetch_request_receiver);

            let result = truncate_to_pool_activation_height(
                &NETWORK,
                fetch_request_sender,
                &mut wallet,
                ShieldedPool::Ironwood,
                BlockHeight::from_u32(TRANSACTION_HEIGHT),
                10,
                5,
            )
            .await;

            assert!(result.is_err());
            assert!(
                wallet
                    .get_wallet_transactions()
                    .unwrap()
                    .contains_key(&txid),
                "the transaction must be kept while its scan range is still recorded as scanned"
            );
            let sync_state = wallet.get_sync_state().unwrap();
            assert_eq!(sync_state.ironwood_shard_ranges(), ironwood_shard_ranges);
            assert_eq!(sync_state.scan_ranges(), scan_ranges);
        }

        /// The wallet's records of the pool are wrong, not the chain's, so the transactions the rescan targets
        /// were served and are targeted as the sync engine's own.
        #[tokio::test]
        async fn rescan_targets_the_wallets_transactions_as_the_sync_engines_own() {
            const TRANSACTION_HEIGHT: u32 = 200;
            let txid = TxId::from_bytes([1; 32]);
            let mut wallet = MockWalletBuilder::new()
                .birthday(BlockHeight::from_u32(1))
                .sync_state(SyncState::new_for_test(vec![ScanRange::from_parts(
                    BlockHeight::from_u32(1)..BlockHeight::from_u32(301),
                    ScanPriority::Scanned,
                )]))
                .wallet_blocks(BTreeMap::from([(BlockHeight::from_u32(99), block(99))]))
                .wallet_transactions(HashMap::from([(
                    txid,
                    TransactionRecord::new_for_test(
                        txid,
                        ConfirmationStatus::Confirmed(BlockHeight::from_u32(TRANSACTION_HEIGHT)),
                    ),
                )]))
                .create_mock_wallet();

            truncate_to_pool_activation_height(
                &NETWORK,
                spawn_fetcher(),
                &mut wallet,
                ShieldedPool::Ironwood,
                BlockHeight::from_u32(TRANSACTION_HEIGHT),
                10,
                5,
            )
            .await
            .unwrap();

            let targets = wallet
                .get_sync_state()
                .unwrap()
                .scan_targets()
                .iter()
                .copied()
                .collect::<Vec<_>>();
            assert_eq!(
                targets,
                [ScanTarget::internal(
                    BlockHeight::from_u32(TRANSACTION_HEIGHT),
                    txid
                )]
            );
            assert_eq!(targets[0].origin(), ScanTargetOrigin::Internal);
        }
    }

    /// The geometry of a scan range against a block range, which the engine asks at six sites.
    mod scan_range_geometry {
        use zcash_protocol::consensus::BlockHeight;

        use crate::sync::{ScanPriority, ScanRange};

        fn blocks(start: u32, end: u32) -> std::ops::Range<BlockHeight> {
            BlockHeight::from_u32(start)..BlockHeight::from_u32(end)
        }

        #[test]
        fn encloses_a_block_range_within_its_bounds() {
            let scan_range = ScanRange::from_parts(blocks(21, 41), ScanPriority::Scanning);

            assert!(scan_range.encloses(&blocks(21, 41)));
            assert!(scan_range.encloses(&blocks(21, 31)));
            assert!(scan_range.encloses(&blocks(31, 41)));
            assert!(!scan_range.encloses(&blocks(20, 31)));
            assert!(!scan_range.encloses(&blocks(31, 42)));
            assert!(!scan_range.encloses(&blocks(1, 21)));
        }

        #[test]
        fn overlaps_a_block_range_that_shares_a_block() {
            let scan_range = ScanRange::from_parts(blocks(21, 41), ScanPriority::Scanning);

            assert!(scan_range.overlaps(&blocks(31, 51)));
            assert!(scan_range.overlaps(&blocks(1, 22)));
            assert!(scan_range.overlaps(&blocks(1, 51)));
            assert!(!scan_range.overlaps(&blocks(41, 51)));
            assert!(!scan_range.overlaps(&blocks(1, 21)));
        }
    }

    /// The priority a selected scan range is held at while its task is in flight.
    mod in_flight_priority {
        use crate::sync::ScanPriority;

        #[test]
        fn refetching_nullifiers_for_scanned_without_mapping_and_scanning_for_every_other_selection()
         {
            assert_eq!(
                ScanPriority::ScannedWithoutMapping.in_flight(),
                ScanPriority::RefetchingNullifiers
            );
            for selected in [
                ScanPriority::Historic,
                ScanPriority::OpenAdjacent,
                ScanPriority::FoundNote,
                ScanPriority::ChainTip,
                ScanPriority::Verify,
            ] {
                assert_eq!(selected.in_flight(), ScanPriority::Scanning);
            }
        }
    }

    /// The empty result of a discarded or re-org-handled load.
    mod processed_scan_results {
        use crate::sync::ProcessedScanResults;

        #[test]
        fn default_carries_no_addresses() {
            let processed = ProcessedScanResults::default();

            assert!(processed.new_transparent_inuse_addresses.is_empty());
            assert!(processed.new_transparent_gap_addresses.is_empty());
        }
    }

    /// A session-start request is abandoned when shutdown is requested while it is pending.
    mod unless_shutdown {
        use std::time::Duration;

        use crate::sync::unless_shutdown;
        use crate::wallet::{SyncMode, SyncModeHandle};

        #[tokio::test]
        async fn a_request_that_completes_while_running_is_served() {
            let sync_mode = SyncModeHandle::new(SyncMode::Running);

            let outcome = unless_shutdown(&sync_mode, async { 7 }).await;

            assert_eq!(outcome, Some(7));
        }

        #[tokio::test]
        async fn a_pending_request_is_abandoned_when_shutdown_is_requested() {
            let sync_mode = SyncModeHandle::new(SyncMode::Running);
            let request = std::future::pending::<()>();
            let stop = async {
                tokio::time::sleep(Duration::from_millis(25)).await;
                sync_mode.set(SyncMode::Shutdown);
            };

            let (outcome, ()) = tokio::time::timeout(
                Duration::from_secs(5),
                futures::future::join(unless_shutdown(&sync_mode, request), stop),
            )
            .await
            .expect("the request is abandoned as shutdown is requested");

            assert_eq!(outcome, None);
        }

        #[tokio::test]
        async fn a_request_pending_under_pause_is_kept() {
            let sync_mode = SyncModeHandle::new(SyncMode::Paused);
            let request = async {
                tokio::time::sleep(Duration::from_millis(150)).await;
                "served"
            };

            let outcome = unless_shutdown(&sync_mode, request).await;

            assert_eq!(outcome, Some("served"));
        }

        /// A request made under a shutdown already requested is abandoned at once.
        #[tokio::test]
        async fn a_request_under_a_requested_shutdown_is_abandoned_at_once() {
            let sync_mode = SyncModeHandle::new(SyncMode::Shutdown);

            let outcome = unless_shutdown(&sync_mode, std::future::pending::<()>()).await;

            assert_eq!(outcome, None);
        }
    }

    mod write_when_not_paused {
        use std::time::Duration;

        use tokio::sync::RwLock;

        use crate::sync::{holds_wallet_writes, write_when_not_paused};
        use crate::wallet::{SyncMode, SyncModeHandle};

        const WALLET_BEFORE: u32 = 1;
        const WALLET_AFTER: u32 = 2;
        const WRITE_WAIT: Duration = Duration::from_secs(5);
        const PAUSE_OBSERVED: Duration = Duration::from_millis(500);
        const RESUME_DELAY: Duration = Duration::from_millis(100);

        #[test]
        fn only_a_pause_holds_wallet_writes() {
            assert!(holds_wallet_writes(SyncMode::Paused));
            assert!(!holds_wallet_writes(SyncMode::NotRunning));
            assert!(!holds_wallet_writes(SyncMode::Running));
            assert!(!holds_wallet_writes(SyncMode::Shutdown));
        }

        #[tokio::test]
        async fn a_running_engine_writes_at_once() {
            let wallet = RwLock::new(WALLET_BEFORE);
            let sync_mode = SyncModeHandle::new(SyncMode::Running);

            *write_when_not_paused(&wallet, &sync_mode).await = WALLET_AFTER;

            assert_eq!(*wallet.read().await, WALLET_AFTER);
        }

        #[tokio::test]
        async fn a_paused_engine_writes_nothing_and_leaves_the_lock_free() {
            let wallet = RwLock::new(WALLET_BEFORE);
            let sync_mode = SyncModeHandle::new(SyncMode::Paused);

            let write =
                tokio::time::timeout(PAUSE_OBSERVED, write_when_not_paused(&wallet, &sync_mode))
                    .await;

            assert!(write.is_err());
            assert_eq!(*wallet.read().await, WALLET_BEFORE);
        }

        #[tokio::test]
        async fn a_resumed_engine_writes() {
            let wallet = RwLock::new(WALLET_BEFORE);
            let sync_mode = SyncModeHandle::new(SyncMode::Paused);
            let resume = async {
                tokio::time::sleep(RESUME_DELAY).await;
                sync_mode.set(SyncMode::Running);
            };

            let (mut write, ()) = tokio::time::timeout(
                WRITE_WAIT,
                futures::future::join(write_when_not_paused(&wallet, &sync_mode), resume),
            )
            .await
            .expect("the resume notifies the waiting write, which then takes the free lock");
            *write = WALLET_AFTER;
            drop(write);

            assert_eq!(*wallet.read().await, WALLET_AFTER);
        }
    }
}
