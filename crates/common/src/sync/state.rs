use std::{collections::BTreeSet, ops::Range};

use zcash_protocol::{
    ShieldedPool,
    consensus::{self, BlockHeight},
};

use crate::{
    engine::{ScanTargetOps, ScanTargetOrigin, SyncStateOps, VERIFY_BLOCK_RANGE_SIZE, VerifyEnd},
    sync::{InitialSyncState, ScanPriority, ScanRange, SyncState},
    wallet::{ScanTarget, TransactionRecord, TreeBounds},
};

const NARROW_SCAN_AREA: u32 = 1_000;

impl SyncStateOps for SyncState {
    /// Returns true if all scan ranges are scanned.
    fn scan_complete(&self) -> bool {
        self.scan_ranges
            .iter()
            .all(|scan_range| scan_range.priority() == ScanPriority::Scanned)
    }

    /// - Inserts `scan_target`, merged into the target already held for the same block height and txid if any.
    fn insert_scan_target(&mut self, scan_target: ScanTarget) {
        let merged = self
            .scan_targets
            .take(&scan_target)
            .map_or(scan_target, |held| held.merge(scan_target));
        self.scan_targets.insert(merged);
    }

    fn scan_targets(&self) -> &BTreeSet<ScanTarget> {
        &self.scan_targets
    }

    fn initial_sync_state(&self) -> &InitialSyncState {
        &self.initial_sync_state
    }

    fn transparent_scan_floor(&self) -> Option<BlockHeight> {
        self.transparent_scan_floor
    }

    /// - Replaces the initial sync state of the session.
    fn set_initial_sync_state(&mut self, initial_sync_state: InitialSyncState) {
        self.initial_sync_state = initial_sync_state;
    }

    /// - Sets the transparent scan floor to `height`.
    fn set_transparent_scan_floor(&mut self, height: BlockHeight) {
        self.transparent_scan_floor = Some(height);
    }

    /// - Removes every held scan target that `keep` rejects.
    fn retain_scan_targets(&mut self, keep: impl FnMut(&ScanTarget) -> bool) {
        self.scan_targets.retain(keep);
    }

    /// - Replaces the tree bounds of the initial sync state.
    fn set_wallet_tree_bounds(&mut self, wallet_tree_bounds: TreeBounds) {
        self.initial_sync_state.parts.wallet_tree_bounds = wallet_tree_bounds;
    }

    /// Returns the `scan_targets` for a given `block_range` from the wallet's [`crate::sync::SyncState`]
    fn find_scan_targets(&self, block_range: &Range<BlockHeight>) -> BTreeSet<ScanTarget> {
        self.scan_targets
            .range(ScanTarget::new(block_range.start, None)..ScanTarget::new(block_range.end, None))
            .copied()
            .collect()
    }

    /// - Removes every external scan target whose block height is below the wallet birthday or above `chain_height`,
    ///   which no scan range reaches.
    fn drop_external_scan_targets_outside_the_chain(&mut self, chain_height: BlockHeight) {
        let Some(birthday) = self.wallet_birthday() else {
            return;
        };
        self.scan_targets.retain(|scan_target| {
            let reachable = scan_target.origin() == ScanTargetOrigin::Internal
                || (birthday..=chain_height).contains(&scan_target.block_height());
            if !reachable {
                tracing::warn!(
                    "scan target at block {} dropped: outside the wallet's chain range {birthday}..={chain_height}",
                    scan_target.block_height()
                );
            }
            reachable
        });
    }

    /// - Removes every scan target of `sync_state` that is settled at `fully_scanned_height`.
    fn drop_settled_scan_targets(&mut self, fully_scanned_height: BlockHeight) {
        let settled = self
            .scan_targets
            .iter()
            .filter(|scan_target| self.scan_target_is_settled(scan_target, fully_scanned_height))
            .copied()
            .collect::<Vec<_>>();
        for scan_target in settled {
            self.scan_targets.remove(&scan_target);
        }
    }

