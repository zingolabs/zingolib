use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::Arc;

use tokio::sync::{RwLock, mpsc};

use zcash_keys::address::TransparentReceiver;
use zcash_primitives::transaction::TxId;
use zcash_protocol::consensus::{self, BlockHeight, NetworkUpgrade};
use zl_common::address_book::ReceiverIds;

use crate::client::{self, FetchRequest};
use crate::config::TransparentAddressDiscovery;
use crate::engine::{ScanTargetOps, SyncStateOps, TransactionRecordOps};
use crate::error::SyncError;
use crate::keys::transparent::TransparentAddressId;
use crate::scan::{DecryptedNoteData, transactions::scan_transactions};
use crate::wallet::traits::{SyncBlocks, SyncOutPoints, SyncTransactions, SyncWallet};
use crate::wallet::{OutputInterface, ScanTarget, TransactionRecord};

use super::{MAX_REORG_ALLOWANCE, ScanRange, spend};

/// Discovers all addresses in use by the wallet and stores `scan_targets` for any new relevant transactions to scan
/// transparent bundles.
/// `last_known_chain_height` should be the value before updating to latest chain height.
/// The search starts at the height returned by [`discovery_start_height`].
///
/// - Searches every receiver the wallet's address book watches
/// - Receiver found in use → `record_use` (lookahead window moves), newly watched receivers searched in turn
// TODO: improve this to not make all the calls at once
pub(crate) async fn address_discovery<
    W: SyncWallet + SyncBlocks + SyncTransactions + SyncOutPoints,
