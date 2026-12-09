use super::{Batcher, deep_scan_range};
use crate::{
    error::SyncError,
    proto::{CompactBlock, CompactOrchardAction, CompactTx},
};

#[test]
fn deep_scan_range_starts_at_the_birthday_segment_and_stops_before_recent_blocks() {
    const SAPLING: u64 = 419_200;
    let cases: [(&str, u64, u64, Option<std::ops::Range<u64>>); 5] = [
        (
            "mid-segment birthday",
            2_000_500,
            2_100_000,
            Some(1_999_872..2_099_200),
        ),
        ("birthday below Sapling", 0, 500_000, Some(418_816..499_712)),
        (
            "last block exactly 100 below tip is deep",
            2_040_000,
            2_048_099,
            Some(2_039_808..2_048_000),
        ),
        (
            "last block 99 below tip is recent",
            2_040_000,
            2_048_098,
            Some(2_039_808..2_046_976),
        ),
        ("birthday segment still recent", 2_099_500, 2_100_000, None),
    ];
    for (case, birthday, tip, expected) in cases {
        assert_eq!(deep_scan_range(birthday, SAPLING, tip), expected, "{case}");
    }
}

/// - cap 1500 outputs: batches close on the block reaching the cap, mid-segment, overshoot = that block
/// - reopened stream: replay of `reopen_height()..next_height` dropped, then chaining resumes
/// - broken chain or a height outside the replay → `Discontinuity`
#[test]
fn batches_close_at_the_output_cap_and_survive_a_segment_aligned_reopen() {
    const START: u64 = 1024;
    const MAX_OUTPUTS: usize = 1500;
    let block = |height: u64, prev_hash: u64, outputs: usize| CompactBlock {
        height,
        hash: height.to_le_bytes().to_vec(),
        prev_hash: prev_hash.to_le_bytes().to_vec(),
        vtx: vec![CompactTx {
            actions: vec![CompactOrchardAction::default(); outputs],
            ..CompactTx::default()
        }],
        ..CompactBlock::default()
    };
    // one output per block, except 1000 at height 2000 (crosses the cap: 976 + 1000)
    let outputs = |height: u64| if height == 2000 { 1000 } else { 1 };
    let mut batcher = Batcher::new(START, MAX_OUTPUTS, None);

    let closed = (START..3082)
        .filter_map(|height| {
            batcher
                .push(block(height, height - 1, outputs(height)))
                .expect("chained")
        })
        .map(|batch| {
            let total: usize = batch.iter().map(|b| b.vtx[0].actions.len()).sum();
            (
                batch[0].height,
                batch.last().expect("non-empty").height,
                total,
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        closed,
        vec![(1024, 2000, 1976)],
        "batch closes on the 1000-output block, mid-segment; next one (from 2001) still open"
    );
    assert_eq!(
        (batcher.next_height(), batcher.reopen_height()),
        (3082, 3072)
    );

    // stream reopened at 3072: 3072..3082 replayed and dropped
    for height in 3072..3082 {
        let replayed = batcher.push(block(height, 0xdead, 1)).expect("replay");
        assert!(replayed.is_none(), "replayed {height} dropped");
    }
    assert!(matches!(
        batcher.push(block(3071, 3070, 1)),
        Err(SyncError::Discontinuity {
            height: 3071,
            expected: 3082
        })
    ));
    assert!(matches!(
        batcher.push(block(3082, 9999, 1)),
        Err(SyncError::Discontinuity {
            height: 3082,
            expected: 3082
        })
    ));
    assert!(matches!(
        batcher.push(block(3090, 3089, 1)),
        Err(SyncError::Discontinuity {
            height: 3090,
            expected: 3082
        })
    ));
    for height in 3082..3085 {
        let pushed = batcher
            .push(block(height, height - 1, 1))
            .expect("chained after reopen");
        assert!(pushed.is_none());
    }

    let tail = batcher.finish().expect("pending blocks");
    assert_eq!(
        (tail[0].height, tail.last().map(|b| b.height), tail.len()),
        (2001, Some(3084), 1084),
        "pending batch kept across the reopen, no block twice"
    );
    assert!(batcher.finish().is_none());
}