    /// Merges all adjacent ranges of a given `scan_priority`.
    fn merge_scan_ranges(&mut self, scan_priority: ScanPriority) {
        'main: loop {
            let filtered_ranges = self
                .scan_ranges()
                .iter()
                .cloned()
                .enumerate()
                .filter(|(_, scan_range)| scan_range.priority() == scan_priority)
                .collect::<Vec<_>>();
            if filtered_ranges.is_empty() {
                break;
            }
            let mut peekable_ranges = filtered_ranges.iter().peekable();
            while let Some((index, range)) = peekable_ranges.next() {
                if let Some((next_index, next_range)) = peekable_ranges.peek() {
                    if range.block_range().end == next_range.block_range().start {
                        assert!(*next_index == *index + 1);
                        self.scan_ranges.splice(
                            *index..=*next_index,
                            vec![ScanRange::from_parts(
                                Range {
                                    start: range.block_range().start,
                                    end: next_range.block_range().end,
                                },
                                scan_priority,
                            )],
                        );
                        continue 'main;
                    }
                } else {
                    break 'main;
                }
            }
        }
    }

    /// Create scan range between the wallet height and the chain height from the server.
    fn create_scan_range(
        &mut self,
        last_known_chain_height: BlockHeight,
        chain_height: BlockHeight,
    ) {
        if last_known_chain_height >= chain_height {
            return;
        }

        let new_scan_range = ScanRange::from_parts(
            Range {
                start: last_known_chain_height + 1,
                end: chain_height + 1,
            },
            ScanPriority::Historic,
        );
        self.scan_ranges.push(new_scan_range);
    }

    /// Splits the range containing [`truncate_height` + 1] and removes all ranges containing block heights above
    /// `truncate_height`.
    /// If `truncate_height` is zero, the sync state will be cleared completely.
    fn truncate_scan_ranges(&mut self, truncate_height: BlockHeight) {
        if truncate_height == zcash_protocol::consensus::H0 {
            *self = SyncState::new();
        }
        let Some((index, range_to_split)) = self
            .scan_ranges()
            .iter()
            .cloned()
            .enumerate()
            .find(|(_index, range)| range.block_range().contains(&(truncate_height + 1)))
        else {
            return;
        };

        if let Some((first_segment, second_segment)) = range_to_split.split_at(truncate_height + 1)
        {
            let split_ranges = vec![first_segment, second_segment];
            self.scan_ranges.splice(index..=index, split_ranges);
        }

        let truncated_scan_ranges = self.scan_ranges[..self
            .scan_ranges()
            .partition_point(|range| range.block_range().start <= truncate_height)]
            .to_vec();
        self.scan_ranges = truncated_scan_ranges;
    }

    /// Resets scan ranges to recover from previous sync interruptions.
    ///
    /// A range that was previously scanning when sync was last interrupted is set to `FoundNote` to be prioritised for
    /// scanning.
    /// A range that was previously refetching nullifiers when sync was last interrupted is set to `ScannedWithoutMapping`
    /// so the nullifiers can be fetched again.
    fn reset_scan_ranges(&mut self) {
        let previously_scanning_scan_ranges = self
            .scan_ranges
            .iter()
            .filter(|&range| range.priority() == ScanPriority::Scanning)
            .cloned()
            .collect::<Vec<_>>();
        for scan_range in previously_scanning_scan_ranges {
            self.set_scan_priority(scan_range.block_range(), ScanPriority::FoundNote);
        }

        let previously_refetching_nullifiers_scan_ranges = self
            .scan_ranges
            .iter()
            .filter(|&range| range.priority() == ScanPriority::RefetchingNullifiers)
            .cloned()
            .collect::<Vec<_>>();
        for scan_range in previously_refetching_nullifiers_scan_ranges {
            self.set_scan_priority(
                scan_range.block_range(),
                ScanPriority::ScannedWithoutMapping,
            );
        }
    }

    /// Splits out the highest or lowest `VERIFY_BLOCK_RANGE_SIZE` blocks from the scan range containing the given `block height`
    /// and sets it's priority to `Verify`.
    /// Returns a clone of the scan range to be verified.
    fn set_verify_scan_range(
        &mut self,
        block_height: BlockHeight,
        verify_end: VerifyEnd,
    ) -> ScanRange {
        let (index, scan_range) = self
            .scan_ranges()
            .iter()
            .enumerate()
            .find(|(_, range)| range.block_range().contains(&block_height))
            .expect("scan range containing given block height should always exist!");

        let block_range_to_verify = match verify_end {
            VerifyEnd::VerifyHighest => Range {
                start: scan_range.block_range().end - VERIFY_BLOCK_RANGE_SIZE,
                end: scan_range.block_range().end,
            },
            VerifyEnd::VerifyLowest => Range {
                start: scan_range.block_range().start,
                end: scan_range.block_range().start + VERIFY_BLOCK_RANGE_SIZE,
            },
        };

        let split_ranges = split_out_scan_range(
            scan_range.clone(),
            block_range_to_verify,
            ScanPriority::Verify,
        );

        let scan_range_to_verify = match verify_end {
            VerifyEnd::VerifyHighest => split_ranges
                .last()
                .expect("vec should always be non-empty")
                .clone(),
            VerifyEnd::VerifyLowest => split_ranges
                .first()
                .expect("vec should always be non-empty")
                .clone(),
        };

        self.scan_ranges.splice(index..=index, split_ranges);

        scan_range_to_verify
    }

    /// Punches in the chain tip block range with `ScanPriority::ChainTip`.
    ///
    /// Determines the chain tip block range by finding the lowest start height of the latest incomplete shard for each
    /// shielded protocol.
    ///
    /// The latest incomplete shard of the newest shielded protocol is kept as a range of its own above the rest of the
    /// chain tip. The scan selects the highest range of a priority first while nullifiers are mapped, so the
    /// nullifiers of the blocks nearest the chain height are mapped before the nullifier map limit is reached.
    fn set_chain_tip_scan_range(
        &mut self,
        consensus_parameters: &impl consensus::Parameters,
        chain_height: BlockHeight,
    ) {
        let sapling_incomplete_shard = self.determine_block_range(
            consensus_parameters,
            chain_height,
            Some(ShieldedPool::Sapling),
        );
        let orchard_incomplete_shard = self.determine_block_range(
            consensus_parameters,
            chain_height,
            Some(ShieldedPool::Orchard),
        );
        let ironwood_incomplete_shard = self.determine_block_range(
            consensus_parameters,
            chain_height,
            Some(ShieldedPool::Ironwood),
        );

        let chain_tip = [
            sapling_incomplete_shard,
            orchard_incomplete_shard,
            ironwood_incomplete_shard.clone(),
        ]
        .into_iter()
        .min_by_key(|r| r.start)
        .expect("non-empty");

        self.punch_scan_priority(chain_tip, ScanPriority::ChainTip);
        // the chain tip ranges of earlier sessions are merged before the split, so the split follows the newest
        // shielded protocol's incomplete shard as it moves up the chain.
        self.merge_scan_ranges(ScanPriority::ChainTip);
        self.scan_ranges = split_out_overlapping(
            std::mem::take(&mut self.scan_ranges),
            &ironwood_incomplete_shard,
            ScanPriority::ChainTip,
            ScanPriority::ChainTip,
        );
    }

    /// Punches in the `shielded_protocol` shard block ranges surrounding each scan target with `ScanPriority::FoundNote`.
    ///
    fn set_found_note_scan_ranges<T: Iterator<Item = ScanTarget>>(
        &mut self,
        consensus_parameters: &impl consensus::Parameters,
        scan_targets: T,
    ) {
        for scan_target in scan_targets {
            // the narrow range around a target whose transaction holds no known note, and the whole shard of each pool
            // the transaction holds notes of, so those notes become spendable.
            let pools = scan_target.pools();
            let shielded_protocols = if pools.is_empty() {
                vec![None]
            } else {
                pools.iter().map(Some).collect()
            };
            for shielded_protocol in shielded_protocols {
                self.set_found_note_scan_range(
                    consensus_parameters,
                    shielded_protocol,
                    scan_target.block_height(),
                );
            }
        }
    }

    fn set_scanned_scan_range(
        &mut self,
        scanned_range: Range<BlockHeight>,
        nullifiers_mapped: bool,
    ) {
        let Some((index, scan_range)) = self
            .scan_ranges
            .iter()
            .enumerate()
            .find(|(_, scan_range)| scan_range.encloses(&scanned_range))
        else {
            panic!("scan range containing scanned range should exist!");
        };

        let split_ranges = split_out_scan_range(
            scan_range.clone(),
            scanned_range.clone(),
            if nullifiers_mapped {
                ScanPriority::Scanned
            } else {
                ScanPriority::ScannedWithoutMapping
            },
        );
        self.scan_ranges.splice(index..=index, split_ranges);
    }

    fn reset_refetching_nullifiers_scan_range(
        &mut self,
        invalid_refetch_range: Range<BlockHeight>,
    ) {
        let Some((index, scan_range)) = self
            .scan_ranges
            .iter()
            .enumerate()
            .find(|(_, scan_range)| scan_range.encloses(&invalid_refetch_range))
        else {
            panic!("scan range containing invalid refetch range should exist!");
        };

        let split_ranges = split_out_scan_range(
            scan_range.clone(),
            invalid_refetch_range.clone(),
            ScanPriority::ScannedWithoutMapping,
        );
        self.scan_ranges.splice(index..=index, split_ranges);
    }

    /// Sets the `reset` blocks of a stale load from `task_priority.in_flight()` back to `task_priority`.
    fn reset_stale_load(&mut self, task_priority: ScanPriority, reset: &[Range<BlockHeight>]) {
        for block_range in reset {
            self.scan_ranges = split_out_overlapping(
                std::mem::take(&mut self.scan_ranges),
                block_range,
                task_priority.in_flight(),
                task_priority,
            );
        }
    }

    /// Sets the blocks of a failed `Verify` load from `Scanning` back to `Verify` within whichever wallet range holds them.
    fn reset_verify_scan_range(&mut self, block_range: &Range<BlockHeight>) {
        self.scan_ranges = split_out_overlapping(
            std::mem::take(&mut self.scan_ranges),
            block_range,
            ScanPriority::Scanning,
            ScanPriority::Verify,
        );
    }

    /// Sets the scan range in `sync_state` with `block_range` to the given `scan_priority`.
    ///
    /// Panics if no scan range is found in `sync_state` with a block range of exactly `block_range`.
    fn set_scan_priority(&mut self, block_range: &Range<BlockHeight>, scan_priority: ScanPriority) {
        if let Some((index, range)) = self
            .scan_ranges
            .iter()
            .enumerate()
            .find(|(_, range)| range.block_range() == block_range)
        {
            self.scan_ranges[index] =
                ScanRange::from_parts(range.block_range().clone(), scan_priority);
        } else {
            panic!("scan range with block range {block_range:?} not found!")
        }
    }

    /// Selects and prepares the next scan range for scanning.
    ///
    /// Sets the range for scanning to `Scanning` priority in the wallet `sync_state` but returns the scan range with its
    /// initial priority for use in scanning and post-scan processing.
    /// If the selected range is of `ScannedWithoutMapping` priority, the range is set to `RefetchingNullifiers` in the
    /// wallet `sync_state` but returns the scan range with priority `ScannedWithoutMapping` for use in scanning and
    /// post-scan processing.
    /// Returns `None` if there are no more ranges to scan.
    ///
    /// Set `nullifier_map_limit_exceeded` to `true` if the nullifiers are not going to be mapped to the wallet's main
    /// nullifier map due to performance constraints.
    fn select_scan_range(
        &mut self,
        consensus_parameters: &impl consensus::Parameters,
        nullifier_map_limit_exceeded: bool,
    ) -> Option<ScanRange> {
        let (first_unscanned_index, first_unscanned_range) = self
            .scan_ranges
            .iter()
            .enumerate()
            .find(|(_, scan_range)| {
                scan_range.priority() != ScanPriority::Scanned
                    && scan_range.priority() != ScanPriority::RefetchingNullifiers
            })?;
        let (selected_index, selected_scan_range) =
            if first_unscanned_range.priority() == ScanPriority::ScannedWithoutMapping {
                // prioritise re-fetching the nullifiers when a range with priority `ScannedWithoutMapping` is the first
                // unscanned range.
                // the `first_unscanned_range` may have `Scanning` priority here as we must select a `ScannedWithoutMapping` range only when all ranges below are `Scanned`. if a `ScannedwithoutMapping` range is selected and completes *before* a lower range that is currently `Scanning`, the nullifiers will need to be discarded and re-fetched afterwards. so this avoids a race condition that results in a sync inefficiency.
                (first_unscanned_index, first_unscanned_range.clone())
            } else {
                // scan ranges are sorted from lowest to highest priority.
                // scan ranges with the same priority are sorted in block height order.
                // the highest priority scan range is then selected from the end of the list, the highest priority with highest
                // starting block height.
                // if the highest priority is `Historic` the range with the lowest starting block height is selected instead.
                // if nullifiers are not being mapped to the wallet's main nullifier map due to performance constraints
                // (`nullifier_map_limit_exceeded` is set `true`) then the range with the highest priority and lowest starting block
                // height is selected to allow notes to be spendable quickly on rescan, otherwise spends would not be detected as nullifiers will be temporarily discarded.
                // TODO: add this documentation of performance levels and order of scanning to pepper-sync doc comments
                // `ScannedWithoutMapping` ranges are only selected above, when they are the first unscanned range.
                let mut scan_ranges_priority_sorted: Vec<(usize, ScanRange)> = self
                    .scan_ranges
                    .iter()
                    .cloned()
                    .enumerate()
                    .filter(|(_, range)| range.priority() != ScanPriority::ScannedWithoutMapping)
                    .collect();
                if nullifier_map_limit_exceeded {
                    scan_ranges_priority_sorted
                        .sort_by_key(|(_, range)| std::cmp::Reverse(range.block_range().start));
                }
                scan_ranges_priority_sorted.sort_by_key(|(_, scan_range)| scan_range.priority());

                scan_ranges_priority_sorted
                    .last()
                    .map(|(index, highest_priority_range)| {
                        if highest_priority_range.priority() == ScanPriority::Historic {
                            if nullifier_map_limit_exceeded {
                                // in this case, scan ranges are already sorted from highest to lowest and we are selecting
                                // the last range (lowest range with historic priority)
                                (*index, highest_priority_range.clone())
                            } else {
                                // in this case, scan ranges are sorted from lowest to highest and we are selecting
                                // the lowest range with historic priority
                                scan_ranges_priority_sorted
                                    .iter()
                                    .find(|(_, range)| range.priority() == ScanPriority::Historic)
                                    .expect("range with Historic priority exists in this scope")
                                    .clone()
                            }
                        } else {
                            // select the last range in the list
                            (*index, highest_priority_range.clone())
                        }
                    })?
            };

        let selected_priority = selected_scan_range.priority();

        if selected_priority == ScanPriority::Scanned
            || selected_priority == ScanPriority::Scanning
            || selected_priority == ScanPriority::RefetchingNullifiers
        {
            return None;
        }

        // historic scan ranges can be larger than a shard block range so must be split out.
        // otherwise, just set the scan priority of selected range to `Scanning` in sync state.
        // if the selected range is of `ScannedWithoutMapping` priority, set the range to `RefetchingNullifiers` priority
        // instead of `Scanning`.
        let selected_block_range = match selected_priority {
            ScanPriority::Historic => {
                let shard_block_range = self.determine_block_range(
                    consensus_parameters,
                    selected_scan_range.block_range().start,
                    Some(ShieldedPool::Ironwood),
                );
                let split_ranges = split_out_scan_range(
                    selected_scan_range,
                    shard_block_range,
                    ScanPriority::Scanning,
                );
                let selected_block_range = split_ranges
                    .first()
                    .expect("split ranges should always be non-empty")
                    .block_range()
                    .clone();
                self.scan_ranges
                    .splice(selected_index..=selected_index, split_ranges);

                selected_block_range
            }
            _ => {
                let selected_scan_range = self
                    .scan_ranges
                    .get_mut(selected_index)
                    .expect("scan range should exist due to previous logic");

                *selected_scan_range = ScanRange::from_parts(
                    selected_scan_range.block_range().clone(),
                    selected_priority.in_flight(),
                );

                selected_scan_range.block_range().clone()
            }
        };

        Some(ScanRange::from_parts(
            selected_block_range,
            selected_priority,
        ))
    }

    /// Lowers the transparent scan floor to `height` if `height` is below the current floor.
    fn lower_transparent_scan_floor(&mut self, height: BlockHeight) {
        if let Some(floor) = self.transparent_scan_floor.as_mut() {
            *floor = (*floor).min(height);
        }
    }

    /// Sets the caught up height to the last known chain height if the block at that height is scanned. Otherwise,
    /// the caught up height is left as it is, so it holds while blocks mined above it wait to be scanned.
    fn record_caught_up_height(&mut self) {
        let last_known_chain_height = self.last_known_chain_height();
        if last_known_chain_height.is_some()
            && self.highest_scanned_height() == last_known_chain_height
        {
            self.caught_up_height = last_known_chain_height;
        }
    }

    /// Unsets the caught up height.
    fn clear_caught_up_height(&mut self) {
        self.caught_up_height = None;
    }

    /// Unsets the caught up height if it is above `height`.
    fn clear_caught_up_height_above(&mut self, height: BlockHeight) {
        if self
            .caught_up_height
            .is_some_and(|caught_up_height| caught_up_height > height)
        {
            self.caught_up_height = None;
        }
    }

    fn calculate_scanned_blocks(&self) -> u32 {
        self.scan_ranges()
            .iter()
            .filter(|scan_range| scan_range.priority().is_scanned())
            .map(super::ScanRange::block_range)
            .fold(0, |acc, block_range| {
                acc + (block_range.end - block_range.start)
            })
    }

    /// Removes all shard ranges of `shielded_protocol` so they can be rebuilt from the pool's subtree roots through
    /// [`Self::add_shard_ranges`].
    fn clear_shard_ranges(&mut self, shielded_protocol: ShieldedPool) {
        match shielded_protocol {
            ShieldedPool::Sapling => self.sapling_shard_ranges.clear(),
            ShieldedPool::Orchard => self.orchard_shard_ranges.clear(),
            ShieldedPool::Ironwood => self.ironwood_shard_ranges.clear(),
        }
    }

    fn reopen_scan_ranges_inner(&mut self, from_height: BlockHeight) {
        if let Some((index, range_to_split)) = self
            .scan_ranges()
            .iter()
            .cloned()
            .enumerate()
            .find(|(_index, range)| range.block_range().contains(&from_height))
            && let Some((below, above)) = range_to_split.split_at(from_height)
        {
            self.scan_ranges.splice(index..=index, vec![below, above]);
        }

        for scan_range in &mut self.scan_ranges {
            if scan_range.block_range().start >= from_height && scan_range.priority().is_scanned() {
                *scan_range =
                    ScanRange::from_parts(scan_range.block_range().clone(), ScanPriority::Historic);
            }
        }
    }

    /// - Truncates the `shielded_protocol` shard ranges of `sync_state` to `start_index` and appends one range per
    ///   subtree completing height, unless `subtree_completing_heights` is empty.
    fn add_shard_ranges(
        &mut self,
        consensus_parameters: &impl consensus::Parameters,
        shielded_protocol: ShieldedPool,
        start_index: u32,
        subtree_completing_heights: &[BlockHeight],
    ) {
        // A server that serves no root from `start_index` is behind, or a re-org returned the newest recorded shard
        // to incomplete. Neither is told from the other here, so the recorded ranges are kept.
        if subtree_completing_heights.is_empty() {
            return;
        }

        let network_upgrade_activation_height =
            crate::wallet::PoolActivation::of(consensus_parameters, shielded_protocol)
                .expect("activation height should exist for this network upgrade!")
                .height();

        let shard_ranges: &mut Vec<Range<BlockHeight>> = match shielded_protocol {
            ShieldedPool::Sapling => self.sapling_shard_ranges.as_mut(),
            ShieldedPool::Orchard => self.orchard_shard_ranges.as_mut(),
            ShieldedPool::Ironwood => self.ironwood_shard_ranges.as_mut(),
        };

        // The fetch starts at the newest recorded root at the latest (see `crate::sync::subtree_root_fetch_index`), so
        // the ranges from `start_index` are rebuilt from the roots the server holds now. Range `i` then belongs to
        // subtree root `i`, and a range whose completing block a re-org moved is corrected.
        shard_ranges.truncate(start_index as usize);

        let highest_subtree_completing_height = if let Some(shard_range) = shard_ranges.last() {
            shard_range.end - 1
        } else {
            network_upgrade_activation_height
        };

        subtree_completing_heights.iter().copied().fold(
                highest_subtree_completing_height,
                |previous_subtree_completing_height, subtree_completing_height| {
                    if subtree_completing_height > previous_subtree_completing_height {
                        shard_ranges.push(Range {
                            start: previous_subtree_completing_height,
                            end: subtree_completing_height + 1,
                        });

                        subtree_completing_height
                    } else {
                        // A block holds far fewer note commitments than a shard, so no block completes two shards.
                        // A root completing at or below the recorded height contradicts the ranges kept below
                        // `start_index`, which only a re-org reaching below the refetched root can cause. The root
                        // is skipped so the ranges stay contiguous.
                        tracing::warn!(
                            "{:?} subtree root completing at block {} contradicts the recorded shard ranges, whose \
                             newest range completes at block {}",
                            shielded_protocol,
                            subtree_completing_height,
                            previous_subtree_completing_height
                        );

                        previous_subtree_completing_height
                    }
                },
            );

        debug_assert!(
            shard_ranges_are_contiguous(shard_ranges),
            "{shielded_protocol:?} shard ranges must stay contiguous: {shard_ranges:?}"
        );
    }

    /// - Sets the `shielded_protocol` shard range around `wallet_transaction` to `FoundNote` scan priority if the
    ///   transaction holds a note of that pool.
    /// - Records the pool on the transaction's scan target, so the shard is prioritised again at the start of every
    ///   later sync session until the fully scanned height passes the transaction.
    fn update_found_note_shard_priority(
        &mut self,
        consensus_parameters: &impl consensus::Parameters,
        shielded_protocol: ShieldedPool,
        wallet_transaction: &TransactionRecord,
    ) {
        let found_note = match shielded_protocol {
            ShieldedPool::Sapling => !wallet_transaction.sapling_notes().is_empty(),
            ShieldedPool::Orchard => !wallet_transaction.orchard_notes().is_empty(),
            ShieldedPool::Ironwood => !wallet_transaction.ironwood_notes().is_empty(),
        };
        if found_note {
            let block_height = wallet_transaction.status().get_height();
            self.set_found_note_scan_range(
                consensus_parameters,
                Some(shielded_protocol),
                block_height,
            );
            self.insert_scan_target(
                ScanTarget::internal(block_height, wallet_transaction.txid())
                    .with_pool(shielded_protocol),
            );
        }
    }
}

