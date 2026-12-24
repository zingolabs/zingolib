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
    error::{MempoolError, ServerError, SyncRecoveryObservables},
    protocol,
    witness::Frontiers,
};

pub(crate) mod fetch;

const MAX_RETRIES: u8 = 3;
const RETRY_PAUSE: Duration = Duration::from_secs(3);

use zl_netutils::time::STREAM_MSG_TIMEOUT;

pub(crate) async fn next_stream_item<T>(
    stream: &mut protocol::IndexerStream<T>,
    stream_name: &'static str,
) -> Result<Option<T>, ServerError> {
    match tokio::time::timeout(STREAM_MSG_TIMEOUT, stream.next()).await {
        Ok(next) => next.map_err(ServerError::RequestFailed),
        Err(_) => Err(ServerError::StreamStalled {
            stream: stream_name,
            timeout: STREAM_MSG_TIMEOUT,
        }),
    }
}

/// - `MaybeRecoverableServer` failure + retries left: sleep [`RETRY_PAUSE`], count one retry
/// - otherwise: the failure, to surface
pub(crate) async fn retry_or_fail(
    failure: ServerError,
    retry_count: &mut u8,
) -> Result<(), ServerError> {
    if *retry_count == MAX_RETRIES {
        return Err(failure);
    }
    if failure.recovery_recommendation() != SyncRecoveryObservables::MaybeRecoverableServer {
        return Err(failure);
    }
    *retry_count += 1;
    tracing::debug!(%failure, retry = *retry_count, "retrying the request");
    tokio::time::sleep(RETRY_PAUSE).await;
    Ok(())
}

/// Reply channel of one [`FetchRequest`]
pub type Reply<T> = oneshot::Sender<Result<T, protocol::IndexerError>>;

/// `request` sent to the fetcher until answered, through [`retry_or_fail`]
async fn fetched<T>(
    fetch_request_sender: &UnboundedSender<FetchRequest>,
    request: impl Fn(Reply<T>) -> FetchRequest,
) -> Result<T, ServerError> {
    let mut retry_count = 0;
    loop {
        let (reply_sender, reply_receiver) = oneshot::channel();
        fetch_request_sender
            .send(request(reply_sender))
            .map_err(|_| ServerError::FetcherDropped)?;
        let reply = reply_receiver
            .await
            .map_err(|_| ServerError::FetcherDropped)?;
        match reply {
            Ok(fetched) => return Ok(fetched),
            Err(failure) => {
                retry_or_fail(ServerError::RequestFailed(failure), &mut retry_count).await?;
            }
        }
    }
}

/// Fetch requests are created and sent to the [`crate::client::fetch::fetch`] task when a connection to the server is required.
///
/// Each variant includes a [`Reply`] for returning the fetched data to the requester.
#[derive(Debug)]
pub enum FetchRequest {
    /// Gets the height of the blockchain from the server.
    ChainTip(Reply<protocol::BlockId>),
    /// Gets  a compact block of the given block height.
    CompactBlock(Reply<protocol::CompactBlock>, BlockHeight),
    /// Gets the specified range of compact blocks from the server (end exclusive).
    ///
    /// Compact blocks include transparent data if the `bool` is true, otherwise only shielded data.
    CompactBlockRange(Reply<protocol::CompactBlocks>, protocol::BlockSpan, bool),
    /// Gets the specified range of nullifiers from the server (end exclusive).
    NullifierRange(Reply<protocol::CompactBlocks>, protocol::BlockSpan),
    /// Gets the tree states for a specified block height.
    TreeState(Reply<blockchain::TreeStateReply>, BlockHeight),
    /// Get a full transaction by txid.
    Transaction(Reply<protocol::RawTransaction>, TxId),
    /// Get a list of unspent transparent output metadata for a given list of transparent addresses and start height.
    #[allow(dead_code)]
    UtxoMetadata(
        Reply<Vec<protocol::GetAddressUtxosReply>>,
        (Vec<String>, BlockHeight),
    ),
    /// Get a list of transactions for a given transparent address and block range.
    TransparentAddressTxs(
        Reply<protocol::RawTransactions>,
        (String, protocol::BlockSpan),
    ),
    /// Get a stream of shards.
    SubtreeRoots(Reply<protocol::SubtreeRoots>, u32, i32, u32),
}

/// Minimum lightwallet protocol version the server must serve. v0.4.0 added transparent data to compact blocks and
/// v0.5.0 added the Ironwood pool.
const MIN_LIGHTWALLET_PROTOCOL_VERSION: (u64, u64, u64) = (0, 5, 0);

