//! The temporal parameters of every crate that can see this one, in one
//! place.
//!
//! Every timeout, cadence, pause, and window that tunes a mechanism in a
//! crate depending on `zl-netutils` lives here, so a retune moves one
//! number per physical fact and a reader surveys every knob on one page
//! (issue #2565). Each constant documents the physical quantity it names;
//! two call sites share a constant only when they bound the *same*
//! quantity, never because their numbers coincide — the census behind this
//! module adjudicated every coincidence. Values that exist only for tests
//! live in the `test` submodule, which `cfg(test)` exposes to this crate's
//! own tests and the `experimental-testutils` feature exposes to downstream
//! test code.
//!
//! The one production exception: `zingolib::price::REQUEST_TIMEOUT` (20 s) and
//! `zingolib::price::CONNECT_TIMEOUT` (10 s) stay in the `price` module of
//! `zingolib`, role-tuned to a decorative datum under the mobile UI's
//! 25-second watchdog.
#![forbid(unsafe_code)]

use std::time::Duration;

// ---------------------------------------------------------------------------
// The in-process Nym client (`nym::NymClient`, one exit per stream)
// ---------------------------------------------------------------------------

/// One start of the Nym client (directory + gateway connection); past it = a failed start
///
/// - cold start 5–7 s on mainnet (2026-12-16), directory up to [`DISCOVERY_TIMEOUT`] on top
pub const MIXNET_START_ATTEMPT: Duration = Duration::from_secs(60);

/// Pause before a Nym client restart: doubled per consecutive failure, from `MIN` up to `MAX`
pub const MIXNET_RESTART_BACKOFF_MIN: Duration = Duration::from_secs(1);
pub const MIXNET_RESTART_BACKOFF_MAX: Duration = Duration::from_secs(30);

/// `Ready` held this long clears the failure count (a client that flaps keeps its backoff)
pub const MIXNET_STABLE_AFTER: Duration = Duration::from_secs(60);

/// Self-ping cadence of a running Nym client (a miss is retried at once)
pub const MIXNET_PING_INTERVAL: Duration = Duration::from_secs(30);

/// Self-ping round trip (3 mix hops + our gateway); past it = one miss
///
/// - healthy fetch through an exit and back: median 2.4 s on mainnet (2026-12-17)
pub const MIXNET_PING_DEADLINE: Duration = Duration::from_secs(10);

/// Consecutive missed self-pings that restart the Nym client
pub const MIXNET_PING_MISSES: u32 = 2;

/// Gateway socket's `TCP_USER_TIMEOUT`: unacknowledged this long = the kernel drops the connection
///
/// - cover traffic never stops, so a half-open socket always holds unacknowledged bytes
/// - without it: 948 s until the kernel gave up after a NAT rebind (2026-12-17)
pub const MIXNET_GATEWAY_UNACKED: Duration = Duration::from_secs(20);

/// One Nym client's teardown; past it the client is abandoned (logged)
pub const MIXNET_TEARDOWN: Duration = Duration::from_secs(10);

/// One nym-api directory query: topology, node descriptions (unbounded otherwise)
pub const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(15);

/// Stream's first write → exit's first reply; past it the stream moves to the next exit
///
/// - healthy 1.1–2.5 s on mainnet (2026-11-24 scout)
pub const EXIT_FIRST_REPLY_DEADLINE: Duration = Duration::from_secs(10);

/// Empty `Send` cadence on an open mixnet stream (exits drop a stream silent for 5 min)
pub const MIXNET_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(60);

/// Connect (incl. TLS, HTTP/2) over a routed connector: every exit's first-reply deadline + margin
pub const ROUTED_CONNECT_TIMEOUT: Duration = Duration::from_secs(60);

/// One dial attempt over a routed connector, then a fresh exit
///
/// - an exit that answers and then goes silent mid-handshake has no failover of its own (bytes already exchanged)
/// - = one silent exit's [`EXIT_FIRST_REPLY_DEADLINE`] + a handshake (≤ 9 s of 40 on mainnet, 2026-12-09)
pub const ROUTED_DIAL_ATTEMPT: Duration = Duration::from_secs(20);

/// One unary RPC over a routed connector (mixnet round trip tails ≫ [`UNARY_RPC_TIMEOUT`])
pub const ROUTED_RPC_TIMEOUT: Duration = Duration::from_secs(30);

// ---------------------------------------------------------------------------
// The gRPC data path (sync and send)
// ---------------------------------------------------------------------------

/// Bound on one ordinary unary indexer request: the wallet's default
/// patience for a single gRPC call on the send and query paths.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Bound on establishing a connection to an indexer: TCP, TLS and the HTTP/2
/// handshake together.
///
/// A request's own deadline (`Request::set_timeout`, which tonic enforces on
/// the client) only starts once the channel has a connection to send it on.
/// Without this bound, a channel that has to reconnect over a path that has
/// gone silent — a dropped network, a machine that slept, a NAT that forgot
/// the mapping — waits for that connection forever, and so does every request
/// queued behind it, none of them reaching the point where their deadline
/// would fire. Nothing fails, so nothing reports: a sync in that state stays
/// "running" with no progress and no error until the process is restarted.
pub const INDEXER_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Indexer socket's `TCP_USER_TIMEOUT` (Linux + Android): sent bytes unacknowledged this long = the
/// kernel drops the connection, the channel redials on its next call
///
/// - a call's deadline ends the call, never its connection: without this a half-open one failed
///   every call for 989 s after a NAT rebind (2026-12-17)
/// - no HTTP/2 keepalive ping instead: grpc-go servers (lightwalletd) close a connection pinged
///   more than once per 5 min without server traffic (`too_many_pings`)
pub const INDEXER_TCP_UNACKED: Duration = Duration::from_secs(20);