impl SyncState {
    // A scan target is settled once the fully scanned height has passed its block and, for every pool its transaction
    // holds notes of, the block lies below the completing block of the pool's newest recorded shard and every recorded
    // shard range holding the block is scanned through its completing block. A target at or above that completing
    // block lies in the pool's incomplete shard, whose remaining blocks are yet to be mined, and is kept so they are
    // prioritised when they are. A target without a pool has had its transaction scanned, or names none, once the
    // fully scanned height passes it.
    fn scan_target_is_settled(
        &self,
        scan_target: &ScanTarget,
        fully_scanned_height: BlockHeight,
    ) -> bool {
        let block_height = scan_target.block_height();
        block_height <= fully_scanned_height
            && scan_target.pools().iter().all(|pool| {
                let shard_ranges = self.shard_ranges(pool);
                let below_incomplete_shard = shard_ranges
                    .last()
                    .is_some_and(|newest| block_height < newest.end - 1);
                below_incomplete_shard
                    && shard_ranges
                        .iter()
                        .filter(|range| range.contains(&block_height))
                        .all(|range| range.end - 1 <= fully_scanned_height)
            })
    }

    /// Punches in the `shielded_protocol` shard block range surrounding the `block_height` with `ScanPriority::FoundNote`.
    ///
    /// If `shielded_protocol` is `None`, punch in the surrounding `NARROW_SCAN_AREA` blocks starting from the
    /// closest lower multiple of `NARROW_SCAN_AREA` to `block_height`.
    pub(crate) fn set_found_note_scan_range(
        &mut self,
        consensus_parameters: &impl consensus::Parameters,
        shielded_protocol: Option<ShieldedPool>,
        block_height: BlockHeight,
    ) {
        let block_range =
            self.determine_block_range(consensus_parameters, block_height, shielded_protocol);
        self.punch_scan_priority(block_range, ScanPriority::FoundNote);
    }

