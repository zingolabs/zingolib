use std::ops::AddAssign;
use std::time::Duration;

/// Log line prefix read by `sync-bench` / `sync-ab` (pepper-sync's keys plus the v2-only phases)
pub const SYNC_PHASES_MARKER: &str = "SYNC_PHASES";
const CLIENT_LABEL: &str = "v2";

/// Per-phase sync time
///
/// - `fetch_wait`: scanner idle on the block stream; `retrieval`: scanner held by `GetBlock` batches (delays included)
/// - `tip`: whole `StreamTip` phase (its per-block scan time also lands in the scan phases)
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PhaseTimings {
    pub fetch_wait: Duration,
    pub trial_decryption: Duration,
    pub transparent_filter: Duration,
    pub tree_build: Duration,
    pub shard_tree_insert: Duration,
    pub wallet_update: Duration,
    pub retrieval: Duration,
    pub tip: Duration,
}

impl AddAssign for PhaseTimings {
    fn add_assign(&mut self, other: Self) {
        self.fetch_wait += other.fetch_wait;
        self.trial_decryption += other.trial_decryption;
        self.transparent_filter += other.transparent_filter;
        self.tree_build += other.tree_build;
        self.shard_tree_insert += other.shard_tree_insert;
        self.wallet_update += other.wallet_update;
        self.retrieval += other.retrieval;
        self.tip += other.tip;
    }
}

impl PhaseTimings {
    /// - one `info` log line
    pub fn log(&self) {
        tracing::info!(
            "{SYNC_PHASES_MARKER} client={CLIENT_LABEL} fetch_wait_ms={} trial_decryption_ms={} tree_build_ms={} shard_tree_insert_ms={} wallet_update_ms={} transparent_filter_ms={} retrieval_ms={} tip_ms={}",
            self.fetch_wait.as_millis(),
            self.trial_decryption.as_millis(),
            self.tree_build.as_millis(),
            self.shard_tree_insert.as_millis(),
            self.wallet_update.as_millis(),
            self.transparent_filter.as_millis(),
            self.retrieval.as_millis(),
            self.tip.as_millis(),
        );
    }
}
