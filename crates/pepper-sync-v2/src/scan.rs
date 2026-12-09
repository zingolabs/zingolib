//! Batch scanning: trial decryption, spend detection and commitment trees
//!
//! - own key set and decryption (pepper-sync's `ScanningKeys` and runners are crate-private)

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io;
use std::num::NonZeroU32;
use std::time::Instant;

use incrementalmerkletree::{Address, Marking, MerklePath, Position, Retention};
use orchard::{
    keys::FullViewingKey,
    note::{ExtractedNoteCommitment, Nullifier},
    note_encryption::{CompactAction, IronwoodDomain, OrchardDomain},
    tree::MerkleHashOrchard,
};
use rayon::{iter::ParallelIterator, slice::ParallelSlice};
use sapling_crypto::{NullifierDerivingKey, note_encryption::CompactOutputDescription};
use shardtree::store::{Checkpoint, ShardStore, TreeState};
use zcash_keys::keys::UnifiedFullViewingKey;
use zcash_note_encryption::{
    BatchDomain, EphemeralKeyBytes, ShieldedOutput, batch::try_compact_note_decryption,
};
use zcash_primitives::transaction::components::sapling::zip212_enforcement;
use zcash_protocol::{
    ShieldedPool,
    consensus::{self, BlockHeight},
};
use zip32::{AccountId, Scope};

use crate::{
    client::SubtreeRoot,
    error::SyncError,
    filter::{FilterMatch, TransparentOutPoint, TransparentQuery, match_block},
    full::{Memo, decrypt_action, decrypt_sapling},
    proto::{Block, CompactBlock, CompactOrchardAction, Transaction, TreeFrontier},
    segment::scanned_height,
    store::ResumePoint,
    timings::PhaseTimings,
    transparent::{TransparentLedger, touches_wallet},
    tree::{
        NodeBytes, PoolTree, TREE_DEPTH, TreeNode, build_located_trees_from_nodes,
        checkpoint_at_or_below, clone_tree, completed_node_addresses, empty_tree,
        insert_located_trees, insert_starting_frontier, insert_subtree_root,
    },
};
use zl_common::{engine::SHARD_HEIGHT, wallet::ShardTrees};

/// Outputs per `try_compact_note_decryption` call (one rayon task)
const DECRYPTION_CHUNK: usize = 1 << 10;
/// Leading note plaintext bytes in a compact output
const COMPACT_NOTE_SIZE: usize = 52;
pub(crate) const POOLS: [ShieldedPool; 3] = [
    ShieldedPool::Sapling,
    ShieldedPool::Orchard,
    ShieldedPool::Ironwood,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KeyOwner {
    pub account: AccountId,
    pub scope: Scope,
}

/// Decryption keys per pool (Ironwood shares the Orchard keys)
pub(crate) struct ScanKeys {
    pub(crate) sapling: Vec<(
        KeyOwner,
        sapling_crypto::keys::PreparedIncomingViewingKey,
        NullifierDerivingKey,
    )>,
    pub(crate) orchard: Vec<(
        KeyOwner,
        orchard::keys::PreparedIncomingViewingKey,
        FullViewingKey,
    )>,
}

impl ScanKeys {
    pub(crate) fn from_ufvks<'a>(
        ufvks: impl IntoIterator<Item = &'a (AccountId, UnifiedFullViewingKey)>,
    ) -> Self {
        let mut keys = Self {
            sapling: Vec::new(),
            orchard: Vec::new(),
        };
        for (account, ufvk) in ufvks {
            for scope in [Scope::External, Scope::Internal] {
                let owner = KeyOwner {
                    account: *account,
                    scope,
                };
                if let Some(dfvk) = ufvk.sapling() {
                    keys.sapling.push((
                        owner,
                        sapling_crypto::keys::PreparedIncomingViewingKey::new(&dfvk.to_ivk(scope)),
                        dfvk.to_nk(scope),
                    ));
                }
                if let Some(fvk) = ufvk.orchard() {
                    keys.orchard.push((
                        owner,
                        orchard::keys::PreparedIncomingViewingKey::new(&fvk.to_ivk(scope)),
                        fvk.clone(),
                    ));
                }
            }
        }
        keys
    }
}

/// Note received by a scanned key (`txid`: internal byte order)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceivedNote {
    pub pool: ShieldedPool,
    pub owner: KeyOwner,
    pub height: BlockHeight,
    pub txid: Vec<u8>,
    pub position: Position,
    pub value: u64,
    pub commitment: NodeBytes,
    pub nullifier: NodeBytes,
    pub spent_at: Option<BlockHeight>,
    pub memo: Option<Memo>,
    pub spendability: Spendability,
}

impl ReceivedNote {
    pub fn spendable(&self) -> bool {
        self.witness().is_some()
    }

    /// Merkle path at the view's anchor (`None`: not spendable there)
    pub fn witness(&self) -> Option<&NoteWitness> {
        match &self.spendability {
            Spendability::Witnessed(witness) => Some(witness),
            _ => None,
        }
    }
}

/// Merkle path of a note commitment, leaf to root, as the spend builders take it
///
/// - `Orchard`: Orchard and Ironwood pools (`orchard::tree::MerklePath::from` for the Orchard builder)
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoteWitness {
    Sapling(sapling_crypto::MerklePath),
    Orchard(MerklePath<MerkleHashOrchard, TREE_DEPTH>),
}

impl NoteWitness {
    /// 32 siblings, leaf level first
    pub(crate) fn siblings(&self) -> Vec<NodeBytes> {
        match self {
            Self::Sapling(path) => path
                .path_elems()
                .iter()
                .map(|node| node.to_bytes())
                .collect(),
            Self::Orchard(path) => path
                .path_elems()
                .iter()
                .map(|node| node.to_bytes())
                .collect(),
        }
    }
}