>(
    consensus_parameters: &impl consensus::Parameters,
    wallet: Arc<RwLock<W>>,
    fetch_request_sender: mpsc::UnboundedSender<FetchRequest>,
    last_known_chain_height: BlockHeight,
    chain_height: BlockHeight,
    config: TransparentAddressDiscovery,
) -> Result<(), SyncError<W::Error>> {
    let legacy_searched = config.scopes.external || config.scopes.internal || config.scopes.refund;
    // post-quantum receiver searched from NU8 on (no post-quantum output exists before it)
    let post_quantum_searched =
        consensus_parameters.is_nu_active(NetworkUpgrade::Nu8, chain_height);
    if !legacy_searched && !post_quantum_searched {
        return Ok(());
    }

    let wallet_guard = wallet.read().await;
    // copy (wallet lock not held across server calls)
    let mut book = wallet_guard
        .get_transparent_address_book()
        .map_err(SyncError::WalletError)?
        .clone();
    let sync_state = wallet_guard
        .get_sync_state()
        .map_err(SyncError::WalletError)?;
    let transparent_scan_floor = sync_state.transparent_scan_floor();
    let scan_ranges = sync_state.scan_ranges().to_vec();
    drop(wallet_guard);
    let mut scan_targets: BTreeSet<ScanTarget> = BTreeSet::new();
    let mut unscannable: BTreeSet<(TransparentAddressId, ScanTarget)> = BTreeSet::new();

    // receivers added by `set_discovery` = part of `watched()` below
    let _searched_with_the_watch_set = book
        .set_discovery(config.clone())
        .map_err(SyncError::TransparentAddressBookError)?;
    let mut unsearched: VecDeque<(TransparentAddressId, TransparentReceiver)> =
        book.watched().collect();
    let mut used: BTreeSet<TransparentAddressId> = BTreeSet::new();
    while let Some((address_id, receiver)) = unsearched.pop_front() {
        let searched = if receiver.legacy().is_some() {
            legacy_searched
        } else {
            post_quantum_searched
        };
        if !searched {
            continue;
        }
        let Some(start) = discovery_start_height(
            consensus_parameters,
            &receiver,
            last_known_chain_height,
            transparent_scan_floor,
        ) else {
            continue;
        };
        let transactions = client::get_transparent_address_transactions(
            fetch_request_sender.clone(),
            consensus_parameters,
            &receiver,
            start..chain_height + 1,
        )
        .await?;
        if transactions.is_empty() {
            continue;
        }

        // The transaction is not scanned here, instead the scan target is stored to be later sent to a scan task for these reasons:
        // - We must search for all relevant transactions MAX_REORG_ALLOWANCE blocks below wallet height in case of re-org.
        // These would be scanned again which would be inefficient
        // - In case of re-org, any scanned transactions with heights within the re-org range would be wrongly invalidated
        // - The scan target will cause the surrounding range to be set to high priority which will often also contain shielded notes
        // relevant to the wallet
        // - Scanning a transaction without scanning the surrounding range of compact blocks in the context of a scan task creates
        // complications. Instead of writing all the information into a wallet transaction once, it would result in "incomplete"
        // transactions that only contain transparent outputs and must be updated with shielded notes and other data when scanned.
        // - We would need to add additional processing here to fetch the compact block for transaction metadata such as block time
        // and append this to the wallet.
        // - It allows SyncState to maintain complete knowledge and control of all the tasks that have and will be performed by the
        // sync engine.
        //
        // To summarise, keeping transaction scanning within the scanner is much better co-ordinated and allows us to leverage
        // any new developments to sync state management and scanning. It also separates concerns, with tasks happening in one
        // place and performed once, wherever possible.
        for (height, tx) in &transactions {
            let scan_target = ScanTarget::internal(*height, tx.txid());
            if receiver.legacy().is_some() || awaits_scan(&scan_ranges, *height) {
                scan_targets.insert(scan_target);
            } else {
                unscannable.insert((address_id, scan_target));
            }
        }
        used.insert(address_id);
        let newly_watched = book
            .record_use(address_id)
            .map_err(SyncError::TransparentAddressBookError)?;
        unsearched.extend(newly_watched);
    }
    record_unscannable(
        consensus_parameters,
        &wallet,
        fetch_request_sender,
        unscannable,
        book.watched().collect(),
    )
    .await?;

    let mut wallet_guard = wallet.write().await;
    let wallet_book = wallet_guard
        .get_transparent_address_book_mut()
        .map_err(SyncError::WalletError)?;
    // `NewlyWatched` of the wallet's book = receivers already searched on the copy
    let _searched_on_the_copy = wallet_book
        .set_discovery(config)
        .map_err(SyncError::TransparentAddressBookError)?;
    for address_id in used {
        let _searched_on_the_copy = wallet_book
            .record_use(address_id)
            .map_err(SyncError::TransparentAddressBookError)?;
    }
    let sync_state = wallet_guard
        .get_sync_state_mut()
        .map_err(SyncError::WalletError)?;
    for scan_target in scan_targets {
        sync_state.insert_scan_target(scan_target);
    }
    wallet_guard
        .set_save_flag()
        .map_err(SyncError::WalletError)?;

    Ok(())
}

fn discovery_start_height(
    consensus_parameters: &impl consensus::Parameters,
    receiver: &TransparentReceiver,
    last_known_chain_height: BlockHeight,
    transparent_scan_floor: Option<BlockHeight>,
) -> Option<BlockHeight> {
    match receiver {
        TransparentReceiver::PqP2sh(_) => {
            consensus_parameters.activation_height(NetworkUpgrade::Nu8)
        }
        TransparentReceiver::Legacy(_) => {
            let reorg_start_height =
                last_known_chain_height.saturating_sub(MAX_REORG_ALLOWANCE) + 1;
            let start_height = transparent_scan_floor.map_or(reorg_start_height, |floor| {
                reorg_start_height.min(floor + 1)
            });

            consensus_parameters
                .activation_height(NetworkUpgrade::Sapling)
                .map(|sapling_activation_height| start_height.max(sapling_activation_height))
        }
    }
}

fn awaits_scan(scan_ranges: &[ScanRange], height: BlockHeight) -> bool {
    scan_ranges.iter().any(|scan_range| {
        scan_range.block_range().contains(&height) && !scan_range.priority().is_scanned()
    })
}

fn is_recorded(
    wallet_transactions: &HashMap<TxId, TransactionRecord>,
    address_id: TransparentAddressId,
    txid: TxId,
) -> bool {
    is_confirmed(wallet_transactions.get(&txid))
        && wallet_transactions
            .values()
            .flat_map(TransactionRecord::transparent_outputs)
            .filter(|output| output.key_id() == address_id)
            .any(|output| {
                output.output_id().txid() == txid || output.spending_transaction() == Some(txid)
            })
}

