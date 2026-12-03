#![allow(dead_code)]
#![allow(unused_variables)]

use crate::wallet::{
    NullifierMap, OutputId, ScanTarget, ShardTrees, SyncState, TransactionRecord, WalletBlock,
    traits::{
        SyncBlocks, SyncNullifiers, SyncOutPoints, SyncShardTrees, SyncTransactions, SyncWallet,
    },
};
use incrementalmerkletree::{Hashable as _, Level, Marking, Position, Retention};
use orchard::tree::MerkleHashOrchard;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::convert::Infallible;
use std::future;
use std::net::Ipv4Addr;
use std::ops::Range;
use std::sync::{
    Arc,
    atomic::{self, AtomicUsize},
};
use std::task;
use std::time::Duration;
use tokio::sync::mpsc;
use tonic::codegen::http;
use tonic::transport;
use zcash_protocol::{ShieldedPool, TxId, consensus::BlockHeight};
use zl_common::chain;
use zl_netutils::lightwallet_protocol::{
    Address, AddressList, Balance, CompactTxStreamerClient, GetAddressUtxosReplyList,
    GetMempoolTxRequest, StandardFee,
};
use zl_netutils::request;
use zl_netutils::wire::Vocabulary as _;
use zl_netutils::{Indexer, TransparentIndexer};

use crate::{client, protocol, vocabulary};

pub(crate) const BLOCK_HASH_BYTES: usize = 32;
pub(crate) const EMPTY_TREE_HEX: &str = "000000";
pub(crate) const OMITTED_TREE_HEX: &str = "";

pub(crate) fn empty_trees(block_height: BlockHeight) -> protocol::TreeState {
    protocol::TreeState {
        height: u64::from(block_height),
        hash: hex::encode([0u8; BLOCK_HASH_BYTES]),
        sapling_tree: EMPTY_TREE_HEX.to_string(),
        orchard_tree: EMPTY_TREE_HEX.to_string(),
        ironwood_tree: EMPTY_TREE_HEX.to_string(),
        ..Default::default()
    }
}

pub(crate) fn with_tree_hex(
    mut tree_state: protocol::TreeState,
    pool: ShieldedPool,
    tree_hex: &str,
) -> protocol::TreeState {
    let pool_tree_hex = match pool {
        ShieldedPool::Sapling => &mut tree_state.sapling_tree,
        ShieldedPool::Orchard => &mut tree_state.orchard_tree,
        ShieldedPool::Ironwood => &mut tree_state.ironwood_tree,
    };
    *pool_tree_hex = tree_hex.to_string();

    tree_state
}

fn spawn_fetcher(
    mut answer: impl FnMut(client::FetchRequest) -> Result<(), client::FetchRequest> + Send + 'static,
) -> mpsc::UnboundedSender<client::FetchRequest> {
    let (fetch_request_sender, mut fetch_request_receiver) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(fetch_request) = fetch_request_receiver.recv().await {
            if answer(fetch_request).is_err() {
                panic!("unexpected fetch request");
            }
        }
    });

    fetch_request_sender
}

fn answer_tree_state(
    tree_state_at: &impl Fn(BlockHeight) -> protocol::TreeState,
    fetch_request: client::FetchRequest,
) -> Result<(), client::FetchRequest> {
    match fetch_request {
        client::FetchRequest::TreeState(reply_sender, block_height) => {
            let reply = vocabulary::Zcash::tree_state(tree_state_at(block_height));
            let _ignore_error = reply_sender.send(Ok(reply));
            Ok(())
        }
        other => Err(other),
    }
}

fn answer_transaction(
    reply_to: &mut impl FnMut(TxId) -> Option<TransactionReply>,
    fetch_request: client::FetchRequest,
) -> Result<(), client::FetchRequest> {
    match fetch_request {
        client::FetchRequest::Transaction(reply_sender, txid) => {
            if let Some(reply) = reply_to(txid) {
                let _ignore_error = reply_sender.send(reply);
            }
            Ok(())
        }
        other => Err(other),
    }
}

