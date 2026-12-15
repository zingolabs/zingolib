use std::collections::{BTreeMap, HashMap, VecDeque};
use std::num::NonZeroU32;
use std::ops::Range;
use std::time::{Duration, Instant};

use rand::rngs::StdRng;
use tokio::sync::mpsc;
use zcash_keys::keys::UnifiedFullViewingKey;
use zcash_primitives::block::BlockHash;
use zcash_protocol::{
    consensus::{self, BlockHeight, NetworkType, NetworkUpgrade},
    value::Zatoshis,
};
use zip32::AccountId;
use zl_netutils::time::STREAM_MSG_TIMEOUT;
use zl_netutils::uplink::IndexerChannel;

use crate::{
    client::{
        BlockTransport, GrpcIndex, Index, MAX_ATTEMPTS, MessageStream, RETRY_PAUSE, permanent,
    },
    error::SyncError,
    fee,
    filter::TransparentQuery,
    full::compact_block,
    proto::{BlockId, Capability, CompactBlock, stream_tip_response::Event},
    retrieval::{Retriever, WINDOW_LENGTH, WindowBlock},
    scan::{HistoryMark, MempoolTx, POOLS, ReceivedNote, ScanKeys, ScanState, Spendability, Zone},
    segment::{
        BATCH_MAX_OUTPUTS, Batcher, RECENT_DEPTH, SEGMENT_LENGTH, checked_tip, deep_scan_range,
        scanned_height as height, segment_start,
    },
    store::{KeysFingerprint, LatestView, ResumePoint, WalletStore, keys_fingerprint},
    timings::PhaseTimings,
    transparent::{TransparentCoin, TransparentSpend},
    tree::{MAX_CHECKPOINTS, NodeBytes},
};

/// `GetServerInfo.protocol_version` major of this protocol (ZIP "Versioning": `2.MINOR.PATCH`)
const PROTOCOL_MAJOR: u32 = 2;
const SAPLING_UPGRADE_NAME: &str = "Sapling";
/// Segments per `GetCompactBlockRange` stream (bounded by `FINITE_STREAM_TIMEOUT`)
const STREAM_SEGMENTS: u64 = 4;
/// Batches fetched ahead of the scanner
const BATCH_QUEUE: usize = 2;
/// Retrieval windows held for late filter re-matches before the scanner waits on retrieval
const MAX_RETAINED_WINDOWS: usize = 4;
/// Windows of history per stored resume point (a sync interrupted later resumes above them)
const PASS_WINDOWS: u64 = 8;
/// Depth of `StreamTip.from` at the switch (half of [`RECENT_DEPTH`]: the tip moves before the request lands)
const SWITCH_DEPTH: u64 = RECENT_DEPTH / 2;
/// Consecutive `StreamTip` refusals of a freshly scanned `from` before sync gives up
const MAX_TIP_REFUSALS: u32 = 3;
/// Quiet tip stream after catching up = initial mempool replay done ([`TipMode::UntilTip`])
const MEMPOOL_SETTLE: Duration = Duration::from_secs(2);
/// Tip stream silent this long = failed (ZIP "Tip stream": server `tip` heartbeat every 30 s)
const TIP_STREAM_LIVENESS: Duration = Duration::from_secs(90);

/// Where sync stops once every block up to the tip is scanned
///
/// - `Continuous`: wallet in use; follows the tip stream until the server ends it or the caller drops the sync
/// - `UntilTip`: background catch-up; stops at the server's tip once its mempool replay goes quiet
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TipMode {
    #[default]
    Continuous,
    UntilTip,
}

/// Confirmations of the anchor by default (zingolib's `ConfirmationsPolicy`: 3)
const DEFAULT_ANCHOR_CONFIRMATIONS: NonZeroU32 = NonZeroU32::new(3).expect("non-zero");

/// - `retrieval_max_delay`: upper bound of each `GetBlock` request's own uniform delay
/// - anchor = block `tip + 1 − anchor_confirmations` (1: the tip)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncOptions {
    pub retrieval_max_delay: Duration,
    pub tip: TipMode,
    pub anchor_confirmations: NonZeroU32,
}

impl Default for SyncOptions {
    fn default() -> Self {
        Self {
            retrieval_max_delay: Duration::ZERO,
            tip: TipMode::default(),
            anchor_confirmations: DEFAULT_ANCHOR_CONFIRMATIONS,
        }
    }
}

/// Wallet input to [`sync_with_transport`]
///
/// - `store` = `None`: scan from the birthday's segment
/// - `progress`: state to store each time more settles (sync waits while the channel is full)
#[derive(Clone)]
pub struct SyncRequest<P> {
    pub params: P,
    pub ufvks: Vec<(AccountId, UnifiedFullViewingKey)>,
    pub birthday: BlockHeight,
    pub transparent: TransparentQuery,
    pub options: SyncOptions,
    pub store: Option<WalletStore>,
    pub progress: Option<mpsc::Sender<WalletStore>>,
}

/// What the session's server offers (`GetServerInfo`, `GetStandardFee`)
///
/// - `marginal_fee` = `None`: quote not permitted by ZIP 317 at the server's tip (ignored)
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionInfo {
    pub protocol_minor: u32,
    pub marginal_fee: Option<Zatoshis>,
    pub verification: bool,
}

/// Run's report and the state to store for the next sync
#[derive(Debug, Clone)]
pub struct Synced {
    pub report: SyncReport,
    pub store: WalletStore,
}