/// Note's standing at the view's anchor
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Spendability {
    Witnessed(NoteWitness),
    Spent,
    AboveAnchor,
    SubtreeUnscanned,
    Unchecked,
}

/// Which part of the chain a scanned block belongs to
///
/// - `Tip` = session base and up: scanned first, may still reorganize, rebuilt by every session
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Zone {
    History,
    Tip,
}

/// Mempool transaction paying or spending the wallet
///
/// - `txid`: internal byte order
/// - `received`: per pool (Sapling, Orchard, Ironwood)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MempoolTx {
    pub txid: Vec<u8>,
    pub received: [u64; 3],
    pub notes_spent: usize,
    pub transparent: bool,
}

/// - `tree`: history + this session's tip range (anchor, witnesses)
/// - `settled`: history + held roots only (stored)
/// - `sizes`: leaves below the next block to scan, per [`Zone`]
pub(crate) struct PoolState<H: TreeNode> {
    pool: ShieldedPool,
    pub(crate) tree: PoolTree<H>,
    pub(crate) settled: PoolTree<H>,
    sizes: [u64; 2],
    pub(crate) roots: Vec<SubtreeRoot>,
}

/// History as of the end of a pass (stored once the blocks below `front` are retrieved)
#[derive(Debug, Clone)]
pub(crate) struct HistoryMark {
    pub(crate) front: u64,
    prev_hash: Vec<u8>,
    anchor: Option<BlockHeight>,
    counters: Counters,
}

#[derive(Debug, Clone, Copy, Default)]
struct Counters {
    outputs: [u64; 3],
    filters_matched: u64,
    filters_absent: u64,
}

/// Share of a batch in one pool (`leaves`: `(height, txid, commitment)` per output, tree order)
#[derive(Default)]
struct PoolBatch {
    leaves: Vec<(BlockHeight, Vec<u8>, NodeBytes)>,
    nodes: HashMap<Address, NodeBytes>,
}

/// Wallet records and trees of one session
///
/// - [`Zone::Tip`] scanned before [`Zone::History`]: spends and inputs of tip blocks remembered, matched
///   against notes and coins found later
pub(crate) struct ScanState<P> {
    params: P,
    keys: ScanKeys,
    pub(crate) sapling: PoolState<sapling_crypto::Node>,
    pub(crate) orchard: PoolState<MerkleHashOrchard>,
    pub(crate) ironwood: PoolState<MerkleHashOrchard>,
    notes: Vec<ReceivedNote>,
    nullifier_index: HashMap<(ShieldedPool, NodeBytes), usize>,
    tip_spends: HashMap<(ShieldedPool, NodeBytes), BlockHeight>,
    tip_inputs: HashMap<TransparentOutPoint, (BlockHeight, [u8; 32])>,
    tip_base: Option<BlockHeight>,
    tip_scanned: Option<BlockHeight>,
    view_anchor: Option<BlockHeight>,
    history_anchor: Option<BlockHeight>,
    counters: [Counters; 2],
    pub(crate) transparent_query: TransparentQuery,
    pub(crate) transparent: TransparentLedger,
    pub(crate) transparent_hits: Vec<BlockHeight>,
    pub(crate) wallet_heights: Vec<u64>,
}

fn pool_index(pool: ShieldedPool) -> usize {
    usize::from(crate::store::pool_byte(pool))
}

fn pool_outputs(block: &CompactBlock, pool: ShieldedPool) -> u64 {
    block
        .vtx
        .iter()
        .map(|tx| match pool {
            ShieldedPool::Sapling => tx.outputs.len(),
            ShieldedPool::Orchard => tx.actions.len(),
            ShieldedPool::Ironwood => tx.ironwood_actions.len(),
        } as u64)
        .sum()
}

/// `(size before, size after)` of `pool`'s tree across `block`
fn tree_sizes(block: &CompactBlock, pool: ShieldedPool) -> Result<(u64, u64), SyncError> {
    let invalid = || SyncError::InvalidTreeSize {
        height: block.height,
        pool,
    };
    let metadata = block.chain_metadata.as_ref().ok_or_else(invalid)?;
    let after = match pool {
        ShieldedPool::Sapling => metadata.sapling_commitment_tree_size,
        ShieldedPool::Orchard => metadata.orchard_commitment_tree_size,
        ShieldedPool::Ironwood => metadata.ironwood_commitment_tree_size,
    };
    let before = after
        .checked_sub(pool_outputs(block, pool))
        .ok_or_else(invalid)?;
    Ok((before, after))
}

impl<H: TreeNode> PoolState<H> {
    /// Trees as stored (`settled`), `tree` a copy of them
    fn new(pool: ShieldedPool, settled: PoolTree<H>, roots: Vec<SubtreeRoot>) -> Self {
        Self {
            pool,
            tree: clone_tree(&settled),
            settled,
            sizes: [0; 2],
            roots,
        }
    }

    /// Trees a write into `zone` reaches
    fn trees(&mut self, zone: Zone) -> impl Iterator<Item = &mut PoolTree<H>> {
        let settled = (zone == Zone::History).then_some(&mut self.settled);
        std::iter::once(&mut self.tree).chain(settled)
    }

    /// Range of `zone` starting at tree size `size`, below it only `frontier`
    fn begin(
        &mut self,
        zone: Zone,
        size: u64,
        frontier: Option<&TreeFrontier>,
    ) -> Result<(), SyncError> {
        let pool = self.pool;
        let frontier = frontier.map_or(&[][..], |frontier| &frontier.nodes[..]);
        for tree in self.trees(zone) {
            insert_starting_frontier(pool, tree, size, frontier)?;
        }
        self.sizes[zone as usize] = size;
        Ok(())
    }

