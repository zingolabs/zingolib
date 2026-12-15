//! `GetBlock` retrieval of compact-scanned blocks (ZIP "Retrieval", "Client operation")
//!
//! - window = 16 aligned segments; batches of exactly 4 requests by height, decoys drawn ∝ the window's items
//! - each request: own delay uniform in `[0, max_delay]`, own route ([`BlockTransport`])
//! - block of another hash than the scanned one = discarded, requested again once the scanned chain is confirmed
//! - windows and their retrieved blocks retained until every earlier one is quiescent (late outpoints re-match)

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::Duration;

use rand::{RngExt as _, rngs::StdRng, seq::SliceRandom as _};
use tokio::task::JoinSet;

use crate::{
    client::{BlockTransport, MAX_ATTEMPTS, RETRY_PAUSE, permanent},
    error::SyncError,
    filter::{
        FilterMatch, TransparentQuery, block_items, encode_filter, filter_item_count, match_filter,
    },
    proto::{Block, CompactBlock},
    segment::SEGMENT_LENGTH,
};

pub(crate) const WINDOW_SEGMENTS: u64 = 16;
pub(crate) const WINDOW_LENGTH: u64 = WINDOW_SEGMENTS * SEGMENT_LENGTH;
pub(crate) const BATCH_REQUESTS: usize = 4;

pub(crate) fn window_of(height: u64) -> u64 {
    height / WINDOW_LENGTH
}

/// Compact-scanned block as retrieval sees it
#[derive(Debug, Clone)]
pub(crate) struct WindowBlock {
    pub(crate) height: u64,
    pub(crate) hash: Vec<u8>,
    pub(crate) filter: Vec<u8>,
    /// Decoy items: outputs, actions, nullifiers and transparent filter items
    pub(crate) weight: u64,
}

impl WindowBlock {
    pub(crate) fn of(block: &CompactBlock) -> Self {
        let shielded = block
            .vtx
            .iter()
            .map(|tx| {
                // outputs and nullifiers: an action is both
                tx.outputs.len()
                    + tx.spends.len()
                    + 2 * (tx.actions.len() + tx.ironwood_actions.len())
            })
            .sum::<usize>() as u64;
        Self {
            height: block.height,
            hash: block.hash.clone(),
            filter: block.transparent_filter.clone(),
            weight: shielded + filter_item_count(&block.transparent_filter),
        }
    }
}

/// One sent batch (test and telemetry view)
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BatchRecord {
    pub(crate) window: u64,
    pub(crate) heights: Vec<u64>,
    pub(crate) real: usize,
}

struct Window {
    index: u64,
    blocks: Vec<WindowBlock>,
    /// Inclusive running weight per block
    cumulative: Vec<u64>,
    closed: bool,
    pending: BTreeSet<u64>,
    requested: BTreeSet<u64>,
    filter_hits: BTreeSet<u64>,
    processed: BTreeSet<u64>,
    discarded: BTreeSet<u64>,
    retried: BTreeSet<u64>,
    in_flight: usize,
    batches_sent: usize,
    /// Real blocks retrieved so far
    held: BTreeMap<u64, Block>,
}

impl Window {
    fn new(index: u64) -> Self {
        Self {
            index,
            blocks: Vec::new(),
            cumulative: Vec::new(),
            closed: false,
            pending: BTreeSet::new(),
            requested: BTreeSet::new(),
            filter_hits: BTreeSet::new(),
            processed: BTreeSet::new(),
            discarded: BTreeSet::new(),
            retried: BTreeSet::new(),
            in_flight: 0,
            batches_sent: 0,
            held: BTreeMap::new(),
        }
    }

    fn block(&self, height: u64) -> Option<&WindowBlock> {
        self.blocks
            .binary_search_by_key(&height, |block| block.height)
            .ok()
            .map(|at| &self.blocks[at])
    }

