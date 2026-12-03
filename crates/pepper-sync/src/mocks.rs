#![allow(dead_code)]
#![allow(unused_variables)]

use crate::engine::{WalletBlockOps as _, WalletBlockParts};
use crate::wallet::{
    NullifierMap, OutputId, ScanTarget, ShardTrees, SyncState, TransactionRecord, TreeBounds,
    WalletBlock,
    traits::{
        SyncBlocks, SyncNullifiers, SyncOutPoints, SyncShardTrees, SyncTransactions, SyncWallet,
    },
};
use incrementalmerkletree::{Hashable as _, Level, Marking, Position, Retention};
use orchard::tree::MerkleHashOrchard;
use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::sync::{
    Arc,
    atomic::{self, AtomicUsize},
};
use tokio::sync::mpsc;
use zcash_primitives::block::BlockHash;
use zcash_protocol::{ShieldedPool, TxId, consensus::BlockHeight, local_consensus::LocalNetwork};
use zl_netutils::request;
use zl_netutils::wire::Vocabulary as _;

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

pub(crate) fn spawn_tree_state_transaction_and_cover_fetcher(
    tree_state_at: impl Fn(BlockHeight) -> protocol::TreeState + Send + 'static,
    mut reply_to: impl FnMut(TxId) -> Option<TransactionReply> + Send + 'static,
    chain_height: u32,
    cover_blocks_of: impl Fn(protocol::BlockSpan) -> Vec<protocol::CompactBlock> + Send + 'static,
) -> mpsc::UnboundedSender<client::FetchRequest> {
    spawn_fetcher(move |fetch_request| {
        answer_tree_state(&tree_state_at, fetch_request)
            .or_else(|fetch_request| answer_transaction(&mut reply_to, fetch_request))
            .or_else(|fetch_request| answer_chain_tip(chain_height, fetch_request))
            .or_else(|fetch_request| match fetch_request {
                client::FetchRequest::CoverBlocks(reply_sender, block_span) => {
                    let _ignore_error = reply_sender.send(Ok(cover_blocks_of(block_span)));
                    Ok(())
                }
                other => Err(other),
            })
    })
}

// Answers as a chain that ends at `spend_height`: tree state requests with empty note commitment trees,
// transaction requests with `reply_to`, and cover block requests with the block at `spend_height` alone.
pub(crate) fn spawn_spend_fetcher(
    reply_to: impl FnMut(TxId) -> Option<TransactionReply> + Send + 'static,
    spend_height: BlockHeight,
) -> mpsc::UnboundedSender<client::FetchRequest> {
    spawn_tree_state_transaction_and_cover_fetcher(
        empty_trees,
        reply_to,
        spend_height.into(),
        move |_block_span| {
            vec![protocol::CompactBlock {
                height: spend_height.into(),
                ..Default::default()
            }]
        },
    )
}

fn answer_chain_tip(
    chain_height: u32,
    fetch_request: client::FetchRequest,
) -> Result<(), client::FetchRequest> {
    match fetch_request {
        client::FetchRequest::ChainTip(reply_sender) => {
            let _ignore_error = reply_sender.send(Ok(request::block_id(u64::from(chain_height))));
            Ok(())
        }
        other => Err(other),
    }
}

pub(crate) fn spawn_chain_tip_fetcher(
    chain_height: u32,
) -> mpsc::UnboundedSender<client::FetchRequest> {
    spawn_fetcher(move |fetch_request| answer_chain_tip(chain_height, fetch_request))
}

/// A local network with every upgrade active from `height`.
pub(crate) const fn activated_at(height: u32) -> LocalNetwork {
    let activation = Some(BlockHeight::from_u32(height));
    LocalNetwork {
        overwinter: activation,
        sapling: activation,
        blossom: activation,
        heartwood: activation,
        canopy: activation,
        nu5: activation,
        nu6: activation,
        nu6_1: activation,
        nu6_2: activation,
        nu6_3: activation,
        nu7: activation,
    }
}

pub(crate) const NO_REQUESTS: usize = 0;

pub(crate) fn wallet_block(block_height: BlockHeight, txids: Vec<TxId>) -> WalletBlock {
    const EMPTY_TREE_SIZE: u32 = 0;
    const UNIX_EPOCH: u32 = 0;

    WalletBlock::from_parts(WalletBlockParts {
        block_height,
        block_hash: BlockHash([0; BLOCK_HASH_BYTES]),
        prev_hash: BlockHash([0; BLOCK_HASH_BYTES]),
        time: UNIX_EPOCH,
        txids,
        tree_bounds: TreeBounds {
            sapling_initial_tree_size: EMPTY_TREE_SIZE,
            sapling_final_tree_size: EMPTY_TREE_SIZE,
            orchard_initial_tree_size: EMPTY_TREE_SIZE,
            orchard_final_tree_size: EMPTY_TREE_SIZE,
            ironwood_initial_tree_size: EMPTY_TREE_SIZE,
            ironwood_final_tree_size: EMPTY_TREE_SIZE,
        },
    })
}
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