fn is_confirmed(transaction: Option<&TransactionRecord>) -> bool {
    transaction.is_some_and(|transaction| transaction.status().is_confirmed())
}

fn merged(held: Option<TransactionRecord>, scanned: TransactionRecord) -> TransactionRecord {
    match held {
        Some(held) if held.status().is_confirmed() => held.with_transparent_outputs_of(scanned),
        Some(_) | None => scanned,
    }
}

/// - Requests from the server each transaction of `found` that the wallet does not record, and its block.
/// - Holds the wallet's write lock while it requests a transaction that spends one of the outputs found.
/// - Adds the transparent outputs found, and their spends, to the wallet's transactions.
async fn record_unscannable<W>(
    consensus_parameters: &impl consensus::Parameters,
    wallet: &RwLock<W>,
    fetch_request_sender: mpsc::UnboundedSender<FetchRequest>,
    found: BTreeSet<(TransparentAddressId, ScanTarget)>,
    receiver_ids: ReceiverIds,
) -> Result<(), SyncError<W::Error>>
where
    W: SyncWallet + SyncBlocks + SyncTransactions + SyncOutPoints,
{
    let wallet_guard = wallet.read().await;
    let wallet_transactions = wallet_guard
        .get_wallet_transactions()
        .map_err(SyncError::WalletError)?;
    let unrecorded: BTreeSet<ScanTarget> = found
        .into_iter()
        .filter(|(address_id, scan_target)| {
            scan_target
                .txid()
                .is_some_and(|txid| !is_recorded(wallet_transactions, *address_id, txid))
        })
        .map(|(_, scan_target)| scan_target)
        .collect();
    let ufvks = wallet_guard
        .get_unified_full_viewing_keys()
        .map_err(SyncError::WalletError)?;
    drop(wallet_guard);
    if unrecorded.is_empty() {
        return Ok(());
    }

    let mut outpoints = BTreeMap::new();
    let mut scanned: HashMap<TxId, TransactionRecord> = scan_transactions(
        fetch_request_sender.clone(),
        consensus_parameters,
        &HashMap::new(),
        unrecorded,
        DecryptedNoteData::new(),
        &BTreeMap::new(),
        &mut outpoints,
        receiver_ids,
    )
    .await?
    .transactions
    .into_iter()
    .filter(|(_, transaction)| !transaction.transparent_outputs().is_empty())
    .collect();

    let mut wallet_guard = wallet.write().await;
    let spends = spend::locate_transparent_spends(
        consensus_parameters,
        &*wallet_guard,
        fetch_request_sender,
        &ufvks,
        &BTreeMap::new(),
        &mut scanned,
        &outpoints,
    )
    .await?;
    let wallet_transactions = wallet_guard
        .get_wallet_transactions_mut()
        .map_err(SyncError::WalletError)?;
    for (txid, transaction) in scanned {
        let held = wallet_transactions.remove(&txid);
        wallet_transactions.insert(txid, merged(held, transaction));
    }

    spend::apply_transparent_spends(&mut *wallet_guard, spends).map_err(SyncError::WalletError)
}

// TODO: process memo encoded address indexes.
// 1. return any memo address ids from scan in ScanResults
// 2. derive the addresses up to that index, add to wallet addresses and send them to GetTaddressTxids
// 3. for each transaction returned:
// a) if the tx is in a range that is not scanned, add scan_targets to sync_state
// b) if the range is scanned and the tx is already in the wallet, rescan the zcash transaction transparent bundles in
// the wallet transaction
// c) if the range is scanned and the tx does not exist in the wallet, fetch the compact block if its not in the wallet
// and scan the transparent bundles

#[cfg(test)]
mod tests {
    use zcash_address::unified::PqP2shReceiver;
    use zcash_protocol::consensus::{MAIN_NETWORK, Parameters as _};
    use zcash_transparent::address::TransparentAddress;

    use super::*;
    use crate::sync::ScanPriority;