    fn quiescent(&self) -> bool {
        self.closed && self.in_flight == 0 && self.pending.is_empty() && self.discarded.is_empty()
    }

    fn needs_batch(&self) -> bool {
        self.closed && (self.batches_sent == 0 || !self.pending.is_empty())
    }
}

/// Block of an item drawn uniformly from the window's items (uniform block when it holds none)
fn draw_decoy(blocks: &[WindowBlock], cumulative: &[u64], rng: &mut StdRng) -> u64 {
    match cumulative.last() {
        Some(&total) if total > 0 => {
            let item = rng.random_range(0..total);
            blocks[cumulative.partition_point(|&running| running <= item)].height
        }
        _ => blocks[rng.random_range(0..blocks.len())].height,
    }
}

type BatchResult = (u64, Vec<(u64, Result<Block, tonic::Status>)>);

/// One request after its own `delay`, sent again (own route each time) while the failure may pass
async fn get_block<T: BlockTransport>(
    transport: T,
    height: u64,
    delay: Duration,
) -> (u64, Result<Block, tonic::Status>) {
    tokio::time::sleep(delay).await;
    let mut attempts = 1;
    loop {
        match transport.get_block(height).await {
            Err(status) if attempts < MAX_ATTEMPTS && !permanent(status.code()) => {
                tracing::warn!(
                    "lcp v2 retrieval of block {height} failed, sending again: {status}"
                );
                attempts += 1;
                tokio::time::sleep(RETRY_PAUSE).await;
            }
            answer => return (height, answer),
        }
    }
}

/// Filter hits of a re-match: every hit height, and the hit blocks already held
#[derive(Debug, Default)]
pub(crate) struct Rematch {
    pub(crate) hits: Vec<u64>,
    pub(crate) held: Vec<Block>,
}

fn reproduces_filter(block: &Block, filter: &[u8]) -> bool {
    encode_filter(&block.hash, &block_items(block)).as_deref() == Some(filter)
}

/// Blocks retrieved for real requests, checked against the scanned block and its filter
pub(crate) struct Retriever<T> {
    transport: T,
    max_delay: Duration,
    rng: StdRng,
    /// Quiescent windows kept (blocks scanned later may still request or re-match their blocks)
    keep: bool,
    windows: VecDeque<Window>,
    tasks: JoinSet<BatchResult>,
    pub(crate) batches: Vec<BatchRecord>,
}

impl<T: BlockTransport> Retriever<T> {
    pub(crate) fn new(transport: T, max_delay: Duration, rng: StdRng, keep: bool) -> Self {
        Self {
            transport,
            max_delay,
            rng,
            keep,
            windows: VecDeque::new(),
            tasks: JoinSet::new(),
            batches: Vec::new(),
        }
    }

    fn window_mut(&mut self, index: u64) -> Option<&mut Window> {
        self.windows.iter_mut().find(|window| window.index == index)
    }

    /// Scanned blocks in height order; a block of a later window closes the earlier ones
    pub(crate) fn record(&mut self, blocks: impl IntoIterator<Item = WindowBlock>) {
        for block in blocks {
            let index = window_of(block.height);
            if self
                .windows
                .back()
                .is_none_or(|window| window.index != index)
            {
                for window in &mut self.windows {
                    window.closed = true;
                }
                self.windows.push_back(Window::new(index));
            }
            let window = self.windows.back_mut().expect("pushed above");
            let running = window.cumulative.last().copied().unwrap_or(0) + block.weight;
            window.cumulative.push(running);
            window.blocks.push(block);
        }
        self.launch_ready();
    }

    /// Requests again every discarded block below `below` (second other hash → `RetrievedBlockMismatch`)
    ///
    /// - callers: once the session's server has shown the scanned blocks below `below` on its best chain
    pub(crate) fn retry_discarded(&mut self, below: u64) {
        for window in &mut self.windows {
            let retry = window.discarded.range(..below).copied().collect::<Vec<_>>();
            for height in retry {
                window.discarded.remove(&height);
                window.retried.insert(height);
                window.pending.insert(height);
            }
        }
        self.launch_ready();
    }

