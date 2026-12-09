//! Per-phase sync time, one `SYNC_PHASES` info line per session (same keys as `pepper-sync-v2`)
//!
//! - process-wide sums, reset at session start (concurrent sessions in one process share them)
//! - worker phases overlap, so sums can exceed wall time

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const SYNC_PHASES_MARKER: &str = "SYNC_PHASES";
const CLIENT_LABEL: &str = "v1";
const PHASE_COUNT: usize = 5;

static PHASE_NANOS: [AtomicU64; PHASE_COUNT] = [const { AtomicU64::new(0) }; PHASE_COUNT];

/// - `FetchWait`: loader idle on the compact block stream
/// - `WalletUpdate`: scan result processing, shard tree insertion excluded at log time
#[derive(Debug, Clone, Copy)]
pub(crate) enum Phase {
    FetchWait,
    TrialDecryption,
    TreeBuild,
    ShardTreeInsert,
    WalletUpdate,
}

impl Phase {
    pub(crate) fn start(self) -> PhaseTimer {
        PhaseTimer {
            phase: self,
            started: Instant::now(),
        }
    }

    fn total(self) -> Duration {
        Duration::from_nanos(PHASE_NANOS[self as usize].load(Ordering::Relaxed))
    }
}

/// - adds its elapsed time to its phase on drop
pub(crate) struct PhaseTimer {
    phase: Phase,
    started: Instant,
}

impl Drop for PhaseTimer {
    fn drop(&mut self) {
        let nanos = u64::try_from(self.started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        PHASE_NANOS[self.phase as usize].fetch_add(nanos, Ordering::Relaxed);
    }
}

pub(crate) fn reset() {
    PHASE_NANOS
        .iter()
        .for_each(|nanos| nanos.store(0, Ordering::Relaxed));
}

/// - one `info` log line
pub(crate) fn log() {
    tracing::info!(
        "{SYNC_PHASES_MARKER} client={CLIENT_LABEL} fetch_wait_ms={} trial_decryption_ms={} tree_build_ms={} shard_tree_insert_ms={} wallet_update_ms={}",
        Phase::FetchWait.total().as_millis(),
        Phase::TrialDecryption.total().as_millis(),
        Phase::TreeBuild.total().as_millis(),
        Phase::ShardTreeInsert.total().as_millis(),
        Phase::WalletUpdate
            .total()
            .saturating_sub(Phase::ShardTreeInsert.total())
            .as_millis(),
    );
}
