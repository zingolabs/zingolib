use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

use tokio::sync::{RwLock, mpsc};

use zcash_keys::keys::transparent::window::SETTLEMENT_DEPTH;
use zcash_primitives::transaction::TxId;
use zcash_protocol::consensus::{self, BlockHeight};
use zl_common::address_book::{BookError, TransparentAddressBook};
use zl_common::blockchain;

use crate::client::{self, FetchRequest};
use crate::engine::SyncStateOps;
use crate::error::{ServerError, SyncError};
use crate::keys::transparent::{TransparentAddressId, TransparentScope};
use crate::protocol;
use crate::scan::task;
use crate::utils::{block, transaction};
use crate::wallet::traits::{SyncBlocks, SyncOutPoints, SyncTransactions, SyncWallet};
use crate::wallet::{OutputId, OutputInterface};

use super::{PqScanUnserved, ScanPriority, ScanRange, state};

const PQ_SCAN_BLOCKS_PER_REQUEST: u32 = 1_000;
const FIRST_CONFIRMATION: u32 = 1;
const BLOCK_BELOW: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PqScanCapability {
    NoKeys,
    Compact,
    Unserved,
}

impl PqScanCapability {
    pub(crate) fn of(book: &TransparentAddressBook, support: client::PqSupport) -> Self {
        let holds_pq_keys = book
            .watched()
            .any(|(_, receiver)| receiver.legacy().is_none());

        Self::from_parts(holds_pq_keys, support)
    }

