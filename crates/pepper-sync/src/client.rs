//! Module for handling all connections to the server

use std::{
    ops::Range,
    sync::{
        Arc,
        atomic::{self, AtomicBool},
    },
    time::Duration,
};

use tokio::sync::{mpsc::UnboundedSender, oneshot};

use zcash_keys::address::{TransparentReceiver, UnifiedAddress};
use zcash_keys::encoding::AddressCodec;
use zcash_primitives::transaction::{
    Transaction, TxId,
    bytes::{TransactionBodyBytes, TransactionBytes},
    zip248::BundleId,
};
use zcash_protocol::consensus::{self, BlockHeight};

use zl_common::blockchain;
use zl_netutils::{Indexer, TransparentIndexer};

use crate::{
    error::{MempoolError, ServerError, stream_error_is_retryable},
    protocol,
    witness::Frontiers,
};

pub(crate) mod fetch;

const MAX_RETRIES: u8 = 3;
const STREAM_RETRY_DELAY: Duration = Duration::from_secs(3);

use zl_netutils::time::STREAM_MSG_TIMEOUT;

pub(crate) async fn next_stream_item<T>(
    stream: &mut protocol::Streaming<T>,
    timeout_message: &'static str,
) -> Result<Option<T>, protocol::Status> {
    match tokio::time::timeout(STREAM_MSG_TIMEOUT, stream.message()).await {
        Ok(res) => res,
        Err(_) => Err(protocol::Status::deadline_exceeded(timeout_message)),
    }
}

/// Fetch requests are created and sent to the [`crate::client::fetch::fetch`] task when a connection to the server is required.
///
/// Each variant includes a [`tokio::sync::oneshot::Sender`] for returning the fetched data to the requester.
#[derive(Debug)]
pub enum FetchRequest {
    /// Gets the height of the blockchain from the server.
    ChainTip(oneshot::Sender<Result<protocol::BlockId, protocol::Status>>),
    /// Gets  a compact block of the given block height.
    CompactBlock(
        oneshot::Sender<Result<protocol::CompactBlock, protocol::Status>>,
        BlockHeight,
    ),
    /// Gets the specified range of compact blocks from the server (end exclusive).
    ///
    /// Compact blocks include transparent data if the `bool` is true, otherwise only shielded data.
    CompactBlockRange(
        oneshot::Sender<Result<protocol::CompactBlocks, protocol::Status>>,
        protocol::BlockSpan,
        bool,
    ),
    PqCompactBlockRange(
        oneshot::Sender<Result<protocol::CompactBlocks, protocol::Status>>,
        protocol::BlockSpan,
    ),
    /// Gets the specified range of nullifiers from the server (end exclusive).
    NullifierRange(
        oneshot::Sender<Result<protocol::CompactBlocks, protocol::Status>>,
        protocol::BlockSpan,
    ),
    /// Gets the tree states for a specified block height.
    TreeState(
        oneshot::Sender<Result<blockchain::TreeStateReply, protocol::Status>>,
        BlockHeight,
    ),
    /// Get a full transaction by txid.
    Transaction(
        oneshot::Sender<Result<protocol::RawTransaction, protocol::Status>>,
        TxId,
    ),
    /// Get a list of unspent transparent output metadata for a given list of transparent addresses and start height.
    #[allow(dead_code)]
    UtxoMetadata(
        oneshot::Sender<Result<Vec<protocol::GetAddressUtxosReply>, protocol::Status>>,
        (Vec<String>, BlockHeight),
    ),
    /// Get a list of transactions for a given transparent address and block range.
    TransparentAddressTxs(
        oneshot::Sender<Result<protocol::RawTransactions, protocol::Status>>,
        (String, protocol::BlockSpan),
    ),
    /// Get a stream of shards.
    SubtreeRoots(
        oneshot::Sender<Result<protocol::SubtreeRoots, protocol::Status>>,
        u32,
        i32,
        u32,
    ),
}

/// Minimum lightwallet protocol version the server must serve. v0.4.0 added transparent data to compact blocks and
/// v0.5.0 added the Ironwood pool.
const MIN_LIGHTWALLET_PROTOCOL_VERSION: (u64, u64, u64) = (0, 5, 0);

