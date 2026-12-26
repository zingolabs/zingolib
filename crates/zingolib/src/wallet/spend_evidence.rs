use std::ops;

use pepper_sync::{sync, wallet};
use zcash_protocol::consensus;

pub(crate) fn ceiling(sync_state: &wallet::SyncState) -> Option<consensus::BlockHeight> {
    // `fully_scanned_height`, not `highest_scanned_height`: scan ranges
    // complete out of order, and a scanned-but-unmapped block still
    // lacks spend evidence. Only the gap-free, nullifier-mapped
    // frontier is evidence-complete.
    sync_state.fully_scanned_height()
}

/// The most blocks above the caught up height that [`floor`] leaves out while they wait to be scanned.
///
/// A block mined while the wallet follows the chain tip is scanned within moments, so more unscanned blocks than
/// this mean the scan has stalled and the wallet no longer follows the tip.
pub(crate) const MAX_UNSCANNED_TIP_BLOCKS: u32 = 10;

/// The height below which an output's spends are not all known: the end of the highest range that awaits spend
/// detection, or the wallet birthday when no range does.
///
/// Ranges above `caught_up_height` are left out. Their blocks were mined after the wallet scanned the chain tip, and
/// a block is no evidence of a spend until it is scanned: an output that was spendable when the wallet caught up
/// stays spendable until a scanned block spends it. This only holds while the chain height is no more than
/// [`MAX_UNSCANNED_TIP_BLOCKS`] above `caught_up_height`.
pub(crate) fn floor(
    scan_ranges: &[sync::ScanRange],
    wallet_birthday: Option<consensus::BlockHeight>,
    all_spends_known: bool,
    caught_up_height: Option<consensus::BlockHeight>,
) -> Option<consensus::BlockHeight> {
    let chain_height = scan_ranges
        .last()
        .map(|scan_range| scan_range.block_range().end - 1);
    let caught_up_height = caught_up_height.filter(|&caught_up_height| {
        chain_height.is_some_and(|chain_height| {
            u32::from(chain_height).saturating_sub(u32::from(caught_up_height))
                <= MAX_UNSCANNED_TIP_BLOCKS
        })
    });
    let mined_since_caught_up = |scan_range: &sync::ScanRange| {
        caught_up_height
            .is_some_and(|caught_up_height| scan_range.block_range().start > caught_up_height)
    };
    let mut scan_ranges_top_to_bottom = scan_ranges
        .iter()
        .rev()
        .filter(|&scan_range| !mined_since_caught_up(scan_range));
    let awaits_spend_detection = |scan_range: &&sync::ScanRange| {
        if all_spends_known {
            scan_range.priority() >= sync::ScanPriority::FoundNote
                || scan_range.priority() == sync::ScanPriority::Scanning
        } else {
            !scan_range.priority().is_scanned()
        }
    };
    let highest_range_awaiting_detection = scan_ranges_top_to_bottom.find(awaits_spend_detection);
    highest_range_awaiting_detection
        .map(|awaiting_range| awaiting_range.block_range().end)
        .or(wallet_birthday)
}

pub(crate) fn note_spends_confirmed(
    note_height: consensus::BlockHeight,
    floor: consensus::BlockHeight,
    refetch_nullifier_ranges: &[ops::Range<consensus::BlockHeight>],
    scan_ranges: &[sync::ScanRange],
) -> bool {
    note_height >= floor
        && refetch_nullifier_ranges.iter().all(|refetch_range| {
            scan_ranges.iter().any(|scan_range| {
                scan_range.priority() == sync::ScanPriority::Scanned
                    && scan_range.block_range().contains(&refetch_range.start)
                    && scan_range.block_range().contains(&(refetch_range.end - 1))
            })
        })
}

impl super::LightWallet {
    pub(crate) fn spend_evidence_floor(
        &self,
        all_spends_known: bool,
    ) -> Option<consensus::BlockHeight> {
        floor(
            self.sync_state.scan_ranges(),
            self.sync_state.wallet_birthday(),
            all_spends_known,
            self.sync_state.caught_up_height(),
        )
    }