    /// Sets the blocks of `block_range` to `scan_priority` within every unscanned, idle wallet range of a lower priority, splitting the ranges at the bounds.
    pub(crate) fn punch_scan_priority(
        &mut self,
        block_range: Range<BlockHeight>,
        scan_priority: ScanPriority,
    ) {
        self.scan_ranges = split_out_where(
            std::mem::take(&mut self.scan_ranges),
            &block_range,
            scan_priority,
            |priority| {
                !priority.is_scanned()
                    && priority != ScanPriority::Scanning
                    && priority < scan_priority
            },
        );
    }

    /// Determines the block range which contains all the note commitments for the shard of a given `shielded_protocol` surrounding
    /// the specified `block_height`.
    ///
    /// If no shard range exists for the given `block_height`, return the range of the incomplete shard at the chain tip.
    /// If `block_height` contains note commitments from multiple shards, return the block range of all of those shards combined.
    ///
    /// If `shielded_protocol` is `None`, return the surrounding [`self::NARROW_SCAN_AREA`] blocks starting from the
    /// closest lower multiple of [`self::NARROW_SCAN_AREA`] to `block_height`.
    fn determine_block_range(
        &self,
        consensus_parameters: &impl consensus::Parameters,
        block_height: BlockHeight,
        shielded_protocol: Option<ShieldedPool>,
    ) -> Range<BlockHeight> {
        if let Some(mut shielded_protocol) = shielded_protocol {
            // Walk down to the newest pool already active at `block_height`,
            // judging each pool by its Pool Activation (the single
            // pool-to-upgrade derivation; a missing activation means the pool
            // is not active).
            loop {
                let active =
                    crate::wallet::PoolActivation::of(consensus_parameters, shielded_protocol)
                        .is_some_and(|activation| block_height >= activation.height());
                if active {
                    break;
                }
                shielded_protocol = match shielded_protocol {
                    ShieldedPool::Sapling => panic!("pre-sapling not supported"),
                    ShieldedPool::Orchard => ShieldedPool::Sapling,
                    ShieldedPool::Ironwood => ShieldedPool::Orchard,
                };
            }

            let shard_ranges = self.shard_ranges(shielded_protocol);

            let target_ranges = shard_ranges
                .iter()
                .filter(|range| range.contains(&block_height))
                .cloned()
                .collect::<Vec<_>>();

            if target_ranges.is_empty() {
                let start = if let Some(range) = shard_ranges.last() {
                    range.end - 1
                } else {
                    // With no shard ranges at all (a pool freshly activated, with
                    // no complete shards), fall back to the
                    // pool's own history: the wallet birthday clamped to the
                    // pool's activation height. An unclamped birthday would let
                    // the chain-tip punch flood the entire wallet range.
                    crate::wallet::PoolActivation::of(consensus_parameters, shielded_protocol)
                        .expect("the pool was selected because its upgrade is active")
                        .max_with(
                            self.wallet_birthday()
                                .expect("scan range should not be empty"),
                        )
                };
                let end = self
                    .last_known_chain_height()
                    .expect("scan range should not be empty")
                    + 1;

                let range = Range { start, end };

                assert!(
                    range.contains(&block_height),
                    "block height should always be within the incomplete shard at chain tip when no complete shard range is found!"
                );

                range
            } else {
                Range {
                    start: target_ranges
                        .first()
                        .expect("this branch runs only when target_ranges is not empty")
                        .start,
                    end: target_ranges
                        .last()
                        .expect("this branch runs only when target_ranges is not empty")
                        .end,
                }
            }
        } else {
            let block_height = u32::from(block_height);
            let lower_bound =
                BlockHeight::from_u32(block_height - (block_height % NARROW_SCAN_AREA));
            let higher_bound = lower_bound + NARROW_SCAN_AREA;

            lower_bound..higher_bound
        }
    }
}

/// Splits every scan range of `from` priority that overlaps `block_range` so the overlap takes `to`, and passes every other range through.
pub(crate) fn split_out_overlapping(
    scan_ranges: Vec<ScanRange>,
    block_range: &Range<BlockHeight>,
    from: ScanPriority,
    to: ScanPriority,
) -> Vec<ScanRange> {
    split_out_where(scan_ranges, block_range, to, |priority| priority == from)
}

/// Splits every scan range whose priority passes `eligible` and overlaps `block_range` so the overlap takes `to`, and passes every other range through.
fn split_out_where(
    scan_ranges: Vec<ScanRange>,
    block_range: &Range<BlockHeight>,
    to: ScanPriority,
    eligible: impl Fn(ScanPriority) -> bool,
) -> Vec<ScanRange> {
    scan_ranges
        .into_iter()
        .flat_map(|scan_range| {
            if eligible(scan_range.priority()) && scan_range.overlaps(block_range) {
                split_out_scan_range(scan_range, block_range.clone(), to)
            } else {
                vec![scan_range]
            }
        })
        .collect()
}