/// - `scan_range`: history scanned by this sync, below the tip range
/// - `anchor_roots`: per pool (Sapling, Orchard, Ironwood)
/// - `blocks_retrieved`: real `GetBlock` retrievals (decoys excluded)
#[derive(Debug, Clone)]
pub struct SyncReport {
    pub session: SessionInfo,
    pub tip: BlockHeight,
    pub scan_range: Range<BlockHeight>,
    pub tip_blocks: u64,
    pub rollbacks: u64,
    pub sapling_outputs: u64,
    pub orchard_outputs: u64,
    pub ironwood_outputs: u64,
    pub notes: Vec<ReceivedNote>,
    pub anchor: Option<BlockHeight>,
    pub anchor_roots: [Option<NodeBytes>; 3],
    pub witnesses_verified: usize,
    pub transparent_hits: Vec<BlockHeight>,
    pub filters_matched: u64,
    pub filters_absent: u64,
    pub transparent_coins: Vec<TransparentCoin>,
    pub transparent_spends: Vec<TransparentSpend>,
    pub blocks_retrieved: u64,
    pub retrieval_batches: usize,
    pub mempool: Vec<MempoolTx>,
    pub timings: PhaseTimings,
}

impl SyncReport {
    /// Unspent value per pool: Sapling, Orchard, Ironwood
    pub fn unspent_values(&self) -> [u64; 3] {
        self.notes
            .iter()
            .filter(|note| note.spent_at.is_none())
            .fold([0; 3], |[sapling, orchard, ironwood], note| {
                match note.pool {
                    zcash_protocol::ShieldedPool::Sapling => {
                        [sapling + note.value, orchard, ironwood]
                    }
                    zcash_protocol::ShieldedPool::Orchard => {
                        [sapling, orchard + note.value, ironwood]
                    }
                    zcash_protocol::ShieldedPool::Ironwood => {
                        [sapling, orchard, ironwood + note.value]
                    }
                }
            })
    }
}

/// Light client protocol v2 sync: session RPCs over `index`, `GetBlock` retrievals over `transport`
///
/// - tip range first (last deep segment boundary → `SWITCH_DEPTH` below the tip, then `StreamTip` + mempool)
/// - then history below it, oldest first, in segment-aligned ranges
pub async fn sync_with_transport<P, T>(
    request: SyncRequest<P>,
    index: IndexerChannel,
    transport: T,
) -> Result<Synced, SyncError>
where
    P: consensus::Parameters + Send + 'static,
    T: BlockTransport,
{
    run(request, GrpcIndex::over(index), transport, rand::make_rng()).await
}

/// Last block of the tip range and the rollback targets below it
///
/// - `checkpoints`: tip-zone tree sizes and hash per block received through `StreamTip`
struct TipCursor {
    last: (u64, Vec<u8>),
    checkpoints: BTreeMap<u64, ([u64; 3], Vec<u8>)>,
}

/// - `front`: next history block (every block below it scanned)
/// - `marks`: pass ends not stored yet (blocks below them still being retrieved)
/// - `tip_range` kept after quiescence (notes and coins found in history later request its blocks)
struct Session<P, I, T> {
    index: Option<I>,
    state: Option<ScanState<P>>,
    history: Retriever<T>,
    tip_range: Retriever<T>,
    sapling_activation: u64,
    birthday: u64,
    keys: KeysFingerprint,
    front: u64,
    front_hash: Option<Vec<u8>>,
    marks: VecDeque<HistoryMark>,
    resume: Option<(u64, Vec<u8>)>,
    tip: Option<TipCursor>,
    view_tip: Option<(u64, Vec<u8>)>,
    anchor_confirmations: NonZeroU32,
    tip_prev_hash: Option<Vec<u8>>,
    mempool: Vec<MempoolTx>,
    progress: Option<mpsc::Sender<WalletStore>>,
    timings: PhaseTimings,
    blocks_retrieved: u64,
    tip_blocks: u64,
    rollbacks: u64,
}

/// End of a tip stream (`Refused`: `from` off the server's best chain or deeper than it streams)
enum TipOutcome {
    Followed,
    Refused(tonic::Code),
}

/// `StreamTip` answer to a `from` it will not stream from (ZIP "Tip stream")
fn refuses_from(code: tonic::Code) -> bool {
    matches!(code, tonic::Code::OutOfRange | tonic::Code::NotFound)
}

/// End of the pass starting at `start`: next multiple of [`PASS_WINDOWS`] windows, at most `end`
fn pass_end(start: u64, end: u64) -> u64 {
    let pass = PASS_WINDOWS * WINDOW_LENGTH;
    end.min((start / pass + 1) * pass)
}

