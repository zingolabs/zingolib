use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::sync::Arc;

use tokio::sync::{RwLock, mpsc};

use zcash_address::unified::{PqP2shReceiver, PqScheme};
use zcash_keys::address::TransparentReceiver;
use zcash_keys::keys::UnifiedFullViewingKey;
use zcash_keys::keys::transparent::window::SETTLEMENT_DEPTH;
use zcash_primitives::block::BlockHash;
use zcash_primitives::transaction::TxId;
use zcash_protocol::consensus::{self, BlockHeight};
use zcash_transparent::bundle::pq;
use zip32::AccountId;
use zl_common::address_book::{BookError, ReceiverIds, TransparentAddressBook};
use zl_common::blockchain;

use crate::client::{self, FetchRequest};
use crate::engine::{ScanTargetOps, SyncStateOps};
use crate::error::{ServerError, SyncError};
use crate::keys::transparent::{TransparentAddressId, TransparentScope};
use crate::protocol;
use crate::utils::{block, transaction};
use crate::wallet::traits::{SyncBlocks, SyncOutPoints, SyncTransactions};
use crate::wallet::{OutputId, ScanTarget};

use super::{MAX_REORG_ALLOWANCE, ScanRange, spend};

const PQ_SCAN_BLOCKS_PER_REQUEST: u32 = 1_000;
const FIRST_CONFIRMATION: u32 = 1;
const BLOCK_BELOW: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PqScanCapability {
    NoKeys,
    CompactAndLookups,
    CompactOnly,
    LookupsOnly,
    Unserved,
}