pub(crate) type TransactionReply = Result<protocol::RawTransaction, protocol::Status>;

pub(crate) fn spawn_tree_state_fetcher(
    tree_state_at: impl Fn(BlockHeight) -> protocol::TreeState + Send + 'static,
) -> mpsc::UnboundedSender<client::FetchRequest> {
    spawn_fetcher(move |fetch_request| answer_tree_state(&tree_state_at, fetch_request))
}

pub(crate) fn spawn_transaction_fetcher(
    mut reply_to: impl FnMut(TxId) -> Option<TransactionReply> + Send + 'static,
) -> mpsc::UnboundedSender<client::FetchRequest> {
    spawn_fetcher(move |fetch_request| answer_transaction(&mut reply_to, fetch_request))
}

pub(crate) fn spawn_tree_state_and_transaction_fetcher(
    tree_state_at: impl Fn(BlockHeight) -> protocol::TreeState + Send + 'static,
    mut reply_to: impl FnMut(TxId) -> Option<TransactionReply> + Send + 'static,
) -> mpsc::UnboundedSender<client::FetchRequest> {
    spawn_fetcher(move |fetch_request| {
        answer_tree_state(&tree_state_at, fetch_request)
            .or_else(|fetch_request| answer_transaction(&mut reply_to, fetch_request))
    })
}

pub(crate) fn spawn_chain_tip_fetcher(
    chain_height: u32,
) -> mpsc::UnboundedSender<client::FetchRequest> {
    spawn_fetcher(move |fetch_request| match fetch_request {
        client::FetchRequest::ChainTip(reply_sender) => {
            let _ignore_error = reply_sender.send(Ok(request::block_id(u64::from(chain_height))));
            Ok(())
        }
        other => Err(other),
    })
}

pub(crate) const NO_REQUESTS: usize = 0;
pub(crate) const EMPTY_RANGE_HEIGHT: u32 = 5;

pub(crate) fn empty_block_range() -> Range<BlockHeight> {
    BlockHeight::from_u32(EMPTY_RANGE_HEIGHT)..BlockHeight::from_u32(EMPTY_RANGE_HEIGHT)
}

pub(crate) fn spawn_request_counter() -> (
    mpsc::UnboundedSender<client::FetchRequest>,
    Arc<AtomicUsize>,
) {
    let request_count = Arc::new(AtomicUsize::new(0));
    let counted_requests = request_count.clone();
    let fetch_request_sender = spawn_fetcher(move |_unanswered| {
        counted_requests.fetch_add(1, atomic::Ordering::Release);
        Ok(())
    });

    (fetch_request_sender, request_count)
}

pub(crate) fn subtree_root(completing_block_height: u64) -> protocol::SubtreeRoot {
    protocol::SubtreeRoot {
        completing_block_height,
        ..Default::default()
    }
}

pub(crate) fn compact_block(height: u64) -> protocol::CompactBlock {
    protocol::CompactBlock {
        height,
        ..Default::default()
    }
}

pub(crate) fn orchard_subtree_root(root_hash: MerkleHashOrchard) -> protocol::SubtreeRoot {
    protocol::SubtreeRoot {
        root_hash: root_hash.to_bytes().to_vec(),
        ..Default::default()
    }
}

