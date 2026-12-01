//! Queue and prioritise fetch requests to fetch data from the server

use tokio::sync::mpsc::UnboundedReceiver;

use tracing::instrument;
use zcash_protocol::consensus::BlockHeight;
use zl_common::chain;
use zl_netutils::{Indexer, TransparentIndexer};

use std::ops::Range;

use zcash_primitives::transaction::TxId;

use crate::{
    client::{
        FetchRequest, MAX_RETRIES,
        cover::{self, CoverCache, CoverSource},
        next_stream_item,
    },
    protocol,
};

use zl_netutils::time::{FINITE_STREAM_TIMEOUT, UNARY_RPC_TIMEOUT};

/// Receives [`self::FetchRequest`]'s via an [`tokio::sync::mpsc::UnboundedReceiver`] for queueing,
/// prioritisation and fetching from the server.
/// Returns the data specified in the [`self::FetchRequest`] variant via the provided [`tokio::sync::oneshot::Sender`].
///
/// Allows all requests to the server to be handled from a single task for efficiency and also enables
/// request prioritisation for further performance enhancement
pub(crate) async fn fetch<C>(
    mut fetch_request_receiver: UnboundedReceiver<FetchRequest>,
    mut client: C,
) where
    C: Clone
        + Indexer<TreeState = chain::TreeStateReply>
        + TransparentIndexer
        + Sync
        + Send
        + 'static,
{
    let mut fetch_request_queue: Vec<FetchRequest> = Vec::new();
    let mut cover_cache = CoverCache::default();

    loop {
        // `fetcher` returns `Ok` here when all requests have successfully been fetched and the
        // fetch_request channel is closed on sync completion.
        if receive_fetch_requests(&mut fetch_request_receiver, &mut fetch_request_queue).await {
            return;
        }

        let fetch_request = select_fetch_request(&mut fetch_request_queue);

        if let Some(request) = fetch_request {
            fetch_from_server(&mut client, &mut cover_cache, request).await;
        }
    }
}

// receives fetch requests and populates the fetch request queue
//
// returns `true` if the fetch request channel is closed and all fetch requests have been completed,
// signalling sync is complete and no longer needs to fetch data from the server.
async fn receive_fetch_requests(
    receiver: &mut UnboundedReceiver<FetchRequest>,
    fetch_request_queue: &mut Vec<FetchRequest>,
) -> bool {
    // if there are no fetch requests to process, sleep until the next fetch request is received
    // or channel is closed
    if fetch_request_queue.is_empty()
        && let Some(fetch_request) = receiver.recv().await
    {
        fetch_request_queue.push(fetch_request);
    }
    // receive all remaining fetch requests from channel
    // when channel is empty return `false` to continue fetching data from the server
    // when channel is closed and all fetch requests are processed, return `true`
    loop {
        match receiver.try_recv() {
            Ok(fetch_request) => fetch_request_queue.push(fetch_request),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                if fetch_request_queue.is_empty() {
                    return true;
                }
                break;
            }
        }
    }

    false
}

// TODO: placeholder for algorithm that selects the next fetch request to be processed
// return `None` if a fetch request could not be selected
fn select_fetch_request(fetch_request_queue: &mut Vec<FetchRequest>) -> Option<FetchRequest> {
    // TODO: improve priority logic
    if fetch_request_queue.is_empty() {
        None
    } else {
        Some(fetch_request_queue.remove(0))
    }
}