/// `network`'s genesis block hash as `GetServerInfo.genesis_hash` serves it (internal byte order)
///
/// - well-known values, defined here (no constant in the zcash crates)
fn genesis_hash(network: NetworkType) -> BlockHash {
    BlockHash(match network {
        // 00040fe8ec8471911baa1db1266ea15dd06b4a8a5c453883c000b031973dce08
        NetworkType::Main => [
            0x08, 0xce, 0x3d, 0x97, 0x31, 0xb0, 0x00, 0xc0, 0x83, 0x38, 0x45, 0x5c, 0x8a, 0x4a,
            0x6b, 0xd0, 0x5d, 0xa1, 0x6e, 0x26, 0xb1, 0x1d, 0xaa, 0x1b, 0x91, 0x71, 0x84, 0xec,
            0xe8, 0x0f, 0x04, 0x00,
        ],
        // 05a60a92d99d85997cce3b87616c089f6124d7342af37106edc76126334a2c38
        NetworkType::Test => [
            0x38, 0x2c, 0x4a, 0x33, 0x26, 0x61, 0xc7, 0xed, 0x06, 0x71, 0xf3, 0x2a, 0x34, 0xd7,
            0x24, 0x61, 0x9f, 0x08, 0x6c, 0x61, 0x87, 0x3b, 0xce, 0x7c, 0x99, 0x85, 0x9d, 0xd9,
            0x92, 0x0a, 0xa6, 0x05,
        ],
        // 029f11d80ef9765602235e1bc9727e3eb6ba20839319f761fee920d63401e327
        NetworkType::Regtest => [
            0x27, 0xe3, 0x01, 0x34, 0xd6, 0x20, 0xe9, 0xfe, 0x61, 0xf7, 0x19, 0x93, 0x83, 0x20,
            0xba, 0xb6, 0x3e, 0x7e, 0x72, 0xc9, 0x1b, 0x5e, 0x23, 0x02, 0x56, 0x76, 0xf9, 0x0e,
            0xd8, 0x11, 0x9f, 0x02,
        ],
    })
}

/// `MINOR` of a `2.MINOR.PATCH` version (`None`: not three numbers, or another major)
fn protocol_minor(version: &str) -> Option<u32> {
    let mut parts = version.split('.').map(|part| part.parse::<u32>().ok());
    match (parts.next()??, parts.next()??, parts.next()??, parts.next()) {
        (PROTOCOL_MAJOR, minor, _patch, None) => Some(minor),
        _ => None,
    }
}

/// One session, run once more from the birthday when a server contradicts the stored trees or subtree roots
///
/// - `progress` then receives the store without history (no later sync starts from them); second contradiction → error
pub(crate) async fn run<P, I, T>(
    request: SyncRequest<P>,
    index: I,
    transport: T,
    mut rng: StdRng,
) -> Result<Synced, SyncError>
where
    P: consensus::Parameters + Send + 'static,
    I: Index + Clone,
    T: BlockTransport,
{
    let contradicted = |error: &SyncError| {
        matches!(
            error,
            SyncError::FrontierMismatch { .. } | SyncError::SubtreeRootMismatch { .. }
        )
    };
    let held = request
        .store
        .as_ref()
        .is_some_and(|store| store.resume.is_some());
    let distrusted = match request.store.clone() {
        Some(store) => store.without_history(),
        None => WalletStore::new(
            request
                .params
                .activation_height(NetworkUpgrade::Sapling)
                .map_or(0, u64::from),
            u64::from(request.birthday),
            keys_fingerprint(&request.ufvks, &request.transparent),
        ),
    };
    let report_distrusted = async |progress: &Option<mpsc::Sender<WalletStore>>| {
        if let Some(progress) = progress {
            // receiver gone: nobody stores
            let _unreceived = progress.send(distrusted.clone()).await;
        }
    };
    let again = SyncRequest {
        store: Some(distrusted.clone()),
        ..request.clone()
    };
    let progress = request.progress.clone();
    let retry_rng = rand::SeedableRng::from_rng(&mut rng);
    let outcome = match session(request, index.clone(), transport.clone(), rng).await {
        Err(error) if contradicted(&error) && held => {
            tracing::warn!(
                "lcp v2 {error}: syncing again from the birthday without the stored trees and roots"
            );
            report_distrusted(&progress).await;
            session(again, index, transport, retry_rng).await
        }
        outcome => outcome,
    };
    if outcome.as_ref().is_err_and(contradicted) {
        report_distrusted(&progress).await;
    }
    outcome
}