    /// Real request for a recorded block (`filter_hit`: matched the transparent query, checked on arrival)
    ///
    /// - `false`: block not recorded here
    pub(crate) fn request(&mut self, height: u64, filter_hit: bool) -> bool {
        let Some(window) = self
            .window_mut(window_of(height))
            .filter(|window| window.block(height).is_some())
        else {
            return false;
        };
        if filter_hit {
            window.filter_hits.insert(height);
        }
        if !window.requested.contains(&height) {
            window.pending.insert(height);
        }
        self.launch_ready();
        true
    }

    /// Re-matches retained blocks above `above` against outpoints found late
    ///
    /// - hit not held yet → real request; hit already held → returned after its filter check
    pub(crate) fn rematch(
        &mut self,
        above: u64,
        added: &TransparentQuery,
    ) -> Result<Rematch, SyncError> {
        let mut hits = Vec::new();
        if added.is_empty() {
            return Ok(Rematch::default());
        }
        for window in &mut self.windows {
            for block in window.blocks.iter().filter(|block| block.height > above) {
                match match_filter(&block.hash, &block.filter, added.items()) {
                    Some(FilterMatch::Hit) => hits.push(block.height),
                    Some(FilterMatch::Miss | FilterMatch::Absent) => {}
                    None => {
                        return Err(SyncError::InvalidTransparentFilter {
                            height: block.height,
                        });
                    }
                }
            }
        }
        let mut held = Vec::new();
        for &height in &hits {
            let Some(window) = self.window_mut(window_of(height)) else {
                continue;
            };
            window.filter_hits.insert(height);
            match window.held.get(&height) {
                Some(block) => {
                    let scanned = window.block(height).expect("hits are recorded blocks");
                    if !reproduces_filter(block, &scanned.filter) {
                        return Err(SyncError::FilterMismatch { height });
                    }
                    held.push(block.clone());
                }
                None => {
                    window.pending.insert(height);
                }
            }
        }
        self.launch_ready();
        Ok(Rematch { hits, held })
    }

    /// `true` when every retained window with blocks below `height` is closed, answered and owes nothing
    pub(crate) fn quiescent_below(&self, height: u64) -> bool {
        self.windows
            .iter()
            .filter(|window| window.index * WINDOW_LENGTH < height)
            .all(Window::quiescent)
    }

    /// Forgets every window (tip range rescanned)
    ///
    /// Aborts and drains any task still in flight first, discarding its result: a stale
    /// completion must never surface through `next()`/`try_next()` against a window built
    /// after this call (it may share the same window index), and must never decrement a
    /// fresh window's `in_flight` that it was never counted against.
    pub(crate) async fn reset(&mut self) {
        self.tasks.abort_all();
        while self.tasks.join_next().await.is_some() {}
        self.windows.clear();
    }

    /// End of the scanned range: every window closes and gets its batches
    pub(crate) fn close_all(&mut self) {
        for window in &mut self.windows {
            window.closed = true;
        }
        self.launch_ready();
    }

    pub(crate) fn retained(&self) -> usize {
        self.windows.len()
    }

    pub(crate) fn is_idle(&self) -> bool {
        self.tasks.is_empty() && self.windows.iter().all(Window::quiescent)
    }

    fn launch_ready(&mut self) {
        let ready = self
            .windows
            .iter()
            .filter(|window| window.needs_batch())
            .map(|window| window.index)
            .collect::<Vec<_>>();
        for index in ready {
            self.launch(index);
        }
    }

    /// Drops the leading quiescent windows (the last one stays)
    ///
    /// - callers: after every returned block is applied and re-matched (its coin may be spent in a later window)
    pub(crate) fn release(&mut self) {
        while !self.keep
            && self.windows.front().is_some_and(Window::quiescent)
            && self.windows.len() > 1
        {
            self.windows.pop_front();
        }
    }