/// - Requests the server's `LightdInfo`.
pub(crate) async fn check_lightwallet_protocol_version<C>(client: &mut C) -> Result<(), ServerError>
where
    C: Indexer,
{
    let version = fetch::get_lightd_info(client)
        .await?
        .lightwallet_protocol_version;

    if parse_protocol_version(&version)
        .is_some_and(|version| version >= MIN_LIGHTWALLET_PROTOCOL_VERSION)
    {
        Ok(())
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
    let chain_tip = fetched(&fetch_request_sender, FetchRequest::ChainTip).await?;
    Ok(BlockHeight::from_u32(chain_tip.height as u32))
}

/// Gets the specified range of compact blocks from the server (end exclusive).
///
/// Requires [`crate::client::fetch::fetch`] to be running concurrently, connected via the `fetch_request` channel.
pub(crate) async fn get_compact_block(
    fetch_request_sender: UnboundedSender<FetchRequest>,
    block_height: BlockHeight,
) -> Result<protocol::CompactBlock, ServerError> {
    fetched(&fetch_request_sender, |reply| {
        FetchRequest::CompactBlock(reply, block_height)
    })
    .await
}

/// Gets the specified range of compact blocks from the server (end exclusive).
///
/// Requires [`crate::client::fetch::fetch`] to be running concurrently, connected via the `fetch_request` channel.
pub(crate) async fn get_compact_block_range(
    fetch_request_sender: UnboundedSender<FetchRequest>,
    block_span: protocol::BlockSpan,
    include_transparent: bool,
) -> Result<protocol::CompactBlocks, ServerError> {
    fetched(&fetch_request_sender, |reply| {
        FetchRequest::CompactBlockRange(reply, block_span, include_transparent)
    })
    .await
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
    fetched(&fetch_request_sender, |reply| {
        FetchRequest::NullifierRange(reply, block_span)
    })
    .await
}

/// Gets the stream of shards (subtree roots)
/// from the server.
///
/// Requires [`crate::client::fetch::fetch`] to be running concurrently, connected via the `fetch_request` channel.
/// - failed stream: resumed after the last root received, through [`retry_or_fail`] (count reset
///   per root received)
pub(crate) async fn get_subtree_roots(
    fetch_request_sender: UnboundedSender<FetchRequest>,
    start_index: u32,
    shielded_protocol: i32,
    max_entries: u32,
) -> Result<Vec<protocol::SubtreeRoot>, ServerError> {
    let mut subtree_roots = Vec::new();
    let mut retry_count = 0;
    loop {
        let received = subtree_roots.len() as u32;
        let entries_left = match max_entries {
            protocol::UNLIMITED_ENTRIES => protocol::UNLIMITED_ENTRIES,
            cap if received == cap => return Ok(subtree_roots),
            cap => cap - received,
        };
        let mut subtree_root_stream = fetched(&fetch_request_sender, |reply| {
            FetchRequest::SubtreeRoots(
                reply,
                start_index + received,
                shielded_protocol,
                entries_left,
            )
        })
        .await?;
        loop {
            match next_stream_item(&mut subtree_root_stream, "SubtreeRoots").await {
                Ok(Some(subtree_root)) => {
                    subtree_roots.push(subtree_root);
                    retry_count = 0;
                }
                Ok(None) => return Ok(subtree_roots),
                Err(failure) => {
                    retry_or_fail(failure, &mut retry_count).await?;
                    break;
                }
            }
        }
    }
}

/// Gets the frontiers for a specified block height.
///
/// Requires [`crate::client::fetch::fetch`] to be running concurrently, connected via the `fetch_request` channel.
pub(crate) async fn get_frontiers(
    fetch_request_sender: UnboundedSender<FetchRequest>,
    consensus_parameters: &impl consensus::Parameters,
    block_height: BlockHeight,
) -> Result<Frontiers, ServerError> {
    let tree_state = fetched(&fetch_request_sender, |reply| {
        FetchRequest::TreeState(reply, block_height)
    })
    .await?;
    Frontiers::of_tree_state(&tree_state, consensus_parameters, block_height)
}

/// zaino's `Unknown` answer to a request caught between two mempool snapshots
const SNAPSHOT_RETRY_HINT: &str = "retry with a fresh snapshot";

/// - also asked again after each answer carrying [`SNAPSHOT_RETRY_HINT`] (at most [`MAX_RETRIES`])
pub(crate) async fn get_raw_transaction(
    fetch_request_sender: UnboundedSender<FetchRequest>,
    txid: TxId,
) -> Result<protocol::RawTransaction, ServerError> {
    let mut snapshot_retries = 0;
    loop {
        let reply = fetched(&fetch_request_sender, |reply| {
            FetchRequest::Transaction(reply, txid)
        })
        .await;
        match reply {
            Err(ServerError::RequestFailed(protocol::IndexerError::Answered(status)))
                if status.message().contains(SNAPSHOT_RETRY_HINT)
                    && snapshot_retries < MAX_RETRIES =>
            {
                snapshot_retries += 1;
            }
            reply => return reply,
        }
    }
}

pub(crate) fn parse_raw_transaction(
    consensus_parameters: &impl consensus::Parameters,
    raw_transaction: &protocol::RawTransaction,
) -> Result<(Transaction, BlockHeight), ServerError> {
    let block_height =
        BlockHeight::from_u32(u32::try_from(raw_transaction.height).expect("should be valid u32"));
    let transaction = read_transaction(consensus_parameters, block_height, &raw_transaction.data)?;

    Ok((transaction, block_height))
}

pub(crate) fn read_transaction(
    consensus_parameters: &impl consensus::Parameters,
    block_height: BlockHeight,
    data: &[u8],
) -> Result<Transaction, ServerError> {
    Transaction::read(
        data,
        consensus::BranchId::for_height(consensus_parameters, block_height),
    )
    .map_err(|error| {
        let bundles = unrecognized_bundles(data);
        if bundles.is_empty() {
            ServerError::InvalidTransaction(error)
        } else {
            ServerError::UnrecognizedBundles {
                block_height,
                bundles,
            }
        }
    })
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

    fetched(&fetch_request_sender, |reply| {
        FetchRequest::UtxoMetadata(reply, (transparent_addresses.clone(), start_height))
    })
    .await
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
    let address = server_address(consensus_parameters, receiver);
    let mut retry_count = 0;
    let raw_transactions = 'fetched: loop {
        let mut raw_transactions: Vec<protocol::RawTransaction> = Vec::new();
        let mut raw_transaction_stream = fetched(&fetch_request_sender, |reply| {
            FetchRequest::TransparentAddressTxs(reply, (address.clone(), block_span))
        })
        .await?;
        loop {
            match next_stream_item(&mut raw_transaction_stream, "TransparentAddressTxs").await {
                Ok(Some(raw_transaction)) => raw_transactions.push(raw_transaction),
                Ok(None) => break 'fetched raw_transactions,
                Err(failure) => {
                    retry_or_fail(failure, &mut retry_count).await?;
                    break;
                }
            }
        }
    };

    let transactions = raw_transactions
        .into_iter()
        .map(|raw_transaction| {
            let block_height = BlockHeight::from_u32(
                u32::try_from(raw_transaction.height).expect("should be valid u32"),
            );

            let transaction =
                read_transaction(consensus_parameters, block_height, &raw_transaction.data)?;

            Ok((block_height, transaction))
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

    /// Answers transaction requests with each of `replies` in turn, then
    /// panics, so a caller that asks more often than the script allows fails.
    fn spawn_transaction_fetcher(
        replies: Vec<mocks::TransactionReply>,
    ) -> mpsc::UnboundedSender<FetchRequest> {
        let mut replies = replies.into_iter();
        mocks::spawn_transaction_fetcher(move |_txid| {
            Some(
                replies
                    .next()
                    .expect("the test scripts one reply for each request it makes"),
            )
        })
    }

    /// zaino's answer to a transaction request caught between two mempool
    /// snapshots: retried up to the ceiling, then surfaced.
    #[tokio::test]
    async fn a_snapshot_race_is_retried_up_to_the_ceiling() {
        let snapshot_race = || {
            Err(protocol::IndexerError::Answered(protocol::Status::unknown(
                "Chain index error: unavailable: mempool is not coherent with the requested \
                 snapshot; retry with a fresh snapshot",
            )))
        };
        let within_ceiling = (0..MAX_RETRIES)
            .map(|_| snapshot_race())
            .chain([Ok(protocol::RawTransaction::default())])
            .collect();
        let fetched = get_raw_transaction(
            spawn_transaction_fetcher(within_ceiling),
            TxId::from_bytes([0; 32]),
        )
        .await;
        assert_eq!(
            fetched.expect("answered on the last try"),
            protocol::RawTransaction::default()
        );

        let beyond_ceiling = (0..=MAX_RETRIES).map(|_| snapshot_race()).collect();
        let fetched = get_raw_transaction(
            spawn_transaction_fetcher(beyond_ceiling),
            TxId::from_bytes([0; 32]),
        )
        .await;
        assert!(
            matches!(&fetched, Err(ServerError::RequestFailed(protocol::IndexerError::Answered(status)))
                if status.code() == protocol::Code::Unknown),
            "{fetched:?}"
        );
    }

    /// Each failure the same server may recover from: retried [`RETRY_PAUSE`]
    /// apart up to the ceiling, then surfaced; a refusal: surfaced at once.
    #[tokio::test(start_paused = true)]
    async fn a_request_is_retried_only_on_a_failure_the_server_may_recover_from() {
        let transient = [
            protocol::IndexerError::Unreached(protocol::Status::unavailable("no exit")),
            protocol::IndexerError::Lost(protocol::Status::unknown("reset")),
            protocol::IndexerError::Deadline(protocol::Status::cancelled("timeout expired")),
            protocol::IndexerError::Answered(protocol::Status::unavailable("overloaded")),
        ];
        for failure in transient {
            let within_ceiling = (0..MAX_RETRIES)
                .map(|_| Err(failure.clone()))
                .chain([Ok(protocol::RawTransaction::default())])
                .collect();
            let asked = tokio::time::Instant::now();
            let fetched = get_raw_transaction(
                spawn_transaction_fetcher(within_ceiling),
                TxId::from_bytes([0; 32]),
            )
            .await;
            assert_eq!(
                fetched.expect("answered on the last try"),
                protocol::RawTransaction::default(),
                "{failure:?}"
            );
            assert_eq!(
                asked.elapsed(),
                RETRY_PAUSE * MAX_RETRIES.into(),
                "{failure:?}"
            );

            let beyond_ceiling = (0..=MAX_RETRIES).map(|_| Err(failure.clone())).collect();
            let fetched = get_raw_transaction(
                spawn_transaction_fetcher(beyond_ceiling),
                TxId::from_bytes([0; 32]),
            )
            .await;
            assert!(
                matches!(fetched, Err(ServerError::RequestFailed(_))),
                "{failure:?}"
            );
        }

        let refused = vec![Err(protocol::IndexerError::Answered(
            protocol::Status::internal("broken"),
        ))];
        let fetched = get_raw_transaction(
            spawn_transaction_fetcher(refused),
            TxId::from_bytes([0; 32]),
        )
        .await;
        assert!(
            matches!(&fetched, Err(ServerError::RequestFailed(protocol::IndexerError::Answered(status)))
                if status.code() == protocol::Code::Internal),
            "{fetched:?}"
        );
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

    // the Bonsai post-quantum funding transaction, mined on testnet in block 4,732,144
    const V7_PQ_FUND_HEX: &str = include_str!("client/test_data/v7_pq_fund.hex");
    const V7_PQ_FUND_TXID: &str =
        "7d2bacef47fb7be565e6261f8787ff5c87b0dc48c43adbff8344a79b363fb804";
    const V7_PQ_FUND_HEIGHT: u32 = 4_732_144;
    // the same transaction with one more bundle, of a type that ZIP 248 does not assign
    const V7_UNKNOWN_BUNDLE_HEX: &str = include_str!("client/test_data/v7_unknown_bundle.hex");
    const UNKNOWN_BUNDLE_TYPE: u64 = 7;

    fn read_testnet(data: &[u8]) -> Result<Transaction, ServerError> {
        read_transaction(
            &consensus::TEST_NETWORK,
            BlockHeight::from_u32(V7_PQ_FUND_HEIGHT),
            data,
        )
    }

    fn decode(test_data: &str) -> Vec<u8> {
        hex::decode(test_data.trim()).expect("the test data is hex")
    }

    #[test]
    fn a_v7_transaction_with_recognized_bundles_is_read() {
        let transaction = read_testnet(&decode(V7_PQ_FUND_HEX))
            .expect("this build recognizes every bundle of it");
        assert_eq!(transaction.txid().to_string(), V7_PQ_FUND_TXID);
    }

    #[test]
    fn an_unrecognized_bundle_asks_for_a_wallet_update() {
        use zcash_primitives::transaction::zip248::{BundleType, BundleVariant};

        use crate::error::SyncRecoveryObservables;

        let unrecognized = BundleId::new(
            BundleType::new(UNKNOWN_BUNDLE_TYPE)
                .expect("a small bundle type has a compactSize encoding"),
            BundleVariant::DEFAULT,
        );
        let error = read_testnet(&decode(V7_UNKNOWN_BUNDLE_HEX))
            .expect_err("no build recognizes an unassigned bundle type");

        assert!(
            matches!(
                &error,
                ServerError::UnrecognizedBundles { block_height, bundles }
                    if *block_height == BlockHeight::from_u32(V7_PQ_FUND_HEIGHT)
                        && *bundles == [unrecognized]
            ),
            "{error:?}"
        );
        assert_eq!(
            error.recovery_recommendation(),
            SyncRecoveryObservables::Abort
        );
    }

    #[test]
    fn a_truncated_transaction_is_invalid() {
        let mut truncated = decode(V7_PQ_FUND_HEX);
        truncated.pop();
        assert!(matches!(
            read_testnet(&truncated),
            Err(ServerError::InvalidTransaction(_))
        ));
    }
}