    /// Roots continuing the held ones (their shards settled: no reorganization reaches them)
    fn hold_roots(&mut self, roots: Vec<SubtreeRoot>) -> Result<(), SyncError> {
        let pool = self.pool;
        for root in roots {
            let index = self.roots.len() as u64;
            let mismatch = SyncError::SubtreeRootMismatch { pool, index };
            let node = H::from_node_bytes(root.root)
                .ok_or(SyncError::InvalidSubtreeRoot { pool, index })?;
            for tree in self.trees(Zone::History) {
                if !insert_subtree_root(tree, index, node) {
                    return Err(mismatch);
                }
            }
            self.roots.push(root);
        }
        Ok(())
    }

    /// Inserts the batch's leaves (`marked` offsets kept) and checkpoints `batch_end`
    fn extend(
        &mut self,
        zone: Zone,
        batch: &PoolBatch,
        marked: &HashSet<usize>,
        batch_end: BlockHeight,
        timings: &mut PhaseTimings,
    ) -> Result<(), SyncError> {
        let tree_build_start = Instant::now();
        let pool = self.pool;
        let size = self.sizes[zone as usize];
        let last = batch.leaves.len().checked_sub(1);
        let leaves_and_retentions = batch
            .leaves
            .iter()
            .enumerate()
            .map(|(offset, (height, _, commitment))| {
                let leaf = H::from_node_bytes(*commitment).ok_or(SyncError::InvalidOutput {
                    height: *height,
                    pool,
                })?;
                let marking = if marked.contains(&offset) {
                    Marking::Marked
                } else {
                    Marking::None
                };
                Ok((
                    leaf,
                    match (Some(offset) == last, marking) {
                        (true, marking) => Retention::Checkpoint {
                            id: batch_end,
                            marking,
                        },
                        (false, Marking::Marked) => Retention::Marked,
                        (false, _) => Retention::Ephemeral,
                    },
                ))
            })
            .collect::<Result<Vec<_>, SyncError>>()?;
        let located_trees = build_located_trees_from_nodes(
            pool,
            Position::from(size),
            &leaves_and_retentions,
            &batch.nodes,
        )?;
        timings.tree_build += tree_build_start.elapsed();

        let insert_start = Instant::now();
        let end = size + batch.leaves.len() as u64;
        for tree in self.trees(zone) {
            insert_located_trees(pool, tree, located_trees.clone())?;
            if last.is_none() {
                let tree_state = match end.checked_sub(1) {
                    Some(position) => TreeState::AtPosition(Position::from(position)),
                    None => TreeState::Empty,
                };
                let Ok(()) = tree.store_mut().add_checkpoint(
                    batch_end,
                    Checkpoint::from_parts(tree_state, BTreeSet::new()),
                );
            }
        }
        self.sizes[zone as usize] = end;
        timings.shard_tree_insert += insert_start.elapsed();
        Ok(())
    }

    /// Note's Merkle path at `anchor`, checked against `root` there (`None`: tree incomplete around it)
    fn witness(
        &self,
        note: &ReceivedNote,
        anchor: &BlockHeight,
        root: Option<H>,
    ) -> Result<Option<MerklePath<H, TREE_DEPTH>>, SyncError> {
        let Ok(Some(path)) = self.tree.witness_at_checkpoint_id(note.position, anchor) else {
            return Ok(None);
        };
        let leaf = H::from_node_bytes(note.commitment);
        match (leaf, root) {
            (Some(leaf), Some(root)) if path.root(leaf) == root => Ok(Some(path)),
            _ => Err(SyncError::WitnessMismatch {
                pool: self.pool,
                position: u64::from(note.position),
            }),
        }
    }

    fn root_at(&self, anchor: &BlockHeight) -> Option<H> {
        self.tree.root_at_checkpoint_id(anchor).ok().flatten()
    }
}

fn trial_decrypt<D, O>(
    ivks: &[D::IncomingViewingKey],
    outputs: &[(D, O)],
) -> Vec<Option<(D::Note, usize)>>
where
    D: BatchDomain + Sync,
    D::IncomingViewingKey: Sync,
    D::Note: Send,
    O: ShieldedOutput<D> + Sync,
{
    if ivks.is_empty() {
        return outputs.iter().map(|_| None).collect();
    }
    outputs
        .par_chunks(DECRYPTION_CHUNK)
        .flat_map_iter(|chunk| {
            try_compact_note_decryption(ivks, chunk)
                .into_iter()
                .map(|hit| hit.map(|((note, _recipient), key)| (note, key)))
        })
        .collect()
}

fn compact_ciphertext(bytes: &[u8]) -> Option<[u8; COMPACT_NOTE_SIZE]> {
    bytes.get(..COMPACT_NOTE_SIZE)?.try_into().ok()
}

fn compact_action(action: &CompactOrchardAction) -> Option<CompactAction> {
    Some(CompactAction::from_parts(
        Nullifier::from_bytes(&action.nullifier.clone().try_into().ok()?).into_option()?,
        ExtractedNoteCommitment::from_bytes(&action.cmx.clone().try_into().ok()?).into_option()?,
        EphemeralKeyBytes(action.ephemeral_key.clone().try_into().ok()?),
        compact_ciphertext(&action.ciphertext)?,
    ))
}