    /// Every pending real request in batches of exactly [`BATCH_REQUESTS`], decoys filling each
    fn launch(&mut self, index: u64) {
        let Some(at) = self.windows.iter().position(|window| window.index == index) else {
            return;
        };
        let window = &mut self.windows[at];
        let reals = std::mem::take(&mut window.pending)
            .into_iter()
            .collect::<Vec<_>>();
        window.requested.extend(reals.iter().copied());
        let mut chunks = reals
            .chunks(BATCH_REQUESTS)
            .map(<[u64]>::to_vec)
            .collect::<Vec<_>>();
        if chunks.is_empty() {
            chunks.push(Vec::new());
        }
        let mut batches = Vec::new();
        for chunk in chunks {
            let real = chunk.len();
            let mut heights = chunk;
            while heights.len() < BATCH_REQUESTS {
                heights.push(draw_decoy(
                    &window.blocks,
                    &window.cumulative,
                    &mut self.rng,
                ));
            }
            heights.shuffle(&mut self.rng);
            let requests = heights
                .iter()
                .map(|&height| {
                    let delay_ms = self.rng.random_range(
                        0..=u64::try_from(self.max_delay.as_millis()).unwrap_or(u64::MAX),
                    );
                    (height, Duration::from_millis(delay_ms))
                })
                .collect::<Vec<_>>();
            batches.push((
                BatchRecord {
                    window: index,
                    heights,
                    real,
                },
                requests,
            ));
        }
        window.batches_sent += batches.len();
        window.in_flight += batches.len();
        for (record, requests) in batches {
            self.batches.push(record);
            let requests = requests
                .into_iter()
                .map(|(height, delay)| get_block(self.transport.clone(), height, delay));
            let requests = futures::future::join_all(requests);
            self.tasks.spawn(async move { (index, requests.await) });
        }
    }

    /// Next finished batch's real blocks (`None` once nothing is in flight)
    pub(crate) async fn next(&mut self) -> Option<Result<Vec<Block>, SyncError>> {
        let joined = self.tasks.join_next().await?;
        Some(self.finish(joined))
    }

    /// Finished batch's real blocks without waiting
    pub(crate) fn try_next(&mut self) -> Option<Result<Vec<Block>, SyncError>> {
        let joined = self.tasks.try_join_next()?;
        Some(self.finish(joined))
    }

    fn finish(
        &mut self,
        joined: Result<BatchResult, tokio::task::JoinError>,
    ) -> Result<Vec<Block>, SyncError> {
        let (index, results) = joined.map_err(|error| SyncError::FetchTask(error.to_string()))?;
        let window = self
            .window_mut(index)
            .expect("windows with batches in flight are retained");
        window.in_flight -= 1;
        let mut real = Vec::new();
        for (height, result) in results {
            let is_real = window.requested.contains(&height) && !window.processed.contains(&height);
            if !is_real {
                continue;
            }
            let block = result.map_err(|status| SyncError::Retrieval { height, status })?;
            let scanned = window.block(height).expect("requested blocks are recorded");
            // ZIP "Retrieval": another hash = chain reorganized, block discarded
            if block.height != height || block.hash != scanned.hash {
                if window.retried.contains(&height) {
                    return Err(SyncError::RetrievedBlockMismatch { height });
                }
                window.requested.remove(&height);
                window.discarded.insert(height);
                continue;
            }
            if window.filter_hits.contains(&height) && !reproduces_filter(&block, &scanned.filter) {
                return Err(SyncError::FilterMismatch { height });
            }
            window.processed.insert(height);
            window.held.insert(height, block.clone());
            real.push(block);
        }
        self.launch_ready();
        Ok(real)
    }
}

#[cfg(test)]
mod tests;