/// Post-quantum transparent data a server serves, as its `LightdInfo` declares.
/// A server without `compact` answers UNIMPLEMENTED to a block range naming `PoolType::PqTransparent`,
/// and one without `address_lookups` to a post-quantum lookup address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PqSupport {
    pub(crate) address_lookups: bool,
    pub(crate) compact: bool,
}

/// Checks the server's lightwallet protocol version is at least [`MIN_LIGHTWALLET_PROTOCOL_VERSION`] so that it serves
/// the transparent and Ironwood data in compact blocks required for sync, and returns its [`PqSupport`].
///
/// Servers that pre-date the protocol version field do not set it and are rejected.
pub(crate) async fn check_lightwallet_protocol_version<C>(
    client: &mut C,
) -> Result<PqSupport, ServerError>
where
    C: Indexer,
{
    let info = fetch::get_lightd_info(client).await?;
    let version = info.lightwallet_protocol_version;

    if parse_protocol_version(&version)
        .is_some_and(|version| version >= MIN_LIGHTWALLET_PROTOCOL_VERSION)
    {
        Ok(PqSupport {
            address_lookups: info.pq_transparent_support,
            compact: info.pq_compact_support,
        })
    } else {
        Err(ServerError::UnsupportedProtocolVersion { version })
    }
}

/// Parses a `major.minor.patch` version with an optional `v` prefix. Any pre-release or build suffix on the patch
/// version is ignored.
fn parse_protocol_version(version: &str) -> Option<(u64, u64, u64)> {
    let mut parts = version.trim().trim_start_matches('v').splitn(3, '.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?;
    let patch = patch[..patch
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(patch.len())]
        .parse()
        .ok()?;

    Some((major, minor, patch))
}

/// Gets the height of the blockchain from the server.
///
/// Requires [`crate::client::fetch::fetch`] to be running concurrently, connected via the `fetch_request` channel.
pub(crate) async fn get_chain_height(
    fetch_request_sender: UnboundedSender<FetchRequest>,
) -> Result<BlockHeight, ServerError> {
    let (reply_sender, reply_receiver) = oneshot::channel();
    fetch_request_sender
        .send(FetchRequest::ChainTip(reply_sender))
        .map_err(|_| ServerError::FetcherDropped)?;

    let chain_tip = reply_receiver
        .await
        .map_err(|_| ServerError::FetcherDropped)?
        .map_err(ServerError::RequestFailed)?;

    Ok(BlockHeight::from_u32(chain_tip.height as u32))
}

/// Gets the specified range of compact blocks from the server (end exclusive).
///
/// Requires [`crate::client::fetch::fetch`] to be running concurrently, connected via the `fetch_request` channel.
pub(crate) async fn get_compact_block(
    fetch_request_sender: UnboundedSender<FetchRequest>,
    block_height: BlockHeight,
) -> Result<protocol::CompactBlock, ServerError> {
    let (reply_sender, reply_receiver) = oneshot::channel();
    fetch_request_sender
        .send(FetchRequest::CompactBlock(reply_sender, block_height))
        .map_err(|_| ServerError::FetcherDropped)?;

    let block = reply_receiver
        .await
        .map_err(|_| ServerError::FetcherDropped)?
        .map_err(ServerError::RequestFailed)?;

    Ok(block)
}

/// Gets the specified range of compact blocks from the server (end exclusive).
///
/// Requires [`crate::client::fetch::fetch`] to be running concurrently, connected via the `fetch_request` channel.
pub(crate) async fn get_compact_block_range(
    fetch_request_sender: UnboundedSender<FetchRequest>,
    block_span: protocol::BlockSpan,
    include_transparent: bool,
) -> Result<protocol::CompactBlocks, ServerError> {
    let (reply_sender, reply_receiver) = oneshot::channel();
    fetch_request_sender
        .send(FetchRequest::CompactBlockRange(
            reply_sender,
            block_span,
            include_transparent,
        ))
        .map_err(|_| ServerError::FetcherDropped)?;

    let block_stream = reply_receiver
        .await
        .map_err(|_| ServerError::FetcherDropped)?
        .map_err(ServerError::RequestFailed)?;

    Ok(block_stream)
}

/// - Sends one block range request that names only the post-quantum transparent pool to the fetcher.
/// - Sends the request again after a retryable stream error, at most [`MAX_RETRIES`] times.
pub(crate) async fn get_pq_compact_blocks(
    fetch_request_sender: UnboundedSender<FetchRequest>,
    block_span: protocol::BlockSpan,
) -> Result<Vec<protocol::CompactBlock>, ServerError> {
    let mut retry_count = 0;

    'retry: loop {
        let mut blocks = Vec::new();
        let (reply_sender, reply_receiver) = oneshot::channel();
        fetch_request_sender
            .send(FetchRequest::PqCompactBlockRange(reply_sender, block_span))
            .map_err(|_| ServerError::FetcherDropped)?;

        let mut block_stream = reply_receiver
            .await
            .map_err(|_| ServerError::FetcherDropped)?
            .map_err(ServerError::RequestFailed)?;

        while let Some(block) = match next_stream_item(
            &mut block_stream,
            "PqCompactBlockRange stream message timeout",
        )
        .await
        {
            Ok(block) => block,
            Err(status) if stream_error_is_retryable(&status) && retry_count < MAX_RETRIES => {
                tokio::time::sleep(STREAM_RETRY_DELAY).await;
                retry_count += 1;
                continue 'retry;
            }
            Err(status) => return Err(status.into()),
        } {
            blocks.push(block);
        }

        return Ok(blocks);
    }
}