impl<P: consensus::Parameters> ScanState<P> {
    /// State as stored at `point` (`None`: nothing scanned, empty trees)
    pub(crate) fn new(
        params: P,
        keys: ScanKeys,
        mut transparent_query: TransparentQuery,
        point: Option<ResumePoint>,
    ) -> Self {
        let point = point.unwrap_or_else(|| ResumePoint {
            height: 0,
            prev_hash: Vec::new(),
            trees: ShardTrees {
                sapling: empty_tree(),
                orchard: empty_tree(),
                ironwood: empty_tree(),
            },
            roots: Default::default(),
            notes: Vec::new(),
            coins: Vec::new(),
            spends: Vec::new(),
            anchor: None,
            outputs_scanned: [0; 3],
            transparent_hits: Vec::new(),
            filters_matched: 0,
            filters_absent: 0,
        });
        transparent_query.add_outpoints(point.coins.iter().map(|coin| coin.outpoint));
        let nullifier_index = point
            .notes
            .iter()
            .enumerate()
            .map(|(index, note)| ((note.pool, note.nullifier), index))
            .collect();
        let [sapling_roots, orchard_roots, ironwood_roots] = point.roots;
        Self {
            params,
            keys,
            sapling: PoolState::new(ShieldedPool::Sapling, point.trees.sapling, sapling_roots),
            orchard: PoolState::new(ShieldedPool::Orchard, point.trees.orchard, orchard_roots),
            ironwood: PoolState::new(ShieldedPool::Ironwood, point.trees.ironwood, ironwood_roots),
            notes: point.notes,
            nullifier_index,
            tip_spends: HashMap::new(),
            tip_inputs: HashMap::new(),
            tip_base: None,
            tip_scanned: None,
            view_anchor: None,
            history_anchor: point.anchor,
            counters: [
                Counters {
                    outputs: point.outputs_scanned,
                    filters_matched: point.filters_matched,
                    filters_absent: point.filters_absent,
                },
                Counters::default(),
            ],
            transparent_query,
            transparent: TransparentLedger {
                coins: point.coins,
                spends: point.spends,
            },
            transparent_hits: point.transparent_hits,
            wallet_heights: Vec::new(),
        }
    }

    fn size(&self, pool: ShieldedPool, zone: Zone) -> u64 {
        match pool {
            ShieldedPool::Sapling => self.sapling.sizes[zone as usize],
            ShieldedPool::Orchard => self.orchard.sizes[zone as usize],
            ShieldedPool::Ironwood => self.ironwood.sizes[zone as usize],
        }
    }

    /// Count of held roots of `pool` (`GetSubtreeRoots.start_index`)
    pub(crate) fn roots_held(&self, pool: ShieldedPool) -> u32 {
        let held = match pool {
            ShieldedPool::Sapling => self.sapling.roots.len(),
            ShieldedPool::Orchard => self.orchard.roots.len(),
            ShieldedPool::Ironwood => self.ironwood.roots.len(),
        };
        u32::try_from(held).expect("2^16 roots fill a depth-32 tree")
    }

    /// Roots of `pool` continuing the held ones
    ///
    /// - root contradicting scanned or held nodes → `SubtreeRootMismatch`
    pub(crate) fn hold_roots(
        &mut self,
        pool: ShieldedPool,
        roots: Vec<SubtreeRoot>,
    ) -> Result<(), SyncError> {
        match pool {
            ShieldedPool::Sapling => self.sapling.hold_roots(roots),
            ShieldedPool::Orchard => self.orchard.hold_roots(roots),
            ShieldedPool::Ironwood => self.ironwood.hold_roots(roots),
        }
    }

    fn held_root(&self, pool: ShieldedPool, index: u64) -> Option<&SubtreeRoot> {
        let roots = match pool {
            ShieldedPool::Sapling => &self.sapling.roots,
            ShieldedPool::Orchard => &self.orchard.roots,
            ShieldedPool::Ironwood => &self.ironwood.roots,
        };
        roots.get(usize::try_from(index).ok()?)
    }

    /// Range of `zone` starting at `first_block` (a segment's first block: every tree below it = its `frontiers`)
    pub(crate) fn begin_range(
        &mut self,
        first_block: &CompactBlock,
        zone: Zone,
    ) -> Result<(), SyncError> {
        let frontiers = first_block
            .frontiers
            .as_ref()
            .ok_or(SyncError::MissingFrontier {
                height: first_block.height,
            })?;
        let size = |pool| tree_sizes(first_block, pool).map(|(before, _)| before);
        let contradicted = |error| match error {
            SyncError::ShardTree { pool, .. } => SyncError::FrontierMismatch {
                pool,
                height: first_block.height,
            },
            error => error,
        };
        self.sapling
            .begin(
                zone,
                size(ShieldedPool::Sapling)?,
                frontiers.sapling.as_ref(),
            )
            .map_err(contradicted)?;
        self.orchard
            .begin(
                zone,
                size(ShieldedPool::Orchard)?,
                frontiers.orchard.as_ref(),
            )
            .map_err(contradicted)?;
        self.ironwood
            .begin(
                zone,
                size(ShieldedPool::Ironwood)?,
                frontiers.ironwood.as_ref(),
            )
            .map_err(contradicted)?;
        if zone == Zone::Tip {
            self.tip_base = Some(scanned_height(first_block.height));
        }
        Ok(())
    }

    /// Forgets the tip range: trees back to history alone, tip notes, coins, spends and counters dropped
    pub(crate) fn reset_tip(&mut self) {
        self.sapling.tree = clone_tree(&self.sapling.settled);
        self.orchard.tree = clone_tree(&self.orchard.settled);
        self.ironwood.tree = clone_tree(&self.ironwood.settled);
        self.tip_spends.clear();
        self.tip_inputs.clear();
        self.counters[Zone::Tip as usize] = Counters::default();
        self.tip_scanned = None;
        self.view_anchor = None;
        if let Some(base) = self.tip_base.take() {
            self.drop_records(|height| height >= base);
        }
    }