async fn session<P, I, T>(
    request: SyncRequest<P>,
    mut index: I,
    transport: T,
    mut rng: StdRng,
) -> Result<Synced, SyncError>
where
    P: consensus::Parameters + Send + 'static,
    I: Index,
    T: BlockTransport,
{
    let SyncRequest {
        params,
        ufvks,
        birthday,
        transparent,
        options,
        store,
        progress,
    } = request;
    let info = index.server_info().await?;
    let Some(protocol_minor) = protocol_minor(&info.protocol_version) else {
        return Err(SyncError::NotProtocolV2(info.protocol_version));
    };
    let offers = |capability: Capability| info.capabilities.contains(&i32::from(capability));
    if !offers(Capability::LightClient) {
        return Err(SyncError::NotLightClient);
    }
    let network = params.network_type();
    let expected = genesis_hash(network);
    if info.genesis_hash != expected.0 {
        return Err(SyncError::WrongNetwork {
            network,
            expected,
            served: info.genesis_hash,
        });
    }
    let tip = checked_tip(info.tip.as_ref().ok_or(SyncError::NoTip)?.height)?;
    let sapling_activation = params
        .activation_height(NetworkUpgrade::Sapling)
        .map_or(0, u64::from);
    if let Some(upgrade) = info
        .upgrades
        .iter()
        .find(|upgrade| upgrade.name.eq_ignore_ascii_case(SAPLING_UPGRADE_NAME))
        && upgrade.activation_height != sapling_activation
    {
        return Err(SyncError::NetworkMismatch {
            server: upgrade.activation_height,
            local: sapling_activation,
        });
    }
    let quoted = index.standard_fee().await?;
    let session_info = SessionInfo {
        protocol_minor,
        marginal_fee: fee::permitted(network, height(tip), quoted.marginal_fee_zat),
        verification: offers(Capability::Verification),
    };
    if session_info.marginal_fee.is_none() {
        tracing::warn!(
            "lcp v2 server quotes a marginal fee of {} zat that ZIP 317 does not permit at tip {tip}, ignored",
            quoted.marginal_fee_zat
        );
    }

    let keys = keys_fingerprint(&ufvks, &transparent);
    if let Some(store) = &store
        && !store.can_resume_from(&params, birthday, &ufvks, &transparent)
    {
        return Err(SyncError::StoreMismatch {
            store: (store.sapling_activation, store.birthday),
            request: (sapling_activation, u64::from(birthday)),
            keys_changed: store.keys != keys,
        });
    }
    let store =
        store.unwrap_or_else(|| WalletStore::new(sapling_activation, u64::from(birthday), keys));
    let stored = store
        .resume
        .as_ref()
        .map(|(_, bytes)| ResumePoint::decode(bytes))
        .transpose()
        .map_err(|error| SyncError::Store(error.to_string()))?;
    let start = match &stored {
        Some(point) => point.height,
        None => segment_start(u64::from(birthday).max(sapling_activation)),
    };
    let front_hash = stored.as_ref().map(|point| point.prev_hash.clone());
    let mut report = SyncReport {
        session: session_info,
        tip: height(tip),
        scan_range: height(start)..height(start),
        tip_blocks: 0,
        rollbacks: 0,
        sapling_outputs: 0,
        orchard_outputs: 0,
        ironwood_outputs: 0,
        notes: Vec::new(),
        anchor: None,
        anchor_roots: [None; 3],
        witnesses_verified: 0,
        transparent_hits: Vec::new(),
        filters_matched: 0,
        filters_absent: 0,
        transparent_coins: Vec::new(),
        transparent_spends: Vec::new(),
        blocks_retrieved: 0,
        retrieval_batches: 0,
        mempool: Vec::new(),
        timings: PhaseTimings::default(),
    };
    if start > tip {
        report.timings.log();
        return Ok(Synced { report, store });
    }

    // roots a reorganization cannot reach (completed `RECENT_DEPTH` or more below the tip); the rest come
    // from the tip range's own `tree_nodes`
    let mut state = ScanState::new(params, ScanKeys::from_ufvks(&ufvks), transparent, stored);
    for pool in POOLS {
        let served = index.subtree_roots(pool, state.roots_held(pool)).await?;
        let settled = served
            .into_iter()
            .take_while(|root| u64::from(root.completing_height) + RECENT_DEPTH <= tip)
            .collect();
        state.hold_roots(pool, settled)?;
    }
    let retriever =
        |keep, rng| Retriever::new(transport.clone(), options.retrieval_max_delay, rng, keep);
    let mut session = Session {
        index: Some(index),
        state: Some(state),
        history: retriever(false, rand::SeedableRng::from_rng(&mut rng)),
        tip_range: retriever(true, rng),
        sapling_activation,
        birthday: u64::from(birthday),
        keys,
        front: start,
        front_hash,
        marks: VecDeque::new(),
        resume: store.resume.clone(),
        tip: None,
        view_tip: None,
        anchor_confirmations: options.anchor_confirmations,
        tip_prev_hash: None,
        mempool: Vec::new(),
        progress,
        timings: PhaseTimings::default(),
        blocks_retrieved: 0,
        tip_blocks: 0,
        rollbacks: 0,
    };

    // tip range first, then history below it oldest first, then the tip again
    let mut tip = tip;
    let mut refusals = 0;
    loop {
        let base = deep_scan_range(session.front, sapling_activation, tip)
            .map_or(session.front, |deep| deep.end);
        let switch = tip.saturating_sub(SWITCH_DEPTH).max(base);
        session.scan_tip_range(base..switch + 1).await?;
        let history_pending = session.front < base;
        let mode = match history_pending {
            true => TipMode::UntilTip,
            false => options.tip,
        };
        match session.follow_tip(mode).await? {
            TipOutcome::Followed if !history_pending => break,
            TipOutcome::Followed => refusals = 0,
            TipOutcome::Refused(code) => {
                refusals += 1;
                if refusals >= MAX_TIP_REFUSALS {
                    return Err(SyncError::TipStreamRefused {
                        height: switch,
                        code,
                    });
                }
                tracing::warn!(
                    "lcp v2 tip stream refused block {switch} ({code:?}), scanning from {base} again"
                );
                tip = session.server_tip().await?;
                continue;
            }
        }
        session.send_progress().await?;
        tracing::info!(
            "lcp v2 history scan of blocks {}..{base} (tip {tip})",
            session.front
        );
        session.scan_history(base).await?;
        match session.follow_tip(options.tip).await? {
            TipOutcome::Followed => break,
            // history took longer than the server streams back: tip range again, then the blocks between
            TipOutcome::Refused(_) => tip = session.server_tip().await?,
        }
    }
    report.scan_range = height(start)..height(session.front);

    let witness_start = Instant::now();
    let store = session.store()?;
    let state = session.state.take().expect("state returned by every scan");
    // history complete: every unspent note at or below the anchor has its subtree scanned
    if let Some(note) = store
        .latest
        .notes
        .iter()
        .find(|note| note.spendability == Spendability::SubtreeUnscanned)
    {
        return Err(SyncError::WitnessUnavailable {
            pool: note.pool,
            position: u64::from(note.position),
        });
    }
    session.timings.wallet_update += witness_start.elapsed();
    session.timings.log();

    let mut transparent_hits = state.transparent_hits.clone();
    transparent_hits.sort_unstable();
    transparent_hits.dedup();
    let ([sapling_outputs, orchard_outputs, ironwood_outputs], filters_matched, filters_absent) =
        state.scanned();
    let latest = &store.latest;
    let report = SyncReport {
        tip: latest.tip.unwrap_or(report.tip),
        tip_blocks: session.tip_blocks,
        rollbacks: session.rollbacks,
        sapling_outputs,
        orchard_outputs,
        ironwood_outputs,
        notes: latest.notes.clone(),
        anchor: latest.anchor,
        anchor_roots: latest.anchor_roots,
        witnesses_verified: latest.notes.iter().filter(|note| note.spendable()).count(),
        transparent_hits,
        filters_matched,
        filters_absent,
        transparent_coins: latest.coins.clone(),
        transparent_spends: latest.spends.clone(),
        blocks_retrieved: session.blocks_retrieved,
        retrieval_batches: session.history.batches.len() + session.tip_range.batches.len(),
        mempool: latest.mempool.clone(),
        timings: session.timings,
        ..report
    };
    Ok(Synced { report, store })
}