// An orchard shard tree in the state a wallet reaches once its own scanning has carried the tree past the roots
// the server supplied: shards 0 to 2 are bare server roots, shards 3 and 4 hold the wallet's own leaves, so the
// tree's resume index is 5 while only three roots were ever fetched.
pub(crate) fn orchard_tree_scanned_past_the_fetched_roots() -> ShardTrees {
    let mut shard_trees = ShardTrees::new();
    let tree = &mut shard_trees.orchard;
    // Three server roots land in shards 0 to 2 as bare leaf nodes holding only the hash. Any valid 32 bytes would
    // do, and the empty root keeps the ommers below consistent with the stored shards.
    let fetched_root = MerkleHashOrchard::empty_root(Level::from(crate::witness::SHARD_HEIGHT));
    crate::witness::add_subtree_roots(0, vec![orchard_subtree_root(fetched_root); 3], tree)
        .unwrap();
    // A frontier at the first position of a shard populates that shard with one call, where appending would
    // take a whole shard of leaves to reach the next one. The frontier at shard 3 stands in for the wallet's
    // birthday frontier or scanning landing there, and the one at shard 4 for scanning completing shard 3 and
    // reaching the first commitment of shard 4. A frontier carries one ommer per set bit of its position: shard
    // 3 is binary 11, so it carries the root of shard 2 at the shard level and the root over shards 0 and 1 one
    // level up, and shard 4 is binary 100, so it carries the root over shards 0 to 3 two levels up. The
    // checkpoint heights are arbitrary labels.
    for (shard_index, ommers) in [
        (
            3,
            vec![
                MerkleHashOrchard::empty_root(Level::from(crate::witness::SHARD_HEIGHT)),
                MerkleHashOrchard::empty_root(Level::from(crate::witness::SHARD_HEIGHT + 1)),
            ],
        ),
        (
            4,
            vec![MerkleHashOrchard::empty_root(Level::from(
                crate::witness::SHARD_HEIGHT + 2,
            ))],
        ),
    ] {
        let frontier = incrementalmerkletree::frontier::NonEmptyFrontier::from_parts(
            Position::from(shard_index << crate::witness::SHARD_HEIGHT),
            MerkleHashOrchard::empty_leaf(),
            ommers,
        )
        .unwrap();
        tree.insert_frontier_nodes(
            frontier,
            Retention::Checkpoint {
                id: BlockHeight::from_u32(shard_index as u32 * 100),
                marking: Marking::None,
            },
        )
        .unwrap();
    }
    shard_trees
}

#[derive(Debug, thiserror::Error)]
pub(super) enum MockWalletError {
    #[error("mock error")]
    AnErrorVariant(String),
}

type SyncStatePatch = Box<dyn Fn(&SyncState) -> Result<&SyncState, MockWalletError> + Send>;
type GetBirthdayPatch = Box<dyn Fn(&BlockHeight) -> Result<BlockHeight, MockWalletError> + Send>;
pub(super) struct MockWallet {
    birthday: BlockHeight,
    sync_state: SyncState,
    get_sync_state_patch: Option<SyncStatePatch>,
    get_birthday_patch: Option<GetBirthdayPatch>,
    wallet_blocks: BTreeMap<BlockHeight, WalletBlock>,
    wallet_transactions: HashMap<TxId, TransactionRecord>,
    nullifier_map: NullifierMap,
    outpoint_map: BTreeMap<OutputId, ScanTarget>,
    shard_trees: ShardTrees,
    transparent_addresses: BTreeMap<crate::keys::transparent::TransparentAddressId, String>,
}
impl MockWalletError {}

pub(super) struct MockWalletBuilder {
    birthday: BlockHeight,
    get_sync_state_patch: Option<SyncStatePatch>,
    get_birthday_patch: Option<GetBirthdayPatch>,
    sync_state: SyncState,
    wallet_blocks: BTreeMap<BlockHeight, WalletBlock>,
    wallet_transactions: HashMap<TxId, TransactionRecord>,
    nullifier_map: NullifierMap,
    outpoint_map: BTreeMap<OutputId, ScanTarget>,
    shard_trees: ShardTrees,
}

impl MockWalletBuilder {
    pub(crate) fn birthday(mut self, birthday: BlockHeight) -> Self {
        self.birthday = birthday;
        self
    }

    pub(crate) fn get_sync_state_patch(mut self, patch_fn: SyncStatePatch) -> Self {
        self.get_sync_state_patch = Some(patch_fn);
        self
    }
    pub(crate) fn get_birthday_patch(mut self, patch_fn: GetBirthdayPatch) -> Self {
        self.get_birthday_patch = Some(patch_fn);
        self
    }
    pub(crate) fn sync_state(mut self, sync_state: SyncState) -> Self {
        self.sync_state = sync_state;
        self
    }