    /// Drops notes, coins, spends, hits and retrieval targets at heights `orphaned` holds for
    fn drop_records(&mut self, orphaned: impl Fn(BlockHeight) -> bool) {
        self.notes.retain(|note| !orphaned(note.height));
        for note in &mut self.notes {
            if note.spent_at.is_some_and(&orphaned) {
                note.spent_at = None;
            }
        }
        self.nullifier_index = self
            .notes
            .iter()
            .enumerate()
            .map(|(index, note)| ((note.pool, note.nullifier), index))
            .collect();
        self.transparent.retain(|height| !orphaned(height));
        self.transparent_hits.retain(|hit| !orphaned(*hit));
        self.wallet_heights
            .retain(|height| !orphaned(scanned_height(*height)));
    }

    /// Matches each compact block's `transparent_filter` against the query, returning the hit heights
    pub(crate) fn match_filters(
        &mut self,
        blocks: &[CompactBlock],
        zone: Zone,
        timings: &mut PhaseTimings,
    ) -> Result<Vec<u64>, SyncError> {
        let filter_start = Instant::now();
        let mut counters = self.counters[zone as usize];
        let mut hits = Vec::new();
        for block in blocks {
            let matched =
                if self.transparent_query.is_empty() && !block.transparent_filter.is_empty() {
                    Some(FilterMatch::Miss)
                } else {
                    match_block(
                        &block.hash,
                        &block.transparent_filter,
                        &self.transparent_query,
                    )
                };
            match matched {
                Some(FilterMatch::Absent) => counters.filters_absent += 1,
                Some(FilterMatch::Miss) => counters.filters_matched += 1,
                Some(FilterMatch::Hit) => {
                    counters.filters_matched += 1;
                    self.transparent_hits.push(scanned_height(block.height));
                    hits.push(block.height);
                }
                None => {
                    return Err(SyncError::InvalidTransparentFilter {
                        height: block.height,
                    });
                }
            }
        }
        self.counters[zone as usize] = counters;
        timings.transparent_filter += filter_start.elapsed();
        Ok(hits)
    }