/// Gets the specified range of nullifiers from the server (end exclusive).
///
/// Nullifiers are stored in compact blocks where the actions contain only nullifiers.
///
/// Requires [`crate::client::fetch::fetch`] to be running concurrently, connected via the `fetch_request` channel.
pub(crate) async fn get_nullifier_range(
    fetch_request_sender: UnboundedSender<FetchRequest>,
    block_span: protocol::BlockSpan,
) -> Result<protocol::CompactBlocks, ServerError> {
    let (reply_sender, reply_receiver) = oneshot::channel();
    fetch_request_sender
        .send(FetchRequest::NullifierRange(reply_sender, block_span))
        .map_err(|_| ServerError::FetcherDropped)?;

    let block_stream = reply_receiver
        .await
        .map_err(|_| ServerError::FetcherDropped)?
        .map_err(ServerError::RequestFailed)?;

    Ok(block_stream)
}

/// Gets the stream of shards (subtree roots)
/// from the server.
///
/// Requires [`crate::client::fetch::fetch`] to be running concurrently, connected via the `fetch_request` channel.
pub(crate) async fn get_subtree_roots(
    fetch_request_sender: UnboundedSender<FetchRequest>,
    mut start_index: u32,
    shielded_protocol: i32,
    max_entries: u32,
) -> Result<Vec<protocol::SubtreeRoot>, ServerError> {
    let mut subtree_roots = Vec::new();
    let mut retry_count = 0;

    'retry: loop {
        let roots_before_pass = subtree_roots.len();
        let (reply_sender, reply_receiver) = oneshot::channel();

        fetch_request_sender
            .send(FetchRequest::SubtreeRoots(
                reply_sender,
                start_index,
                shielded_protocol,
                max_entries,
            ))
            .map_err(|_| ServerError::FetcherDropped)?;

        let mut subtree_root_stream = reply_receiver
            .await
            .map_err(|_| ServerError::FetcherDropped)?
            .map_err(ServerError::RequestFailed)?;

        while let Some(subtree_root) = match next_stream_item(
            &mut subtree_root_stream,
            "SubtreeRoots stream message timeout",
        )
        .await
        {
            Ok(s) => s,
            Err(e) if stream_error_is_retryable(&e) && retry_count < MAX_RETRIES => {
                tokio::time::sleep(Duration::from_secs(3)).await;
                retry_count += 1;
                continue 'retry;
            }
            Err(e) => return Err(e.into()),
        } {
            subtree_roots.push(subtree_root);
            start_index += 1;
        }

        // For an unbounded request, a clean stream end is only trusted once
        // a resume pass from the current index comes back empty: a stream
        // cut mid-flight (proxy, flow control) also ends cleanly, and
        // accepting it here silently truncates the wallet's shard tree. The
        // confirmation costs one extra empty round-trip on the happy path.
        // A bounded request (max_entries != 0) keeps single-pass semantics,
        // because resuming would fetch past the caller's cap.
        if max_entries != 0 || subtree_roots.len() == roots_before_pass {
            break 'retry;
        }
    }

    Ok(subtree_roots)
}