/// Takes a `scan_range` and splits it at `block_range.start` and `block_range.end`, returning a vec of scan ranges where
/// the scan range contained within the specified `block_range` has the given `scan_priority`.
///
/// If `block_range` goes beyond the bounds of `scan_range.block_range()` no splitting will occur at the upper and/or
/// lower bound but the priority will still be updated.
///
/// Panics if no blocks in `block_range` are contained within `scan_range.block_range()`.
fn split_out_scan_range(
    scan_range: ScanRange,
    block_range: Range<BlockHeight>,
    scan_priority: ScanPriority,
) -> Vec<ScanRange> {
    let mut split_ranges = Vec::new();
    if let Some((lower_range, higher_range)) = scan_range.split_at(block_range.start) {
        split_ranges.push(lower_range);
        if let Some((middle_range, higher_range)) = higher_range.split_at(block_range.end) {
            // `scan_range` is split at the upper and lower bound of `block_range`
            split_ranges.push(ScanRange::from_parts(
                middle_range.block_range().clone(),
                scan_priority,
            ));
            split_ranges.push(higher_range);
        } else {
            // `scan_range` is split only at the lower bound of `block_range`
            split_ranges.push(ScanRange::from_parts(
                higher_range.block_range().clone(),
                scan_priority,
            ));
        }
    } else if let Some((lower_range, higher_range)) = scan_range.split_at(block_range.end) {
        // `scan_range` is split only at the upper bound of `block_range`
        split_ranges.push(ScanRange::from_parts(
            lower_range.block_range().clone(),
            scan_priority,
        ));
        split_ranges.push(higher_range);
    } else {
        // `scan_range` is not split as it is fully contained within `block_range`
        // only scan priority is updated
        assert!(scan_range.block_range().start >= block_range.start);
        assert!(scan_range.block_range().end <= block_range.end);

        split_ranges.push(ScanRange::from_parts(
            scan_range.block_range().clone(),
            scan_priority,
        ));
    }

    split_ranges
}

pub(crate) fn shard_ranges_are_contiguous(shard_ranges: &[Range<BlockHeight>]) -> bool {
    shard_ranges.iter().all(|range| range.end > range.start + 1)
        && shard_ranges
            .windows(2)
            .all(|pair| pair[1].start + 1 == pair[0].end && pair[1].end > pair[0].end)
}

#[cfg(test)]
mod tests {
    use super::*;
    use zcash_protocol::local_consensus::LocalNetwork;

    fn range(start: u32, end: u32) -> Range<BlockHeight> {
        BlockHeight::from_u32(start)..BlockHeight::from_u32(end)
    }

    fn add_orchard_roots(sync_state: &mut SyncState, start_index: u32, completing_heights: &[u32]) {
        let completing_heights = completing_heights
            .iter()
            .copied()
            .map(BlockHeight::from_u32)
            .collect::<Vec<_>>();
        sync_state.add_shard_ranges(
            &BASE_NETWORK,
            ShieldedPool::Orchard,
            start_index,
            &completing_heights,
        );
    }

    fn orchard_state_from_roots(completing_heights: &[u32]) -> SyncState {
        let mut sync_state = SyncState::new();
        add_orchard_roots(&mut sync_state, 0, completing_heights);
        sync_state
    }

    // The first range starts at the pool's activation height and every range after it starts at the
    // completing block of the range before, the one block whose note commitments belong to both shards.
    #[test]
    fn fetched_roots_build_contiguous_ranges_from_the_activation_height() {
        let sync_state = orchard_state_from_roots(&[100, 200, 300]);

        assert_eq!(
            sync_state.orchard_shard_ranges,
            vec![range(1, 101), range(100, 201), range(200, 301)]
        );
        assert!(shard_ranges_are_contiguous(
            &sync_state.orchard_shard_ranges
        ));
    }

    #[test]
    fn appended_roots_continue_from_the_newest_range() {
        let mut sync_state = orchard_state_from_roots(&[100, 200]);

        add_orchard_roots(&mut sync_state, 2, &[300, 400]);

        assert_eq!(
            sync_state.orchard_shard_ranges,
            vec![
                range(1, 101),
                range(100, 201),
                range(200, 301),
                range(300, 401)
            ]
        );
        assert!(shard_ranges_are_contiguous(
            &sync_state.orchard_shard_ranges
        ));
    }

    // The newest recorded root is fetched again every session (see `crate::sync::subtree_root_fetch_index`):
    // unchanged when its completing block is unchanged, corrected when a re-org moved it, kept when the server
    // serves nothing.
    #[test]
    fn refetched_newest_root_rebuilds_its_shard_range() {
        let mut sync_state = orchard_state_from_roots(&[100, 200]);
        let recorded = sync_state.orchard_shard_ranges.clone();

        add_orchard_roots(&mut sync_state, 1, &[200]);
        assert_eq!(sync_state.orchard_shard_ranges, recorded);

        add_orchard_roots(&mut sync_state, 1, &[205]);
        assert_eq!(
            sync_state.orchard_shard_ranges,
            vec![range(1, 101), range(100, 206)]
        );

        add_orchard_roots(&mut sync_state, 1, &[]);
        assert_eq!(
            sync_state.orchard_shard_ranges,
            vec![range(1, 101), range(100, 206)]
        );
        assert!(shard_ranges_are_contiguous(
            &sync_state.orchard_shard_ranges
        ));
    }

    // A shard tree rolled back below its bare roots fetches from below the recorded count (see
    // `crate::sync::rollback_unscanned_tree_states`). The ranges from there are rebuilt, never duplicated.
    #[test]
    fn a_fetch_below_the_recorded_count_rebuilds_the_ranges_from_there() {
        let mut sync_state = orchard_state_from_roots(&[100, 200, 300]);

        add_orchard_roots(&mut sync_state, 1, &[200, 300, 400]);

        assert_eq!(
            sync_state.orchard_shard_ranges,
            vec![
                range(1, 101),
                range(100, 201),
                range(200, 301),
                range(300, 401)
            ]
        );
        assert!(shard_ranges_are_contiguous(
            &sync_state.orchard_shard_ranges
        ));
    }

    #[test]
    fn a_root_completing_at_or_below_the_kept_ranges_is_skipped() {
        let mut sync_state = orchard_state_from_roots(&[100, 200, 300]);

        add_orchard_roots(&mut sync_state, 2, &[200, 400]);

        assert_eq!(
            sync_state.orchard_shard_ranges,
            vec![range(1, 101), range(100, 201), range(200, 401)]
        );
        assert!(shard_ranges_are_contiguous(
            &sync_state.orchard_shard_ranges
        ));
    }

    #[test]
    fn ranges_with_a_gap_an_overlap_or_a_duplicate_are_not_contiguous() {
        assert!(shard_ranges_are_contiguous(&[]));
        assert!(shard_ranges_are_contiguous(&[range(1, 101)]));
        // a gap
        assert!(!shard_ranges_are_contiguous(&[
            range(1, 101),
            range(101, 201)
        ]));
        // an overlap of two blocks
        assert!(!shard_ranges_are_contiguous(&[
            range(1, 101),
            range(99, 201)
        ]));
        // a duplicate
        assert!(!shard_ranges_are_contiguous(&[
            range(1, 101),
            range(1, 101)
        ]));
        // a degenerate one-block range at the boundary
        assert!(!shard_ranges_are_contiguous(&[
            range(1, 101),
            range(100, 101)
        ]));
        // a range ending below the one before
        assert!(!shard_ranges_are_contiguous(&[
            range(1, 101),
            range(100, 51)
        ]));
    }

    mod scan_targets {
        use sapling_crypto::value::NoteValue;
        use zcash_primitives::transaction::TxId;
        use zcash_protocol::memo::Memo;

        use super::*;
        use crate::{
            status::ConfirmationStatus,
            wallet::{OutputId, TransactionRecord, WalletNote},
        };

        fn height(height: u32) -> BlockHeight {
            BlockHeight::from_u32(height)
        }

        fn txid(byte: u8) -> TxId {
            TxId::from_bytes([byte; 32])
        }

        fn scan_range(start: u32, end: u32, priority: ScanPriority) -> ScanRange {
            ScanRange::from_parts(range(start, end), priority)
        }

        fn sapling_transaction(txid: TxId, block_height: u32) -> TransactionRecord {
            let (_, recipient) = sapling_crypto::zip32::ExtendedSpendingKey::master(&[0; 32])
                .expect("a 32 byte seed derives a key")
                .default_address();
            let note = WalletNote::new_for_test(
                OutputId::new(txid, 0),
                zip32::AccountId::ZERO,
                zip32::Scope::External,
                sapling_crypto::Note::from_parts(
                    recipient,
                    NoteValue::from_raw(1),
                    sapling_crypto::Rseed::AfterZip212([0; 32]),
                ),
                Memo::Empty,
                None,
            );
            TransactionRecord::new_for_test(
                txid,
                ConfirmationStatus::Confirmed(height(block_height)),
            )
            .with_sapling_notes_for_test(vec![note])
        }

