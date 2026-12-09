use zcash_protocol::{
    ShieldedPool,
    consensus::{BlockHeight, MainNetwork},
};

use super::{ScanKeys, ScanState, Zone};
use crate::{
    filter::{FILTER_M, FILTER_P, TransparentOutPoint, TransparentQuery},
    proto::{
        ChainMetadata, CompactBlock, CompactOrchardAction, CompactTx, TreeFrontier, TreeFrontiers,
        TreeNodes,
    },
};

/// - block 0 pays the wallet script, block 2 spends the wallet outpoint, block 1 neither
/// - block 3 filter absent (empty field), block 4 undecodable → scan error
#[test]
fn transparent_filter_hits_are_reported_by_height() {
    const SEGMENT_START: u32 = 1954 * 1024;
    let wallet_script = [&[0x76, 0xa9, 0x14][..], &[0x42; 20], &[0x88, 0xac]].concat();
    let wallet_outpoint = TransparentOutPoint {
        txid: [0x99; 32],
        index: 3,
    };
    let query = TransparentQuery::new([wallet_script.clone()], [wallet_outpoint]);
    let other_script = [&[0xa9, 0x14][..], &[0x07; 20], &[0x87]].concat();
    let block_hash = |block: u32| [&block.to_le_bytes()[..], &[0xb0; 28]].concat();
    let filter = |block: u32, items: &[Vec<u8>]| {
        let hash = block_hash(block);
        let k0 = u64::from_le_bytes(hash[..8].try_into().expect("8 bytes"));
        let k1 = u64::from_le_bytes(hash[8..16].try_into().expect("8 bytes"));
        let mut filter = Vec::new();
        let mut writer =
            bitcoin::bip158::GcsFilterWriter::new(&mut filter, k0, k1, FILTER_M, FILTER_P);
        items.iter().for_each(|item| writer.add_element(item));
        writer.finish().expect("in-memory write");
        filter
    };
    let output = |script: &[u8]| [&[0x10][..], script].concat();
    let input = |outpoint: &TransparentOutPoint| {
        [&[0x11][..], &outpoint.txid, &outpoint.index.to_le_bytes()].concat()
    };
    let unrelated_input = input(&TransparentOutPoint {
        txid: [0x98; 32],
        index: 3,
    });
    let filters = [
        filter(0, &[output(&other_script), output(&wallet_script)]),
        filter(1, &[output(&other_script), unrelated_input.clone()]),
        filter(2, &[unrelated_input, input(&wallet_outpoint)]),
        Vec::new(),
    ];
    let blocks = (0u32..)
        .zip(filters)
        .map(|(block, transparent_filter)| CompactBlock {
            height: u64::from(SEGMENT_START + block),
            hash: block_hash(block),
            chain_metadata: Some(ChainMetadata::default()),
            frontiers: (block == 0).then(|| TreeFrontiers {
                sapling: Some(TreeFrontier::default()),
                orchard: Some(TreeFrontier::default()),
                ironwood: Some(TreeFrontier::default()),
            }),
            transparent_filter,
            ..CompactBlock::default()
        })
        .collect::<Vec<_>>();
    let keys = ScanKeys {
        sapling: Vec::new(),
        orchard: Vec::new(),
    };

    let mut state = ScanState::new(MainNetwork, keys, query, None);
    let mut timings = crate::timings::PhaseTimings::default();
    let hits = state
        .match_filters(&blocks, Zone::History, &mut timings)
        .expect("valid filters");

    assert_eq!(
        hits,
        vec![u64::from(SEGMENT_START), u64::from(SEGMENT_START + 2)]
    );
    assert_eq!(
        (state.transparent_hits.clone(), state.scanned()),
        (
            vec![
                BlockHeight::from_u32(SEGMENT_START),
                BlockHeight::from_u32(SEGMENT_START + 2)
            ],
            ([0; 3], 3, 1)
        )
    );
    let undecodable = CompactBlock {
        height: u64::from(SEGMENT_START + 4),
        transparent_filter: vec![0xfd],
        ..blocks[3].clone()
    };
    assert!(matches!(
        state.match_filters(&[undecodable], Zone::History, &mut timings),
        Err(crate::error::SyncError::InvalidTransparentFilter { height })
            if height == u64::from(SEGMENT_START + 4)
    ));
}

/// Held root 0 from `GetSubtreeRoots`, then the block completing subtree 0 scanned with another level-16 node
/// - refused as `SubtreeRootMismatch` before a leaf is hashed; the held root itself served again is not
#[test]
fn scanned_level_16_node_must_equal_the_held_subtree_root() {
    const SEGMENT_START: u32 = 1954 * 1024;
    const SIZE_BEFORE: u64 = (1 << 16) - 1;
    let node = |seed: u64| {
        let mut bytes = [0; 32];
        bytes[..8].copy_from_slice(&seed.to_le_bytes());
        bytes
    };
    let held = crate::client::SubtreeRoot {
        root: node(16),
        completing_height: BlockHeight::from_u32(SEGMENT_START),
    };
    let block = |level_16: [u8; 32]| CompactBlock {
        height: u64::from(SEGMENT_START),
        vtx: vec![CompactTx {
            txid: vec![1; 32],
            actions: vec![CompactOrchardAction {
                nullifier: node(900).to_vec(),
                cmx: node(901).to_vec(),
                ephemeral_key: vec![0; 32],
                ciphertext: vec![0; 52],
            }],
            ..CompactTx::default()
        }],
        chain_metadata: Some(ChainMetadata {
            orchard_commitment_tree_size: SIZE_BEFORE + 1,
            ..ChainMetadata::default()
        }),
        tree_nodes: Some(TreeNodes {
            orchard: (8..16)
                .map(|level| node(level).to_vec())
                .chain([level_16.to_vec()])
                .collect(),
            ..TreeNodes::default()
        }),
        frontiers: Some(TreeFrontiers {
            sapling: Some(TreeFrontier::default()),
            orchard: Some(TreeFrontier {
                nodes: (0..16).map(|level| node(100 + level).to_vec()).collect(),
            }),
            ironwood: Some(TreeFrontier::default()),
        }),
        ..CompactBlock::default()
    };
    let scan = |level_16: [u8; 32]| {
        let keys = ScanKeys {
            sapling: Vec::new(),
            orchard: Vec::new(),
        };
        let mut state = ScanState::new(MainNetwork, keys, TransparentQuery::default(), None);
        state
            .hold_roots(ShieldedPool::Orchard, vec![held.clone()])
            .expect("first root of an empty tree");
        assert_eq!(state.roots_held(ShieldedPool::Orchard), 1);
        let block = block(level_16);
        state
            .begin_range(&block, Zone::History)
            .expect("frontier below a held root: nothing to compare yet");
        state.scan_batch(&[block], Zone::History).map(|_| ())
    };

    let contradicted = scan(node(17));
    assert!(
        matches!(
            contradicted,
            Err(crate::error::SyncError::SubtreeRootMismatch {
                pool: ShieldedPool::Orchard,
                index: 0
            })
        ),
        "{contradicted:?}"
    );
    let same = scan(node(16));
    assert!(
        !matches!(
            same,
            Err(crate::error::SyncError::SubtreeRootMismatch { .. })
        ),
        "{same:?}"
    );
}