//
async fn fetch_from_server<C>(
    client: &mut C,
    cover_cache: &mut CoverCache,
    fetch_request: FetchRequest,
) where
    C: Clone
        + Indexer<TreeState = chain::TreeStateReply>
        + TransparentIndexer
        + Sync
        + Send
        + 'static,
{
    match fetch_request {
        FetchRequest::ChainTip(sender) => {
            tracing::debug!("Fetching chain tip.");
            let block_id = get_latest_block(client).await;
            let _ignore_error = sender.send(block_id);
        }
        FetchRequest::CompactBlock(sender, block_height) => {
            tracing::debug!("Fetching compact block. {:?}", &block_height);
            let block = client
                .get_block(protocol::block_id_at(block_height), UNARY_RPC_TIMEOUT)
                .await;
            let _ignore_error = sender.send(block);
        }
        FetchRequest::CompactBlockRange(sender, block_range, include_transparent) => {
            tracing::debug!(
                "Fetching compact blocks. {:?}. include transparent: {}",
                &block_range,
                include_transparent
            );
            let pool_types = protocol::pool_types(include_transparent);
            let block_stream = client
                .get_block_range(
                    protocol::block_range(block_range, pool_types),
                    FINITE_STREAM_TIMEOUT,
                )
                .await;
            let _ignore_error = sender.send(block_stream);
        }
        FetchRequest::NullifierRange(sender, block_range) => {
            tracing::debug!("Fetching nullifiers. {:?}", &block_range);
            #[allow(deprecated)]
            let block_stream = client
                .get_block_range_nullifiers(
                    protocol::nullifier_range(block_range),
                    FINITE_STREAM_TIMEOUT,
                )
                .await;
            let _ignore_error = sender.send(block_stream);
        }
        FetchRequest::SubtreeRoots(sender, start_index, shielded_protocol, max_entries) => {
            tracing::debug!(
                "Fetching subtree roots. start index: {}. shielded protocol: {}",
                start_index,
                shielded_protocol
            );
            let subtree_roots = client
                .get_subtree_roots(
                    protocol::subtree_roots_arg(start_index, shielded_protocol, max_entries),
                    FINITE_STREAM_TIMEOUT,
                )
                .await;
            let _ignore_error = sender.send(subtree_roots);
        }
        FetchRequest::TreeState(sender, block_height) => {
            tracing::debug!("Fetching tree state. {:?}", &block_height);
            let tree_state = get_tree_state(client, block_height).await;
            let _ignore_error = sender.send(tree_state);
        }
        FetchRequest::Cover(sender, request) => {
            tracing::debug!("Fetching transactions under cover. {:?}", &request);
            let cover_fetch = cover::fetch(&mut IndexerSource(client), cover_cache, request).await;
            let _ignore_error = sender.send(cover_fetch);
        }
        FetchRequest::UtxoMetadata(sender, (addresses, start_height)) => {
            tracing::debug!(
                "Fetching unspent transparent output metadata from {:?} for addresses:\n{:?}",
                &start_height,
                &addresses
            );
            let utxo_metadata = client
                .get_address_utxos(
                    protocol::address_utxos_arg(
                        addresses,
                        start_height,
                        protocol::UNLIMITED_ENTRIES,
                    ),
                    UNARY_RPC_TIMEOUT,
                )
                .await
                .map(|reply| reply.address_utxos);
            let _ignore_error = sender.send(utxo_metadata);
        }
        FetchRequest::TransparentAddressTxs(sender, (address, block_range)) => {
            tracing::debug!(
                "Fetching raw transactions in block range {:?} for address {:?}",
                &block_range,
                &address
            );
            #[allow(deprecated)]
            let raw_transaction_stream = client
                .get_taddress_txids(
                    protocol::address_block_filter(address, block_range),
                    FINITE_STREAM_TIMEOUT,
                )
                .await;
            let _ignore_error = sender.send(raw_transaction_stream);
        }
    }
}

#[instrument(skip(client), name = "fetch::get_lightd_info", err, level = "info")]
pub(super) async fn get_lightd_info<C>(
    client: &mut C,
) -> Result<protocol::LightdInfo, protocol::Status>
where
    C: Indexer,
{
    client.get_lightd_info(UNARY_RPC_TIMEOUT).await
}

#[instrument(skip(client), name = "fetch::get_latest_block", err, level = "info")]
async fn get_latest_block<C>(client: &mut C) -> Result<protocol::BlockId, protocol::Status>
where
    C: Clone + Indexer + TransparentIndexer + Sync + Send + 'static,
{
    client.get_latest_block(UNARY_RPC_TIMEOUT).await
}

#[instrument(skip(client), name = "fetch::get_tree_state", err, level = "info")]
async fn get_tree_state<C>(
    client: &mut C,
    block_height: BlockHeight,
) -> Result<chain::TreeStateReply, protocol::Status>
where
    C: Clone
        + Indexer<TreeState = chain::TreeStateReply>
        + TransparentIndexer
        + Sync
        + Send
        + 'static,
{
    client
        .get_tree_state(protocol::block_id_at(block_height), UNARY_RPC_TIMEOUT)
        .await
}