        // A target whose transaction holds no known note prioritises the narrow range of blocks around it, and a
        // target whose transaction holds a note of a pool prioritises that pool's whole shard around it.
        #[test]
        fn a_target_prioritises_the_narrow_range_without_a_pool_and_the_shard_with_one() {
            let mut sync_state = sync_state_with_ranges(1, 5000);
            sync_state.orchard_shard_ranges = vec![range(1, 1501), range(1500, 3001)];
            sync_state.set_found_note_scan_ranges(
                &BASE_NETWORK,
                [ScanTarget::new(height(2200), None)].into_iter(),
            );
            assert_eq!(
                sync_state.scan_ranges(),
                [
                    scan_range(1, 2000, ScanPriority::Historic),
                    scan_range(2000, 3000, ScanPriority::FoundNote),
                    scan_range(3000, 5001, ScanPriority::Historic),
                ]
            );

            let mut sync_state = sync_state_with_ranges(1, 5000);
            sync_state.orchard_shard_ranges = vec![range(1, 1501), range(1500, 3001)];
            sync_state.set_found_note_scan_ranges(
                &BASE_NETWORK,
                [ScanTarget::internal(height(2200), txid(1)).with_pool(ShieldedPool::Orchard)]
                    .into_iter(),
            );
            assert_eq!(
                sync_state.scan_ranges(),
                [
                    scan_range(1, 1500, ScanPriority::Historic),
                    scan_range(1500, 3001, ScanPriority::FoundNote),
                    scan_range(3001, 5001, ScanPriority::Historic),
                ]
            );
        }

        #[test]
        fn a_found_note_records_its_pool_on_the_transaction_scan_target() {
            let mut sync_state = sync_state_with_ranges(1, 5000);
            sync_state.sapling_shard_ranges = vec![range(1, 1501), range(1500, 3001)];
            let transaction = sapling_transaction(txid(7), 2200);

            for pool in [ShieldedPool::Sapling, ShieldedPool::Orchard] {
                sync_state.update_found_note_shard_priority(&BASE_NETWORK, pool, &transaction);
            }

            let targets = sync_state.scan_targets.iter().copied().collect::<Vec<_>>();
            assert_eq!(targets, [ScanTarget::internal(height(2200), txid(7))]);
            assert_eq!(
                targets[0].pools().iter().collect::<Vec<_>>(),
                [ShieldedPool::Sapling]
            );
            assert_eq!(targets[0].origin(), ScanTargetOrigin::Internal);
            assert_eq!(
                sync_state.scan_ranges(),
                [
                    scan_range(1, 1500, ScanPriority::Historic),
                    scan_range(1500, 3001, ScanPriority::FoundNote),
                    scan_range(3001, 5001, ScanPriority::Historic),
                ]
            );
        }

        // Targets naming the same block height and txid are one target: it holds the pools of every insertion,
        // and it is internal once any insertion was.
        #[test]
        fn inserting_the_same_target_merges_its_pools_and_keeps_the_internal_origin() {
            let mut sync_state = SyncState::new();
            sync_state.insert_scan_target(ScanTarget::new(height(50), Some(txid(1))));
            sync_state.insert_scan_target(
                ScanTarget::internal(height(50), txid(1)).with_pool(ShieldedPool::Orchard),
            );
            sync_state.insert_scan_target(ScanTarget::new(height(50), Some(txid(1))));
            sync_state.insert_scan_target(
                ScanTarget::internal(height(50), txid(1)).with_pool(ShieldedPool::Ironwood),
            );
            sync_state.insert_scan_target(ScanTarget::new(height(50), None));

            let targets = sync_state.scan_targets.iter().copied().collect::<Vec<_>>();
            assert_eq!(
                targets,
                [
                    ScanTarget::new(height(50), None),
                    ScanTarget::new(height(50), Some(txid(1))),
                ]
            );
            assert!(targets[0].pools().is_empty());
            assert_eq!(targets[0].origin(), ScanTargetOrigin::External);
            assert_eq!(
                targets[1].pools().iter().collect::<Vec<_>>(),
                [ShieldedPool::Orchard, ShieldedPool::Ironwood]
            );
            assert_eq!(targets[1].origin(), ScanTargetOrigin::Internal);
        }

        #[test]
        fn external_targets_outside_the_chain_are_dropped_and_internal_ones_kept() {
            let mut sync_state = sync_state_with_ranges(100, 200);
            for scan_target in [
                ScanTarget::new(height(50), None),
                ScanTarget::new(height(150), None),
                ScanTarget::new(height(250), None),
                ScanTarget::internal(height(250), txid(1)),
            ] {
                sync_state.insert_scan_target(scan_target);
            }

            sync_state.drop_external_scan_targets_outside_the_chain(height(200));

            assert_eq!(
                sync_state.scan_targets.iter().copied().collect::<Vec<_>>(),
                [
                    ScanTarget::new(height(150), None),
                    ScanTarget::internal(height(250), txid(1)),
                ]
            );
        }

        fn settled_targets_dropped(
            orchard_shard_ranges: Vec<Range<BlockHeight>>,
            scan_targets: Vec<ScanTarget>,
            fully_scanned_height: u32,
        ) -> Vec<ScanTarget> {
            let mut sync_state = SyncState::new();
            sync_state.orchard_shard_ranges = orchard_shard_ranges;
            sync_state.sapling_shard_ranges = vec![range(1, 101)];
            for scan_target in scan_targets {
                sync_state.insert_scan_target(scan_target);
            }
            sync_state.drop_settled_scan_targets(height(fully_scanned_height));
            sync_state.scan_targets.into_iter().collect()
        }

        // A target that recorded a pool outlives the fully scanned height while the pool's shard holding it is
        // incomplete, so the rest of the shard is prioritised when it is mined. A target without a pool does not.
        #[test]
        fn a_pool_target_is_kept_until_its_shard_is_complete_and_scanned() {
            let orchard = ShieldedPool::Orchard;
            let in_the_incomplete_shard =
                ScanTarget::internal(height(250), txid(1)).with_pool(orchard);
            let in_a_complete_shard = ScanTarget::internal(height(150), txid(2)).with_pool(orchard);
            let without_a_pool = ScanTarget::new(height(250), None);

            assert_eq!(
                settled_targets_dropped(
                    vec![range(1, 101), range(100, 201)],
                    vec![in_the_incomplete_shard, in_a_complete_shard, without_a_pool],
                    300,
                ),
                [in_the_incomplete_shard]
            );
            assert_eq!(
                settled_targets_dropped(
                    vec![range(1, 101), range(100, 201)],
                    vec![in_a_complete_shard],
                    180,
                ),
                [in_a_complete_shard],
                "the shard is not scanned through its completing block"
            );
        }

        // The completing block of the newest recorded shard also holds the first commitments of the incomplete
        // shard, so a target there is kept until the next shard is recorded and scanned.
        #[test]
        fn a_pool_target_on_the_newest_completing_block_is_kept() {
            let on_the_boundary =
                ScanTarget::internal(height(200), txid(1)).with_pool(ShieldedPool::Orchard);

            assert_eq!(
                settled_targets_dropped(
                    vec![range(1, 101), range(100, 201)],
                    vec![on_the_boundary],
                    300
                ),
                [on_the_boundary]
            );
            assert_eq!(
                settled_targets_dropped(
                    vec![range(1, 101), range(100, 201), range(200, 301)],
                    vec![on_the_boundary],
                    300
                ),
                []
            );
            assert_eq!(
                settled_targets_dropped(
                    vec![range(1, 101), range(100, 201), range(200, 301)],
                    vec![on_the_boundary],
                    250
                ),
                [on_the_boundary],
                "the next shard is not scanned through its completing block"
            );
        }

        #[test]
        fn a_target_recording_two_pools_is_kept_while_either_shard_is_incomplete() {
            // the orchard shard holding block 150 is complete and scanned, the sapling one is not yet recorded
            let in_both_pools = ScanTarget::internal(height(150), txid(1))
                .with_pool(ShieldedPool::Orchard)
                .with_pool(ShieldedPool::Sapling);

            assert_eq!(
                settled_targets_dropped(
                    vec![range(1, 101), range(100, 201)],
                    vec![in_both_pools],
                    300
                ),
                [in_both_pools]
            );
        }
    }