    fn from_parts(holds_pq_keys: bool, support: client::PqSupport) -> Self {
        match (holds_pq_keys, support.compact) {
            (false, _) => Self::NoKeys,
            (true, true) => Self::Compact,
            (true, false) => Self::Unserved,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PqScanStep {
    Nothing,
    Compact(Range<BlockHeight>),
    Unserved(Range<BlockHeight>),
}

pub(crate) fn pq_scan_step(
    rule: blockchain::PqScanRule,
    capability: PqScanCapability,
    heights: Range<BlockHeight>,
) -> PqScanStep {
    let Some(required) = rule.required_in(heights) else {
        return PqScanStep::Nothing;
    };

    match capability {
        PqScanCapability::NoKeys => PqScanStep::Nothing,
        PqScanCapability::Compact => PqScanStep::Compact(required),
        PqScanCapability::Unserved => PqScanStep::Unserved(required),
    }
}

pub(crate) struct Session {
    rule: blockchain::PqScanRule,
    capability: PqScanCapability,
    discovered_through: Option<BlockHeight>,
    discovery: PqDiscovery,
}

impl Session {
    pub(crate) fn of(rule: blockchain::PqScanRule, capability: PqScanCapability) -> Self {
        Self {
            rule,
            capability,
            discovered_through: None,
            discovery: PqDiscovery::Complete,
        }
    }

    pub(crate) fn awaits_scan_tasks(&self) -> bool {
        self.discovery == PqDiscovery::AwaitsScanTasks
    }

    pub(crate) fn unserved(&self) -> Option<PqScanUnserved> {
        match self.discovery {
            PqDiscovery::Unserved(unserved) => Some(unserved),
            PqDiscovery::Complete | PqDiscovery::AwaitsScanTasks => None,
        }
    }

    /// - Runs [`discover`] where the chain height changed or the last discovery awaits scan tasks.
    /// - Logs a warning where the server serves no post-quantum compact data.
    pub(crate) async fn discover<W>(
        &mut self,
        consensus_parameters: &impl consensus::Parameters,
        wallet: Arc<RwLock<W>>,
        fetch_request_sender: mpsc::UnboundedSender<FetchRequest>,
        chain_height: BlockHeight,
    ) -> Result<(), SyncError<W::Error>>
    where
        W: SyncWallet + SyncBlocks + SyncTransactions + SyncOutPoints,
    {
        if !self.awaits_scan_tasks() && self.discovered_through == Some(chain_height) {
            return Ok(());
        }
        tracing::debug!("Sync stage: discovering post-quantum transparent data.");
        self.discovery = discover(
            consensus_parameters,
            wallet,
            fetch_request_sender,
            self.rule,
            self.capability,
            chain_height,
        )
        .await?;
        self.discovered_through = Some(chain_height);
        if let Some(unserved) = self.unserved() {
            tracing::warn!(
                "The server serves no post-quantum transparent data for blocks {} to {}.",
                unserved.first,
                unserved.last
            );
        }

        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PqDiscovery {
    Complete,
    AwaitsScanTasks,
    Unserved(PqScanUnserved),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reopening {
    Nothing,
    AwaitsScanTasks,
    FromScanned(BlockHeight),
}

fn first_unread(pq_scan_floor: Option<BlockHeight>) -> BlockHeight {
    pq_scan_floor.map_or(consensus::H0, |floor| floor + BLOCK_BELOW)
}

fn rescan_from(missing: &BTreeSet<BlockHeight>, scan_ranges: &[ScanRange]) -> Option<BlockHeight> {
    let first_without_a_range = scan_ranges
        .last()
        .map_or(consensus::H0, |scan_range| scan_range.block_range().end);
    let will_be_scanned = |height: &BlockHeight| {
        *height >= first_without_a_range
            || scan_ranges.iter().any(|scan_range| {
                scan_range.block_range().contains(height) && scan_range.priority().awaits_scan()
            })
    };

    missing
        .iter()
        .copied()
        .find(|height| !will_be_scanned(height))
}

fn reopening(missing: &BTreeSet<BlockHeight>, scan_ranges: &[ScanRange]) -> Reopening {
    let Some(from_height) = rescan_from(missing, scan_ranges) else {
        return Reopening::Nothing;
    };
    let a_task_is_in_flight = scan_ranges.iter().any(|scan_range| {
        matches!(
            scan_range.priority(),
            ScanPriority::Scanning | ScanPriority::RefetchingNullifiers
        )
    });

    if a_task_is_in_flight {
        Reopening::AwaitsScanTasks
    } else {
        Reopening::FromScanned(from_height)
    }
}

struct Pass {
    book: TransparentAddressBook,
    chain_height: BlockHeight,
    confirmed_transactions: HashSet<TxId>,
    spends_of_held_outputs: HashMap<OutputId, Option<TxId>>,
    spends_awaiting_detection: HashSet<OutputId>,
    missing: BTreeSet<BlockHeight>,
    earliest_unsettled_payment: Option<BlockHeight>,
}

#[derive(Default)]
struct Findings {
    used: BTreeSet<TransparentAddressId>,
    settled: BTreeSet<TransparentAddressId>,
}

impl Pass {
    fn of<W>(wallet: &W, chain_height: BlockHeight) -> Result<Self, W::Error>
    where
        W: SyncWallet + SyncTransactions + SyncOutPoints,
    {
        let confirmed = || {
            wallet.get_wallet_transactions().map(|transactions| {
                transactions
                    .values()
                    .filter(|transaction| transaction.status().is_confirmed())
            })
        };

        Ok(Self {
            book: wallet.get_transparent_address_book()?.clone(),
            chain_height,
            confirmed_transactions: confirmed()?.map(|transaction| transaction.txid()).collect(),
            spends_of_held_outputs: confirmed()?
                .flat_map(|transaction| transaction.transparent_outputs())
                .map(|output| (output.output_id(), output.spending_transaction()))
                .collect(),
            spends_awaiting_detection: wallet.get_outpoints()?.keys().copied().collect(),
            missing: BTreeSet::new(),
            earliest_unsettled_payment: None,
        })
    }

    fn read_payment(
        &mut self,
        findings: &mut Findings,
        address_id: TransparentAddressId,
        height: BlockHeight,
    ) -> Result<(), BookError> {
        if findings.used.insert(address_id) {
            let _watched_from_the_next_output_on = self.book.record_use(address_id)?;
        }
        if address_id.scope() != TransparentScope::PQExternal {
            return Ok(());
        }

        let settled = height <= self.chain_height
            && self.chain_height - height + FIRST_CONFIRMATION >= SETTLEMENT_DEPTH;
        if !settled {
            self.earliest_unsettled_payment = Some(
                self.earliest_unsettled_payment
                    .map_or(height, |earliest| earliest.min(height)),
            );
        } else if findings.settled.insert(address_id) {
            let _watched_from_the_next_output_on = self.book.record_settled(address_id)?;
        }

        Ok(())
    }

    fn read_block(
        &mut self,
        findings: &mut Findings,
        compact_block: &protocol::CompactBlock,
    ) -> Result<(), BookError> {
        let height = block::get_compact_height(compact_block);
        for compact_transaction in &compact_block.vtx {
            let txid = transaction::get_compact_txid(compact_transaction);
            for (output_id, receiver) in transaction::pq_payments(compact_transaction) {
                let Some(address_id) = self.book.id_of(&receiver) else {
                    continue;
                };
                self.spends_of_held_outputs
                    .entry(output_id)
                    .or_insert_with(|| {
                        self.missing.insert(height);
                        None
                    });
                self.read_payment(findings, address_id, height)?;
            }
            for prevout in transaction::pq_spends(compact_transaction) {
                let Some(recorded_spend) = self.spends_of_held_outputs.get(&prevout) else {
                    continue;
                };
                let recorded =
                    *recorded_spend == Some(txid) && self.confirmed_transactions.contains(&txid);
                if !recorded && !self.spends_awaiting_detection.contains(&prevout) {
                    self.missing.insert(height);
                }
            }
        }

        Ok(())
    }

    fn floor_after(
        &self,
        read_through: BlockHeight,
        rescan_from: Option<BlockHeight>,
    ) -> BlockHeight {
        self.earliest_unsettled_payment
            .into_iter()
            .chain(rescan_from)
            .map(|height| height - BLOCK_BELOW)
            .fold(read_through, BlockHeight::min)
    }
}

async fn read_compact_blocks(
    fetch_request_sender: mpsc::UnboundedSender<FetchRequest>,
    heights: &Range<BlockHeight>,
) -> Result<Vec<protocol::CompactBlock>, ServerError> {
    let Some(block_span) = protocol::BlockSpan::of(heights) else {
        return Ok(Vec::new());
    };
    let compact_blocks =
        client::get_pq_compact_blocks(fetch_request_sender.clone(), block_span).await;
    let checked = compact_blocks.and_then(|compact_blocks| {
        match first_missing_height(&compact_blocks, heights) {
            Some(missing) => Err(ServerError::BlockRangeIncomplete { missing }),
            None => Ok(compact_blocks),
        }
    });

    match checked {
        Ok(compact_blocks) => Ok(compact_blocks),
        Err(error) => Err(task::fetch_failure(fetch_request_sender, heights, error).await),
    }
}

fn first_missing_height(
    compact_blocks: &[protocol::CompactBlock],
    heights: &Range<BlockHeight>,
) -> Option<BlockHeight> {
    let mut served = compact_blocks.iter().map(block::get_compact_height);

    (u32::from(heights.start)..u32::from(heights.end))
        .map(BlockHeight::from_u32)
        .find(|height| served.next() != Some(*height))
}

/// - Takes the wallet's read lock, and its write lock once per block range request and once to reopen scan ranges.
/// - Requests compact blocks that name only the post-quantum transparent pool, with the wallet unlocked.
/// - Writes receiver use and settlement and the post-quantum scan floor to the wallet, and sets its save flag.
/// - Reopens the scan ranges from the lowest payment or spend that the wallet lacks and no scan task will reach.
async fn discover<W>(
    consensus_parameters: &impl consensus::Parameters,
    wallet: Arc<RwLock<W>>,
    fetch_request_sender: mpsc::UnboundedSender<FetchRequest>,
    rule: blockchain::PqScanRule,
    capability: PqScanCapability,
    chain_height: BlockHeight,
) -> Result<PqDiscovery, SyncError<W::Error>>
where
    W: SyncWallet + SyncBlocks + SyncTransactions + SyncOutPoints,
{
    let wallet_guard = wallet.read().await;
    let pq_scan_floor = wallet_guard
        .get_sync_state()
        .map_err(SyncError::WalletError)?
        .pq_scan_floor();
    let step = pq_scan_step(
        rule,
        capability,
        first_unread(pq_scan_floor)..chain_height + BLOCK_BELOW,
    );
    let required = match step {
        PqScanStep::Nothing => return Ok(PqDiscovery::Complete),
        PqScanStep::Unserved(required) => {
            return Ok(PqDiscovery::Unserved(PqScanUnserved {
                first: required.start,
                last: required.end - BLOCK_BELOW,
            }));
        }
        PqScanStep::Compact(required) => required,
    };
    let mut pass = Pass::of(&*wallet_guard, chain_height).map_err(SyncError::WalletError)?;
    drop(wallet_guard);

    let mut findings = Findings::default();
    let mut next = required.start;
    while next < required.end {
        let request_end = (next + PQ_SCAN_BLOCKS_PER_REQUEST).min(required.end);
        let compact_blocks =
            read_compact_blocks(fetch_request_sender.clone(), &(next..request_end)).await?;
        for compact_block in &compact_blocks {
            pass.read_block(&mut findings, compact_block)
                .map_err(SyncError::TransparentAddressBookError)?;
        }
        record_findings(
            &mut *wallet.write().await,
            &pass,
            &findings,
            request_end - BLOCK_BELOW,
        )?;
        next = request_end;
    }

    reconcile(
        consensus_parameters,
        &wallet,
        fetch_request_sender,
        &pass,
        chain_height,
    )
    .await
}

fn record_findings<W>(
    wallet: &mut W,
    pass: &Pass,
    findings: &Findings,
    read_through: BlockHeight,
) -> Result<(), SyncError<W::Error>>
where
    W: SyncWallet,
{
    let wallet_book = wallet
        .get_transparent_address_book_mut()
        .map_err(SyncError::WalletError)?;
    for address_id in &findings.used {
        let _read_on_the_copy = wallet_book
            .record_use(*address_id)
            .map_err(SyncError::TransparentAddressBookError)?;
    }
    for address_id in &findings.settled {
        let _read_on_the_copy = wallet_book
            .record_settled(*address_id)
            .map_err(SyncError::TransparentAddressBookError)?;
    }
    let sync_state = wallet
        .get_sync_state_mut()
        .map_err(SyncError::WalletError)?;
    let rescan_from = rescan_from(&pass.missing, sync_state.scan_ranges());
    sync_state.set_pq_scan_floor(pass.floor_after(read_through, rescan_from));
    wallet.set_save_flag().map_err(SyncError::WalletError)
}

async fn reconcile<W>(
    consensus_parameters: &impl consensus::Parameters,
    wallet: &RwLock<W>,
    fetch_request_sender: mpsc::UnboundedSender<FetchRequest>,
    pass: &Pass,
    chain_height: BlockHeight,
) -> Result<PqDiscovery, SyncError<W::Error>>
where
    W: SyncWallet + SyncBlocks + SyncTransactions + SyncOutPoints,
{
    let wallet_guard = wallet.read().await;
    let reopening = reopening(
        &pass.missing,
        wallet_guard
            .get_sync_state()
            .map_err(SyncError::WalletError)?
            .scan_ranges(),
    );
    let missing_block_bound = match reopening {
        Reopening::FromScanned(from_height) => {
            state::missing_block_bound_height(&*wallet_guard, from_height)
        }
        _ => None,
    };
    drop(wallet_guard);

    match reopening {
        Reopening::Nothing => return Ok(PqDiscovery::Complete),
        Reopening::AwaitsScanTasks => return Ok(PqDiscovery::AwaitsScanTasks),
        Reopening::FromScanned(from_height) => {
            tracing::info!("Rescanning from {from_height} for post-quantum transparent data.");
            let block_bound = match missing_block_bound {
                Some(height) => Some(
                    state::fetch_wallet_block(consensus_parameters, fetch_request_sender, height)
                        .await?,
                ),
                None => None,
            };
            state::reopen_scan_ranges_from(&mut *wallet.write().await, from_height, block_bound)
                .map_err(SyncError::WalletError)?;
        }
    }

    let mut wallet_guard = wallet.write().await;
    wallet_guard
        .get_sync_state_mut()
        .map_err(SyncError::WalletError)?
        .set_pq_scan_floor(pass.floor_after(chain_height, None));
    wallet_guard
        .set_save_flag()
        .map_err(SyncError::WalletError)?;

    Ok(PqDiscovery::Complete)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NU8_ACTIVATION: u32 = 100;
    const BELOW_ACTIVATION: u32 = 90;
    const HEIGHTS_END: u32 = 120;
    const BIRTHDAY: u32 = 200;
    const PAYMENT: u32 = 250;
    const CHAIN_HEIGHT: u32 = 299;

    fn at(height: u32) -> BlockHeight {
        BlockHeight::from_u32(height)
    }

    fn rule() -> blockchain::PqScanRule {
        blockchain::PqScanRule::of(
            &blockchain::local_network(&[(consensus::NetworkUpgrade::Nu8, NU8_ACTIVATION)]),
            consensus::H0,
        )
    }

    fn range_at(start: u32, end: u32, priority: ScanPriority) -> ScanRange {
        ScanRange::from_parts(at(start)..at(end), priority)
    }

    fn whole_wallet_at(priority: ScanPriority) -> [ScanRange; 1] {
        [range_at(BIRTHDAY, CHAIN_HEIGHT + BLOCK_BELOW, priority)]
    }

    fn reopening_for(height: u32, scan_ranges: &[ScanRange]) -> Reopening {
        reopening(&BTreeSet::from([at(height)]), scan_ranges)
    }

    #[test]
    fn each_capability_takes_its_own_step_over_the_required_heights() {
        let required = at(NU8_ACTIVATION)..at(HEIGHTS_END);
        for (holds_pq_keys, compact, step) in [
            (false, false, PqScanStep::Nothing),
            (false, true, PqScanStep::Nothing),
            (true, true, PqScanStep::Compact(required.clone())),
            (true, false, PqScanStep::Unserved(required)),
        ] {
            let capability =
                PqScanCapability::from_parts(holds_pq_keys, client::PqSupport { compact });

            assert_eq!(
                pq_scan_step(rule(), capability, at(BELOW_ACTIVATION)..at(HEIGHTS_END)),
                step
            );
            assert_eq!(
                pq_scan_step(rule(), capability, at(BELOW_ACTIVATION)..at(NU8_ACTIVATION)),
                PqScanStep::Nothing
            );
        }
    }

    #[test]
    fn a_payment_in_a_range_that_awaits_its_scan_reopens_nothing() {
        assert_eq!(
            reopening_for(PAYMENT, &whole_wallet_at(ScanPriority::Historic)),
            Reopening::Nothing
        );
    }

    #[test]
    fn a_payment_above_every_range_reopens_nothing() {
        assert_eq!(
            reopening_for(
                CHAIN_HEIGHT + BLOCK_BELOW,
                &whole_wallet_at(ScanPriority::Scanned)
            ),
            Reopening::Nothing
        );
        assert_eq!(reopening_for(BIRTHDAY, &[]), Reopening::Nothing);
    }

    #[test]
    fn a_payment_in_a_scanned_range_reopens_from_its_height() {
        assert_eq!(
            reopening_for(PAYMENT, &whole_wallet_at(ScanPriority::Scanned)),
            Reopening::FromScanned(at(PAYMENT))
        );
    }

    #[test]
    fn a_task_in_flight_postpones_every_reopening() {
        for in_flight in [ScanPriority::Scanning, ScanPriority::RefetchingNullifiers] {
            let scan_ranges = [
                range_at(BIRTHDAY, PAYMENT + BLOCK_BELOW, ScanPriority::Scanned),
                range_at(PAYMENT + BLOCK_BELOW, CHAIN_HEIGHT + BLOCK_BELOW, in_flight),
            ];

            assert_eq!(
                reopening_for(PAYMENT, &scan_ranges),
                Reopening::AwaitsScanTasks
            );
        }
    }

    #[test]
    fn the_first_height_the_server_leaves_out_is_reported() {
        let served = |heights: &[u32]| -> Vec<protocol::CompactBlock> {
            heights
                .iter()
                .map(|height| protocol::CompactBlock {
                    height: u64::from(*height),
                    ..Default::default()
                })
                .collect()
        };
        let requested = at(5)..at(8);

        assert_eq!(first_missing_height(&served(&[5, 6, 7]), &requested), None);
        assert_eq!(
            first_missing_height(&served(&[5, 7]), &requested),
            Some(at(6))
        );
        assert_eq!(
            first_missing_height(&served(&[5, 6]), &requested),
            Some(at(7))
        );
    }
}