impl<P, I, T> Session<P, I, T>
where
    P: consensus::Parameters + Send + 'static,
    I: Index,
    T: BlockTransport,
{
    fn index_mut(&mut self) -> &mut I {
        self.index.as_mut().expect("index returned by every fetch")
    }

    fn state_mut(&mut self) -> &mut ScanState<P> {
        self.state.as_mut().expect("state returned by every scan")
    }

    async fn server_tip(&mut self) -> Result<u64, SyncError> {
        let info = self.index_mut().server_info().await?;
        checked_tip(info.tip.ok_or(SyncError::NoTip)?.height)
    }

    /// State to store now: history up to the last retrieved pass end, views at the last tip block
    fn store(&mut self) -> Result<WalletStore, SyncError> {
        let (tip, tip_hash) = match self.view_tip.clone() {
            Some((tip, hash)) => (Some(height(tip)), hash),
            None => (None, Vec::new()),
        };
        let mempool = self.mempool.clone();
        let confirmations = self.anchor_confirmations;
        let state = self.state_mut();
        state.refresh_spendability(confirmations)?;
        let latest = LatestView {
            tip,
            tip_hash,
            anchor: state.view_anchor(),
            anchor_roots: state.anchor_roots(),
            notes: state.notes(),
            coins: state.transparent.coins.clone(),
            spends: state.transparent.spends.clone(),
            mempool,
        };
        Ok(WalletStore {
            sapling_activation: self.sapling_activation,
            birthday: self.birthday,
            keys: self.keys,
            resume: self.resume.clone(),
            latest,
        })
    }

    async fn send_progress(&mut self) -> Result<(), SyncError> {
        if let Some(progress) = self.progress.clone() {
            // receiver gone: nobody stores, sync goes on
            let _unreceived = progress.send(self.store()?).await;
        }
        Ok(())
    }

    /// Stores the latest pass end whose blocks are all retrieved, and reports it
    async fn settle_marks(&mut self) -> Result<(), SyncError> {
        let mut settled = None;
        while let Some(mark) = self.marks.front()
            && self.history.quiescent_below(mark.front)
            && self.tip_range.is_idle()
        {
            settled = self.marks.pop_front();
        }
        if let Some(mark) = settled {
            let bytes = self
                .state_mut()
                .encode_history(&mark)
                .map_err(|error| SyncError::Store(error.to_string()))?;
            self.resume = Some((mark.front, bytes));
            self.send_progress().await?;
        }
        Ok(())
    }

    /// Tip range scanned afresh: `range` compact from a segment's first block, its hits retrieved
    async fn scan_tip_range(&mut self, range: Range<u64>) -> Result<(), SyncError> {
        self.state_mut().reset_tip();
        self.tip_range.reset();
        self.tip = None;
        self.view_tip = None;
        self.tip_prev_hash = None;
        self.mempool.clear();
        self.scan_range(range, Zone::Tip).await?;
        self.tip_range.close_all();
        self.drain_retrieval().await?;
        let (last, sizes) = (
            self.tip.as_ref().expect("range not empty").last.clone(),
            self.state_mut().sizes(),
        );
        self.view_tip = Some(last.clone());
        self.tip = Some(TipCursor {
            checkpoints: BTreeMap::from([(last.0, (sizes, last.1.clone()))]),
            last,
        });
        Ok(())
    }

    /// History from `front` up to `base` in passes, each stored once its blocks are retrieved
    ///
    /// - `base` reached: the tip range's first block must chain to the last history block
    /// - it does: history as scanned = the server's best chain, retrievals discarded for another hash sent again
    async fn scan_history(&mut self, base: u64) -> Result<(), SyncError> {
        while self.front < base {
            let pass = self.front..pass_end(self.front, base);
            self.scan_range(pass, Zone::History).await?;
        }
        self.history.close_all();
        self.drain_retrieval().await?;
        if let (Some(tip_prev_hash), Some(front_hash)) = (&self.tip_prev_hash, &self.front_hash)
            && tip_prev_hash != front_hash
        {
            return Err(SyncError::ResumePointOffChain { height: base });
        }
        self.history.retry_discarded(base);
        self.drain_retrieval().await?;
        self.settle_marks().await
    }

    /// Scans `range` (segment-aligned start) compact into `zone`, retrieving hits as windows close
    ///
    /// - first block off the chain of the block scanned below it → `ResumePointOffChain`
    async fn scan_range(&mut self, range: Range<u64>, zone: Zone) -> Result<(), SyncError> {
        let index = self.index.take().expect("index returned by every fetch");
        let (sender, mut receiver) = mpsc::channel(BATCH_QUEUE);
        let prev_hash = self
            .front_hash
            .clone()
            .filter(|_| self.front == range.start);
        let chained = prev_hash.is_some();
        let (start, end) = (range.start, range.end);
        let fetcher = tokio::spawn(fetch_batches(
            index,
            range,
            prev_hash,
            BATCH_MAX_OUTPUTS,
            sender,
        ));
        let mut begun = false;
        loop {
            let wait_start = Instant::now();
            let batch = receiver.recv().await;
            self.timings.fetch_wait += wait_start.elapsed();
            let Some(batch) = batch else {
                break;
            };
            if !begun {
                let first = batch.first().expect("batches hold at least one block");
                self.state_mut().begin_range(first, zone)?;
                if zone == Zone::Tip && !chained {
                    self.tip_prev_hash = Some(first.prev_hash.clone());
                }
                // first block chains to the scanned block below: history below `start` still the best chain
                if chained {
                    self.history.retry_discarded(start);
                }
                begun = true;
            }
            self.scan_batch(batch, zone).await?;
        }
        let fetched = fetcher
            .await
            .map_err(|error| SyncError::FetchTask(error.to_string()))?;
        match fetched {
            Ok(index) => self.index = Some(index),
            Err(error) => {
                // outstanding retrievals finished first: the passes they complete are stored and reported
                let _fetch_error_reported = match self.drain_retrieval().await {
                    Ok(()) => self.settle_marks().await,
                    Err(retrieval_error) => Err(retrieval_error),
                };
                return Err(match error {
                    SyncError::Discontinuity { height, .. } if chained && height == start => {
                        SyncError::ResumePointOffChain { height }
                    }
                    error => error,
                });
            }
        }
        if zone == Zone::History {
            let prev_hash = self.front_hash.clone().expect("pass scanned a block");
            self.front = end;
            let mark = self.state_mut().mark_history(end, prev_hash);
            self.marks.push_back(mark);
            if end.is_multiple_of(WINDOW_LENGTH) {
                self.history.close_all();
            }
            self.settle_marks().await?;
        }
        Ok(())
    }

    /// Applies the retrieved blocks that have arrived, then stores what they settle
    async fn apply_arrived(&mut self) -> Result<(), SyncError> {
        while let Some(blocks) = self
            .history
            .try_next()
            .or_else(|| self.tip_range.try_next())
        {
            self.apply_retrieved(blocks?)?;
        }
        self.settle_marks().await
    }

    async fn scan_batch(&mut self, batch: Vec<CompactBlock>, zone: Zone) -> Result<(), SyncError> {
        let window_blocks = batch.iter().map(WindowBlock::of).collect::<Vec<_>>();
        let last = batch.last().map(|block| (block.height, block.hash.clone()));
        let mut state = self.state.take().expect("state returned by every scan");
        let (state, outcome) = tokio::task::spawn_blocking(move || {
            let mut timings = PhaseTimings::default();
            let outcome = state
                .match_filters(&batch, zone, &mut timings)
                .and_then(|hits| {
                    timings += state.scan_batch(&batch, zone)?;
                    Ok((hits, timings))
                });
            (state, outcome)
        })
        .await
        .map_err(|error| SyncError::FetchTask(error.to_string()))?;
        self.state = Some(state);
        let (hits, timings) = outcome?;
        self.timings += timings;
        match (zone, last) {
            (Zone::History, Some((_, hash))) => self.front_hash = Some(hash),
            (Zone::Tip, Some(last)) => {
                self.tip = Some(TipCursor {
                    last,
                    checkpoints: BTreeMap::new(),
                });
            }
            (_, None) => {}
        }

        let retrieval_start = Instant::now();
        let scanned = match zone {
            Zone::History => &mut self.history,
            Zone::Tip => &mut self.tip_range,
        };
        scanned.record(window_blocks);
        for hit in hits {
            scanned.request(hit, true);
        }
        for wallet_height in std::mem::take(&mut self.state_mut().wallet_heights) {
            // a note found in history may be spent in a tip block scanned before it
            if !self.history.request(wallet_height, false) {
                self.tip_range.request(wallet_height, false);
            }
        }
        self.apply_arrived().await?;
        while self.history.retained() > MAX_RETAINED_WINDOWS {
            let Some(blocks) = self.history.next().await else {
                break;
            };
            self.apply_retrieved(blocks?)?;
        }
        self.timings.retrieval += retrieval_start.elapsed();
        self.settle_marks().await
    }

    /// Memos, transparent coins and spends; late outpoints re-match the retained filters
    ///
    /// - re-match hit on a block already held: applied again from the held copy, not requested again
    fn apply_retrieved(&mut self, blocks: Vec<crate::proto::Block>) -> Result<(), SyncError> {
        self.blocks_retrieved += blocks.len() as u64;
        let mut blocks = VecDeque::from(blocks);
        while let Some(block) = blocks.pop_front() {
            let added = self.state_mut().apply_full_block(&block);
            for retriever in [&mut self.history, &mut self.tip_range] {
                let rematch = retriever.rematch(block.height, &added)?;
                blocks.extend(rematch.held);
                self.state
                    .as_mut()
                    .expect("state returned by every scan")
                    .transparent_hits
                    .extend(rematch.hits.into_iter().map(height));
            }
        }
        self.history.release();
        Ok(())
    }

    async fn drain_retrieval(&mut self) -> Result<(), SyncError> {
        let retrieval_start = Instant::now();
        loop {
            let blocks = match self.history.next().await {
                Some(blocks) => blocks,
                None => match self.tip_range.next().await {
                    Some(blocks) => blocks,
                    None => break,
                },
            };
            self.apply_retrieved(blocks?)?;
        }
        self.timings.retrieval += retrieval_start.elapsed();
        Ok(())
    }

    /// `StreamTip` from the last tip block: scans each block, unwinds rollbacks, tracks the mempool
    ///
    /// - stream accepted `from`: tip range as scanned = the server's best chain, its retrievals discarded for
    ///   another hash are sent again and awaited (refused: tip range rescanned, which requests them anew)
    async fn follow_tip(&mut self, mode: TipMode) -> Result<TipOutcome, SyncError> {
        let tip_start = Instant::now();
        let outcome = self.stream_tip(mode).await;
        self.timings.tip += tip_start.elapsed();
        if matches!(outcome, Ok(TipOutcome::Followed)) {
            self.tip_range.retry_discarded(u64::MAX);
            self.drain_retrieval().await?;
        }
        outcome
    }

    fn set_view_tip(&mut self, last: &(u64, Vec<u8>), mempool: &HashMap<Vec<u8>, MempoolTx>) {
        self.view_tip = Some(last.clone());
        self.mempool = mempool.values().cloned().collect();
        self.mempool.sort_by(|a, b| a.txid.cmp(&b.txid));
    }

    /// Store as of tip block `last` (anchor and witnesses recomputed) to `progress`
    async fn report_tip(
        &mut self,
        last: &(u64, Vec<u8>),
        mempool: &HashMap<Vec<u8>, MempoolTx>,
    ) -> Result<(), SyncError> {
        self.set_view_tip(last, mempool);
        self.send_progress().await
    }

    async fn stream_tip(&mut self, mode: TipMode) -> Result<TipOutcome, SyncError> {
        let TipCursor {
            mut last,
            mut checkpoints,
        } = self.tip.take().expect("tip range scanned");
        let mut target = self.server_tip().await?;
        let mut mempool = HashMap::<Vec<u8>, MempoolTx>::new();
        let mut failures = 0u32;
        let mut stream = None;
        loop {
            let opened = match stream.as_mut() {
                Some(opened) => opened,
                None => {
                    let from = BlockId {
                        height: last.0,
                        hash: last.1.clone(),
                    };
                    match self.index_mut().stream_tip(from).await {
                        Ok(opened) => stream.insert(opened),
                        Err(status) if refuses_from(status.code()) => {
                            return Ok(TipOutcome::Refused(status.code()));
                        }
                        Err(status) => return Err(status.into()),
                    }
                }
            };
            let caught_up = last.0 >= target;
            let wait = match (mode, caught_up) {
                (TipMode::UntilTip, true) => MEMPOOL_SETTLE,
                _ => TIP_STREAM_LIVENESS,
            };
            let response = match tokio::time::timeout(wait, opened.message()).await {
                Ok(Ok(Some(response))) => {
                    failures = 0;
                    // `from` accepted (a long-lived stream: not left to the end of it)
                    self.tip_range.retry_discarded(u64::MAX);
                    self.apply_arrived().await?;
                    response
                }
                Err(_) if mode == TipMode::UntilTip && caught_up => break,
                Ok(Ok(None)) if mode == TipMode::Continuous => break,
                Ok(Err(status)) if refuses_from(status.code()) => {
                    return Ok(TipOutcome::Refused(status.code()));
                }
                Ok(Err(status)) if permanent(status.code()) => return Err(status.into()),
                failure => {
                    failures += 1;
                    let status = match failure {
                        Ok(Err(status)) => status,
                        _ => tonic::Status::unavailable("tip stream ended or went quiet"),
                    };
                    if failures >= MAX_ATTEMPTS {
                        return Err(SyncError::StreamRetriesExhausted {
                            attempts: failures,
                            height: last.0,
                            status,
                        });
                    }
                    tracing::warn!(
                        "lcp v2 tip stream failed, reopening at {}: {status}",
                        last.0
                    );
                    tokio::time::sleep(RETRY_PAUSE).await;
                    // new stream replays the whole mempool
                    stream = None;
                    mempool.clear();
                    continue;
                }
            };
            // no case this client knows (a later minor version's event): ignored, the stream is alive
            let Some(event) = response.event else {
                continue;
            };
            match event {
                Event::Block(block) => {
                    if block.height != checked_tip(last.0 + 1)? || block.prev_hash != last.1 {
                        return Err(SyncError::Discontinuity {
                            height: block.height,
                            expected: last.0 + 1,
                        });
                    }
                    let compact = compact_block(&block);
                    let mut state = self.state.take().expect("state returned by every scan");
                    let (state, scanned) = tokio::task::spawn_blocking(move || {
                        let scanned = state.scan_batch(std::slice::from_ref(&compact), Zone::Tip);
                        (state, scanned)
                    })
                    .await
                    .map_err(|error| SyncError::FetchTask(error.to_string()))?;
                    self.state = Some(state);
                    self.timings += scanned?;
                    let state = self.state_mut();
                    state.wallet_heights.clear();
                    state.apply_full_block(&block);
                    state.see_inputs(&block);
                    let txids = block.vtx.iter().map(|tx| &tx.txid).collect::<Vec<_>>();
                    mempool.retain(|txid, _| !txids.contains(&txid));
                    checkpoints.insert(block.height, (state.sizes(), block.hash.clone()));
                    while checkpoints.len() >= MAX_CHECKPOINTS {
                        checkpoints.pop_first();
                    }
                    last = (block.height, block.hash);
                    self.tip_blocks += 1;
                    // block beyond the tip the stream started at: the anchor moved, the view is reported again
                    if caught_up {
                        self.report_tip(&last, &mempool).await?;
                    }
                }
                Event::Rollback(to) => {
                    let Some((sizes, hash)) = checkpoints.get(&to.height).cloned() else {
                        let lowest = checkpoints.keys().next().copied().unwrap_or(0);
                        // below the streamed blocks: the compact-scanned `from` left the best chain
                        return match to.height < lowest {
                            true => Ok(TipOutcome::Refused(tonic::Code::NotFound)),
                            false => Err(SyncError::UnknownRollback { height: to.height }),
                        };
                    };
                    if hash != to.hash {
                        return Err(SyncError::UnknownRollback { height: to.height });
                    }
                    self.state_mut().rollback(height(to.height), sizes)?;
                    checkpoints.split_off(&(to.height + 1));
                    last = (to.height, hash);
                    self.rollbacks += 1;
                    // witnesses reported so far may rest on a block now off the chain
                    self.report_tip(&last, &mempool).await?;
                }
                Event::MempoolAdd(tx) => {
                    if let Some(relevant) = self.state_mut().mempool_tx(&tx) {
                        mempool.insert(tx.txid, relevant);
                    }
                }
                Event::MempoolRemove(txid) => {
                    mempool.remove(&txid);
                }
                // heartbeat: server's best tip (ahead of `last` → blocks still due)
                Event::Tip(best) => target = best.height,
            }
        }
        self.set_view_tip(&last, &mempool);
        self.tip = Some(TipCursor { last, checkpoints });
        Ok(TipOutcome::Followed)
    }
}