    /// Scans consecutive `blocks` continuing the range of `zone`
    pub(crate) fn scan_batch(
        &mut self,
        blocks: &[CompactBlock],
        zone: Zone,
    ) -> Result<PhaseTimings, SyncError> {
        let mut timings = PhaseTimings::default();
        let Some(batch_end) = blocks.last().map(|block| scanned_height(block.height)) else {
            return Ok(timings);
        };

        let mut pools: [PoolBatch; 3] = Default::default();
        let mut sapling_outputs = Vec::new();
        let mut orchard_actions = Vec::new();
        let mut ironwood_actions = Vec::new();
        let mut spends = Vec::new();
        for block in blocks {
            let height = scanned_height(block.height);
            let tree_nodes = block.tree_nodes.clone().unwrap_or_default();
            for pool in POOLS {
                let batch = &mut pools[pool_index(pool)];
                let (before, after) = tree_sizes(block, pool)?;
                if before != self.size(pool, zone) + batch.leaves.len() as u64 {
                    return Err(SyncError::InvalidTreeSize {
                        height: block.height,
                        pool,
                    });
                }
                let served = match pool {
                    ShieldedPool::Sapling => &tree_nodes.sapling,
                    ShieldedPool::Orchard => &tree_nodes.orchard,
                    ShieldedPool::Ironwood => &tree_nodes.ironwood,
                };
                let addresses = completed_node_addresses(before, after).collect::<Vec<_>>();
                if addresses.len() != served.len() {
                    return Err(SyncError::TreeNodeCount {
                        height: block.height,
                        pool,
                        expected: addresses.len(),
                        served: served.len(),
                    });
                }
                for (address, node) in addresses.into_iter().zip(served) {
                    let node: NodeBytes = node
                        .as_slice()
                        .try_into()
                        .map_err(|_| SyncError::InvalidTreeNode { pool, address })?;
                    // scanned level-16 node against the root held for it
                    if u8::from(address.level()) == SHARD_HEIGHT
                        && self
                            .held_root(pool, address.index())
                            .is_some_and(|held| held.root != node)
                    {
                        return Err(SyncError::SubtreeRootMismatch {
                            pool,
                            index: address.index(),
                        });
                    }
                    batch.nodes.insert(address, node);
                }
            }
            let invalid = |pool| SyncError::InvalidOutput { height, pool };
            let commitment = |bytes: &[u8], pool| -> Result<NodeBytes, SyncError> {
                bytes.try_into().map_err(|_| invalid(pool))
            };
            let zip212 = zip212_enforcement(&self.params, height);
            for tx in &block.vtx {
                for spend in &tx.spends {
                    spends.push((
                        ShieldedPool::Sapling,
                        spend.nf.clone(),
                        height,
                        tx.txid.clone(),
                    ));
                }
                for output in &tx.outputs {
                    let cmu = commitment(&output.cmu, ShieldedPool::Sapling)?;
                    let description = CompactOutputDescription {
                        ephemeral_key: EphemeralKeyBytes(commitment(
                            &output.ephemeral_key,
                            ShieldedPool::Sapling,
                        )?),
                        cmu: sapling_crypto::note::ExtractedNoteCommitment::from_bytes(&cmu)
                            .into_option()
                            .ok_or(invalid(ShieldedPool::Sapling))?,
                        enc_ciphertext: compact_ciphertext(&output.ciphertext)
                            .ok_or(invalid(ShieldedPool::Sapling))?,
                    };
                    sapling_outputs.push((
                        sapling_crypto::note_encryption::SaplingDomain::new(zip212),
                        description,
                    ));
                    pools[0].leaves.push((height, tx.txid.clone(), cmu));
                }
                for (pool, actions, decryptable) in [
                    (ShieldedPool::Orchard, &tx.actions, &mut orchard_actions),
                    (
                        ShieldedPool::Ironwood,
                        &tx.ironwood_actions,
                        &mut ironwood_actions,
                    ),
                ] {
                    for action in actions {
                        spends.push((pool, action.nullifier.clone(), height, tx.txid.clone()));
                        decryptable.push(compact_action(action).ok_or(invalid(pool))?);
                        pools[pool_index(pool)].leaves.push((
                            height,
                            tx.txid.clone(),
                            commitment(&action.cmx, pool)?,
                        ));
                    }
                }
            }
        }

        let decryption_start = Instant::now();
        let sapling_ivks = self
            .keys
            .sapling
            .iter()
            .map(|(_, ivk, _)| ivk.clone())
            .collect::<Vec<_>>();
        let orchard_ivks = self
            .keys
            .orchard
            .iter()
            .map(|(_, ivk, _)| ivk.clone())
            .collect::<Vec<_>>();
        let sapling_hits = trial_decrypt(&sapling_ivks, &sapling_outputs);
        let orchard_hits = trial_decrypt(
            &orchard_ivks,
            &orchard_actions
                .into_iter()
                .map(|action| (OrchardDomain::for_compact_action(&action), action))
                .collect::<Vec<_>>(),
        );
        let ironwood_hits = trial_decrypt(
            &orchard_ivks,
            &ironwood_actions
                .into_iter()
                .map(|action| (IronwoodDomain::for_compact_action(&action), action))
                .collect::<Vec<_>>(),
        );
        timings.trial_decryption += decryption_start.elapsed();

        let update_start = Instant::now();
        let mut marked: [HashSet<usize>; 3] = Default::default();
        let mut received = Vec::new();
        for (offset, hit) in sapling_hits.into_iter().enumerate() {
            if let Some((note, key)) = hit {
                let (owner, _, nk) = &self.keys.sapling[key];
                let position = self.size(ShieldedPool::Sapling, zone) + offset as u64;
                received.push((
                    ShieldedPool::Sapling,
                    offset,
                    *owner,
                    note.value().inner(),
                    note.nf(nk, position).0,
                ));
            }
        }
        for (pool, hits) in [
            (ShieldedPool::Orchard, orchard_hits),
            (ShieldedPool::Ironwood, ironwood_hits),
        ] {
            for (offset, hit) in hits.into_iter().enumerate() {
                if let Some((note, key)) = hit {
                    let (owner, _, fvk) = &self.keys.orchard[key];
                    received.push((
                        pool,
                        offset,
                        *owner,
                        note.value().inner(),
                        note.nullifier(fvk).to_bytes(),
                    ));
                }
            }
        }
        for (pool, offset, owner, value, nullifier) in received {
            let (height, txid, commitment) = pools[pool_index(pool)].leaves[offset].clone();
            marked[pool_index(pool)].insert(offset);
            self.wallet_heights.push(u64::from(height));
            // spent in a tip block scanned before this note
            let spent_at = self.tip_spends.get(&(pool, nullifier)).copied();
            self.wallet_heights.extend(spent_at.map(u64::from));
            self.nullifier_index
                .insert((pool, nullifier), self.notes.len());
            self.notes.push(ReceivedNote {
                pool,
                owner,
                height,
                txid,
                position: Position::from(self.size(pool, zone) + offset as u64),
                value,
                commitment,
                nullifier,
                spent_at,
                memo: None,
                spendability: Spendability::Unchecked,
            });
        }
        for (pool, nullifier, height, _txid) in spends {
            let Ok(nullifier) = NodeBytes::try_from(nullifier.as_slice()) else {
                return Err(SyncError::InvalidOutput { height, pool });
            };
            if zone == Zone::Tip {
                self.tip_spends.entry((pool, nullifier)).or_insert(height);
            }
            if let Some(index) = self.nullifier_index.get(&(pool, nullifier)) {
                self.notes[*index].spent_at.get_or_insert(height);
                self.wallet_heights.push(u64::from(height));
            }
        }
        timings.wallet_update += update_start.elapsed();

        let counters = &mut self.counters[zone as usize];
        for pool in POOLS {
            counters.outputs[pool_index(pool)] += pools[pool_index(pool)].leaves.len() as u64;
        }
        let [sapling_batch, orchard_batch, ironwood_batch] = &pools;
        let [sapling_marked, orchard_marked, ironwood_marked] = &marked;
        self.sapling
            .extend(zone, sapling_batch, sapling_marked, batch_end, &mut timings)?;
        self.orchard
            .extend(zone, orchard_batch, orchard_marked, batch_end, &mut timings)?;
        self.ironwood.extend(
            zone,
            ironwood_batch,
            ironwood_marked,
            batch_end,
            &mut timings,
        )?;
        match zone {
            Zone::History => self.history_anchor = Some(batch_end),
            Zone::Tip => self.tip_scanned = Some(batch_end),
        }
        Ok(timings)
    }

    /// History scanned up to segment boundary `front` (`prev_hash`: hash of block `front − 1`)
    pub(crate) fn mark_history(&self, front: u64, prev_hash: Vec<u8>) -> HistoryMark {
        HistoryMark {
            front,
            prev_hash,
            anchor: self.history_anchor,
            counters: self.counters[Zone::History as usize],
        }
    }

