//! Note commitment trees from segment `frontiers` and streamed `tree_nodes`

use std::collections::{BTreeMap, HashMap};
use std::ops::Range;

use incrementalmerkletree::{Address, Hashable, Level, Position, Retention};
use orchard::tree::MerkleHashOrchard;
use rayon::iter::{IntoParallelIterator, ParallelIterator};
use shardtree::{
    LocatedPrunableTree, LocatedTree, RetentionFlags, ShardTree, Tree,
    store::{ShardStore, memory::MemoryShardStore},
};
use zcash_protocol::{ShieldedPool, consensus::BlockHeight};
use zl_common::engine::SHARD_HEIGHT;

use crate::error::SyncError;

/// Lowest `tree_nodes` level (ZIP "Note commitment trees": client hashes levels 1..8)
pub(crate) const STREAMED_NODE_MIN_LEVEL: u8 = 8;
/// Sapling, Orchard and Ironwood note commitment tree depth
pub(crate) const TREE_DEPTH: u8 = 32;
pub(crate) const NODE_BYTES: usize = 32;
/// Checkpoints kept per tree (one per scanned batch)
pub(crate) const MAX_CHECKPOINTS: usize = 100;

pub(crate) type NodeBytes = [u8; NODE_BYTES];
pub(crate) type PoolTree<H> = ShardTree<MemoryShardStore<H, BlockHeight>, TREE_DEPTH, SHARD_HEIGHT>;

/// Tree node with its 32-byte wire encoding
pub(crate) trait TreeNode: Hashable + Copy + PartialEq + Send + Sync + 'static {
    fn from_node_bytes(bytes: NodeBytes) -> Option<Self>;
    fn to_node_bytes(&self) -> NodeBytes;
}

impl TreeNode for sapling_crypto::Node {
    fn from_node_bytes(bytes: NodeBytes) -> Option<Self> {
        sapling_crypto::Node::from_bytes(bytes).into_option()
    }

    fn to_node_bytes(&self) -> NodeBytes {
        self.to_bytes()
    }
}

impl TreeNode for MerkleHashOrchard {
    fn from_node_bytes(bytes: NodeBytes) -> Option<Self> {
        MerkleHashOrchard::from_bytes(&bytes).into_option()
    }

    fn to_node_bytes(&self) -> NodeBytes {
        self.to_bytes()
    }
}

pub(crate) fn empty_tree<H: TreeNode>() -> PoolTree<H> {
    PoolTree::new(MemoryShardStore::empty(), MAX_CHECKPOINTS)
}

/// Copy of `tree`: shards, cap and checkpoints (`MemoryShardStore` is not `Clone`)
pub(crate) fn clone_tree<H: TreeNode>(tree: &PoolTree<H>) -> PoolTree<H> {
    let store = tree.store();
    let mut copy = MemoryShardStore::empty();
    let Ok(shard_roots) = store.get_shard_roots();
    for shard_root in shard_roots {
        let Ok(shard) = store.get_shard(shard_root);
        if let Some(shard) = shard {
            let Ok(()) = copy.put_shard(shard);
        }
    }
    let Ok(cap) = store.get_cap();
    let Ok(()) = copy.put_cap(cap);
    let Ok(()) = store.for_each_checkpoint(usize::MAX, |id, checkpoint| {
        copy.add_checkpoint(*id, checkpoint.clone())
    });
    PoolTree::new(copy, MAX_CHECKPOINTS)
}

/// Highest checkpointed block at or below `height`
pub(crate) fn checkpoint_at_or_below<H: TreeNode>(
    tree: &PoolTree<H>,
    height: BlockHeight,
) -> Option<BlockHeight> {
    let mut found = None;
    let Ok(()) = tree.store().for_each_checkpoint(usize::MAX, |id, _| {
        if *id <= height {
            found = found.max(Some(*id));
        }
        Ok(())
    });
    found
}

/// Complete level-`SHARD_HEIGHT` node `index` into `tree` (`false`: it contradicts nodes already there)
///
/// - `ShardTree::insert`: cap + shard, merged with scanned detail, root kept as the shard's annotation
pub(crate) fn insert_subtree_root<H: TreeNode>(
    tree: &mut PoolTree<H>,
    index: u64,
    root: H,
) -> bool {
    let address = Address::from_parts(Level::from(SHARD_HEIGHT), index);
    tree.insert(address, root).is_ok()
}