/// Streams `range` in segment-aligned requests, batched by outputs ([`Batcher`])
///
/// - failed stream → reopened at the segment holding the next block, replayed blocks dropped
/// - `prev_hash`: hash the first block must chain to (`None` at the scan start)
/// - returns the index for the session's later RPCs
async fn fetch_batches<I: Index>(
    mut index: I,
    range: Range<u64>,
    prev_hash: Option<Vec<u8>>,
    max_outputs: usize,
    sender: mpsc::Sender<Vec<CompactBlock>>,
) -> Result<I, SyncError> {
    let mut batcher = Batcher::new(range.start, max_outputs, prev_hash);
    let mut cursor = range.start;
    let mut failures = 0;
    while cursor < range.end {
        let stream_end = range.end.min(cursor + STREAM_SEGMENTS * SEGMENT_LENGTH);
        let reached = batcher.next_height();
        match stream_blocks(&mut index, cursor..stream_end, &mut batcher, &sender).await? {
            Ok(()) => {
                cursor = stream_end;
                failures = 0;
            }
            Err(status) if permanent(status.code()) => return Err(status.into()),
            Err(status) => {
                // consecutive failures without a new block (a long sync outlives many connections)
                failures = match batcher.next_height() > reached {
                    true => 1,
                    false => failures + 1,
                };
                cursor = batcher.reopen_height();
                if failures >= MAX_ATTEMPTS {
                    return Err(SyncError::StreamRetriesExhausted {
                        attempts: failures,
                        height: cursor,
                        status,
                    });
                }
                tracing::warn!("lcp v2 block stream failed, resuming at {cursor}: {status}");
                tokio::time::sleep(RETRY_PAUSE).await;
            }
        }
    }
    if let Some(batch) = batcher.finish() {
        send(&sender, batch).await?;
    }
    Ok(index)
}