    pub(crate) fn wallet_blocks(
        mut self,
        wallet_blocks: BTreeMap<BlockHeight, WalletBlock>,
    ) -> Self {
        self.wallet_blocks = wallet_blocks;
        self
    }

    pub(crate) fn wallet_transactions(
        mut self,
        wallet_transactions: HashMap<TxId, TransactionRecord>,
    ) -> Self {
        self.wallet_transactions = wallet_transactions;
        self
    }

    pub(crate) fn nullifier_map(mut self, nullifier_map: NullifierMap) -> Self {
        self.nullifier_map = nullifier_map;
        self
    }

    pub(crate) fn outpoint_map(mut self, outpoint_map: BTreeMap<OutputId, ScanTarget>) -> Self {
        self.outpoint_map = outpoint_map;
        self
    }

    pub(crate) fn shard_trees(mut self, shard_trees: ShardTrees) -> Self {
        self.shard_trees = shard_trees;
        self
    }
    pub(crate) fn new() -> MockWalletBuilder {
        MockWalletBuilder::default()
    }
    pub(crate) fn create_mock_wallet(self) -> MockWallet {
        MockWallet {
            birthday: self.birthday,
            get_sync_state_patch: self.get_sync_state_patch,
            get_birthday_patch: self.get_birthday_patch,
            sync_state: self.sync_state,
            wallet_blocks: self.wallet_blocks,
            wallet_transactions: self.wallet_transactions,
            nullifier_map: self.nullifier_map,
            outpoint_map: self.outpoint_map,
            shard_trees: self.shard_trees,
            transparent_addresses: BTreeMap::new(),
        }
    }
}
impl Default for MockWalletBuilder {
    fn default() -> Self {
        MockWalletBuilder {
            birthday: BlockHeight::from_u32(0),
            sync_state: SyncState::new(),
            get_sync_state_patch: None,
            get_birthday_patch: None,
            wallet_blocks: BTreeMap::new(),
            wallet_transactions: HashMap::new(),
            nullifier_map: NullifierMap::new(),
            outpoint_map: BTreeMap::new(),
            shard_trees: ShardTrees::new(),
        }
    }
}

impl SyncWallet for MockWallet {
    type Error = MockWalletError;

    fn get_birthday(&self) -> Result<BlockHeight, Self::Error> {
        if let Some(patch) = &self.get_birthday_patch {
            return patch(&self.birthday);
        }
        Ok(self.birthday)
    }

    fn get_sync_state(&self) -> Result<&crate::wallet::SyncState, Self::Error> {
        if let Some(patch) = &self.get_sync_state_patch {
            return patch(&self.sync_state);
        }
        Ok(&self.sync_state)
    }

    fn get_sync_state_mut(&mut self) -> Result<&mut crate::wallet::SyncState, Self::Error> {
        Ok(&mut self.sync_state)
    }

    fn get_unified_full_viewing_keys(
        &self,
    ) -> Result<
        std::collections::HashMap<zip32::AccountId, zcash_keys::keys::UnifiedFullViewingKey>,
        Self::Error,
    > {
        todo!()
    }

    /// The mock wallet does not keep shielded addresses, so a discovered address is accepted and dropped.
    fn add_orchard_address(
        &mut self,
        _account_id: zip32::AccountId,
        _address: orchard::Address,
        _diversifier_index: zip32::DiversifierIndex,
    ) -> Result<(), Self::Error> {
        Ok(())
    }

    /// The mock wallet does not keep shielded addresses, so a discovered address is accepted and dropped.
    fn add_sapling_address(
        &mut self,
        _account_id: zip32::AccountId,
        _address: sapling_crypto::PaymentAddress,
        _diversifier_index: zip32::DiversifierIndex,
    ) -> Result<(), Self::Error> {
        Ok(())
    }

    fn get_transparent_addresses(
        &self,
    ) -> Result<
        &std::collections::BTreeMap<crate::keys::transparent::TransparentAddressId, String>,
        Self::Error,
    > {
        Ok(&self.transparent_addresses)
    }

