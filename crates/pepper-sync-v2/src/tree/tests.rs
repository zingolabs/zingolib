use std::collections::{BTreeSet, HashMap};
use std::hash::Hasher as _;

use incrementalmerkletree::{
    Address, Hashable, Level, Marking, Position, Retention, frontier::NonEmptyFrontier,
};
use orchard::tree::MerkleHashOrchard;
use shardtree::{
    LocatedPrunableTree,
    store::{Checkpoint, ShardStore, TreeState, memory::MemoryShardStore},
};
use siphasher::sip::SipHasher;
use zcash_protocol::{ShieldedPool, consensus::BlockHeight};

use super::{
    LocatedTreeData, MAX_CHECKPOINTS, NodeBytes, PoolTree, SHARD_HEIGHT, STREAMED_NODE_MIN_LEVEL,
    TreeNode, build_located_trees_from_nodes, clone_tree, completed_node_addresses,
    frontier_node_addresses, insert_located_trees, insert_starting_frontier, insert_subtree_root,
};
use crate::error::SyncError;

#[test]
fn node_addresses_follow_the_zip_rules() {
    let node = |level: u8, index: u64| Address::from_parts(Level::from(level), index);
    let tree_nodes: [(u64, u64, Vec<Address>); 6] = [
        (0, 0, vec![]),
        (0, 255, vec![]),
        (0, 256, vec![node(8, 0)]),
        (256, 256, vec![]),
        (255, 513, vec![node(8, 0), node(8, 1), node(9, 0)]),
        (
            65_535,
            65_536,
            (8..=16)
                .map(|level| node(level, (65_536 >> level) - 1))
                .collect(),
        ),
    ];
    for (size_before, size_after, expected) in tree_nodes {
        assert_eq!(
            completed_node_addresses(size_before, size_after).collect::<Vec<_>>(),
            expected,
            "tree_nodes for sizes {size_before} → {size_after}"
        );
    }
    let frontiers: [(u64, Vec<Address>); 4] = [
        (0, vec![]),
        (1, vec![node(0, 0)]),
        (
            1000,
            vec![
                node(3, 124),
                node(5, 30),
                node(6, 14),
                node(7, 6),
                node(8, 2),
                node(9, 0),
            ],
        ),
        ((1 << 17) + 1, vec![node(0, 1 << 17), node(17, 0)]),
    ];
    for (size, expected) in frontiers {
        assert_eq!(
            frontier_node_addresses(size).collect::<Vec<_>>(),
            expected,
            "frontier for size {size}"
        );
    }
}

/// Sip-hashed node (cases hash 2^18+ leaves; Sinsemilla too slow)
#[derive(Clone, Copy, Debug, PartialEq)]
struct SipNode(u64);

impl Hashable for SipNode {
    fn empty_leaf() -> Self {
        Self(0)
    }

    fn combine(level: Level, left: &Self, right: &Self) -> Self {
        let mut hasher = SipHasher::new();
        hasher.write_u8(u8::from(level));
        hasher.write_u64(left.0);
        hasher.write_u64(right.0);
        Self(hasher.finish())
    }
}

impl TreeNode for SipNode {
    fn from_node_bytes(bytes: NodeBytes) -> Option<Self> {
        let (value, padding) = bytes.split_at(8);
        padding
            .iter()
            .all(|byte| *byte == 0)
            .then(|| Self(u64::from_le_bytes(value.try_into().expect("8-byte prefix"))))
    }

    fn to_node_bytes(&self) -> NodeBytes {
        let mut bytes = [0; 32];
        bytes[..8].copy_from_slice(&self.0.to_le_bytes());
        bytes
    }
}