const SNAPSHOT_RETRY_HINT: &str = "retry with a fresh snapshot";

/// Sends `request` again after each refusal that carries [`SNAPSHOT_RETRY_HINT`], at most [`MAX_RETRIES`] times.
async fn retry_snapshot_races<F>(
    mut request: impl FnMut() -> F,
) -> Result<protocol::RawTransaction, protocol::Status>
where
    F: Future<Output = Result<protocol::RawTransaction, protocol::Status>>,
{
    let mut retry_count = 0;
    loop {
        match request().await {
            Err(status)
                if status.message().contains(SNAPSHOT_RETRY_HINT) && retry_count < MAX_RETRIES =>
            {
                retry_count += 1;
            }
            reply => break reply,
        }
    }
}

struct IndexerSource<'a, C>(&'a mut C);

impl<C> CoverSource for IndexerSource<'_, C>
where
    C: Clone + Indexer + TransparentIndexer + Sync + Send + 'static,
{
    async fn compact_blocks(
        &mut self,
        block_range: Range<BlockHeight>,
    ) -> Result<Vec<protocol::CompactBlock>, protocol::Status> {
        let Some(block_span) = protocol::BlockSpan::of(&block_range) else {
            return Ok(Vec::new());
        };
        let mut block_stream = self
            .0
            .get_block_range(
                protocol::block_range(block_span, protocol::pool_types(true)),
                FINITE_STREAM_TIMEOUT,
            )
            .await?;
        let mut compact_blocks = Vec::new();
        while let Some(compact_block) = next_stream_item(&mut block_stream, "cover block").await? {
            compact_blocks.push(compact_block);
        }

        Ok(compact_blocks)
    }

    async fn transaction(
        &mut self,
        txid: TxId,
    ) -> Result<protocol::RawTransaction, protocol::Status> {
        let client = self.0.clone();
        retry_snapshot_races(|| {
            let mut client = client.clone();
            async move {
                client
                    .get_transaction(protocol::tx_filter(txid), UNARY_RPC_TIMEOUT)
                    .await
            }
        })
        .await
    }
}

/// Call `GetMempoolStream` client gPRC.
///
/// This is not called from the fetch request framework and is intended to be called independently.
pub(crate) async fn get_mempool_stream<C>(
    client: &mut C,
) -> Result<protocol::RawTransactions, protocol::Status>
where
    C: Clone + Indexer + TransparentIndexer + Sync + Send + 'static,
{
    client.get_mempool_stream().await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot_race() -> protocol::Status {
        protocol::Status::unknown(
            "Chain index error: unavailable: mempool is not coherent with the requested \
             snapshot; retry with a fresh snapshot",
        )
    }

    async fn status_after(replies: Vec<protocol::Status>) -> protocol::Status {
        let mut replies = replies.into_iter();
        retry_snapshot_races(|| {
            let status = replies.next().expect("no request beyond the script");
            async move { Err(status) }
        })
        .await
        .expect_err("every scripted reply is an error")
    }

    #[tokio::test]
    async fn a_snapshot_race_is_retried_up_to_the_ceiling() {
        let within_ceiling = (0..MAX_RETRIES)
            .map(|_| snapshot_race())
            .chain([protocol::Status::not_found("gone")])
            .collect();
        assert_eq!(
            status_after(within_ceiling).await.code(),
            protocol::Code::NotFound
        );

        let beyond_ceiling = (0..=MAX_RETRIES)
            .map(|_| snapshot_race())
            .chain([protocol::Status::not_found("never asked")])
            .collect();
        assert_eq!(
            status_after(beyond_ceiling).await.code(),
            protocol::Code::Unknown
        );
    }

    #[tokio::test]
    async fn an_unrelated_failure_is_not_retried() {
        assert_eq!(
            status_after(vec![protocol::Status::internal("broken")])
                .await
                .code(),
            protocol::Code::Internal
        );
    }
}