    fn get_transparent_addresses_mut(
        &mut self,
    ) -> Result<
        &mut std::collections::BTreeMap<crate::keys::transparent::TransparentAddressId, String>,
        Self::Error,
    > {
        Ok(&mut self.transparent_addresses)
    }

    fn set_save_flag(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}
impl SyncBlocks for MockWallet {
    fn get_wallet_block(
        &self,
        block_height: BlockHeight,
    ) -> Result<crate::wallet::WalletBlock, Self::Error> {
        self.wallet_blocks
            .get(&block_height)
            .cloned()
            .ok_or_else(|| {
                MockWalletError::AnErrorVariant(format!("no wallet block at {block_height}"))
            })
    }

    fn get_wallet_blocks_mut(
        &mut self,
    ) -> Result<&mut std::collections::BTreeMap<BlockHeight, crate::wallet::WalletBlock>, Self::Error>
    {
        Ok(&mut self.wallet_blocks)
    }
}
impl SyncTransactions for MockWallet {
    fn get_wallet_transactions(
        &self,
    ) -> Result<
        &std::collections::HashMap<zcash_protocol::TxId, crate::wallet::TransactionRecord>,
        Self::Error,
    > {
        Ok(&self.wallet_transactions)
    }

    fn get_wallet_transactions_mut(
        &mut self,
    ) -> Result<
        &mut std::collections::HashMap<zcash_protocol::TxId, crate::wallet::TransactionRecord>,
        Self::Error,
    > {
        Ok(&mut self.wallet_transactions)
    }
}
impl SyncNullifiers for MockWallet {
    fn get_nullifiers(&self) -> Result<&crate::wallet::NullifierMap, Self::Error> {
        Ok(&self.nullifier_map)
    }

    fn get_nullifiers_mut(&mut self) -> Result<&mut crate::wallet::NullifierMap, Self::Error> {
        Ok(&mut self.nullifier_map)
    }
}
impl SyncOutPoints for MockWallet {
    fn get_outpoints(
        &self,
    ) -> Result<
        &std::collections::BTreeMap<crate::wallet::OutputId, crate::wallet::ScanTarget>,
        Self::Error,
    > {
        Ok(&self.outpoint_map)
    }

    fn get_outpoints_mut(
        &mut self,
    ) -> Result<
        &mut std::collections::BTreeMap<crate::wallet::OutputId, crate::wallet::ScanTarget>,
        Self::Error,
    > {
        Ok(&mut self.outpoint_map)
    }
}
impl SyncShardTrees for MockWallet {
    fn get_shard_trees(&self) -> Result<&crate::wallet::ShardTrees, Self::Error> {
        todo!()
    }

    fn get_shard_trees_mut(&mut self) -> Result<&mut crate::wallet::ShardTrees, Self::Error> {
        Ok(&mut self.shard_trees)
    }
}

type SubtreeRootsScript =
    Arc<std::sync::Mutex<VecDeque<Vec<Result<protocol::SubtreeRoot, protocol::Status>>>>>;
type TaddressTxidsScript =
    Arc<std::sync::Mutex<VecDeque<Vec<Result<protocol::RawTransaction, protocol::Status>>>>>;

/// A real, second [`Indexer`] implementor with no network dependency, for
/// exercising `fetch_from_server`'s dispatch logic directly. Each method
/// panics unless its result was scripted first; extend with a `with_*`
/// builder method as more of `fetch_from_server`'s variants get tests.
#[derive(Clone, Default)]
pub(crate) struct MockIndexer {
    subtree_roots: SubtreeRootsScript,
    subtree_roots_requests: Arc<std::sync::Mutex<Vec<u32>>>,
    taddress_txids: TaddressTxidsScript,
    block_range: Option<Vec<Result<protocol::CompactBlock, protocol::Status>>>,
    block_range_nullifiers: Option<Vec<Result<protocol::CompactBlock, protocol::Status>>>,
}

impl MockIndexer {
    /// Scripts the one reply `get_subtree_roots` gives its only call.
    pub(crate) fn with_subtree_roots(
        self,
        roots: Vec<Result<protocol::SubtreeRoot, protocol::Status>>,
    ) -> Self {
        self.with_subtree_roots_calls(vec![roots])
    }