/// - reference: `subtree_hash` over every leaf from position 0 (no shardtree involved)
/// - per size: seed, rollback before any leaf, append leaves + streamed nodes, rollback after
#[test]
fn starting_frontier_alone_reproduces_every_root_and_witness() {
    const APPENDED: u64 = 1_000;
    const START: BlockHeight = BlockHeight::from_u32(3_000_000);
    const EMPTY_BATCH: BlockHeight = BlockHeight::from_u32(3_000_001);
    const END: BlockHeight = BlockHeight::from_u32(3_000_002);
    fn leaf(position: u64) -> SipNode {
        SipNode(position + 1)
    }
    /// Node at `address` of the tree holding leaves `0..size`
    fn subtree_hash(address: Address, size: u64) -> SipNode {
        match address.children() {
            _ if u64::from(address.position_range_start()) >= size => {
                SipNode::empty_root(address.level())
            }
            None => leaf(address.index()),
            Some((left, right)) => SipNode::combine(
                left.level(),
                &subtree_hash(left, size),
                &subtree_hash(right, size),
            ),
        }
    }
    let bytes = |node: SipNode| {
        let mut bytes = [0; 32];
        bytes[..8].copy_from_slice(&node.0.to_le_bytes());
        bytes
    };
    let tree_root = Address::from_parts(Level::from(32), 0);
    let sizes: [(u64, &str); 7] = [
        (0, "empty tree"),
        (1_000, "even, frontier below the shard"),
        (
            (1 << 16) - 3,
            "odd, appended leaves cross the first shard boundary",
        ),
        (1 << 16, "one complete shard"),
        (
            1 << 17,
            "one cap node, nothing stored in the boundary shard",
        ),
        (
            (1 << 17) + (1 << 16) + 777,
            "odd, levels 0, 3, 8, 9, 16, 17",
        ),
        ((1 << 18) + (1 << 16) + 4_096, "even, levels 12, 16, 18"),
    ];

    for (size, case) in sizes {
        let end = size + APPENDED;
        let frontier = frontier_node_addresses(size)
            .map(|address| bytes(subtree_hash(address, size)).to_vec())
            .collect::<Vec<_>>();
        let start_root = subtree_hash(tree_root, size);
        let start_state = size.checked_sub(1).map_or(TreeState::Empty, |last| {
            TreeState::AtPosition(Position::from(last))
        });

        let mut tree = PoolTree::<SipNode>::new(MemoryShardStore::empty(), MAX_CHECKPOINTS);
        insert_starting_frontier(ShieldedPool::Orchard, &mut tree, size, &frontier)
            .unwrap_or_else(|error| panic!("{case}: seeding: {error}"));
        for id in [START, EMPTY_BATCH] {
            let Ok(()) = tree
                .store_mut()
                .add_checkpoint(id, Checkpoint::from_parts(start_state, BTreeSet::new()));
        }
        let rollback = tree.truncate_to_checkpoint(&START);
        assert!(
            matches!(rollback, Ok(true)),
            "{case}: rollback before any leaf: {rollback:?}"
        );
        assert_eq!(
            tree.root_at_checkpoint_id(&START)
                .map_err(|error| error.to_string()),
            Ok(Some(start_root)),
            "{case}: root at the start"
        );

        // marks: first appended leaf, mid-range, last leaf (+ checkpoint)
        let marked = [size, size + 499, end - 1];
        let leaves_and_retentions = (size..end)
            .map(|position| {
                let retention = match (position == end - 1, marked.contains(&position)) {
                    (true, _) => Retention::Checkpoint {
                        id: END,
                        marking: Marking::Marked,
                    },
                    (false, true) => Retention::Marked,
                    (false, false) => Retention::Ephemeral,
                };
                (leaf(position), retention)
            })
            .collect::<Vec<_>>();
        let nodes = completed_node_addresses(size, end)
            .map(|address| (address, bytes(subtree_hash(address, end))))
            .collect::<HashMap<_, _>>();
        let located_trees = build_located_trees_from_nodes(
            ShieldedPool::Orchard,
            Position::from(size),
            &leaves_and_retentions,
            &nodes,
        )
        .expect("valid generated nodes");
        insert_located_trees(ShieldedPool::Orchard, &mut tree, located_trees)
            .unwrap_or_else(|error| panic!("{case}: appending: {error}"));

        assert_eq!(
            tree.root_at_checkpoint_id(&END)
                .map_err(|error| error.to_string()),
            Ok(Some(subtree_hash(tree_root, end))),
            "{case}: root at the end"
        );
        for position in marked {
            let expected = (0..32)
                .map(|level| {
                    let sibling = Address::from_parts(Level::from(level), (position >> level) ^ 1);
                    subtree_hash(sibling, end)
                })
                .collect::<Vec<_>>();
            let witness = tree
                .witness_at_checkpoint_id(Position::from(position), &END)
                .unwrap_or_else(|error| panic!("{case}: witness of {position}: {error}"))
                .expect("END checkpoint present");
            assert_eq!(
                witness.path_elems(),
                expected,
                "{case}: witness of {position}"
            );
        }

        let rollback = tree.truncate_to_checkpoint(&START);
        assert!(
            matches!(rollback, Ok(true)),
            "{case}: rollback after appending: {rollback:?}"
        );
        assert_eq!(
            [&START, &END].map(|id| {
                tree.root_at_checkpoint_id(id)
                    .map_err(|error| error.to_string())
            }),
            [Ok(Some(start_root)), Ok(None)],
            "{case}: roots after rollback to the start"
        );
    }

    // size 2^17 + 2^16 + 777: 6 frontier nodes
    const SIZE: u64 = (1 << 17) + (1 << 16) + 777;
    let frontier = frontier_node_addresses(SIZE)
        .map(|address| bytes(subtree_hash(address, SIZE)).to_vec())
        .collect::<Vec<_>>();
    let surplus = [frontier.clone(), vec![bytes(leaf(0)).to_vec()]].concat();
    for (served, nodes) in [(5, &frontier[1..]), (7, &surplus[..])] {
        let mut tree = PoolTree::<SipNode>::new(MemoryShardStore::empty(), MAX_CHECKPOINTS);
        let result = insert_starting_frontier(ShieldedPool::Orchard, &mut tree, SIZE, nodes);
        assert!(
            matches!(
                result,
                Err(SyncError::FrontierNodeCount {
                    pool: ShieldedPool::Orchard,
                    size: SIZE,
                    expected: 6,
                    served: actual,
                }) if actual == served
            ),
            "{served} frontier nodes: {result:?}"
        );
    }
}

