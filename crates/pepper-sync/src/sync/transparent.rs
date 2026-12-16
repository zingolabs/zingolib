use std::collections::{BTreeSet, VecDeque};
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::AtomicU8;

use tokio::sync::{RwLock, mpsc};

use zcash_keys::address::TransparentReceiver;
use zcash_keys::keys::transparent::window::SETTLEMENT_DEPTH;
use zcash_protocol::consensus::{self, BlockHeight, NetworkUpgrade};
use zl_common::wallet::settled_post_quantum_receivers;

use crate::client::{self, FetchRequest};
use crate::config::TransparentAddressDiscovery;
use crate::engine::{ScanTargetOps, SyncStateOps};
use crate::error::SyncError;
use crate::keys::transparent::{TransparentAddressId, TransparentScope};
use crate::wallet::ScanTarget;
use crate::wallet::traits::{SyncTransactions, SyncWallet};

use super::{MAX_REORG_ALLOWANCE, unless_shutdown};

/// Discovers all addresses in use by the wallet and stores `scan_targets` for any new relevant transactions to scan
/// transparent bundles.
/// `last_known_chain_height` should be the value before updating to latest chain height.
/// The search starts at the height returned by [`discovery_start_height`].
///
/// - Searches every receiver the wallet's address book watches
/// - Receiver found in use → `record_use` (lookahead window moves), newly watched receivers searched in turn
// TODO: improve this to not make all the calls at once
pub(crate) async fn address_discovery<W: SyncTransactions>(
    consensus_parameters: &impl consensus::Parameters,
    wallet: Arc<RwLock<W>>,
    fetch_request_sender: mpsc::UnboundedSender<FetchRequest>,
    last_known_chain_height: BlockHeight,
    chain_height: BlockHeight,
    config: TransparentAddressDiscovery,
    server_looks_up_pq_addresses: bool,
) -> Result<(), SyncError<W::Error>> {
    let legacy_searched = config.scopes.external || config.scopes.internal || config.scopes.refund;
    // post-quantum receiver searched from NU8 on (no post-quantum output exists before it)
    // `LightdInfo.pq_transparent_support` = false → UNIMPLEMENTED for a post-quantum lookup address
    let post_quantum_searched = server_looks_up_pq_addresses
        && consensus_parameters.is_nu_active(NetworkUpgrade::Nu8, chain_height);
    if !legacy_searched && !post_quantum_searched {
        return Ok(());
    }

    let wallet_guard = wallet.read().await;
    // copy (wallet lock not held across server calls)
    let mut book = wallet_guard
        .get_transparent_address_book()
        .map_err(SyncError::WalletError)?
        .clone();
    let transparent_scan_floor = wallet_guard
        .get_sync_state()
        .map_err(SyncError::WalletError)?
        .transparent_scan_floor();
    // payment scanned by an earlier session + settled since → window moves before this search
    let mut settled: BTreeSet<TransparentAddressId> = settled_post_quantum_receivers(
        wallet_guard
            .get_wallet_transactions()
            .map_err(SyncError::WalletError)?
            .values(),
        chain_height,
    );
    drop(wallet_guard);
    let mut scan_targets: BTreeSet<ScanTarget> = BTreeSet::new();
    let block_range = Range {
        start: discovery_start_height(
            consensus_parameters,
            last_known_chain_height,
            transparent_scan_floor,
        ),
        end: chain_height + 1,
    };

    // receivers added by `set_discovery` = part of `watched()` below
    let _searched_with_the_watch_set = book
        .set_discovery(config.clone())
        .map_err(SyncError::TransparentAddressBookError)?;
    for address_id in &settled {
        let _searched_with_the_watch_set = book
            .record_settled(*address_id)
            .map_err(SyncError::TransparentAddressBookError)?;
    }
    let mut unsearched: VecDeque<(TransparentAddressId, TransparentReceiver)> =
        book.searched_by_address().collect();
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
        let transactions = client::get_transparent_address_transactions(
            fetch_request_sender.clone(),
            consensus_parameters,
            &receiver,
            block_range.clone(),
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
            scan_targets.insert(ScanTarget::internal(*height, tx.txid()));
        }
        used.insert(address_id);
        let newly_watched = book
            .record_use(address_id)
            .map_err(SyncError::TransparentAddressBookError)?;
        unsearched.extend(newly_watched);

        // ZIP 333 window moves at settlement, not at use (`record_use` watches nothing new)
        if address_id.scope() != TransparentScope::PQExternal {
            continue;
        }
        // earliest transaction of the receiver = its payment, or a spend of an earlier payment
        let Some(earliest_height) = transactions.iter().map(|(height, _)| *height).min() else {
            continue;
        };
        if earliest_height > chain_height {
            continue;
        }
        let confirmations = chain_height - earliest_height + 1;
        if confirmations < SETTLEMENT_DEPTH {
            continue;
        }
        settled.insert(address_id);
        let newly_watched = book
            .record_settled(address_id)
            .map_err(SyncError::TransparentAddressBookError)?;
        unsearched.extend(newly_watched);
    }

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
    for address_id in settled {
        let _searched_on_the_copy = wallet_book
            .record_settled(address_id)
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

/// - Takes the wallet's read lock, releases it while a blocking task derives the keys, then takes the write lock.
/// - Watches nothing new if `sync_mode` becomes `Shutdown` during the derivation.
/// - Watches the post-quantum receivers of the ZIP 333 windows ahead, once NU8 is active at `chain_height`.
pub(crate) async fn watch_pq_windows_ahead<W: SyncWallet>(
    consensus_parameters: &impl consensus::Parameters,
    wallet: &RwLock<W>,
    chain_height: BlockHeight,
    sync_mode: &AtomicU8,
) -> Result<(), SyncError<W::Error>> {
    if !consensus_parameters.is_nu_active(NetworkUpgrade::Nu8, chain_height) {
        return Ok(());
    }

    let windows_ahead = wallet
        .read()
        .await
        .get_transparent_address_book()
        .map_err(SyncError::WalletError)?
        .pq_windows_ahead()
        .map_err(SyncError::TransparentAddressBookError)?;
    let Some(windows_ahead) = windows_ahead else {
        return Ok(());
    };
    let derivation = tokio::task::spawn_blocking(move || windows_ahead.derive());
    let Some(derived) = unless_shutdown(sync_mode, derivation).await? else {
        return Ok(());
    };
    let derived = derived
        .expect(
            "the derivation returns each failure as a `BookError`, and its task is never aborted",
        )
        .map_err(SyncError::TransparentAddressBookError)?;

    wallet
        .write()
        .await
        .get_transparent_address_book_mut()
        .map_err(SyncError::WalletError)?
        .watch_derived(derived)
        .map_err(SyncError::TransparentAddressBookError)
}

/// Returns the height transparent address discovery searches from.
///
/// The search starts [`MAX_REORG_ALLOWANCE`] blocks below the `last_known_chain_height` in case of re-org.
/// It starts from the block above the `transparent_scan_floor` of the previous sync session if that is lower, as the
/// blocks mined during that session were only covered by compact block transparent data scanning and may still be
/// unscanned.
/// The sapling activation height is the lowest height searched.
fn discovery_start_height(
    consensus_parameters: &impl consensus::Parameters,
    last_known_chain_height: BlockHeight,
    transparent_scan_floor: Option<BlockHeight>,
) -> BlockHeight {
    let sapling_activation_height = consensus_parameters
        .activation_height(consensus::NetworkUpgrade::Sapling)
        .expect("sapling activation height should always return Some");
    let reorg_start_height = last_known_chain_height.saturating_sub(MAX_REORG_ALLOWANCE) + 1;

    transparent_scan_floor
        .map_or(reorg_start_height, |floor| {
            reorg_start_height.min(floor + 1)
        })
        .max(sapling_activation_height)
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
    use zcash_protocol::consensus::{MAIN_NETWORK, Parameters as _};

    use super::*;

    const LAST_KNOWN_CHAIN_HEIGHT: u32 = 3_000_000;
    const REORG_START_HEIGHT: BlockHeight =
        BlockHeight::from_u32(LAST_KNOWN_CHAIN_HEIGHT - MAX_REORG_ALLOWANCE + 1);
    const BLOCKS_MINED_BELOW_REORG_START: u32 = 500;
    const BLOCKS_MINED_ABOVE_SAPLING_ACTIVATION: u32 = 10;

    fn start_height(transparent_scan_floor: Option<BlockHeight>) -> BlockHeight {
        discovery_start_height(
            &MAIN_NETWORK,
            BlockHeight::from_u32(LAST_KNOWN_CHAIN_HEIGHT),
            transparent_scan_floor,
        )
    }

    /// A wallet saved before the transparent scan floor was stored has no floor. The search covers the blocks that
    /// may have been re-orged.
    #[test]
    fn discovery_starts_at_reorg_allowance_with_no_floor() {
        assert_eq!(start_height(None), REORG_START_HEIGHT);
    }

    /// Fewer blocks were mined during the previous sync session than may have been re-orged.
    #[test]
    fn discovery_starts_at_reorg_allowance_with_floor_above() {
        for floor in [
            REORG_START_HEIGHT,
            BlockHeight::from_u32(LAST_KNOWN_CHAIN_HEIGHT),
        ] {
            assert_eq!(start_height(Some(floor)), REORG_START_HEIGHT);
        }
    }

    /// More blocks were mined during the previous sync session than may have been re-orged. Any of them may still be
    /// unscanned, so the search starts from the first block mined during that session.
    #[test]
    fn discovery_starts_above_floor_below_reorg_allowance() {
        let floor = REORG_START_HEIGHT - BLOCKS_MINED_BELOW_REORG_START;

        assert_eq!(start_height(Some(floor)), floor + 1);
    }

    #[test]
    fn discovery_starts_at_sapling_activation_at_the_lowest() {
        let sapling_activation_height = MAIN_NETWORK
            .activation_height(consensus::NetworkUpgrade::Sapling)
            .unwrap();

        assert_eq!(
            discovery_start_height(
                &MAIN_NETWORK,
                sapling_activation_height + BLOCKS_MINED_ABOVE_SAPLING_ACTIVATION,
                None
            ),
            sapling_activation_height
        );
    }
}