    /// Scripts one reply per successive `get_subtree_roots` call, in call
    /// order: `client::get_subtree_roots`'s retry/resume loop calls it
    /// again on every retryable stream error and on every unbounded resume
    /// pass, each time with the `start_index` the previous pass reached.
    pub(crate) fn with_subtree_roots_calls(
        self,
        calls: Vec<Vec<Result<protocol::SubtreeRoot, protocol::Status>>>,
    ) -> Self {
        *self.subtree_roots.lock().expect("not poisoned") = calls.into_iter().collect();
        self
    }

    /// The shared handle a test holds onto before moving `self` into the
    /// fetcher task, to read back which `start_index` each
    /// `get_subtree_roots` call was made with, in call order.
    pub(crate) fn subtree_roots_requests(&self) -> Arc<std::sync::Mutex<Vec<u32>>> {
        self.subtree_roots_requests.clone()
    }

    /// Scripts one reply per successive `get_taddress_txids` call, in call
    /// order: `client::get_transparent_address_transactions`'s retry loop
    /// calls it again, from scratch, on every retryable stream error.
    pub(crate) fn with_taddress_txids_calls(
        self,
        calls: Vec<Vec<Result<protocol::RawTransaction, protocol::Status>>>,
    ) -> Self {
        *self.taddress_txids.lock().expect("not poisoned") = calls.into_iter().collect();
        self
    }

    /// Scripts the one reply `get_block_range` gives its only call.
    pub(crate) fn with_block_range(
        mut self,
        blocks: Vec<Result<protocol::CompactBlock, protocol::Status>>,
    ) -> Self {
        self.block_range = Some(blocks);
        self
    }

    /// Scripts the one reply `get_block_range_nullifiers` gives its only
    /// call.
    pub(crate) fn with_block_range_nullifiers(
        mut self,
        blocks: Vec<Result<protocol::CompactBlock, protocol::Status>>,
    ) -> Self {
        self.block_range_nullifiers = Some(blocks);
        self
    }
}

/// Spawns the real fetcher task ([`client::fetch::fetch`]) over `client`, so
/// a test can drive `client.rs`'s request/retry functions against a
/// scripted [`MockIndexer`] through the same channel the production fetcher
/// uses, instead of hand-answering `FetchRequest`s itself.
pub(crate) fn spawn_fetch_task(client: MockIndexer) -> mpsc::UnboundedSender<client::FetchRequest> {
    let (fetch_request_sender, fetch_request_receiver) = mpsc::unbounded_channel();
    tokio::spawn(client::fetch::fetch(fetch_request_receiver, client));
    fetch_request_sender
}

const INDEXER_GRPC_SERVICE: &str = "cash.z.wallet.sdk.rpc.CompactTxStreamer";
const GRPC_CONTENT_TYPE: &str = "application/grpc";

struct NeverEndingBody;

impl tonic::codegen::Body for NeverEndingBody {
    type Data = tonic::codegen::Bytes;
    type Error = protocol::Status;

    fn poll_frame(
        self: std::pin::Pin<&mut Self>,
        _context: &mut task::Context<'_>,
    ) -> task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        task::Poll::Pending
    }
}

#[derive(Clone)]
struct StalledIndexerService;

impl tonic::server::NamedService for StalledIndexerService {
    const NAME: &'static str = INDEXER_GRPC_SERVICE;
}

impl tonic::codegen::Service<http::Request<tonic::body::Body>> for StalledIndexerService {
    type Response = http::Response<tonic::body::Body>;
    type Error = Infallible;
    type Future = future::Ready<Result<Self::Response, Self::Error>>;

    fn poll_ready(
        &mut self,
        _context: &mut task::Context<'_>,
    ) -> task::Poll<Result<(), Self::Error>> {
        task::Poll::Ready(Ok(()))
    }