impl PqScanCapability {
    pub(crate) fn of(holds_pq_keys: bool, support: client::PqSupport) -> Self {
        match (holds_pq_keys, support.compact, support.address_lookups) {
            (false, _, _) => Self::NoKeys,
            (true, true, true) => Self::CompactAndLookups,
            (true, true, false) => Self::CompactOnly,
            (true, false, true) => Self::LookupsOnly,
            (true, false, false) => Self::Unserved,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PqScanStep {
    Nothing,
    Compact(Range<BlockHeight>),
    Lookups(Range<BlockHeight>),
    Refuse(Range<BlockHeight>),
}

pub(crate) fn pq_scan_step(
    rule: &blockchain::PqScanRule,
    capability: PqScanCapability,
    unread: Range<BlockHeight>,
) -> PqScanStep {
    let Some(required) = rule.required_in(unread) else {
        return PqScanStep::Nothing;
    };

    match capability {
        PqScanCapability::NoKeys => PqScanStep::Nothing,
        PqScanCapability::Unserved => PqScanStep::Refuse(required),
        PqScanCapability::CompactOnly | PqScanCapability::CompactAndLookups => {
            PqScanStep::Compact(required)
        }
        PqScanCapability::LookupsOnly => PqScanStep::Lookups(required),
    }
}

struct ReadTip {
    height: BlockHeight,
    hash: Vec<u8>,
}

#[derive(Debug, PartialEq, Eq)]
enum ReadTipState {
    Replaced,
    Confirmed,
    Unverified,
}

fn read_tip_state(
    read_tip: &ReadTip,
    chain_height: BlockHeight,
    wallet_block_hash: Option<BlockHash>,
    highest_scanned_height: Option<BlockHeight>,
) -> ReadTipState {
    if read_tip.height > chain_height {
        return ReadTipState::Replaced;
    }
    match wallet_block_hash {
        Some(hash) if hash.0.as_slice() == read_tip.hash.as_slice() => ReadTipState::Confirmed,
        Some(_) => ReadTipState::Replaced,
        None if highest_scanned_height.is_some_and(|scanned| read_tip.height <= scanned) => {
            ReadTipState::Confirmed
        }
        None => ReadTipState::Unverified,
    }
}

fn read_tip(compact_block: &protocol::CompactBlock) -> ReadTip {
    ReadTip {
        height: block::get_compact_height(compact_block),
        hash: compact_block.hash.clone(),
    }
}

#[derive(Default)]
pub(crate) struct Session {
    first_scan_done: bool,
    reread_due: bool,
    read_tips: Vec<ReadTip>,
}

impl Session {
    pub(crate) fn reread_is_due(&self) -> bool {
        self.reread_due
    }

    /// - Forgets each remembered block that the wallet has confirmed or found replaced.
    /// - Marks a reread of the reorg window as due when a remembered block was replaced.
    pub(crate) fn note_replaced_read_tips<W: SyncBlocks>(
        &mut self,
        wallet: &W,
        chain_height: BlockHeight,
    ) -> Result<bool, W::Error> {
        let highest_scanned_height = wallet.get_sync_state()?.highest_scanned_height();
        let mut replaced = false;
        self.read_tips.retain(|read_tip| {
            let state = read_tip_state(
                read_tip,
                chain_height,
                wallet
                    .get_wallet_block(read_tip.height)
                    .ok()
                    .map(|wallet_block| wallet_block.block_hash()),
                highest_scanned_height,
            );
            replaced |= state == ReadTipState::Replaced;
            state == ReadTipState::Unverified
        });
        self.reread_due |= replaced;

        Ok(self.reread_due)
    }
}

fn first_unread(
    pq_scan_floor: Option<BlockHeight>,
    chain_height: BlockHeight,
    rereads_the_reorg_window: bool,
) -> BlockHeight {
    let Some(floor) = pq_scan_floor else {
        return consensus::H0;
    };
    let above_the_floor = floor + BLOCK_BELOW;
    if rereads_the_reorg_window {
        above_the_floor.min(chain_height.saturating_sub(MAX_REORG_ALLOWANCE) + BLOCK_BELOW)
    } else {
        above_the_floor
    }
}

fn awaits_a_scan_task(scan_ranges: &[ScanRange], height: BlockHeight) -> bool {
    scan_ranges.iter().any(|scan_range| {
        scan_range.block_range().contains(&height) && scan_range.priority().awaits_scan()
    })
}

struct Pass {
    book: TransparentAddressBook,
    chain_height: BlockHeight,
    wallet_outputs: HashSet<OutputId>,
    unscanned_transactions: HashSet<TxId>,
    earliest_unsettled_payment: Option<BlockHeight>,
    used: BTreeSet<TransparentAddressId>,
    settled: BTreeSet<TransparentAddressId>,
}

#[derive(Default)]
struct Findings {
    scan_targets: BTreeSet<ScanTarget>,
    outpoints: BTreeMap<OutputId, ScanTarget>,
    used: Vec<TransparentAddressId>,
    settled: Vec<TransparentAddressId>,
}

impl Pass {
    fn record_payment(
        &mut self,
        findings: &mut Findings,
        address_id: TransparentAddressId,
        height: BlockHeight,
    ) -> Result<Vec<(TransparentAddressId, TransparentReceiver)>, BookError> {
        let mut newly_watched = Vec::new();
        if self.used.insert(address_id) {
            findings.used.push(address_id);
            newly_watched.extend(self.book.record_use(address_id)?);
        }
        if address_id.scope() != TransparentScope::PQExternal {
            return Ok(newly_watched);
        }

        let settled = height <= self.chain_height
            && self.chain_height - height + FIRST_CONFIRMATION >= SETTLEMENT_DEPTH;
        if !settled {
            self.earliest_unsettled_payment = Some(
                self.earliest_unsettled_payment
                    .map_or(height, |earliest| earliest.min(height)),
            );
        } else if self.settled.insert(address_id) {
            findings.settled.push(address_id);
            newly_watched.extend(self.book.record_settled(address_id)?);
        }

        Ok(newly_watched)
    }

    fn read_block(
        &mut self,
        findings: &mut Findings,
        compact_block: &protocol::CompactBlock,
    ) -> Result<(), BookError> {
        let height = block::get_compact_height(compact_block);
        for compact_transaction in &compact_block.vtx {
            let txid = transaction::get_compact_txid(compact_transaction);
            for output in &compact_transaction.pq_vout {
                let Some(address_id) =
                    pq_receiver(output).and_then(|receiver| self.book.id_of(&receiver))
                else {
                    continue;
                };
                findings
                    .scan_targets
                    .insert(ScanTarget::internal(height, txid));
                self.wallet_outputs
                    .insert(OutputId::new(txid, output.index));
                let _watched_from_the_next_output_on =
                    self.record_payment(findings, address_id, height)?;
            }
            for input in &compact_transaction.pq_vin {
                let Ok(prevout_txid) = <[u8; 32]>::try_from(input.prevout_txid.as_slice()) else {
                    continue;
                };
                let prevout_txid = TxId::from_bytes(prevout_txid);
                let prevout = OutputId::new(prevout_txid, input.prevout_index);
                if self.wallet_outputs.contains(&prevout)
                    || self.unscanned_transactions.contains(&prevout_txid)
                {
                    findings
                        .outpoints
                        .insert(prevout, ScanTarget::internal(height, txid));
                }
            }
        }

        Ok(())
    }

    fn floor_after(&self, read_through: BlockHeight) -> BlockHeight {
        self.earliest_unsettled_payment
            .map_or(read_through, |earliest| {
                read_through.min(earliest - BLOCK_BELOW)
            })
    }
}

fn pq_receiver(output: &protocol::CompactPqTxOut) -> Option<TransparentReceiver> {
    if output.format != u32::from(pq::Format::V0.to_byte()) {
        return None;
    }
    let scheme = u8::try_from(output.scheme).ok()?;
    let commitment = <[u8; pq::COMMITMENT_BYTES]>::try_from(output.commitment.as_slice()).ok()?;

    Some(TransparentReceiver::PqP2sh(PqP2shReceiver::from_parts(
        PqScheme::from_u8(scheme),
        commitment,
    )))
}

/// - Takes the wallet's read lock, and its write lock once per block range request.
/// - Requests compact blocks that name only the post-quantum transparent pool, or the history of each watched
///   post-quantum receiver from a server without them.
/// - Requests each transaction that pays the wallet in a block a scan task has passed, with the read lock held.
/// - Writes transactions, scan targets, outpoints, receiver use and settlement, and the post-quantum scan floor
///   to the wallet, and sets its save flag.
/// - Records in `session` the last block it read.
pub(crate) async fn scan<W>(
    consensus_parameters: &impl consensus::Parameters,
    wallet: Arc<RwLock<W>>,
    fetch_request_sender: mpsc::UnboundedSender<FetchRequest>,
    ufvks: &HashMap<AccountId, UnifiedFullViewingKey>,
    session: &mut Session,
    pq_support: client::PqSupport,
    chain_height: BlockHeight,
) -> Result<(), SyncError<W::Error>>
where
    W: SyncBlocks + SyncTransactions + SyncOutPoints,
{
    let wallet_guard = wallet.read().await;
    let book = wallet_guard
        .get_transparent_address_book()
        .map_err(SyncError::WalletError)?
        .clone();
    let sync_state = wallet_guard
        .get_sync_state()
        .map_err(SyncError::WalletError)?;
    let rereads_the_reorg_window = session
        .note_replaced_read_tips(&*wallet_guard, chain_height)
        .map_err(SyncError::WalletError)?
        || !session.first_scan_done;
    let first_unread = first_unread(
        sync_state.pq_scan_floor(),
        chain_height,
        rereads_the_reorg_window,
    );
    let unscanned_transactions = sync_state
        .scan_targets()
        .iter()
        .filter_map(ScanTarget::txid)
        .collect();
    let wallet_outputs = spend::collect_transparent_output_ids(
        wallet_guard
            .get_wallet_transactions()
            .map_err(SyncError::WalletError)?
            .values(),
    )
    .into_iter()
    .collect();
    drop(wallet_guard);

    let holds_pq_keys = book
        .watched()
        .any(|(_, receiver)| receiver.legacy().is_none());
    let step = pq_scan_step(
        &blockchain::PqScanRule::of(consensus_parameters),
        PqScanCapability::of(holds_pq_keys, pq_support),
        first_unread..chain_height + BLOCK_BELOW,
    );
    let mut pass = Pass {
        book,
        chain_height,
        wallet_outputs,
        unscanned_transactions,
        earliest_unsettled_payment: None,
        used: BTreeSet::new(),
        settled: BTreeSet::new(),
    };

    match step {
        PqScanStep::Nothing => (),
        PqScanStep::Refuse(required) => {
            return Err(SyncError::PqScanUnserved {
                first: required.start,
                last: required.end - BLOCK_BELOW,
            });
        }
        PqScanStep::Compact(required) => {
            let mut next = required.start;
            while next < required.end {
                let request_end = (next + PQ_SCAN_BLOCKS_PER_REQUEST).min(required.end);
                let Some(block_span) = protocol::BlockSpan::of(&(next..request_end)) else {
                    break;
                };
                let compact_blocks =
                    client::get_pq_compact_blocks(fetch_request_sender.clone(), block_span).await?;

                let mut findings = Findings::default();
                let mut expected = next;
                for compact_block in &compact_blocks {
                    if block::get_compact_height(compact_block) != expected {
                        return Err(ServerError::BlockRangeIncomplete { missing: expected }.into());
                    }
                    pass.read_block(&mut findings, compact_block)
                        .map_err(SyncError::TransparentAddressBookError)?;
                    expected = expected + BLOCK_BELOW;
                }
                if expected != request_end {
                    return Err(ServerError::BlockRangeIncomplete { missing: expected }.into());
                }

                record_findings(
                    consensus_parameters,
                    &wallet,
                    fetch_request_sender.clone(),
                    ufvks,
                    pass.book.watched().collect(),
                    findings,
                    pass.floor_after(request_end - BLOCK_BELOW),
                )
                .await?;
                session
                    .read_tips
                    .extend(compact_blocks.last().map(read_tip));
                next = request_end;
            }
        }
        PqScanStep::Lookups(required) => {
            let tip_before_the_lookups =
                client::get_compact_block(fetch_request_sender.clone(), required.end - BLOCK_BELOW)
                    .await?;
            session.read_tips.push(read_tip(&tip_before_the_lookups));
            let mut findings = Findings::default();
            let mut unsearched: VecDeque<(TransparentAddressId, TransparentReceiver)> = pass
                .book
                .watched()
                .filter(|(_, receiver)| receiver.legacy().is_none())
                .collect();
            while let Some((address_id, receiver)) = unsearched.pop_front() {
                let transactions = client::get_transparent_address_transactions(
                    fetch_request_sender.clone(),
                    consensus_parameters,
                    &receiver,
                    required.clone(),
                )
                .await?;
                let Some(earliest_height) = transactions.iter().map(|(height, _)| *height).min()
                else {
                    continue;
                };
                for (height, transaction) in &transactions {
                    findings
                        .scan_targets
                        .insert(ScanTarget::internal(*height, transaction.txid()));
                }
                unsearched.extend(
                    pass.record_payment(&mut findings, address_id, earliest_height)
                        .map_err(SyncError::TransparentAddressBookError)?
                        .into_iter()
                        .filter(|(_, receiver)| receiver.legacy().is_none()),
                );
            }

            record_findings(
                consensus_parameters,
                &wallet,
                fetch_request_sender,
                ufvks,
                pass.book.watched().collect(),
                findings,
                pass.floor_after(required.end - BLOCK_BELOW),
            )
            .await?;
        }
    }
    session.first_scan_done = true;
    session.reread_due = false;

    Ok(())
}

/// - Takes the wallet's read lock for the requests, then its write lock for the writes.
/// - Requests each transaction of `findings` in a block that a scan task has passed.
/// - Writes the findings and the post-quantum scan floor to the wallet, and sets its save flag.
async fn record_findings<W>(
    consensus_parameters: &impl consensus::Parameters,
    wallet: &RwLock<W>,
    fetch_request_sender: mpsc::UnboundedSender<FetchRequest>,
    ufvks: &HashMap<AccountId, UnifiedFullViewingKey>,
    watched: ReceiverIds,
    mut findings: Findings,
    pq_scan_floor: BlockHeight,
) -> Result<(), SyncError<W::Error>>
where
    W: SyncBlocks + SyncTransactions + SyncOutPoints,
{
    let wallet_guard = wallet.read().await;
    let scan_ranges = wallet_guard
        .get_sync_state()
        .map_err(SyncError::WalletError)?
        .scan_ranges();
    let (awaiting_a_scan_task, passed_by_scan_tasks): (BTreeSet<ScanTarget>, BTreeSet<ScanTarget>) =
        findings
            .scan_targets
            .iter()
            .copied()
            .partition(|scan_target| awaits_a_scan_task(scan_ranges, scan_target.block_height()));
    let scanned_here = spend::scan_evaded_transactions(
        fetch_request_sender,
        consensus_parameters,
        &*wallet_guard,
        ufvks,
        passed_by_scan_tasks.into_iter(),
        &BTreeMap::new(),
        &HashMap::new(),
        watched,
        &mut findings.outpoints,
    )
    .await?;
    drop(wallet_guard);

    write_findings(
        &mut *wallet.write().await,
        findings,
        scanned_here,
        awaiting_a_scan_task,
        pq_scan_floor,
    )
}

fn write_findings<W>(
    wallet: &mut W,
    mut findings: Findings,
    scanned_here: HashMap<TxId, crate::wallet::TransactionRecord>,
    awaiting_a_scan_task: BTreeSet<ScanTarget>,
    pq_scan_floor: BlockHeight,
) -> Result<(), SyncError<W::Error>>
where
    W: SyncTransactions + SyncOutPoints,
{
    wallet
        .extend_wallet_transactions(scanned_here)
        .map_err(SyncError::WalletError)?;

    let wallet_book = wallet
        .get_transparent_address_book_mut()
        .map_err(SyncError::WalletError)?;
    for address_id in findings.used {
        let _read_on_the_copy = wallet_book
            .record_use(address_id)
            .map_err(SyncError::TransparentAddressBookError)?;
    }
    for address_id in findings.settled {
        let _read_on_the_copy = wallet_book
            .record_settled(address_id)
            .map_err(SyncError::TransparentAddressBookError)?;
    }
    wallet
        .append_outpoints(&mut findings.outpoints)
        .map_err(SyncError::WalletError)?;
    let sync_state = wallet
        .get_sync_state_mut()
        .map_err(SyncError::WalletError)?;
    for scan_target in awaiting_a_scan_task {
        sync_state.insert_scan_target(scan_target);
    }
    sync_state.set_pq_scan_floor(pq_scan_floor);
    wallet.set_save_flag().map_err(SyncError::WalletError)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NU8_ACTIVATION: u32 = 100;
    const FIRST_UNREAD: u32 = 90;
    const UNREAD_END: u32 = 120;

    fn rule() -> blockchain::PqScanRule {
        blockchain::PqScanRule::of(&blockchain::local_network(&[(
            consensus::NetworkUpgrade::Nu8,
            NU8_ACTIVATION,
        )]))
    }

    fn unread() -> Range<BlockHeight> {
        BlockHeight::from_u32(FIRST_UNREAD)..BlockHeight::from_u32(UNREAD_END)
    }

    fn required() -> Range<BlockHeight> {
        BlockHeight::from_u32(NU8_ACTIVATION)..BlockHeight::from_u32(UNREAD_END)
    }

    fn support(compact: bool, address_lookups: bool) -> client::PqSupport {
        client::PqSupport {
            address_lookups,
            compact,
        }
    }

    #[test]
    fn a_wallet_without_post_quantum_keys_scans_nothing_on_any_server() {
        for (compact, address_lookups) in
            [(true, true), (true, false), (false, true), (false, false)]
        {
            let capability = PqScanCapability::of(false, support(compact, address_lookups));

            assert_eq!(capability, PqScanCapability::NoKeys);
            assert_eq!(
                pq_scan_step(&rule(), capability, unread()),
                PqScanStep::Nothing
            );
        }
    }

    #[test]
    fn compact_data_is_read_wherever_the_server_serves_it() {
        for address_lookups in [true, false] {
            let capability = PqScanCapability::of(true, support(true, address_lookups));

            assert_eq!(
                pq_scan_step(&rule(), capability, unread()),
                PqScanStep::Compact(required())
            );
        }
    }

    #[test]
    fn lookups_are_the_fallback_of_a_server_without_compact_data() {
        let capability = PqScanCapability::of(true, support(false, true));

        assert_eq!(capability, PqScanCapability::LookupsOnly);
        assert_eq!(
            pq_scan_step(&rule(), capability, unread()),
            PqScanStep::Lookups(required())
        );
    }

    #[test]
    fn a_server_without_post_quantum_data_is_refused_for_the_required_heights() {
        let capability = PqScanCapability::of(true, support(false, false));

        assert_eq!(capability, PqScanCapability::Unserved);
        assert_eq!(
            pq_scan_step(&rule(), capability, unread()),
            PqScanStep::Refuse(required())
        );
    }

    #[test]
    fn heights_below_nu8_activation_require_no_step_of_any_capability() {
        let below_activation =
            BlockHeight::from_u32(FIRST_UNREAD)..BlockHeight::from_u32(NU8_ACTIVATION);

        for capability in [
            PqScanCapability::CompactAndLookups,
            PqScanCapability::CompactOnly,
            PqScanCapability::LookupsOnly,
            PqScanCapability::Unserved,
        ] {
            assert_eq!(
                pq_scan_step(&rule(), capability, below_activation.clone()),
                PqScanStep::Nothing
            );
        }
    }

    const LOW_FLOOR: u32 = 5;
    const FLOOR: u32 = 5_000;
    const CHAIN_HEIGHT: u32 = 5_010;
    const READ_TIP_HEIGHT: u32 = 5_005;
    const READ_TIP_HASH: [u8; 32] = [7; 32];
    const OTHER_HASH: [u8; 32] = [8; 32];

    fn first_unread_of(floor: Option<u32>, rereads_the_reorg_window: bool) -> BlockHeight {
        first_unread(
            floor.map(BlockHeight::from_u32),
            BlockHeight::from_u32(CHAIN_HEIGHT),
            rereads_the_reorg_window,
        )
    }

    #[test]
    fn a_wallet_without_a_floor_reads_from_the_first_block() {
        assert_eq!(first_unread_of(None, false), consensus::H0);
        assert_eq!(first_unread_of(None, true), consensus::H0);
    }

    #[test]
    fn a_scan_reads_from_the_block_above_its_floor() {
        assert_eq!(
            first_unread_of(Some(FLOOR), false),
            BlockHeight::from_u32(FLOOR + BLOCK_BELOW)
        );
    }

    #[test]
    fn a_scan_that_rereads_the_reorg_window_starts_at_its_first_block() {
        assert_eq!(
            first_unread_of(Some(FLOOR), true),
            BlockHeight::from_u32(CHAIN_HEIGHT - MAX_REORG_ALLOWANCE + BLOCK_BELOW)
        );
    }

    #[test]
    fn a_floor_below_the_reorg_window_is_not_raised_by_a_reread() {
        assert_eq!(
            first_unread_of(Some(LOW_FLOOR), true),
            BlockHeight::from_u32(LOW_FLOOR + BLOCK_BELOW)
        );
    }

    fn state_of(
        chain_height: u32,
        wallet_block_hash: Option<[u8; 32]>,
        highest_scanned_height: Option<u32>,
    ) -> ReadTipState {
        read_tip_state(
            &ReadTip {
                height: BlockHeight::from_u32(READ_TIP_HEIGHT),
                hash: READ_TIP_HASH.to_vec(),
            },
            BlockHeight::from_u32(chain_height),
            wallet_block_hash.map(BlockHash),
            highest_scanned_height.map(BlockHeight::from_u32),
        )
    }

    #[test]
    fn a_read_tip_above_the_chain_height_is_replaced() {
        assert_eq!(
            state_of(READ_TIP_HEIGHT - BLOCK_BELOW, Some(READ_TIP_HASH), None),
            ReadTipState::Replaced
        );
    }

    #[test]
    fn a_read_tip_is_judged_by_the_hash_of_the_wallet_block_at_its_height() {
        assert_eq!(
            state_of(CHAIN_HEIGHT, Some(READ_TIP_HASH), None),
            ReadTipState::Confirmed
        );
        assert_eq!(
            state_of(CHAIN_HEIGHT, Some(OTHER_HASH), None),
            ReadTipState::Replaced
        );
    }

    #[test]
    fn a_read_tip_without_a_wallet_block_is_unverified_until_scan_tasks_pass_it() {
        assert_eq!(state_of(CHAIN_HEIGHT, None, None), ReadTipState::Unverified);
        assert_eq!(
            state_of(CHAIN_HEIGHT, None, Some(READ_TIP_HEIGHT - BLOCK_BELOW)),
            ReadTipState::Unverified
        );
        assert_eq!(
            state_of(CHAIN_HEIGHT, None, Some(READ_TIP_HEIGHT)),
            ReadTipState::Confirmed
        );
    }

    #[test]
    fn a_height_awaits_a_scan_task_only_in_an_idle_unscanned_range() {
        let height = BlockHeight::from_u32(READ_TIP_HEIGHT);
        let range_at = |priority| {
            [ScanRange::from_parts(
                BlockHeight::from_u32(FLOOR)..BlockHeight::from_u32(CHAIN_HEIGHT),
                priority,
            )]
        };

        assert!(awaits_a_scan_task(
            &range_at(zl_common::sync::ScanPriority::Historic),
            height
        ));
        assert!(!awaits_a_scan_task(
            &range_at(zl_common::sync::ScanPriority::Scanning),
            height
        ));
        assert!(!awaits_a_scan_task(
            &range_at(zl_common::sync::ScanPriority::Scanned),
            height
        ));
        assert!(!awaits_a_scan_task(&[], height));
    }

    #[test]
    fn a_read_tip_holds_the_height_and_the_hash_of_its_compact_block() {
        let compact_block = protocol::CompactBlock {
            height: u64::from(READ_TIP_HEIGHT),
            hash: READ_TIP_HASH.to_vec(),
            ..Default::default()
        };

        let read_tip = read_tip(&compact_block);

        assert_eq!(read_tip.height, BlockHeight::from_u32(READ_TIP_HEIGHT));
        assert_eq!(read_tip.hash, READ_TIP_HASH.to_vec());
    }
}