/// Gets the frontiers for a specified block height.
///
/// Requires [`crate::client::fetch::fetch`] to be running concurrently, connected via the `fetch_request` channel.
pub(crate) async fn get_frontiers(
    fetch_request_sender: UnboundedSender<FetchRequest>,
    consensus_parameters: &impl consensus::Parameters,
    block_height: BlockHeight,
) -> Result<Frontiers, ServerError> {
    let (reply_sender, reply_receiver) = oneshot::channel();
    fetch_request_sender
        .send(FetchRequest::TreeState(reply_sender, block_height))
        .map_err(|_| ServerError::FetcherDropped)?;

    let tree_state = reply_receiver
        .await
        .map_err(|_| ServerError::FetcherDropped)?
        .map_err(ServerError::RequestFailed)?;

    Frontiers::of_tree_state(&tree_state, consensus_parameters, block_height)
}

const SNAPSHOT_RETRY_HINT: &str = "retry with a fresh snapshot";

/// - Sends a transaction request to the fetcher, and sends it again after each
///   refusal that carries [`SNAPSHOT_RETRY_HINT`], at most [`MAX_RETRIES`] times.
pub(crate) async fn get_raw_transaction(
    fetch_request_sender: UnboundedSender<FetchRequest>,
    txid: TxId,
) -> Result<protocol::RawTransaction, ServerError> {
    let mut retry_count = 0;
    loop {
        let (reply_sender, reply_receiver) = oneshot::channel();
        fetch_request_sender
            .send(FetchRequest::Transaction(reply_sender, txid))
            .map_err(|_| ServerError::FetcherDropped)?;

        match reply_receiver
            .await
            .map_err(|_| ServerError::FetcherDropped)?
        {
            Ok(raw_transaction) => return Ok(raw_transaction),
            Err(status)
                if status.message().contains(SNAPSHOT_RETRY_HINT) && retry_count < MAX_RETRIES =>
            {
                retry_count += 1;
            }
            Err(status) => return Err(ServerError::RequestFailed(status)),
        }
    }
}

pub(crate) fn parse_raw_transaction(
    consensus_parameters: &impl consensus::Parameters,
    raw_transaction: &protocol::RawTransaction,
) -> Result<Option<(Transaction, BlockHeight)>, ServerError> {
    let block_height =
        BlockHeight::from_u32(u32::try_from(raw_transaction.height).expect("should be valid u32"));

    Ok(
        read_transaction(consensus_parameters, block_height, &raw_transaction.data)?
            .map(|transaction| (transaction, block_height)),
    )
}

/// - Logs a warning when it skips a transaction that holds a bundle this build does not recognize.
pub(crate) fn read_transaction(
    consensus_parameters: &impl consensus::Parameters,
    block_height: BlockHeight,
    data: &[u8],
) -> Result<Option<Transaction>, ServerError> {
    match Transaction::read(
        data,
        consensus::BranchId::for_height(consensus_parameters, block_height),
    ) {
        Ok(transaction) => Ok(Some(transaction)),
        Err(e) => {
            let unrecognized = unrecognized_bundles(data);
            if unrecognized.is_empty() {
                return Err(ServerError::InvalidTransaction(e));
            }
            tracing::warn!(
                "skipping a transaction at block {block_height} with bundles this build does not recognize: {unrecognized:?}"
            );
            Ok(None)
        }
    }
}

fn unrecognized_bundles(data: &[u8]) -> Vec<BundleId> {
    match TransactionBytes::read(data).map(TransactionBytes::into_body) {
        Ok(TransactionBodyBytes::V7(body)) => body
            .effect_bundles()
            .iter()
            .filter(|bundle| bundle.as_opaque().is_some())
            .map(|bundle| bundle.digest_key())
            .collect(),
        _ => Vec::new(),
    }
}

/// Gets unspent transparent output metadata for a list of `transparent addresses` from the specified `start_height`.
///
/// Requires [`crate::client::fetch::fetch`] to be running concurrently, connected via the `fetch_request` channel.
#[allow(dead_code)]
pub(crate) async fn get_utxo_metadata(
    fetch_request_sender: UnboundedSender<FetchRequest>,
    transparent_addresses: Vec<String>,
    start_height: BlockHeight,
) -> Result<Vec<protocol::GetAddressUtxosReply>, ServerError> {
    if transparent_addresses.is_empty() {
        return Ok(Vec::new());
    }

    let (reply_sender, reply_receiver) = oneshot::channel();

    fetch_request_sender
        .send(FetchRequest::UtxoMetadata(
            reply_sender,
            (transparent_addresses, start_height),
        ))
        .map_err(|_| ServerError::FetcherDropped)?;

    reply_receiver
        .await
        .map_err(|_| ServerError::FetcherDropped)?
        .map_err(ServerError::RequestFailed)
}