    /// Encoded history below `mark.front`, once every block below it is retrieved too
    ///
    /// - records above the mark left out; a spend above it not stored (found again by the scan from the mark)
    /// - trees stored as they are: leaves scanned above the mark are inserted again by that scan
    pub(crate) fn encode_history(&mut self, mark: &HistoryMark) -> io::Result<Vec<u8>> {
        let front_height = scanned_height(mark.front);
        let below = |height: BlockHeight| height < front_height;
        let unspent_above = |spent_at: Option<BlockHeight>| spent_at.filter(|at| below(*at));
        let history = mark.counters;
        let mut point = ResumePoint {
            height: mark.front,
            prev_hash: mark.prev_hash.clone(),
            trees: ShardTrees {
                sapling: std::mem::replace(&mut self.sapling.settled, empty_tree()),
                orchard: std::mem::replace(&mut self.orchard.settled, empty_tree()),
                ironwood: std::mem::replace(&mut self.ironwood.settled, empty_tree()),
            },
            roots: [
                self.sapling.roots.clone(),
                self.orchard.roots.clone(),
                self.ironwood.roots.clone(),
            ],
            notes: self
                .notes()
                .into_iter()
                .filter(|note| below(note.height))
                .map(|note| ReceivedNote {
                    spent_at: unspent_above(note.spent_at),
                    spendability: Spendability::Unchecked,
                    ..note
                })
                .collect(),
            coins: self
                .transparent
                .coins
                .iter()
                .filter(|coin| below(coin.height))
                .map(|coin| crate::transparent::TransparentCoin {
                    spent_at: unspent_above(coin.spent_at),
                    ..coin.clone()
                })
                .collect(),
            spends: self
                .transparent
                .spends
                .iter()
                .filter(|spend| below(spend.height))
                .copied()
                .collect(),
            anchor: mark.anchor,
            outputs_scanned: history.outputs,
            transparent_hits: self
                .transparent_hits
                .iter()
                .copied()
                .filter(|hit| below(*hit))
                .collect(),
            filters_matched: history.filters_matched,
            filters_absent: history.filters_absent,
        };
        let encoded = point.encode();
        let ShardTrees {
            sapling,
            orchard,
            ironwood,
        } = point.trees;
        self.sapling.settled = sapling;
        self.orchard.settled = orchard;
        self.ironwood.settled = ironwood;
        encoded
    }

    /// Tip-zone tree sizes: Sapling, Orchard, Ironwood
    pub(crate) fn sizes(&self) -> [u64; 3] {
        POOLS.map(|pool| self.size(pool, Zone::Tip))
    }

    /// Notes by height, pool, position, `spendability` as of the last [`Self::refresh_spendability`]
    pub(crate) fn notes(&self) -> Vec<ReceivedNote> {
        let mut notes = self.notes.clone();
        notes.sort_by_key(|note| (note.height, pool_index(note.pool), note.position));
        notes
    }

    /// Outputs scanned per pool, filters matched, filters absent (history and tip range)
    pub(crate) fn scanned(&self) -> ([u64; 3], u64, u64) {
        let [history, tip] = self.counters;
        (
            [0, 1, 2].map(|pool| history.outputs[pool] + tip.outputs[pool]),
            history.filters_matched + tip.filters_matched,
            history.filters_absent + tip.filters_absent,
        )
    }

    /// Memos of the block's wallet notes and its transparent coins and spends
    ///
    /// - returns the query of only the outpoints received here (re-match of earlier filters)
    pub(crate) fn apply_full_block(&mut self, block: &Block) -> TransparentQuery {
        let height = scanned_height(block.height);
        let zip212 = zip212_enforcement(&self.params, height);
        let keys = &self.keys;
        let pending = self
            .notes
            .iter_mut()
            .filter(|note| note.height == height && note.memo.is_none());
        for note in pending {
            let Some(tx) = block.vtx.iter().find(|tx| tx.txid == note.txid) else {
                continue;
            };
            note.memo = match note.pool {
                ShieldedPool::Sapling => keys
                    .sapling
                    .iter()
                    .filter(|(owner, _, _)| *owner == note.owner)
                    .find_map(|(_, ivk, _)| {
                        tx.outputs
                            .iter()
                            .filter(|output| output.cmu == note.commitment)
                            .find_map(|output| decrypt_sapling(ivk, output, zip212))
                    }),
                pool => {
                    let (actions, ironwood) = match pool {
                        ShieldedPool::Ironwood => (&tx.ironwood_actions, true),
                        _ => (&tx.actions, false),
                    };
                    keys.orchard
                        .iter()
                        .filter(|(owner, _, _)| *owner == note.owner)
                        .find_map(|(_, ivk, _)| {
                            actions
                                .iter()
                                .filter(|action| action.cmx == note.commitment)
                                .find_map(|action| decrypt_action(ivk, action, ironwood))
                        })
                }
            }
            .map(|(_, memo)| memo);
        }
        let added = self
            .transparent
            .apply_block(height, &block.vtx, &mut self.transparent_query);
        // coins spent in a tip block streamed before they were found
        for outpoint in added.outpoints() {
            if let Some((spent_at, txid)) = self.tip_inputs.get(outpoint) {
                self.transparent.record_spend(*outpoint, *spent_at, *txid);
            }
        }
        added
    }

    /// Remembers the inputs of a streamed tip block (a coin found later may be spent here)
    pub(crate) fn see_inputs(&mut self, block: &Block) {
        let height = scanned_height(block.height);
        for tx in block.vtx.iter().filter(|tx| tx.index != 0) {
            let Ok(txid) = <[u8; 32]>::try_from(tx.txid.as_slice()) else {
                continue;
            };
            for input in &tx.vin {
                if let Ok(prevout) = <[u8; 32]>::try_from(input.prevout_txid.as_slice()) {
                    let outpoint = TransparentOutPoint {
                        txid: prevout,
                        index: input.prevout_index,
                    };
                    self.tip_inputs.entry(outpoint).or_insert((height, txid));
                }
            }
        }
    }