    fn call(&mut self, _request: http::Request<tonic::body::Body>) -> Self::Future {
        let mut response = http::Response::new(tonic::body::Body::new(NeverEndingBody));
        response.headers_mut().insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static(GRPC_CONTENT_TYPE),
        );
        future::ready(Ok(response))
    }
}

/// - Binds an ephemeral port on the loopback address.
/// - Spawns a task that serves gRPC on that port until the runtime ends.
/// - Opens one connection to that port.
pub(crate) async fn stalled_subtree_roots() -> protocol::SubtreeRoots {
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("the loopback address has a free ephemeral port");
    let port = listener
        .local_addr()
        .expect("a bound listener has a local address")
        .port();
    tokio::spawn(
        transport::Server::builder()
            .add_service(StalledIndexerService)
            .serve_with_incoming(transport::server::TcpIncoming::from(listener)),
    );
    let channel =
        transport::Endpoint::from_shared(format!("http://{}:{port}", Ipv4Addr::LOCALHOST))
            .expect("a loopback address and a port form a valid URI")
            .connect()
            .await
            .expect("the listener bound above accepts the connection");
    let reply = CompactTxStreamerClient::new(channel)
        .get_subtree_roots(protocol::GetSubtreeRootsArg::default())
        .await
        .expect("the stalled service answers every call with response headers");
    protocol::Streaming::from(reply.into_inner())
}

impl Indexer for MockIndexer {
    type TreeState = chain::TreeStateReply;

    async fn get_lightd_info(
        &mut self,
        _timeout: Duration,
    ) -> Result<protocol::LightdInfo, protocol::Status> {
        unimplemented!("MockIndexer::get_lightd_info is not scripted by this test")
    }

    async fn get_standard_fee(
        &mut self,
        _timeout: Duration,
    ) -> Result<StandardFee, protocol::Status> {
        unimplemented!("MockIndexer::get_standard_fee is not scripted by this test")
    }

    async fn get_latest_block(
        &mut self,
        _timeout: Duration,
    ) -> Result<protocol::BlockId, protocol::Status> {
        unimplemented!("MockIndexer::get_latest_block is not scripted by this test")
    }

    async fn send_transaction(
        &mut self,
        _tx: protocol::RawTransaction,
        _timeout: Duration,
    ) -> Result<String, protocol::Status> {
        unimplemented!("MockIndexer::send_transaction is not scripted by this test")
    }

    async fn get_tree_state(
        &mut self,
        _block_id: protocol::BlockId,
        _timeout: Duration,
    ) -> Result<Self::TreeState, protocol::Status> {
        unimplemented!("MockIndexer::get_tree_state is not scripted by this test")
    }

    async fn get_block(
        &mut self,
        _block_id: protocol::BlockId,
        _timeout: Duration,
    ) -> Result<protocol::CompactBlock, protocol::Status> {
        unimplemented!("MockIndexer::get_block is not scripted by this test")
    }

    #[allow(deprecated)]
    async fn get_block_nullifiers(
        &mut self,
        _block_id: protocol::BlockId,
        _timeout: Duration,
    ) -> Result<protocol::CompactBlock, protocol::Status> {
        unimplemented!("MockIndexer::get_block_nullifiers is not scripted by this test")
    }

    async fn get_block_range(
        &mut self,
        _range: protocol::BlockRange,
        _timeout: Duration,
    ) -> Result<protocol::CompactBlocks, protocol::Status> {
        let blocks = self
            .block_range
            .take()
            .expect("the test scripts get_block_range before calling it");
        Ok(protocol::Streaming::scripted(blocks))
    }

    #[allow(deprecated)]
    async fn get_block_range_nullifiers(
        &mut self,
        _range: protocol::BlockRange,
        _timeout: Duration,
    ) -> Result<protocol::CompactBlocks, protocol::Status> {
        let blocks = self
            .block_range_nullifiers
            .take()
            .expect("the test scripts get_block_range_nullifiers before calling it");
        Ok(protocol::Streaming::scripted(blocks))
    }