/// - range starts mid-chunk, crosses the 2^16 shard boundary
/// - marks: first partial chunk (twice), first leaf of next shard, last leaf
/// - leaves hashed only in 2^8-leaf chunks holding a mark or checkpoint, a streamed node for every other
/// - reference: every leaf hashed by `LocatedPrunableTree::from_iter` (pepper-sync's v1 tree path)
#[test]
fn streamed_nodes_build_the_same_shard_tree_as_hashed_leaves() {
    const SHARD_START: u64 = 1 << SHARD_HEIGHT;
    const RANGE_START: u64 = SHARD_START - 695;
    const FIRST_HEIGHT: u32 = 2_000_003;
    const BLOCK_COUNT: u32 = 80;
    const BLOCK_SIZES: [u64; 8] = [0, 1, 37, 16, 5, 64, 3, 200];
    const CHECKPOINT_EVERY: u32 = 10;
    const CHUNK: u64 = 1 << STREAMED_NODE_MIN_LEVEL;
    const PRIOR_OMMER_SEED: u64 = 1_000_000;
    let leaf = |position: u64| {
        let mut bytes = [0; 32];
        bytes[..8].copy_from_slice(&position.to_le_bytes());
        MerkleHashOrchard::from_bytes(&bytes)
            .expect("small integers are canonical Pallas base elements")
    };
    let block_sizes = (0..BLOCK_COUNT)
        .map(|block| BLOCK_SIZES[block as usize % BLOCK_SIZES.len()])
        .collect::<Vec<_>>();
    let range_end = RANGE_START + block_sizes.iter().sum::<u64>();
    let marked = [RANGE_START, RANGE_START + 100, SHARD_START, range_end - 1];
    assert!(!RANGE_START.is_multiple_of(CHUNK) && range_end > SHARD_START);

    // reference: real frontier over arbitrary ommers below `RANGE_START`
    let prior_position = Position::from(RANGE_START - 1);
    let prior_frontier = NonEmptyFrontier::from_parts(
        prior_position,
        leaf(RANGE_START - 1),
        (0..prior_position.past_ommer_count())
            .map(|ommer| leaf(PRIOR_OMMER_SEED + u64::from(ommer)))
            .collect(),
    )
    .expect("one ommer per set bit of the position");
    let mut frontier = prior_frontier.clone();
    let mut nodes: HashMap<Address, NodeBytes> = HashMap::new();
    let mut expected_checkpoints = Vec::new();
    let mut checkpoint_at = HashMap::new();
    let mut size = RANGE_START;
    for (block, block_size) in (0..).zip(&block_sizes) {
        let height = BlockHeight::from_u32(FIRST_HEIGHT + block);
        let size_after = size + block_size;
        let mut completed = HashMap::new();
        for position in size..size_after {
            frontier.append(leaf(position));
            for level in
                (STREAMED_NODE_MIN_LEVEL..32).take_while(|level| (position + 1) % (1 << level) == 0)
            {
                completed.insert(
                    Address::from_parts(Level::from(level), ((position + 1) >> level) - 1),
                    frontier.root(Some(Level::from(level))),
                );
            }
        }
        for address in completed_node_addresses(size, size_after) {
            nodes.insert(address, completed[&address].to_bytes());
        }
        let checkpointed = (block + 1) % CHECKPOINT_EVERY == 0 || block + 1 == BLOCK_COUNT;
        if checkpointed && *block_size > 0 {
            checkpoint_at.insert(size_after - 1, height);
            expected_checkpoints.push((
                height,
                Position::from(size_after - 1),
                frontier.root(Some(Level::from(32))),
            ));
        }
        size = size_after;
    }
    let leaves_and_retentions = (RANGE_START..range_end)
        .map(|position| {
            let marking = if marked.contains(&position) {
                Marking::Marked
            } else {
                Marking::None
            };
            let retention = match (checkpoint_at.get(&position), marking) {
                (Some(height), marking) => Retention::Checkpoint {
                    id: *height,
                    marking,
                },
                (None, Marking::Marked) => Retention::Marked,
                (None, _) => Retention::Ephemeral,
            };
            (leaf(position), retention)
        })
        .collect::<Vec<_>>();
    let withheld_nodes = nodes
        .iter()
        .filter(|(address, _)| u8::from(address.level()) < 10 && address.index() % 5 != 0)
        .map(|(address, node)| (*address, *node))
        .collect::<HashMap<_, _>>();
    // chunks fully in range with no marked or checkpointed leaf
    let ephemeral_chunks = (RANGE_START.div_ceil(CHUNK)..range_end / CHUNK)
        .filter(|chunk| {
            let offsets = (chunk * CHUNK - RANGE_START) as usize..;
            leaves_and_retentions[offsets]
                .iter()
                .take(CHUNK as usize)
                .all(|(_, retention)| matches!(retention, Retention::Ephemeral))
        })
        .collect::<Vec<_>>();
    assert_eq!(ephemeral_chunks, vec![255, 258, 261, 264, 265]);

    let build_tree = |located_trees: Vec<LocatedTreeData<MerkleHashOrchard>>| {
        let mut tree = PoolTree::new(MemoryShardStore::empty(), MAX_CHECKPOINTS);
        tree.insert_frontier_nodes(prior_frontier.clone(), Retention::Ephemeral)
            .expect("empty memory store");
        insert_located_trees(ShieldedPool::Orchard, &mut tree, located_trees)
            .expect("located trees agree with the prior frontier");
        tree
    };
    let checkpoints = |tree: &PoolTree<MerkleHashOrchard>| {
        let mut checkpoints = Vec::new();
        tree.store()
            .for_each_checkpoint(MAX_CHECKPOINTS, |height, checkpoint| {
                checkpoints.push((*height, checkpoint.position()));
                Ok(())
            })
            .expect("infallible");
        checkpoints
    };
    let hashed = LocatedPrunableTree::from_iter(
        Position::from(RANGE_START)..Position::from(range_end),
        Level::from(SHARD_HEIGHT),
        leaves_and_retentions.iter().copied(),
    )
    .expect("non-empty range");
    let v1_tree = build_tree(vec![LocatedTreeData {
        subtree: hashed.subtree,
        checkpoints: hashed.checkpoints,
    }]);

    let node = |level: u8, index: u64| Address::from_parts(Level::from(level), index);
    for (variant, nodes, streamed_nodes) in [
        (
            "all nodes",
            &nodes,
            vec![node(8, 255), node(8, 258), node(8, 261), node(9, 132)],
        ),
        (
            "withheld nodes",
            &withheld_nodes,
            vec![node(8, 258), node(8, 261), node(9, 132)],
        ),
    ] {
        let v2_located_trees = build_located_trees_from_nodes(
            ShieldedPool::Orchard,
            Position::from(RANGE_START),
            &leaves_and_retentions,
            nodes,
        )
        .expect("valid generated nodes");
        let streamed = v2_located_trees
            .iter()
            .filter(|located| located.subtree.root().is_leaf())
            .map(|located| located.subtree.root_addr())
            .collect::<Vec<_>>();
        assert_eq!(
            streamed, streamed_nodes,
            "{variant}: streamed nodes in place of leaves"
        );
        let v2_tree = build_tree(v2_located_trees);

        assert_eq!(
            checkpoints(&v2_tree),
            expected_checkpoints
                .iter()
                .map(|(height, position, _)| (*height, Some(*position)))
                .collect::<Vec<_>>(),
            "{variant}: checkpoints"
        );
        assert_eq!(checkpoints(&v2_tree), checkpoints(&v1_tree), "{variant}");
        for (height, _, expected_root) in &expected_checkpoints {
            let v2_root = v2_tree.root_at_checkpoint_id(height).expect("infallible");
            assert_eq!(v2_root, Some(*expected_root), "{variant}: root at {height}");
            assert_eq!(
                v2_root,
                v1_tree.root_at_checkpoint_id(height).expect("infallible"),
                "{variant}: v1 root at {height}"
            );
        }
        let (last_height, _, last_root) =
            expected_checkpoints.last().expect("last block checkpoints");
        for position in marked {
            let v2_witness = v2_tree
                .witness_at_checkpoint_id(Position::from(position), last_height)
                .expect("marked leaves keep their witness");
            assert_eq!(
                v2_witness.as_ref().map(|path| path.root(leaf(position))),
                Some(*last_root),
                "{variant}: witness of {position}"
            );
            assert_eq!(
                v2_witness,
                v1_tree
                    .witness_at_checkpoint_id(Position::from(position), last_height)
                    .expect("marked leaves keep their witness"),
                "{variant}: v1 witness of {position}"
            );
        }
    }
}