    /// Unwinds the tip range above `height`: trees, notes, spends and transparent records
    ///
    /// - `sizes`: tip-zone tree sizes after `height` (recorded when it was scanned)
    pub(crate) fn rollback(
        &mut self,
        height: BlockHeight,
        sizes: [u64; 3],
    ) -> Result<(), SyncError> {
        let truncated = [
            self.sapling.tree.truncate_to_checkpoint(&height),
            self.orchard.tree.truncate_to_checkpoint(&height),
            self.ironwood.tree.truncate_to_checkpoint(&height),
        ];
        if !truncated
            .iter()
            .all(|truncated| matches!(truncated, Ok(true)))
        {
            return Err(SyncError::RollbackTooDeep {
                height: u64::from(height),
            });
        }
        let [sapling, orchard, ironwood] = sizes;
        self.sapling.sizes[Zone::Tip as usize] = sapling;
        self.orchard.sizes[Zone::Tip as usize] = orchard;
        self.ironwood.sizes[Zone::Tip as usize] = ironwood;
        self.tip_spends.retain(|_, spent_at| *spent_at <= height);
        self.tip_inputs
            .retain(|_, (spent_at, _)| *spent_at <= height);
        self.drop_records(|record| record > height);
        self.tip_scanned = Some(height);
        Ok(())
    }

    /// Wallet relevance of a mempool transaction (`None` when it neither pays nor spends the wallet)
    pub(crate) fn mempool_tx(&self, tx: &Transaction) -> Option<MempoolTx> {
        let next_height = self.tip_scanned.map_or(BlockHeight::from(0), |tip| tip + 1);
        let zip212 = zip212_enforcement(&self.params, next_height);
        let mut received = [0u64; 3];
        for output in &tx.outputs {
            if let Some((value, _)) = self
                .keys
                .sapling
                .iter()
                .find_map(|(_, ivk, _)| decrypt_sapling(ivk, output, zip212))
            {
                received[0] += value;
            }
        }
        for (slot, actions, ironwood) in [(1, &tx.actions, false), (2, &tx.ironwood_actions, true)]
        {
            for action in actions {
                if let Some((value, _)) = self
                    .keys
                    .orchard
                    .iter()
                    .find_map(|(_, ivk, _)| decrypt_action(ivk, action, ironwood))
                {
                    received[slot] += value;
                }
            }
        }
        let unspent = |pool, nullifier: &[u8]| {
            NodeBytes::try_from(nullifier).is_ok_and(|nullifier| {
                self.nullifier_index
                    .get(&(pool, nullifier))
                    .is_some_and(|index| self.notes[*index].spent_at.is_none())
            })
        };
        let notes_spent = tx
            .spends
            .iter()
            .filter(|spend| unspent(ShieldedPool::Sapling, &spend.nf))
            .count()
            + tx.actions
                .iter()
                .filter(|action| unspent(ShieldedPool::Orchard, &action.nullifier))
                .count()
            + tx.ironwood_actions
                .iter()
                .filter(|action| unspent(ShieldedPool::Ironwood, &action.nullifier))
                .count();
        let transparent = touches_wallet(tx, &self.transparent_query);
        (received != [0; 3] || notes_spent > 0 || transparent).then(|| MempoolTx {
            txid: tx.txid.clone(),
            received,
            notes_spent,
            transparent,
        })
    }

    /// Anchor `confirmations` deep (`tip + 1 − confirmations`), then each note's standing at it
    ///
    /// - anchor = highest checkpointed block at or below that height (`None`: tip range not scanned)
    /// - witness not hashing to the anchor root → `WitnessMismatch` (never a note quietly left unspendable)
    pub(crate) fn refresh_spendability(
        &mut self,
        confirmations: NonZeroU32,
    ) -> Result<(), SyncError> {
        self.view_anchor = self.tip_scanned.and_then(|tip| {
            let depth = confirmations.get() - 1;
            let height = BlockHeight::from(u32::from(tip).saturating_sub(depth));
            checkpoint_at_or_below(&self.orchard.tree, height)
        });
        let anchor = self.view_anchor;
        let sapling_root = anchor.and_then(|anchor| self.sapling.root_at(&anchor));
        let orchard_root = anchor.and_then(|anchor| self.orchard.root_at(&anchor));
        let ironwood_root = anchor.and_then(|anchor| self.ironwood.root_at(&anchor));
        let spendabilities = self
            .notes
            .iter()
            .map(|note| {
                let anchor = match anchor {
                    _ if note.spent_at.is_some() => return Ok(Spendability::Spent),
                    Some(anchor) if note.height <= anchor => anchor,
                    _ => return Ok(Spendability::AboveAnchor),
                };
                let witness = match note.pool {
                    ShieldedPool::Sapling => self
                        .sapling
                        .witness(note, &anchor, sapling_root)?
                        .map(NoteWitness::Sapling),
                    ShieldedPool::Orchard => self
                        .orchard
                        .witness(note, &anchor, orchard_root)?
                        .map(NoteWitness::Orchard),
                    ShieldedPool::Ironwood => self
                        .ironwood
                        .witness(note, &anchor, ironwood_root)?
                        .map(NoteWitness::Orchard),
                };
                Ok(witness.map_or(Spendability::SubtreeUnscanned, Spendability::Witnessed))
            })
            .collect::<Result<Vec<_>, SyncError>>()?;
        for (note, spendability) in self.notes.iter_mut().zip(spendabilities) {
            note.spendability = spendability;
        }
        Ok(())
    }

    /// Anchor of the last [`Self::refresh_spendability`]
    pub(crate) fn view_anchor(&self) -> Option<BlockHeight> {
        self.view_anchor
    }

    /// Note commitment tree roots at the anchor: Sapling, Orchard, Ironwood
    pub(crate) fn anchor_roots(&self) -> [Option<NodeBytes>; 3] {
        let Some(anchor) = self.view_anchor else {
            return [None; 3];
        };
        [
            self.sapling
                .root_at(&anchor)
                .map(|root| root.to_node_bytes()),
            self.orchard
                .root_at(&anchor)
                .map(|root| root.to_node_bytes()),
            self.ironwood
                .root_at(&anchor)
                .map(|root| root.to_node_bytes()),
        ]
    }
}

#[cfg(test)]
mod tests;