    pub(crate) fn note_spends_confirmed(
        &self,
        note_height: consensus::BlockHeight,
        floor: consensus::BlockHeight,
        refetch_nullifier_ranges: &[ops::Range<consensus::BlockHeight>],
    ) -> bool {
        note_spends_confirmed(
            note_height,
            floor,
            refetch_nullifier_ranges,
            self.sync_state.scan_ranges(),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::ops;

    use pepper_sync::sync;
    use zcash_protocol::consensus;

    const BIRTHDAY: consensus::BlockHeight = consensus::BlockHeight::from_u32(0);
    const GAP_START: consensus::BlockHeight = consensus::BlockHeight::from_u32(100);
    const GAP_END: consensus::BlockHeight = consensus::BlockHeight::from_u32(200);
    const TIP_END: consensus::BlockHeight = consensus::BlockHeight::from_u32(300);
    const BELOW_THE_GAP: consensus::BlockHeight = consensus::BlockHeight::from_u32(50);
    const ABOVE_THE_GAP: consensus::BlockHeight = consensus::BlockHeight::from_u32(250);

    fn scan_ranges_with_a_gap(gap_priority: sync::ScanPriority) -> [sync::ScanRange; 3] {
        [
            sync::ScanRange::from_parts(BIRTHDAY..GAP_START, sync::ScanPriority::Scanned),
            sync::ScanRange::from_parts(GAP_START..GAP_END, gap_priority),
            sync::ScanRange::from_parts(GAP_END..TIP_END, sync::ScanPriority::Scanned),
        ]
    }

    #[test]
    fn the_floor_is_the_end_of_the_highest_range_that_awaits_spend_detection() {
        let scan_ranges = scan_ranges_with_a_gap(sync::ScanPriority::Historic);

        assert_eq!(
            super::floor(&scan_ranges, Some(BIRTHDAY), false, None),
            Some(GAP_END)
        );
    }

    #[test]
    fn the_floor_of_a_fully_scanned_wallet_is_its_birthday() {
        let scan_ranges = scan_ranges_with_a_gap(sync::ScanPriority::Scanned);

        assert_eq!(
            super::floor(&scan_ranges, Some(BIRTHDAY), false, None),
            Some(BIRTHDAY)
        );
    }

    #[test]
    fn known_spends_lower_the_floor_past_a_range_that_holds_no_found_note() {
        let scan_ranges = scan_ranges_with_a_gap(sync::ScanPriority::Historic);

        assert_eq!(
            super::floor(&scan_ranges, Some(BIRTHDAY), true, None),
            Some(BIRTHDAY)
        );
    }

    const CAUGHT_UP: consensus::BlockHeight = consensus::BlockHeight::from_u32(299);

    fn scan_ranges_with_blocks_mined_since_caught_up(
        mined: u32,
        priority: sync::ScanPriority,
    ) -> [sync::ScanRange; 2] {
        [
            sync::ScanRange::from_parts(BIRTHDAY..TIP_END, sync::ScanPriority::Scanned),
            sync::ScanRange::from_parts(TIP_END..TIP_END + mined, priority),
        ]
    }

    #[test]
    fn a_block_mined_since_the_wallet_caught_up_does_not_raise_the_floor() {
        for all_spends_known in [false, true] {
            for priority in [
                sync::ScanPriority::Historic,
                sync::ScanPriority::Verify,
                sync::ScanPriority::Scanning,
            ] {
                let scan_ranges = scan_ranges_with_blocks_mined_since_caught_up(1, priority);

                assert_eq!(
                    super::floor(
                        &scan_ranges,
                        Some(BIRTHDAY),
                        all_spends_known,
                        Some(CAUGHT_UP)
                    ),
                    Some(BIRTHDAY)
                );
            }
        }
    }

    #[test]
    fn an_unscanned_block_raises_the_floor_of_a_wallet_that_has_not_caught_up() {
        let scan_ranges =
            scan_ranges_with_blocks_mined_since_caught_up(1, sync::ScanPriority::Historic);

        assert_eq!(
            super::floor(&scan_ranges, Some(BIRTHDAY), false, None),
            Some(TIP_END + 1)
        );
    }

    #[test]
    fn a_range_below_the_caught_up_height_still_raises_the_floor() {
        let mut scan_ranges = scan_ranges_with_a_gap(sync::ScanPriority::Historic).to_vec();
        scan_ranges.push(sync::ScanRange::from_parts(
            TIP_END..TIP_END + 1,
            sync::ScanPriority::Historic,
        ));

        assert_eq!(
            super::floor(&scan_ranges, Some(BIRTHDAY), false, Some(CAUGHT_UP)),
            Some(GAP_END)
        );
    }

    #[test]
    fn blocks_mined_since_the_wallet_caught_up_raise_the_floor_past_the_cap() {
        let at_the_cap = scan_ranges_with_blocks_mined_since_caught_up(
            super::MAX_UNSCANNED_TIP_BLOCKS,
            sync::ScanPriority::Historic,
        );
        let past_the_cap = scan_ranges_with_blocks_mined_since_caught_up(
            super::MAX_UNSCANNED_TIP_BLOCKS + 1,
            sync::ScanPriority::Historic,
        );

        assert_eq!(
            super::floor(&at_the_cap, Some(BIRTHDAY), false, Some(CAUGHT_UP)),
            Some(BIRTHDAY)
        );
        assert_eq!(
            super::floor(&past_the_cap, Some(BIRTHDAY), false, Some(CAUGHT_UP)),
            Some(TIP_END + super::MAX_UNSCANNED_TIP_BLOCKS + 1)
        );
    }

    #[test]
    fn a_note_below_the_floor_has_no_confirmed_spends() {
        let scan_ranges = scan_ranges_with_a_gap(sync::ScanPriority::Historic);
        let no_refetch_ranges: [ops::Range<consensus::BlockHeight>; 0] = [];

        assert!(super::note_spends_confirmed(
            ABOVE_THE_GAP,
            GAP_END,
            &no_refetch_ranges,
            &scan_ranges
        ));
        assert!(!super::note_spends_confirmed(
            BELOW_THE_GAP,
            GAP_END,
            &no_refetch_ranges,
            &scan_ranges
        ));
    }

    #[test]
    fn a_refetch_range_outside_the_scanned_ranges_leaves_spends_unconfirmed() {
        let scan_ranges = scan_ranges_with_a_gap(sync::ScanPriority::Historic);

        assert!(super::note_spends_confirmed(
            ABOVE_THE_GAP,
            GAP_END,
            &[GAP_END..TIP_END],
            &scan_ranges
        ));
        assert!(!super::note_spends_confirmed(
            ABOVE_THE_GAP,
            GAP_END,
            &[GAP_START..GAP_END],
            &scan_ranges
        ));
    }
}