/// Address string a server is asked for the history of `receiver` under.
/// - post-quantum receiver → unified address holding it alone (lightwalletd protocol names no post-quantum receiver yet)
fn server_address(
    consensus_parameters: &impl consensus::Parameters,
    receiver: &TransparentReceiver,
) -> String {
    match receiver {
        TransparentReceiver::Legacy(address) => address.encode(consensus_parameters),
        TransparentReceiver::PqP2sh(post_quantum) => {
            UnifiedAddress::from_pq_p2sh_receiver(None, *post_quantum, None, None)
                .encode(consensus_parameters)
        }
    }
}

/// Gets transactions relevant to a given transparent `receiver` in the specified `block_range`.
///
/// Requires [`crate::client::fetch::fetch`] to be running concurrently, connected via the `fetch_request` channel.
pub(crate) async fn get_transparent_address_transactions(
    fetch_request_sender: UnboundedSender<FetchRequest>,
    consensus_parameters: &impl consensus::Parameters,
    receiver: &TransparentReceiver,
    block_range: Range<BlockHeight>,
) -> Result<Vec<(BlockHeight, Transaction)>, ServerError> {
    let Some(block_span) = protocol::BlockSpan::of(&block_range) else {
        return Ok(Vec::new());
    };
    let mut raw_transactions: Vec<protocol::RawTransaction> = Vec::new();
    let mut retry_count = 0;

    'retry: loop {
        let (reply_sender, reply_receiver) = oneshot::channel();

        fetch_request_sender
            .send(FetchRequest::TransparentAddressTxs(
                reply_sender,
                (server_address(consensus_parameters, receiver), block_span),
            ))
            .map_err(|_| ServerError::FetcherDropped)?;

        let mut raw_transaction_stream = reply_receiver
            .await
            .map_err(|_| ServerError::FetcherDropped)?
            .map_err(ServerError::RequestFailed)?;

        while let Some(raw_tx) = match next_stream_item(
            &mut raw_transaction_stream,
            "TransparentAddressTxs stream message timeout",
        )
        .await
        {
            Ok(s) => s,
            Err(e) if stream_error_is_retryable(&e) && retry_count < MAX_RETRIES => {
                tokio::time::sleep(Duration::from_secs(3)).await;
                retry_count += 1;
                raw_transactions.clear();
                continue 'retry;
            }
            Err(e) => return Err(e.into()),
        } {
            raw_transactions.push(raw_tx);
        }

        break 'retry;
    }

    let transactions = raw_transactions
        .into_iter()
        .filter_map(|raw_transaction| {
            let block_height = BlockHeight::from_u32(
                u32::try_from(raw_transaction.height).expect("should be valid u32"),
            );

            read_transaction(consensus_parameters, block_height, &raw_transaction.data)
                .map(|transaction| transaction.map(|transaction| (block_height, transaction)))
                .transpose()
        })
        .collect::<Result<Vec<(BlockHeight, Transaction)>, ServerError>>()?;

    Ok(transactions)
}