    const LAST_KNOWN_CHAIN_HEIGHT: u32 = 3_000_000;
    const REORG_START_HEIGHT: BlockHeight =
        BlockHeight::from_u32(LAST_KNOWN_CHAIN_HEIGHT - MAX_REORG_ALLOWANCE + 1);
    const BLOCKS_MINED_BELOW_REORG_START: u32 = 500;
    const BLOCKS_MINED_ABOVE_SAPLING_ACTIVATION: u32 = 10;

    const LEGACY: TransparentReceiver =
        TransparentReceiver::Legacy(TransparentAddress::PublicKeyHash([0; 20]));

    fn start_height(transparent_scan_floor: Option<BlockHeight>) -> Option<BlockHeight> {
        discovery_start_height(
            &MAIN_NETWORK,
            &LEGACY,
            BlockHeight::from_u32(LAST_KNOWN_CHAIN_HEIGHT),
            transparent_scan_floor,
        )
    }

    #[test]
    fn post_quantum_discovery_starts_at_nu8_activation_whatever_the_wallet_has_scanned() {
        let nu8_activation_height = MAIN_NETWORK.activation_height(NetworkUpgrade::Nu8);
        let post_quantum = TransparentReceiver::PqP2sh(PqP2shReceiver::from_bytes([1; 33]));

        for last_known_chain_height in [0, LAST_KNOWN_CHAIN_HEIGHT, u32::MAX] {
            for floor in [None, Some(REORG_START_HEIGHT)] {
                assert_eq!(
                    discovery_start_height(
                        &MAIN_NETWORK,
                        &post_quantum,
                        BlockHeight::from_u32(last_known_chain_height),
                        floor,
                    ),
                    nu8_activation_height
                );
            }
        }
    }

    #[test]
    fn a_height_awaits_a_scan_only_inside_an_unscanned_range() {
        let height = BlockHeight::from_u32;
        let scan_ranges = [
            ScanRange::from_parts(height(10)..height(20), ScanPriority::Scanned),
            ScanRange::from_parts(height(20)..height(30), ScanPriority::ScannedWithoutMapping),
            ScanRange::from_parts(height(30)..height(40), ScanPriority::Historic),
        ];

        let awaiting: Vec<u32> = [9, 10, 20, 30, 39, 40]
            .into_iter()
            .filter(|block| awaits_scan(&scan_ranges, height(*block)))
            .collect();

        assert_eq!(awaiting, [30, 39]);
    }

    /// A wallet saved before the transparent scan floor was stored has no floor. The search covers the blocks that
    /// may have been re-orged.
    #[test]
    fn discovery_starts_at_reorg_allowance_with_no_floor() {
        assert_eq!(start_height(None), Some(REORG_START_HEIGHT));
    }

    /// Fewer blocks were mined during the previous sync session than may have been re-orged.
    #[test]
    fn discovery_starts_at_reorg_allowance_with_floor_above() {
        for floor in [
            REORG_START_HEIGHT,
            BlockHeight::from_u32(LAST_KNOWN_CHAIN_HEIGHT),
        ] {
            assert_eq!(start_height(Some(floor)), Some(REORG_START_HEIGHT));
        }
    }

    /// More blocks were mined during the previous sync session than may have been re-orged. Any of them may still be
    /// unscanned, so the search starts from the first block mined during that session.
    #[test]
    fn discovery_starts_above_floor_below_reorg_allowance() {
        let floor = REORG_START_HEIGHT - BLOCKS_MINED_BELOW_REORG_START;

        assert_eq!(start_height(Some(floor)), Some(floor + 1));
    }

    #[test]
    fn discovery_starts_at_sapling_activation_at_the_lowest() {
        let sapling_activation_height = MAIN_NETWORK
            .activation_height(NetworkUpgrade::Sapling)
            .expect("Mainnet activated Sapling");

        assert_eq!(
            discovery_start_height(
                &MAIN_NETWORK,
                &LEGACY,
                sapling_activation_height + BLOCKS_MINED_ABOVE_SAPLING_ACTIVATION,
                None
            ),
            Some(sapling_activation_height)
        );
    }
}
