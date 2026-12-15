use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::ops::Range;
use std::sync::Arc;

use tokio::sync::{RwLock, mpsc};

use zcash_address::unified::{PqP2shReceiver, PqScheme};
use zcash_keys::address::TransparentReceiver;
use zcash_keys::keys::transparent::window::SETTLEMENT_DEPTH;
use zcash_primitives::transaction::TxId;
use zcash_protocol::consensus::{self, BlockHeight};
use zcash_transparent::bundle::pq;
use zl_common::address_book::{BookError, TransparentAddressBook};
use zl_common::blockchain;

use crate::client::{self, FetchRequest};
use crate::engine::{ScanTargetOps, SyncStateOps};
use crate::error::{ServerError, SyncError};
use crate::keys::transparent::{TransparentAddressId, TransparentScope};
use crate::protocol;
use crate::utils::{block, transaction};
use crate::wallet::traits::{SyncOutPoints, SyncTransactions};
use crate::wallet::{OutputId, ScanTarget};

use super::spend;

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

/// - Takes the wallet's read lock once, and its write lock once per block range request.
/// - Requests compact blocks that name only the post-quantum transparent pool, or the history of each watched
///   post-quantum receiver from a server without them.
/// - Writes scan targets, outpoints, receiver use and settlement, and the post-quantum scan floor to the wallet,
///   and sets its save flag.
pub(crate) async fn scan<W>(
    consensus_parameters: &impl consensus::Parameters,
    wallet: Arc<RwLock<W>>,
    fetch_request_sender: mpsc::UnboundedSender<FetchRequest>,
    pq_support: client::PqSupport,
    chain_height: BlockHeight,
) -> Result<(), SyncError<W::Error>>
where
    W: SyncTransactions + SyncOutPoints,
{
    let wallet_guard = wallet.read().await;
    let book = wallet_guard
        .get_transparent_address_book()
        .map_err(SyncError::WalletError)?
        .clone();
    let sync_state = wallet_guard
        .get_sync_state()
        .map_err(SyncError::WalletError)?;
    let first_unread = match sync_state.pq_scan_floor() {
        Some(floor) => floor + BLOCK_BELOW,
        None => wallet_guard
            .get_birthday()
            .map_err(SyncError::WalletError)?,
    };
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
        PqScanStep::Nothing => Ok(()),
        PqScanStep::Refuse(required) => Err(SyncError::PqScanUnserved {
            first: required.start,
            last: required.end - BLOCK_BELOW,
        }),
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

                write_findings(
                    &mut *wallet.write().await,
                    findings,
                    pass.floor_after(request_end - BLOCK_BELOW),
                )?;
                next = request_end;
            }

            Ok(())
        }
        PqScanStep::Lookups(required) => {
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

            write_findings(
                &mut *wallet.write().await,
                findings,
                pass.floor_after(required.end - BLOCK_BELOW),
            )
        }
    }
}

fn write_findings<W>(
    wallet: &mut W,
    mut findings: Findings,
    pq_scan_floor: BlockHeight,
) -> Result<(), SyncError<W::Error>>
where
    W: SyncOutPoints,
{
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
    for scan_target in findings.scan_targets {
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
}