/// Located subtree and the checkpoints its leaves carry
#[derive(Debug, Clone)]
pub(crate) struct LocatedTreeData<H> {
    pub(crate) subtree: LocatedPrunableTree<H>,
    pub(crate) checkpoints: BTreeMap<BlockHeight, Position>,
}

/// Nodes `(ℓ, i)` with `STREAMED_NODE_MIN_LEVEL <= ℓ < 32` and `size_before < (i+1)·2^ℓ <= size_after`, by level then index
pub(crate) fn completed_node_addresses(
    size_before: u64,
    size_after: u64,
) -> impl Iterator<Item = Address> {
    (STREAMED_NODE_MIN_LEVEL..TREE_DEPTH).flat_map(move |level| {
        ((size_before >> level)..(size_after >> level))
            .map(move |index| Address::from_parts(Level::from(level), index))
    })
}

/// Node `(ℓ, ⌊size/2^ℓ⌋ − 1)` per set bit `ℓ` of `size`, by increasing level
pub(crate) fn frontier_node_addresses(size: u64) -> impl Iterator<Item = Address> {
    (0..TREE_DEPTH)
        .filter(move |level| size >> level & 1 == 1)
        .map(move |level| Address::from_parts(Level::from(level), (size >> level) - 1))
}

pub(crate) fn decode_node<H: TreeNode>(
    pool: ShieldedPool,
    address: Address,
    bytes: &[u8],
) -> Result<H, SyncError> {
    bytes
        .try_into()
        .ok()
        .and_then(H::from_node_bytes)
        .ok_or(SyncError::InvalidTreeNode { pool, address })
}

fn ephemeral_node<H: TreeNode>(
    pool: ShieldedPool,
    address: Address,
    node: H,
) -> Result<LocatedPrunableTree<H>, SyncError> {
    LocatedTree::from_parts(address, Tree::leaf((node, RetentionFlags::EPHEMERAL)))
        .map_err(|_| SyncError::InvalidTreeNode { pool, address })
}

fn insert<H: TreeNode>(
    pool: ShieldedPool,
    tree: &mut PoolTree<H>,
    located: LocatedTreeData<H>,
) -> Result<(), SyncError> {
    tree.insert_tree(located.subtree, located.checkpoints)
        .map(drop)
        .map_err(|error| shard_tree_error(pool, error))
}

fn shard_tree_error(pool: ShieldedPool, error: impl std::fmt::Display) -> SyncError {
    SyncError::ShardTree {
        pool,
        message: error.to_string(),
    }
}

/// Tree below a scan start of `size` leaves: each frontier node → node at its address
///
/// - level < `SHARD_HEIGHT`: reference leaf in its shard (never pruned into a neighbour: a range below, scanned
///   later, needs its siblings one by one)
/// - level >= `SHARD_HEIGHT`: `ShardTree::insert` (= → shard + cap, > → cap only)
/// - lowest set bit of `size` > `SHARD_HEIGHT` → empty shard at `size − 1` (for rollback to start)
pub(crate) fn insert_starting_frontier<H: TreeNode>(
    pool: ShieldedPool,
    tree: &mut PoolTree<H>,
    size: u64,
    frontier: &[Vec<u8>],
) -> Result<(), SyncError> {
    let addresses = frontier_node_addresses(size).collect::<Vec<_>>();
    if addresses.len() != frontier.len() {
        return Err(SyncError::FrontierNodeCount {
            pool,
            size,
            expected: addresses.len(),
            served: frontier.len(),
        });
    }
    for (address, node) in addresses.into_iter().zip(frontier) {
        let node = decode_node::<H>(pool, address, node)?;
        if u8::from(address.level()) < SHARD_HEIGHT {
            let reference =
                LocatedTree::from_parts(address, Tree::leaf((node, RetentionFlags::REFERENCE)))
                    .map_err(|_| SyncError::InvalidTreeNode { pool, address })?;
            tree.insert_tree(reference, BTreeMap::new())
                .map_err(|error| shard_tree_error(pool, error))?;
        } else {
            tree.insert(address, node)
                .map_err(|error| shard_tree_error(pool, error))?;
        }
    }
    if let Some(last_position) = size.checked_sub(1) {
        let boundary_shard = PoolTree::<H>::subtree_addr(Position::from(last_position));
        let Ok(stored) = tree.store().get_shard(boundary_shard);
        if stored.is_none() {
            let Ok(()) = tree
                .store_mut()
                .put_shard(LocatedTree::empty(boundary_shard));
        }
    }
    Ok(())
}