async fn send(
    sender: &mpsc::Sender<Vec<CompactBlock>>,
    batch: Vec<CompactBlock>,
) -> Result<(), SyncError> {
    sender
        .send(batch)
        .await
        .map_err(|_| SyncError::FetchTask("scanner stopped".to_string()))
}

/// Outer error ends sync, inner status retries the stream
async fn stream_blocks<I: Index>(
    index: &mut I,
    heights: Range<u64>,
    batcher: &mut Batcher,
    sender: &mpsc::Sender<Vec<CompactBlock>>,
) -> Result<Result<(), tonic::Status>, SyncError> {
    let mut stream = match index.compact_block_range(heights.clone()).await {
        Ok(stream) => stream,
        Err(status) => return Ok(Err(status)),
    };
    loop {
        let block = match tokio::time::timeout(STREAM_MSG_TIMEOUT, stream.message()).await {
            Ok(Ok(Some(block))) => block,
            Ok(Ok(None)) => break,
            Ok(Err(status)) => return Ok(Err(status)),
            Err(_) => {
                return Ok(Err(tonic::Status::deadline_exceeded(
                    "compact block stream message timeout",
                )));
            }
        };
        if let Some(batch) = batcher.push(block)? {
            send(sender, batch).await?;
        }
    }
    if batcher.next_height() != heights.end {
        return Ok(Err(tonic::Status::data_loss(format!(
            "block range stream ended at {} before {}",
            batcher.next_height(),
            heights.end
        ))));
    }
    Ok(Ok(()))
}

#[cfg(test)]
mod tests;