    const BASE_NETWORK: LocalNetwork = LocalNetwork {
        overwinter: Some(BlockHeight::from_u32(1)),
        sapling: Some(BlockHeight::from_u32(1)),
        blossom: Some(BlockHeight::from_u32(1)),
        heartwood: Some(BlockHeight::from_u32(1)),
        canopy: Some(BlockHeight::from_u32(1)),
        nu5: Some(BlockHeight::from_u32(1)),
        nu6: Some(BlockHeight::from_u32(1)),
        nu6_1: Some(BlockHeight::from_u32(1)),
        nu6_2: Some(BlockHeight::from_u32(1)),
        nu6_3: Some(BlockHeight::from_u32(100)),
        nu7: Some(BlockHeight::from_u32(100)),
    };

    const NO_NU6_3_NETWORK: LocalNetwork = LocalNetwork {
        overwinter: Some(BlockHeight::from_u32(1)),
        sapling: Some(BlockHeight::from_u32(1)),
        blossom: Some(BlockHeight::from_u32(1)),
        heartwood: Some(BlockHeight::from_u32(1)),
        canopy: Some(BlockHeight::from_u32(1)),
        nu5: Some(BlockHeight::from_u32(1)),
        nu6: Some(BlockHeight::from_u32(1)),
        nu6_1: Some(BlockHeight::from_u32(1)),
        nu6_2: Some(BlockHeight::from_u32(1)),
        nu6_3: None,
        nu7: None,
    };

    fn sync_state_with_ranges(birthday: u32, tip: u32) -> SyncState {
        let mut s = SyncState::new();
        s.scan_ranges = vec![ScanRange::from_parts(
            BlockHeight::from_u32(birthday)..BlockHeight::from_u32(tip + 1),
            ScanPriority::Historic,
        )];
        s
    }

    #[test]
    fn ironwood_before_nu6_3_downgrades_to_orchard() {
        let sync_state = sync_state_with_ranges(1, 200);
        let range = sync_state.determine_block_range(
            &BASE_NETWORK,
            BlockHeight::from_u32(50),
            Some(ShieldedPool::Ironwood),
        );
        assert!(
            range.contains(&BlockHeight::from_u32(50)),
            "range should cover the requested height even after downgrade"
        );
    }

    #[test]
    fn ironwood_without_nu6_3_always_downgrades_to_orchard() {
        let sync_state = sync_state_with_ranges(1, 200);
        let range = sync_state.determine_block_range(
            &NO_NU6_3_NETWORK,
            BlockHeight::from_u32(150),
            Some(ShieldedPool::Ironwood),
        );
        assert!(range.contains(&BlockHeight::from_u32(150)));
    }

    #[test]
    fn ironwood_at_nu6_3_activation_uses_ironwood_shard_ranges() {
        let mut sync_state = sync_state_with_ranges(1, 200);
        sync_state.ironwood_shard_ranges =
            vec![BlockHeight::from_u32(100)..BlockHeight::from_u32(150)];
        let range = sync_state.determine_block_range(
            &BASE_NETWORK,
            BlockHeight::from_u32(120),
            Some(ShieldedPool::Ironwood),
        );
        assert_eq!(range.start, BlockHeight::from_u32(100));
        assert_eq!(range.end, BlockHeight::from_u32(150));
    }

    /// Mainnet-shaped network: NU6.3 activates recently, near the chain tip.
    const TIP_ACTIVATION_NETWORK: LocalNetwork = LocalNetwork {
        overwinter: Some(BlockHeight::from_u32(1)),
        sapling: Some(BlockHeight::from_u32(1)),
        blossom: Some(BlockHeight::from_u32(1)),
        heartwood: Some(BlockHeight::from_u32(1)),
        canopy: Some(BlockHeight::from_u32(1)),
        nu5: Some(BlockHeight::from_u32(1)),
        nu6: Some(BlockHeight::from_u32(1)),
        nu6_1: Some(BlockHeight::from_u32(1)),
        nu6_2: Some(BlockHeight::from_u32(1)),
        nu6_3: Some(BlockHeight::from_u32(19_000)),
        nu7: Some(BlockHeight::from_u32(19_000)),
    };

    #[test]
    fn chain_tip_priority_confined_to_tip_when_ironwood_shards_are_empty() {
        // A wallet with a long history: birthday (1_000) far below the chain tip (20_000).
        let mut sync_state = sync_state_with_ranges(1_000, 20_000);

        // Sapling and orchard have complete shards reaching near the tip, so their
        // incomplete tip shards start close to the chain tip (17_999 and 18_499).
        sync_state.sapling_shard_ranges =
            vec![BlockHeight::from_u32(1_000)..BlockHeight::from_u32(18_000)];
        sync_state.orchard_shard_ranges =
            vec![BlockHeight::from_u32(1_000)..BlockHeight::from_u32(18_500)];
        // Ironwood shard ranges are empty: the universal state on every network
        // immediately after NU6.3 activation.
        assert!(sync_state.ironwood_shard_ranges.is_empty());

        sync_state.set_chain_tip_scan_range(&TIP_ACTIVATION_NETWORK, BlockHeight::from_u32(20_000));

        let chain_tip_start = sync_state
            .scan_ranges()
            .iter()
            .filter(|range| range.priority() == ScanPriority::ChainTip)
            .map(|range| range.block_range().start)
            .min()
            .expect("chain tip punch should mark at least one range");

        // The chain-tip region must stay confined near the tip. The lowest
        // legitimate anchor is the sapling incomplete tip shard start (17_999);
        // an ironwood fallback may reach no lower than the NU6.3 activation
        // height (19_000). It must never flood down to the wallet birthday.
        assert!(
            chain_tip_start >= BlockHeight::from_u32(17_999),
            "ChainTip priority flooded down to {chain_tip_start} (wallet birthday is 1_000); \
             expected the chain-tip region confined to the tip shards (start >= 17_999)"
        );
    }

    fn chain_tip_block_ranges(sync_state: &SyncState) -> Vec<Range<BlockHeight>> {
        sync_state
            .scan_ranges()
            .iter()
            .filter(|range| range.priority() == ScanPriority::ChainTip)
            .map(|range| range.block_range().clone())
            .collect()
    }

    fn blocks(start: u32, end: u32) -> Range<BlockHeight> {
        BlockHeight::from_u32(start)..BlockHeight::from_u32(end)
    }

    // a wallet whose sapling and orchard incomplete shards start at 17_999 and 18_499, and whose ironwood incomplete
    // shard starts at 19_499.
    fn sync_state_with_tip_shards() -> SyncState {
        let mut sync_state = sync_state_with_ranges(1_000, 20_000);
        sync_state.sapling_shard_ranges = vec![blocks(1_000, 18_000)];
        sync_state.orchard_shard_ranges = vec![blocks(1_000, 18_500)];
        sync_state.ironwood_shard_ranges = vec![blocks(19_000, 19_500)];
        sync_state
    }

    /// The chain tip is two ranges, the upper one the newest shielded protocol's incomplete shard.
    #[test]
    fn chain_tip_is_split_at_the_newest_incomplete_shard() {
        let mut sync_state = sync_state_with_tip_shards();

        sync_state.set_chain_tip_scan_range(&TIP_ACTIVATION_NETWORK, BlockHeight::from_u32(20_000));

        assert_eq!(
            chain_tip_block_ranges(&sync_state),
            [blocks(17_999, 19_499), blocks(19_499, 20_001)]
        );
    }

    /// A later session moves the split up to the new incomplete shard and leaves no range at the old split.
    #[test]
    fn chain_tip_split_follows_the_newest_incomplete_shard() {
        let mut sync_state = sync_state_with_tip_shards();
        sync_state.set_chain_tip_scan_range(&TIP_ACTIVATION_NETWORK, BlockHeight::from_u32(20_000));
        sync_state
            .ironwood_shard_ranges
            .push(blocks(19_499, 19_800));

        sync_state.set_chain_tip_scan_range(&TIP_ACTIVATION_NETWORK, BlockHeight::from_u32(20_000));

        assert_eq!(
            chain_tip_block_ranges(&sync_state),
            [blocks(17_999, 19_799), blocks(19_799, 20_001)]
        );
    }

    /// A chain tip that is the newest incomplete shard alone stays one range.
    #[test]
    fn chain_tip_within_the_newest_incomplete_shard_is_one_range() {
        let mut sync_state = sync_state_with_tip_shards();
        sync_state.sapling_shard_ranges = vec![blocks(1_000, 19_900)];
        sync_state.orchard_shard_ranges = vec![blocks(1_000, 19_900)];

        sync_state.set_chain_tip_scan_range(&TIP_ACTIVATION_NETWORK, BlockHeight::from_u32(20_000));

        assert_eq!(
            chain_tip_block_ranges(&sync_state),
            [blocks(19_499, 20_001)]
        );
    }

