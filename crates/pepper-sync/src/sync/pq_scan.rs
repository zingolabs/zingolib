use std::collections::BTreeSet;

use tokio::sync::{RwLock, mpsc};

use zcash_keys::keys::transparent::window::SETTLEMENT_DEPTH;
use zcash_protocol::consensus;
use zl_common::address_book::BookError;
use zl_common::blockchain;

use crate::client::FetchRequest;
use crate::engine::SyncStateOps;
use crate::error::SyncError;
use crate::keys::transparent::TransparentAddressId;
use crate::wallet::OutputInterface;
use crate::wallet::traits::{
    SyncBlocks, SyncNullifiers, SyncOutPoints, SyncShardTrees, SyncTransactions, SyncWallet,
};

use super::{
    MAX_REORG_ALLOWANCE, add_scan_targets, confirmed_scan_targets, state, truncate_wallet_data,
};

const BLOCK_ABOVE: u32 = 1;

/// - Moves the post-quantum windows past `settled`.
/// - Marks the blocks that can pay a newly opened batch of receivers as unread.
pub(super) fn record_settled<W>(
    wallet: &mut W,
    settled: BTreeSet<TransparentAddressId>,
) -> Result<(), SyncError<W::Error>>
where
    W: SyncWallet + SyncTransactions,
{
    let book = wallet
        .get_transparent_address_book()
        .map_err(SyncError::WalletError)?;
    let opens_a_batch = |address_id| book.settling_opens_a_pq_batch(address_id);
    let unread_from = wallet
        .get_wallet_transactions()
        .map_err(SyncError::WalletError)?
        .values()
        .filter(|transaction| {
            transaction
                .transparent_outputs()
                .iter()
                .any(|output| settled.contains(&output.key_id()) && opens_a_batch(output.key_id()))
        })
        .filter_map(|transaction| transaction.status().get_confirmed_height())
        .min()
        .map(|paid_at| paid_at + SETTLEMENT_DEPTH);

    let book = wallet
        .get_transparent_address_book_mut()
        .map_err(SyncError::WalletError)?;
    settled
        .into_iter()
        .try_for_each(|address_id| book.record_settled(address_id).map(drop))
        .map_err(|error: BookError| SyncError::TransparentAddressBookError(error))?;
    if let Some(unread_from) = unread_from {
        wallet
            .get_sync_state_mut()
            .map_err(SyncError::WalletError)?
            .mark_pq_unread_from(unread_from);
    }

    Ok(())
}

/// - Reopens the scan ranges from the first block whose post-quantum data is unread, and clears that mark.
/// - Truncates the wallet data of the reopened blocks that a re-org can still replace.
/// - Targets every confirmed transaction left in the reopened blocks, so the rescan restores the spends they record.
/// - Holds the wallet lock while the server sends at most one block.
pub(super) async fn reopen_unread_blocks<W>(
    consensus_parameters: &impl consensus::Parameters,
    rule: blockchain::PqScanRule,
    wallet: &RwLock<W>,
    fetch_request_sender: mpsc::UnboundedSender<FetchRequest>,
) -> Result<bool, SyncError<W::Error>>
where
    W: SyncWallet + SyncBlocks + SyncTransactions + SyncNullifiers + SyncOutPoints + SyncShardTrees,
{
    let mut wallet = wallet.write().await;
    let sync_state = wallet.get_sync_state().map_err(SyncError::WalletError)?;
    let (Some(unread_from), Some(birthday), Some(chain_height)) = (
        sync_state.pq_unread_from(),
        sync_state.wallet_birthday(),
        sync_state.last_known_chain_height(),
    ) else {
        return Ok(false);
    };
    let unread = rule.required_in(unread_from..chain_height + BLOCK_ABOVE);
    if let Some(unread) = &unread {
        let block_bound = state::fetch_reopened_block_bound(
            consensus_parameters,
            fetch_request_sender,
            &*wallet,
            unread.start,
        )
        .await?;
        let truncate_height = (unread.start - BLOCK_ABOVE)
            .max(chain_height.saturating_sub(MAX_REORG_ALLOWANCE))
            .max(birthday);
        truncate_wallet_data(&mut *wallet, truncate_height)?;
        let scan_targets = confirmed_scan_targets(&*wallet, unread.start)?;
        state::reopen_scan_ranges_from(&mut *wallet, unread.start, block_bound)
            .map_err(SyncError::WalletError)?;
        let sync_state = wallet
            .get_sync_state_mut()
            .map_err(SyncError::WalletError)?;
        sync_state.lower_transparent_scan_floor(truncate_height);
        sync_state.clear_caught_up_height_above(truncate_height);
        add_scan_targets(sync_state, &scan_targets);
    }
    wallet
        .get_sync_state_mut()
        .map_err(SyncError::WalletError)?
        .clear_pq_unread();
    wallet.set_save_flag().map_err(SyncError::WalletError)?;

    Ok(unread.is_some())
}