/// Indexer socket's TCP keepalive: idle `.0` → a probe every `.1`, dead after `.2` unanswered
/// (the idle half of [`INDEXER_TCP_UNACKED`], which covers only a socket with bytes in flight)
pub const INDEXER_TCP_KEEPALIVE: (Duration, Duration, u32) =
    (Duration::from_secs(15), Duration::from_secs(5), 3);

/// Bound on waiting for the next message on a gRPC stream, so a stalled
/// server ends the wait as a typed timeout rather than hanging the consumer.
/// Shared by pepper-sync's client and scanner, which formerly each carried
/// their own identical copy (issue #2565).
pub const STREAM_MSG_TIMEOUT: Duration = Duration::from_secs(15);

/// Bound on one light unary RPC issued by pepper-sync's fetcher.
pub const UNARY_RPC_TIMEOUT: Duration = Duration::from_secs(10);

/// Bound on one finite server stream issued by pepper-sync's fetcher (a
/// block range, the subtree roots, a transparent address's transactions),
/// from the request leaving to the last message arriving. A stall between
/// messages is caught sooner by [`STREAM_MSG_TIMEOUT`], so this only has to
/// outlast a legitimately long download. The mempool stream is a
/// subscription and carries no such bound.
pub const FINITE_STREAM_TIMEOUT: Duration = Duration::from_secs(120);

/// How long pepper-sync's scanner waits for its workers to wind down before
/// abandoning a clean shutdown.
pub const SCANNER_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

/// The mempool drain's worst-case wait: the pre-c90f8d309 unconditional
/// sleep, demoted to a ceiling so a stream that never connects cannot hold
/// the session open.
pub const MEMPOOL_DRAIN_CEILING: Duration = Duration::from_millis(1500);

/// One settle window after the mempool subscription, inside
/// [`MEMPOOL_DRAIN_CEILING`]. Sized to one indexer mempool poll (zaino's
/// default poll interval is 500 ms) plus margin for delivery, so a
/// transaction accepted by the validator just before the session ends is
/// still streamed to the wallet.
pub const MEMPOOL_DRAIN_SETTLE: Duration = Duration::from_millis(750);

/// Bound on waiting for the sync engine to acknowledge a start request.
pub const SYNC_START_TIMEOUT: Duration = Duration::from_secs(3);

// ---------------------------------------------------------------------------
// The send pipeline and its narration
// ---------------------------------------------------------------------------

/// The interval between transmit retries and queued-verdict probes.
pub const TRANSMIT_RETRY_INTERVAL: Duration = Duration::from_secs(1);

/// Bound on one migration-part submission through the tunnel. More
/// patient than [`DEFAULT_REQUEST_TIMEOUT`] because a part transmission
/// tolerates latency better than an interactive send.
pub const MIGRATION_SUBMIT_TIMEOUT: Duration = Duration::from_secs(30);

/// How long to wait between sync polls while a note-splitting migration
/// round confirms.
pub const CONFIRMATION_POLL_INTERVAL: Duration = Duration::from_secs(5);

/// Every dispatched CLI command narrates its latest progress line at this
/// interval while it runs, so no command is silent past one interval and a
/// command that completes before the first tick stays silent.
pub const PROGRESS_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);

// ---------------------------------------------------------------------------
// Diagnostics and server selection
// ---------------------------------------------------------------------------

/// ```
/// // One Nym network epoch: the hourly topology rotation after which an
/// // observation about an Exit Node describes a network that no longer
/// // exists.
/// use zl_netutils::time::NYM_EPOCH;
/// assert_eq!(NYM_EPOCH, std::time::Duration::from_secs(60 * 60));
/// ```
// TODO: implement sensitivity to, and policy around, real Nym epoch
// boundaries: the live epoch's bounds are queryable from the same API the
// exit discovery uses, and this constant approximates the rotation cadence
// as a sliding window.
pub const NYM_EPOCH: Duration = Duration::from_secs(60 * 60);

/// Temporal parameters owned by tests. Gated so production code cannot
/// reference it: this crate's own unit tests see it via `cfg(test)`, and
/// downstream crates' test code opts in through the `experimental-testutils`
/// feature (declared in their dev-dependencies, so the gate never leaks into
/// a production build).
#[cfg(any(test, feature = "experimental-testutils"))]
pub mod test {
    use std::time::Duration;

    /// Bound for the TLS-handshake tests' requests against their local
    /// listener.
    pub const LOCAL_TLS_TEST_BOUND: Duration = Duration::from_secs(10);

    /// Deadline for a log line to reach the log file on disk.
    pub const LOG_FLUSH_DEADLINE: Duration = Duration::from_secs(15);

    /// Poll cadence while an integration test waits for chain state to
    /// settle.
    pub const SETTLE_POLL_INTERVAL: Duration = Duration::from_secs(5);

    /// Bound on the indexer ingesting a submitted transaction into its
    /// mempool view.
    pub const MEMPOOL_INGEST_BOUND: Duration = Duration::from_secs(10);

    /// Bound on one mempool stream request while polling for a transaction.
    pub const MEMPOOL_STREAM_BOUND: Duration = Duration::from_secs(5);

    /// The simulated duration of a transmission in the CLI heartbeat tests.
    pub const SIMULATED_TRANSMIT: Duration = Duration::from_secs(5);
}