    async fn get_transaction(
        &mut self,
        _filter: protocol::TxFilter,
        _timeout: Duration,
    ) -> Result<protocol::RawTransaction, protocol::Status> {
        unimplemented!("MockIndexer::get_transaction is not scripted by this test")
    }

    async fn get_mempool_tx(
        &mut self,
        _request: GetMempoolTxRequest,
        _timeout: Duration,
    ) -> Result<protocol::Streaming<protocol::CompactTx>, protocol::Status> {
        unimplemented!("MockIndexer::get_mempool_tx is not scripted by this test")
    }

    async fn get_mempool_stream(&mut self) -> Result<protocol::RawTransactions, protocol::Status> {
        unimplemented!("MockIndexer::get_mempool_stream is not scripted by this test")
    }

    async fn get_latest_tree_state(
        &mut self,
        _timeout: Duration,
    ) -> Result<Self::TreeState, protocol::Status> {
        unimplemented!("MockIndexer::get_latest_tree_state is not scripted by this test")
    }

    async fn get_subtree_roots(
        &mut self,
        arg: protocol::GetSubtreeRootsArg,
        _timeout: Duration,
    ) -> Result<protocol::SubtreeRoots, protocol::Status> {
        self.subtree_roots_requests
            .lock()
            .expect("not poisoned")
            .push(arg.start_index);
        let roots = self
            .subtree_roots
            .lock()
            .expect("not poisoned")
            .pop_front()
            .expect("the test scripts a get_subtree_roots reply for every retry/resume pass");
        Ok(protocol::Streaming::scripted(roots))
    }

    #[cfg(feature = "ping-very-insecure")]
    async fn ping(
        &mut self,
        _duration: zl_netutils::lightwallet_protocol::Duration,
        _timeout: Duration,
    ) -> Result<zl_netutils::lightwallet_protocol::PingResponse, protocol::Status> {
        unimplemented!("MockIndexer::ping is not scripted by this test")
    }
}

impl TransparentIndexer for MockIndexer {
    #[allow(deprecated)]
    async fn get_taddress_txids(
        &mut self,
        _filter: protocol::TransparentAddressBlockFilter,
        _timeout: Duration,
    ) -> Result<protocol::RawTransactions, protocol::Status> {
        let raw_transactions = self
            .taddress_txids
            .lock()
            .expect("not poisoned")
            .pop_front()
            .expect("the test scripts a get_taddress_txids reply for every retry pass");
        Ok(protocol::Streaming::scripted(raw_transactions))
    }

    async fn get_taddress_transactions(
        &mut self,
        _filter: protocol::TransparentAddressBlockFilter,
        _timeout: Duration,
    ) -> Result<protocol::RawTransactions, protocol::Status> {
        unimplemented!("MockIndexer::get_taddress_transactions is not scripted by this test")
    }

    async fn get_taddress_balance(
        &mut self,
        _addresses: AddressList,
        _timeout: Duration,
    ) -> Result<Balance, protocol::Status> {
        unimplemented!("MockIndexer::get_taddress_balance is not scripted by this test")
    }

    async fn get_taddress_balance_stream(
        &mut self,
        _addresses: Vec<Address>,
    ) -> Result<Balance, protocol::Status> {
        unimplemented!("MockIndexer::get_taddress_balance_stream is not scripted by this test")
    }

    async fn get_address_utxos(
        &mut self,
        _arg: protocol::GetAddressUtxosArg,
        _timeout: Duration,
    ) -> Result<GetAddressUtxosReplyList, protocol::Status> {
        unimplemented!("MockIndexer::get_address_utxos is not scripted by this test")
    }

    async fn get_address_utxos_stream(
        &mut self,
        _arg: protocol::GetAddressUtxosArg,
        _timeout: Duration,
    ) -> Result<protocol::Streaming<protocol::GetAddressUtxosReply>, protocol::Status> {
        unimplemented!("MockIndexer::get_address_utxos_stream is not scripted by this test")
    }
}