pub(crate) fn insert_located_trees<H: TreeNode>(
    pool: ShieldedPool,
    tree: &mut PoolTree<H>,
    located_trees: Vec<LocatedTreeData<H>>,
) -> Result<(), SyncError> {
    located_trees
        .into_iter()
        .try_for_each(|located| insert(pool, tree, located))
}

/// Located trees for leaves at `initial_position..` (same roots and witnesses as hashing every leaf)
///
/// - chunks with a non-ephemeral leaf, partial chunks and chunks lacking a node → leaves
/// - other runs → largest aligned node of `STREAMED_NODE_MIN_LEVEL..=SHARD_HEIGHT`, ephemeral leaf
pub(crate) fn build_located_trees_from_nodes<H: TreeNode>(
    pool: ShieldedPool,
    initial_position: Position,
    leaves_and_retentions: &[(H, Retention<BlockHeight>)],
    nodes: &HashMap<Address, NodeBytes>,
) -> Result<Vec<LocatedTreeData<H>>, SyncError> {
    let start = u64::from(initial_position);
    let end = start + leaves_and_retentions.len() as u64;
    let mut leaf_chunks = leaves_and_retentions
        .iter()
        .enumerate()
        .filter(|(_, (_, retention))| !matches!(retention, Retention::Ephemeral))
        .map(|(offset, _)| (start + offset as u64) >> STREAMED_NODE_MIN_LEVEL)
        .collect::<Vec<_>>();
    leaf_chunks.dedup();

    let mut leaf_runs: Vec<Range<u64>> = Vec::new();
    let mut located_trees = Vec::new();
    let mut position = start;
    while position < end {
        if let Some((address, node)) = covering_node(position, end, &leaf_chunks, nodes) {
            let node = decode_node::<H>(pool, address, node)?;
            located_trees.push(LocatedTreeData {
                subtree: ephemeral_node(pool, address, node)?,
                checkpoints: BTreeMap::new(),
            });
            position = u64::from(address.position_range_end());
        } else {
            let chunk_end = ((position >> STREAMED_NODE_MIN_LEVEL) + 1) << STREAMED_NODE_MIN_LEVEL;
            let run_end = end.min(chunk_end);
            match leaf_runs.last_mut() {
                Some(run) if run.end == position => run.end = run_end,
                _ => leaf_runs.push(position..run_end),
            }
            position = run_end;
        }
    }

    let leaf_trees = leaf_runs
        .into_par_iter()
        .filter_map(|run| {
            let offsets = (run.start - start) as usize..(run.end - start) as usize;
            LocatedPrunableTree::from_iter(
                Position::from(run.start)..Position::from(run.end),
                Level::from(SHARD_HEIGHT),
                leaves_and_retentions[offsets].iter().copied(),
            )
        })
        .map(|tree| LocatedTreeData {
            subtree: tree.subtree,
            checkpoints: tree.checkpoints,
        })
        .collect::<Vec<_>>();
    located_trees.extend(leaf_trees);
    Ok(located_trees)
}

/// Largest streamed node starting at `position` within `..end` and before the next leaf chunk
fn covering_node<'a>(
    position: u64,
    end: u64,
    leaf_chunks: &[u64],
    nodes: &'a HashMap<Address, NodeBytes>,
) -> Option<(Address, &'a NodeBytes)> {
    let chunk = position >> STREAMED_NODE_MIN_LEVEL;
    let next_leaf_chunk = leaf_chunks.partition_point(|leaf_chunk| *leaf_chunk < chunk);
    let limit = leaf_chunks.get(next_leaf_chunk).map_or(end, |leaf_chunk| {
        end.min(leaf_chunk << STREAMED_NODE_MIN_LEVEL)
    });
    (STREAMED_NODE_MIN_LEVEL..=SHARD_HEIGHT)
        .rev()
        .map(|level| Address::from_parts(Level::from(level), position >> level))
        .filter(|address| {
            u64::from(address.position_range_start()) == position
                && u64::from(address.position_range_end()) <= limit
        })
        .find_map(|address| nodes.get(&address).map(|node| (address, node)))
}

#[cfg(test)]
mod tests;