/// Gets stream of mempool transactions until the next block is mined.
///
/// Checks at intervals if `shutdown_mempool` is set to prevent hanging on awating mempool monitor handle.
pub(crate) async fn get_mempool_transaction_stream<C>(
    client: &mut C,
    shutdown_mempool: Arc<AtomicBool>,
) -> Result<protocol::RawTransactions, MempoolError>
where
    C: Clone + Indexer + TransparentIndexer + Sync + Send + 'static,
{
    tracing::debug!("Fetching mempool stream");
    let mut interval = tokio::time::interval(Duration::from_secs(3));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    interval.tick().await;
    loop {
        tokio::select! {
            mempool_stream_response = fetch::get_mempool_stream(client) => {
                return mempool_stream_response.map_err(|e| MempoolError::ServerError(ServerError::RequestFailed(e)));
            }

            _ = interval.tick() => {
                if shutdown_mempool.load(atomic::Ordering::Acquire) {
                    return Err(MempoolError::ShutdownWithoutStream);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic;

    use tokio::sync::mpsc;
    use zcash_primitives::block;
    use zcash_protocol::consensus::NetworkUpgrade;
    use zcash_protocol::{PoolType, ShieldedPool, local_consensus::LocalNetwork};

    use super::*;
    use crate::mocks;

    const SAPLING_ACTIVATION: u32 = 100;
    const ORCHARD_ACTIVATION: u32 = 200;
    const IRONWOOD_ACTIVATION: u32 = 300;

    const NETWORK: LocalNetwork = match LocalNetwork::new(&[
        (NetworkUpgrade::Overwinter, BlockHeight::from_u32(1)),
        (
            NetworkUpgrade::Canopy,
            BlockHeight::from_u32(SAPLING_ACTIVATION),
        ),
        (
            NetworkUpgrade::Nu6_2,
            BlockHeight::from_u32(ORCHARD_ACTIVATION),
        ),
        (
            NetworkUpgrade::Nu7,
            BlockHeight::from_u32(IRONWOOD_ACTIVATION),
        ),
    ]) {
        Ok(network) => network,
        Err(_) => panic!("activation steps ascend"),
    };

    /// Answers tree state requests with an empty tree for every pool except `omitted_pool`, whose tree state field
    /// is left empty.
    fn spawn_fetcher(omitted_pool: ShieldedPool) -> mpsc::UnboundedSender<FetchRequest> {
        mocks::spawn_tree_state_fetcher(move |block_height| {
            mocks::with_tree_hex(
                mocks::empty_trees(block_height),
                omitted_pool,
                mocks::OMITTED_TREE_HEX,
            )
        })
    }

    /// Servers omit a pool's tree state below the pool's activation height and serve an empty tree as `000000` at
    /// the activation height, so an omitted tree state at or above the activation height means the server does not
    /// serve the pool.
    #[tokio::test]
    async fn omitted_tree_state_is_rejected_at_or_above_activation() {
        for (pool, activation_height) in [
            (ShieldedPool::Sapling, SAPLING_ACTIVATION),
            (ShieldedPool::Orchard, ORCHARD_ACTIVATION),
            (ShieldedPool::Ironwood, IRONWOOD_ACTIVATION),
        ] {
            get_frontiers(
                spawn_fetcher(pool),
                &NETWORK,
                (activation_height - 1).into(),
            )
            .await
            .unwrap();

            for height in [activation_height, activation_height + 1] {
                assert!(matches!(
                    get_frontiers(spawn_fetcher(pool), &NETWORK, height.into()).await,
                    Err(ServerError::TreeStateNotServed { pool: PoolType::Shielded(p), height: h })
                        if p == pool && h == height.into()
                ));
            }
        }
    }

    const MALFORMED_HASH_HEX: &str = "zz";
    const SHORT_HASH_HEX: &str = "00ff";
    const HEIGHT_BEYOND_32_BITS: u64 = u32::MAX as u64 + 1;

    async fn frontiers_of(tree_state: protocol::TreeState) -> Result<Frontiers, ServerError> {
        get_frontiers(
            mocks::spawn_tree_state_fetcher(move |_| tree_state.clone()),
            &NETWORK,
            IRONWOOD_ACTIVATION.into(),
        )
        .await
    }

    const MARKED_BYTE: u8 = 0x01;
    const FIRST_BYTE: usize = 0;
    const LAST_BYTE: usize = mocks::BLOCK_HASH_BYTES - 1;

    #[tokio::test]
    async fn a_well_formed_tree_state_keeps_its_height_and_reverses_its_block_hash() {
        let mut wire_hash = [0; mocks::BLOCK_HASH_BYTES];
        wire_hash[FIRST_BYTE] = MARKED_BYTE;
        let mut reversed_hash = [0; mocks::BLOCK_HASH_BYTES];
        reversed_hash[LAST_BYTE] = MARKED_BYTE;

        let frontiers = frontiers_of(protocol::TreeState {
            hash: hex::encode(wire_hash),
            ..mocks::empty_trees(IRONWOOD_ACTIVATION.into())
        })
        .await;

        assert_eq!(
            frontiers
                .map(|frontiers| (frontiers.block_height(), frontiers.block_hash()))
                .map_err(|unread| unread.to_string()),
            Ok((IRONWOOD_ACTIVATION.into(), block::BlockHash(reversed_hash)))
        );
    }

    #[tokio::test]
    async fn each_malformed_field_keeps_its_report() {
        let well_formed = mocks::empty_trees(IRONWOOD_ACTIVATION.into());
        for (malformed, report) in [
            (
                protocol::TreeState {
                    hash: MALFORMED_HASH_HEX.to_string(),
                    ..well_formed.clone()
                },
                "Block hash is not valid hex",
            ),
            (
                protocol::TreeState {
                    height: HEIGHT_BEYOND_32_BITS,
                    ..well_formed.clone()
                },
                "Invalid block height",
            ),
            (
                protocol::TreeState {
                    hash: SHORT_HASH_HEX.to_string(),
                    ..well_formed.clone()
                },
                "Invalid block hash length.",
            ),
        ] {
            let frontiers = frontiers_of(malformed).await;

            assert!(
                matches!(
                    &frontiers,
                    Err(ServerError::InvalidFrontier(invalid))
                        if invalid.to_string().starts_with(report)
                ),
                "a malformed tree state was reported as {:?}",
                frontiers.map(|_| "valid frontiers")
            );
        }
    }

    #[tokio::test]
    async fn an_omitted_tree_is_reported_as_not_served_when_another_field_is_malformed() {
        let frontiers = frontiers_of(protocol::TreeState {
            hash: MALFORMED_HASH_HEX.to_string(),
            ironwood_tree: mocks::OMITTED_TREE_HEX.to_string(),
            ..mocks::empty_trees(IRONWOOD_ACTIVATION.into())
        })
        .await;

        assert!(
            matches!(
                frontiers,
                Err(ServerError::TreeStateNotServed {
                    pool: PoolType::Shielded(ShieldedPool::Ironwood),
                    height,
                }) if height == IRONWOOD_ACTIVATION.into()
            ),
            "an omitted Ironwood tree was reported as {:?}",
            frontiers.map(|_| "valid frontiers")
        );
    }

    const TRANSPARENT_RECEIVER: TransparentReceiver = TransparentReceiver::Legacy(
        zcash_transparent::address::TransparentAddress::PublicKeyHash([0; 20]),
    );

    #[tokio::test]
    async fn an_empty_block_range_holds_no_transparent_transaction() {
        let (fetch_request_sender, request_count) = mocks::spawn_request_counter();

        let transactions = get_transparent_address_transactions(
            fetch_request_sender,
            &NETWORK,
            &TRANSPARENT_RECEIVER,
            mocks::empty_block_range(),
        )
        .await;

        assert!(
            matches!(transactions.as_deref(), Ok([])),
            "an empty block range gave {:?}",
            transactions.map(|transactions| transactions.len())
        );
        assert_eq!(
            request_count.load(atomic::Ordering::Acquire),
            mocks::NO_REQUESTS,
            "an empty block range reached the fetcher"
        );
    }

    /// Answers transaction requests with each status of `replies` in turn, then
    /// panics, so a caller that asks more often than the script allows fails.
    fn spawn_transaction_fetcher(
        replies: Vec<protocol::Status>,
    ) -> mpsc::UnboundedSender<FetchRequest> {
        let mut replies = replies.into_iter();
        mocks::spawn_transaction_fetcher(move |_txid| {
            Some(Err(replies.next().expect(
                "the test scripts one reply for each request it makes",
            )))
        })
    }

    fn snapshot_race() -> protocol::Status {
        protocol::Status::unknown(
            "Chain index error: unavailable: mempool is not coherent with the requested \
             snapshot; retry with a fresh snapshot",
        )
    }

    fn status_of(result: Result<protocol::RawTransaction, ServerError>) -> protocol::Status {
        match result {
            Err(ServerError::RequestFailed(status)) => status,
            other => panic!("expected a failed request, got {other:?}"),
        }
    }

    /// HYPOTHESIS: zaino answers a transaction request caught between two
    /// mempool snapshots with an `Unknown` status that asks the client to
    /// retry, and the client obeys, up to the retry ceiling. Falsified if the
    /// first such status surfaces, or if the ceiling is not enforced.
    #[tokio::test]
    async fn a_snapshot_race_is_retried_up_to_the_ceiling() {
        let within_ceiling: Vec<protocol::Status> = (0..MAX_RETRIES)
            .map(|_| snapshot_race())
            .chain([protocol::Status::not_found("gone")])
            .collect();
        let status = status_of(
            get_raw_transaction(
                spawn_transaction_fetcher(within_ceiling),
                TxId::from_bytes([0; 32]),
            )
            .await,
        );
        assert_eq!(status.code(), protocol::Code::NotFound, "{status}");

        let beyond_ceiling: Vec<protocol::Status> = (0..=MAX_RETRIES)
            .map(|_| snapshot_race())
            .chain([protocol::Status::not_found("never asked")])
            .collect();
        let status = status_of(
            get_raw_transaction(
                spawn_transaction_fetcher(beyond_ceiling),
                TxId::from_bytes([0; 32]),
            )
            .await,
        );
        assert_eq!(status.code(), protocol::Code::Unknown, "{status}");
    }

    /// HYPOTHESIS: any other failed request surfaces at once. Falsified if a
    /// second request is made.
    #[tokio::test]
    async fn an_unrelated_failure_is_not_retried() {
        let status = status_of(
            get_raw_transaction(
                spawn_transaction_fetcher(vec![protocol::Status::internal("broken")]),
                TxId::from_bytes([0; 32]),
            )
            .await,
        );
        assert_eq!(status.code(), protocol::Code::Internal, "{status}");
    }

    /// Zaino reports the protocol version with a `v` prefix. Servers that pre-date the field report an empty string.
    #[test]
    fn protocol_version_is_parsed_and_compared() {
        for (version, supported) in [
            ("v0.5.0", true),
            ("0.5.0", true),
            ("v0.5.1-rc.1", true),
            ("v1.0.0", true),
            ("v0.4.1", false),
            ("v0.4.0", false),
            ("", false),
            ("v0.5", false),
            ("unknown", false),
        ] {
            assert_eq!(
                parse_protocol_version(version)
                    .is_some_and(|version| version >= MIN_LIGHTWALLET_PROTOCOL_VERSION),
                supported,
                "{version}"
            );
        }
    }

    // the Bonsai post-quantum funding transaction mined on testnet in block 4,732,144. Its PQ output sits inside
    // the transparent bundle, so this build reads it.
    const V7_PQ_FUND_HEX: &str = include_str!("client/test_data/v7_pq_fund.hex");
    const V7_PQ_FUND_TXID: &str =
        "7d2bacef47fb7be565e6261f8787ff5c87b0dc48c43adbff8344a79b363fb804";
    const V7_PQ_FUND_HEIGHT: u32 = 4_732_144;
    // the same transaction with one more effecting bundle, of a type no registry assigns.
    const V7_UNKNOWN_BUNDLE_HEX: &str = include_str!("client/test_data/v7_unknown_bundle.hex");
    const UNKNOWN_BUNDLE_TYPE: u64 = 7;

    fn decode(hex_data: &str) -> Vec<u8> {
        hex::decode(hex_data.trim()).expect("the test data is hex")
    }

    fn read_testnet(data: &[u8]) -> Result<Option<Transaction>, ServerError> {
        read_transaction(
            &consensus::TEST_NETWORK,
            BlockHeight::from_u32(V7_PQ_FUND_HEIGHT),
            data,
        )
    }

    #[test]
    fn a_v7_transaction_with_pq_parts_is_read() {
        let transaction = read_testnet(&decode(V7_PQ_FUND_HEX))
            .expect("the transaction holds only recognized bundles")
            .expect("a transaction with recognized bundles is not skipped");
        assert_eq!(transaction.txid().to_string(), V7_PQ_FUND_TXID);
    }

    #[test]
    fn a_transaction_with_an_unrecognized_bundle_is_skipped() {
        let data = decode(V7_UNKNOWN_BUNDLE_HEX);
        let unknown = BundleId::new(
            zcash_primitives::transaction::zip248::BundleType::new(UNKNOWN_BUNDLE_TYPE)
                .expect("a small bundle type has a compactSize encoding"),
            zcash_primitives::transaction::zip248::BundleVariant::DEFAULT,
        );
        assert_eq!(unrecognized_bundles(&data), vec![unknown]);
        assert!(matches!(read_testnet(&data), Ok(None)));
    }

    #[test]
    fn a_truncated_transaction_is_an_error() {
        let data = decode(V7_PQ_FUND_HEX);
        let (_, truncated) = data.split_last().expect("the transaction is not empty");
        assert!(matches!(
            read_testnet(truncated),
            Err(ServerError::InvalidTransaction(_))
        ));
    }
}
