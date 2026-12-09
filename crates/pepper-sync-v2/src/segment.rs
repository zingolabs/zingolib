//! Segments (ZIP: 1024 blocks) and the deep-block scan range

use std::ops::Range;

use zcash_protocol::consensus::BlockHeight;

use crate::{error::SyncError, proto::CompactBlock};

pub(crate) const SEGMENT_LENGTH: u64 = 1024;
/// Blocks below the tip a segment's last block needs to be deep
pub(crate) const RECENT_DEPTH: u64 = 100;
/// Outputs a batch closes at (overshoot <= one block; bounds scan memory on any chain)
pub(crate) const BATCH_MAX_OUTPUTS: usize = 1 << 16;

/// Server-reported tip: every block scanned below it then fits [`scanned_height`]
pub(crate) fn checked_tip(height: u64) -> Result<u64, SyncError> {
    match u32::try_from(height) {
        Ok(_) => Ok(height),
        Err(_) => Err(SyncError::HeightOutOfRange { height }),
    }
}

/// Height of a scanned or stored block (at most a [`checked_tip`], or checked when the store was read)
pub(crate) fn scanned_height(height: u64) -> BlockHeight {
    BlockHeight::from(u32::try_from(height).expect("scanned heights are checked where they enter"))
}

pub(crate) fn segment_start(height: u64) -> u64 {
    height / SEGMENT_LENGTH * SEGMENT_LENGTH
}

/// Deep segments from the segment holding `max(birthday, sapling_activation)` (end exclusive)
///
/// - segment deep ⇔ `tip − last block >= RECENT_DEPTH`
pub(crate) fn deep_scan_range(
    birthday: u64,
    sapling_activation: u64,
    tip: u64,
) -> Option<Range<u64>> {
    let start = segment_start(birthday.max(sapling_activation));
    let end = segment_start((tip + 1).saturating_sub(RECENT_DEPTH));
    (start < end).then_some(start..end)
}

fn output_count(block: &CompactBlock) -> usize {
    block
        .vtx
        .iter()
        .map(|tx| tx.outputs.len() + tx.actions.len() + tx.ironwood_actions.len())
        .sum()
}

/// Groups a block stream into batches of whole blocks, closed at `max_outputs`
///
/// - batch bounds independent of segments (requests stay segment-aligned: [`Self::reopen_height`])
/// - heights consecutive, `prev_hash` chained across batches and stream reopenings
pub(crate) struct Batcher {
    max_outputs: usize,
    next_height: u64,
    last_hash: Option<Vec<u8>>,
    pending: Vec<CompactBlock>,
    pending_outputs: usize,
}

impl Batcher {
    /// `start` on a segment boundary, `prev_hash` = hash the first block chains to (`None`: unchecked)
    pub(crate) fn new(start: u64, max_outputs: usize, prev_hash: Option<Vec<u8>>) -> Self {
        Self {
            max_outputs,
            next_height: start,
            last_hash: prev_hash,
            pending: Vec::new(),
            pending_outputs: 0,
        }
    }

    pub(crate) fn next_height(&self) -> u64 {
        self.next_height
    }

    /// Segment-aligned start for a stream reopened after a failure (blocks below `next_height` replayed)
    pub(crate) fn reopen_height(&self) -> u64 {
        segment_start(self.next_height)
    }

    /// Full batch once its outputs reach `max_outputs`
    ///
    /// - block in `reopen_height()..next_height` = replay of a reopened stream: dropped (successor's
    ///   `prev_hash` check catches a changed chain)
    pub(crate) fn push(
        &mut self,
        block: CompactBlock,
    ) -> Result<Option<Vec<CompactBlock>>, SyncError> {
        if (self.reopen_height()..self.next_height).contains(&block.height) {
            return Ok(None);
        }
        let chained = self
            .last_hash
            .as_ref()
            .is_none_or(|last_hash| *last_hash == block.prev_hash);
        if block.height != self.next_height || !chained {
            return Err(SyncError::Discontinuity {
                height: block.height,
                expected: self.next_height,
            });
        }
        self.next_height += 1;
        self.last_hash = Some(block.hash.clone());
        self.pending_outputs += output_count(&block);
        self.pending.push(block);
        Ok((self.pending_outputs >= self.max_outputs).then(|| self.take()))
    }

    /// Remaining blocks at the end of the scan range
    pub(crate) fn finish(&mut self) -> Option<Vec<CompactBlock>> {
        (!self.pending.is_empty()).then(|| self.take())
    }

    fn take(&mut self) -> Vec<CompactBlock> {
        self.pending_outputs = 0;
        std::mem::take(&mut self.pending)
    }
}

#[cfg(test)]
mod tests;