/// Tree built out of order, as a session does: tip range `[base, end)` first (its starting frontier alone below
/// it), held roots of the complete shards below `base`, then history `[0, mid)`, then `[mid, base)` from its
/// own frontier
/// - after `[0, mid)`: a marked leaf has its exact witness at the tip checkpoint once its shard is complete
///   (scanned, or the rest of it in the tip range), no witness before that, never a wrong one
/// - after `[mid, base)`: every witness and the root equal the reference over all leaves; a copy of the tree
///   answers the same
/// - a held root that contradicts the scanned leaves is refused
#[test]
fn tip_range_first_then_history_reproduces_every_witness() {
    const TIP: BlockHeight = BlockHeight::from_u32(3_000_900);
    const MID: BlockHeight = BlockHeight::from_u32(3_000_300);
    const BASE: BlockHeight = BlockHeight::from_u32(3_000_600);
    fn leaf(position: u64) -> SipNode {
        SipNode(position + 1)
    }
    /// Node at `address` of the tree holding leaves `0..size` (memoized: complete subtrees recur)
    fn subtree_hash(address: Address, size: u64, memo: &mut HashMap<Address, SipNode>) -> SipNode {
        let complete = u64::from(address.position_range_end()) <= size;
        if let Some(node) = memo.get(&address).filter(|_| complete) {
            return *node;
        }
        let node = match address.children() {
            _ if u64::from(address.position_range_start()) >= size => {
                SipNode::empty_root(address.level())
            }
            None => leaf(address.index()),
            Some((left, right)) => SipNode::combine(
                left.level(),
                &subtree_hash(left, size, memo),
                &subtree_hash(right, size, memo),
            ),
        };
        if complete {
            memo.insert(address, node);
        }
        node
    }
    let bytes = |node: SipNode| node.to_node_bytes();
    let tree_root = Address::from_parts(Level::from(32), 0);
    // (mid, base, end)
    let cases: [(u64, u64, u64, &str); 4] = [
        (700, 1_000, 1_300, "one shard"),
        (
            (1 << 16) + 300,
            (1 << 17) + (1 << 16) + 777,
            (1 << 18) + 5,
            "shards 0 and 3 complete by scanning, 1 and 2 across the history ranges",
        ),
        (
            1 << 16,
            (1 << 18) + (1 << 16),
            (1 << 18) + (1 << 16) + 4_096,
            "ranges on shard boundaries, tip range in a shard of its own",
        ),
        (
            3,
            (1 << 16) - 2,
            (1 << 16) + 40_000,
            "tip range completes shard 0",
        ),
    ];

    for (mid, base, end, case) in cases {
        let mut memo = HashMap::new();
        let mut node = |address: Address, size: u64| subtree_hash(address, size, &mut memo);
        // none near `base`: tip leaves there are prunable, as most are
        let marked = [
            0,
            1,
            mid / 2,
            mid - 1,
            mid,
            (mid + base) / 2,
            base - 1,
            base + 200,
            end - 1,
        ];
        let mut range = |start: u64, end: u64, id: BlockHeight| {
            let leaves_and_retentions = (start..end)
                .map(|position| {
                    let retention = match (position == end - 1, marked.contains(&position)) {
                        (true, true) => Retention::Checkpoint {
                            id,
                            marking: Marking::Marked,
                        },
                        (true, false) => Retention::Checkpoint {
                            id,
                            marking: Marking::None,
                        },
                        (false, true) => Retention::Marked,
                        (false, false) => Retention::Ephemeral,
                    };
                    (leaf(position), retention)
                })
                .collect::<Vec<_>>();
            let frontier = frontier_node_addresses(start)
                .map(|address| bytes(node(address, start)).to_vec())
                .collect::<Vec<_>>();
            let nodes = completed_node_addresses(start, end)
                .map(|address| (address, bytes(node(address, end))))
                .collect::<HashMap<_, _>>();
            let located = build_located_trees_from_nodes(
                ShieldedPool::Orchard,
                Position::from(start),
                &leaves_and_retentions,
                &nodes,
            )
            .expect("valid generated nodes");
            (frontier, located)
        };
        let (tip_frontier, tip_leaves) = range(base, end, TIP);
        let (_, first_leaves) = range(0, mid, MID);
        let (second_frontier, second_leaves) = range(mid, base, BASE);
        let reference = marked.map(|position| {
            (0..32)
                .map(|level| {
                    let sibling = Address::from_parts(Level::from(level), (position >> level) ^ 1);
                    node(sibling, end)
                })
                .collect::<Vec<_>>()
        });
        let root = node(tree_root, end);
        let held_roots = (0..base >> SHARD_HEIGHT)
            .map(|index| node(Address::from_parts(Level::from(SHARD_HEIGHT), index), end))
            .collect::<Vec<_>>();
        let witnesses = |tree: &PoolTree<SipNode>| {
            marked.map(|position| {
                tree.witness_at_checkpoint_id(Position::from(position), &TIP)
                    .ok()
                    .flatten()
                    .map(|path| path.path_elems().to_vec())
            })
        };

        let mut tree = PoolTree::<SipNode>::new(MemoryShardStore::empty(), MAX_CHECKPOINTS);
        insert_starting_frontier(ShieldedPool::Orchard, &mut tree, base, &tip_frontier)
            .unwrap_or_else(|error| panic!("{case}: tip frontier: {error}"));
        insert_located_trees(ShieldedPool::Orchard, &mut tree, tip_leaves)
            .unwrap_or_else(|error| panic!("{case}: tip leaves: {error}"));
        for (index, held) in (0..).zip(&held_roots) {
            assert!(
                insert_subtree_root(&mut tree, index, *held),
                "{case}: root {index}"
            );
        }
        assert_eq!(
            tree.root_at_checkpoint_id(&TIP)
                .map_err(|error| error.to_string()),
            Ok(Some(root)),
            "{case}: root after the tip range"
        );

        insert_located_trees(ShieldedPool::Orchard, &mut tree, first_leaves)
            .unwrap_or_else(|error| panic!("{case}: first history range: {error}"));
        // shard of each marked leaf complete: below `mid`'s shard, or `mid` on a shard boundary, or one shard
        // that the tip range completes
        let mid_shard = mid >> SHARD_HEIGHT;
        let scanned = |position: u64| {
            let shard = position >> SHARD_HEIGHT;
            let shard_end = (shard + 1) << SHARD_HEIGHT;
            position >= base || (position < mid && (shard < mid_shard || shard_end <= mid))
        };
        for ((position, witness), expected) in marked.iter().zip(witnesses(&tree)).zip(&reference) {
            match scanned(*position) {
                true => assert_eq!(
                    witness.as_ref(),
                    Some(expected),
                    "{case}: witness of {position} with history scanned to {mid}"
                ),
                false => assert!(
                    witness.as_ref().is_none_or(|witness| witness == expected),
                    "{case}: wrong witness of {position} with history scanned to {mid}"
                ),
            }
        }

        insert_starting_frontier(ShieldedPool::Orchard, &mut tree, mid, &second_frontier)
            .unwrap_or_else(|error| panic!("{case}: second frontier: {error}"));
        insert_located_trees(ShieldedPool::Orchard, &mut tree, second_leaves)
            .unwrap_or_else(|error| panic!("{case}: second history range: {error}"));
        for tree in [&tree, &clone_tree(&tree)] {
            assert_eq!(
                witnesses(tree),
                reference.clone().map(Some),
                "{case}: witnesses with all history scanned"
            );
            assert_eq!(
                tree.root_at_checkpoint_id(&TIP)
                    .map_err(|error| error.to_string()),
                Ok(Some(root)),
                "{case}: root with all history scanned"
            );
        }
        if let Some(index) = (base >> SHARD_HEIGHT).checked_sub(1) {
            assert!(
                !insert_subtree_root(&mut tree, index, leaf(0)),
                "{case}: contradicting root {index} accepted"
            );
        }
    }
}