    /// The upper chain tip range is scanned first while nullifiers are mapped, and the lower one first once the
    /// nullifier map limit is exceeded.
    #[test]
    fn the_upper_chain_tip_range_is_selected_first_while_nullifiers_are_mapped() {
        for (nullifier_map_limit_exceeded, selected) in [
            (false, blocks(19_499, 20_001)),
            (true, blocks(17_999, 19_499)),
        ] {
            let mut sync_state = sync_state_with_tip_shards();
            sync_state
                .set_chain_tip_scan_range(&TIP_ACTIVATION_NETWORK, BlockHeight::from_u32(20_000));

            assert_eq!(
                sync_state
                    .select_scan_range(&TIP_ACTIVATION_NETWORK, nullifier_map_limit_exceeded)
                    .map(|range| range.block_range().clone()),
                Some(selected),
                "nullifier map limit exceeded: {nullifier_map_limit_exceeded}"
            );
        }
    }

    #[test]
    fn truncate_scan_ranges() {
        let mut sync_state = SyncState::new();
        sync_state.scan_ranges = vec![
            ScanRange::from_parts(1.into()..99.into(), ScanPriority::Historic),
            ScanRange::from_parts(100.into()..199.into(), ScanPriority::Historic),
            ScanRange::from_parts(200.into()..299.into(), ScanPriority::Historic),
            ScanRange::from_parts(300.into()..399.into(), ScanPriority::Historic),
        ];

        sync_state.truncate_scan_ranges(250.into());

        assert_eq!(
            sync_state.scan_ranges,
            vec![
                ScanRange::from_parts(1.into()..99.into(), ScanPriority::Historic),
                ScanRange::from_parts(100.into()..199.into(), ScanPriority::Historic),
                ScanRange::from_parts(200.into()..251.into(), ScanPriority::Historic),
            ]
        );
    }

    /// A re-org lowers the transparent scan floor to the height the wallet was truncated to. A truncation above the
    /// floor leaves it where it is, as transparent address discovery has only covered the blocks at or below it.
    #[test]
    fn lower_transparent_scan_floor() {
        let mut sync_state = SyncState::new();
        sync_state.transparent_scan_floor = Some(100.into());

        sync_state.lower_transparent_scan_floor(110.into());
        assert_eq!(sync_state.transparent_scan_floor, Some(100.into()));

        sync_state.lower_transparent_scan_floor(90.into());
        assert_eq!(sync_state.transparent_scan_floor, Some(90.into()));
    }

    /// The caught up height is recorded while the block at the chain height is scanned, whatever is left to scan
    /// below it, and holds once blocks mined above it wait to be scanned.
    #[test]
    fn record_caught_up_height() {
        let mut sync_state = SyncState::new();
        sync_state.record_caught_up_height();
        assert_eq!(sync_state.caught_up_height(), None);

        sync_state.scan_ranges = vec![
            ScanRange::from_parts(1.into()..100.into(), ScanPriority::Historic),
            ScanRange::from_parts(100.into()..200.into(), ScanPriority::Historic),
        ];
        sync_state.record_caught_up_height();
        assert_eq!(sync_state.caught_up_height(), None);

        sync_state.scan_ranges = vec![
            ScanRange::from_parts(1.into()..100.into(), ScanPriority::Historic),
            ScanRange::from_parts(100.into()..200.into(), ScanPriority::Scanned),
        ];
        sync_state.record_caught_up_height();
        assert_eq!(sync_state.caught_up_height(), Some(199.into()));

        sync_state.create_scan_range(199.into(), 201.into());
        sync_state.record_caught_up_height();
        assert_eq!(sync_state.caught_up_height(), Some(199.into()));

        sync_state.set_scan_priority(&(200.into()..202.into()), ScanPriority::Scanned);
        sync_state.record_caught_up_height();
        assert_eq!(sync_state.caught_up_height(), Some(201.into()));
    }

    /// A truncation below the caught up height unsets it, as the wallet no longer holds the block it caught up to.
    /// A truncation at or above the caught up height leaves it where it is.
    #[test]
    fn clear_caught_up_height_above() {
        let mut sync_state = SyncState::new();
        sync_state.caught_up_height = Some(100.into());

        sync_state.clear_caught_up_height_above(110.into());
        assert_eq!(sync_state.caught_up_height(), Some(100.into()));

        sync_state.clear_caught_up_height_above(100.into());
        assert_eq!(sync_state.caught_up_height(), Some(100.into()));

        sync_state.clear_caught_up_height_above(90.into());
        assert_eq!(sync_state.caught_up_height(), None);
    }

    /// Reopening splits the range straddling the height and returns every
    /// scanned range above it to `Historic`. History below is left scanned,
    /// since a pool's record below its own first commitment is not in
    /// question, and a range being scanned right now is left alone because
    /// its results are already in flight against the bounds it was
    /// dispatched with.
    #[test]
    fn reopen_scan_ranges_from() {
        let mut sync_state = SyncState::new();
        sync_state.scan_ranges = vec![
            ScanRange::from_parts(1.into()..100.into(), ScanPriority::Scanned),
            ScanRange::from_parts(100.into()..200.into(), ScanPriority::Scanned),
            ScanRange::from_parts(200.into()..300.into(), ScanPriority::ScannedWithoutMapping),
            ScanRange::from_parts(300.into()..400.into(), ScanPriority::Scanning),
        ];

        sync_state.reopen_scan_ranges_inner(150.into());

        assert_eq!(
            sync_state.scan_ranges,
            vec![
                ScanRange::from_parts(1.into()..100.into(), ScanPriority::Scanned),
                ScanRange::from_parts(100.into()..150.into(), ScanPriority::Scanned),
                ScanRange::from_parts(150.into()..200.into(), ScanPriority::Historic),
                ScanRange::from_parts(200.into()..300.into(), ScanPriority::Historic),
                ScanRange::from_parts(300.into()..400.into(), ScanPriority::Scanning),
            ]
        );
    }

    /// A `ScannedWithoutMapping` range is not selected while a lower range is still scanning, as its re-fetched
    /// nullifiers would be discarded. It is selected once it is the first unscanned range.
    #[test]
    fn scanned_without_mapping_range_waits_for_lower_ranges() {
        let mut sync_state = SyncState::new();
        sync_state.scan_ranges = vec![
            ScanRange::from_parts(1.into()..21.into(), ScanPriority::Scanned),
            ScanRange::from_parts(21.into()..41.into(), ScanPriority::Scanning),
            ScanRange::from_parts(41.into()..46.into(), ScanPriority::ScannedWithoutMapping),
        ];
        assert_eq!(sync_state.select_scan_range(&BASE_NETWORK, true), None);

        sync_state.scan_ranges[1] =
            ScanRange::from_parts(21.into()..41.into(), ScanPriority::Scanned);
        assert_eq!(
            sync_state.select_scan_range(&BASE_NETWORK, true),
            Some(ScanRange::from_parts(
                41.into()..46.into(),
                ScanPriority::ScannedWithoutMapping
            ))
        );
        assert_eq!(
            sync_state.scan_ranges[2].priority(),
            ScanPriority::RefetchingNullifiers
        );
    }

    /// One pure split over the wallet's scan ranges serves the stale reset and the priority punch alike.
    mod split_out_overlapping {
        use super::*;

        fn blocks(start: u32, end: u32) -> Range<BlockHeight> {
            BlockHeight::from_u32(start)..BlockHeight::from_u32(end)
        }

        #[test]
        fn splits_every_range_of_the_given_priority_that_overlaps_and_passes_the_rest_through() {
            let ranges = vec![
                ScanRange::from_parts(blocks(1, 21), ScanPriority::Scanned),
                ScanRange::from_parts(blocks(21, 31), ScanPriority::Scanning),
                ScanRange::from_parts(blocks(31, 41), ScanPriority::Scanning),
                ScanRange::from_parts(blocks(41, 51), ScanPriority::Historic),
            ];

            assert_eq!(
                split_out_overlapping(
                    ranges,
                    &blocks(28, 45),
                    ScanPriority::Scanning,
                    ScanPriority::ChainTip,
                ),
                vec![
                    ScanRange::from_parts(blocks(1, 21), ScanPriority::Scanned),
                    ScanRange::from_parts(blocks(21, 28), ScanPriority::Scanning),
                    ScanRange::from_parts(blocks(28, 31), ScanPriority::ChainTip),
                    ScanRange::from_parts(blocks(31, 41), ScanPriority::ChainTip),
                    ScanRange::from_parts(blocks(41, 51), ScanPriority::Historic),
                ],
            );
        }
    }
}
