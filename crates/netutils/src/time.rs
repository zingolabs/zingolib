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
//! own tests and the `experimental` feature exposes to downstream
//! test code.
//!
//! Exception: HTTPS `get`/`post` (and the price race) take the top-level caller's
//! `uplink::HttpLimits`.
#![forbid(unsafe_code)]

use std::time::Duration;

// ---------------------------------------------------------------------------
// The in-process Nym client (`nym::NymClient`, one exit per stream)
// ---------------------------------------------------------------------------

/// One start of the Nym client (directory + gateway connection); past it = a failed start
///
/// - cold start 5–7 s on mainnet (2026-12-16), directory up to [`DISCOVERY_TIMEOUT`] on top
/// - × (1 + starts timed out in a row), up to [`MIXNET_START_STRETCH`] (gateway auth ~58 s in on a
///   2 s, 5% loss link, 2026-12-20)
pub const MIXNET_START_ATTEMPT: Duration = Duration::from_secs(60);

/// Most a start attempt stretches, in [`MIXNET_START_ATTEMPT`]s
pub const MIXNET_START_STRETCH: u32 = 3;

/// Pause before a Nym client restart: doubled per consecutive failure, from `MIN` up to `MAX`
pub const MIXNET_RESTART_BACKOFF_MIN: Duration = Duration::from_secs(1);
pub const MIXNET_RESTART_BACKOFF_MAX: Duration = Duration::from_secs(30);

/// `Ready` held this long clears the failure count (a client that flaps keeps its backoff)
pub const MIXNET_STABLE_AFTER: Duration = Duration::from_secs(60);

/// Self-ping cadence of a running Nym client (proof the mixnet round trip is alive)
pub const MIXNET_PING_INTERVAL: Duration = Duration::from_secs(30);

/// Mean gap between a rate-hidden client's main stream packets (2.4 kB each), fastest first
///
/// - 20 ms = nym default (≈ 1.1 Mbit/s up), 80 ms ≈ 280 kbit/s, 160 ms ≈ 150 kbit/s
/// - README floor (500 kbit/s, 2 s round trip, 1% loss): requests complete at 160 ms, not at 20 ms
///   (2026-12-23)
pub const MIXNET_SEND_DELAYS: [Duration; 3] = [
    Duration::from_millis(20),
    Duration::from_millis(80),
    Duration::from_millis(160),
];

/// Gateway socket's delivered bytes read this often (every OS but Windows)
pub const MIXNET_DELIVERY_SAMPLE: Duration = Duration::from_secs(1);

/// Under 60% of the stream acknowledged over this = link too slow for the current
/// [`MIXNET_SEND_DELAYS`] step (30 s: jitter and loss at the README floor trip it)
pub const MIXNET_DELIVERY_WINDOW: Duration = Duration::from_secs(60);

/// Tail of [`MIXNET_DELIVERY_WINDOW`] that says what a just-slowed link carries (the window's
/// start may predate the slowdown)
pub const MIXNET_DELIVERY_RECENT: Duration = Duration::from_secs(15);

/// Slowed Nym client restarted one [`MIXNET_SEND_DELAYS`] step faster (while no stream is open)
/// after `MIN`, doubled per slowdown on one network up to `MAX`
pub const MIXNET_FASTER_RETRY_MIN: Duration = Duration::from_secs(10 * 60);
pub const MIXNET_FASTER_RETRY_MAX: Duration = Duration::from_secs(2 * 60 * 60);

/// Nym's wait for a packet's ack, on top of the packet's own mix delays (nym default 1.5 s)
///
/// - default < the README floor's 2 s round trip: every packet sent twice there
pub const MIXNET_ACK_WAIT: Duration = Duration::from_secs(6);

/// Mean gap between the Nym client's loop cover packets (nym default 200 ms)
///
/// - 1/s × ~2.7 kB ≈ 22 kbit/s on top of the main stream
pub const MIXNET_LOOP_COVER_INTERVAL: Duration = Duration::from_secs(1);

/// Self-ping back within it = in time ([`MIXNET_READY_PINGS`] in a row = `Ready`), later = `Stalled`
/// (link below the README's design floor)
///
/// - also the floor of a client's round trip: slower links stretch that (exits, routed dials and
///   RPCs wait as long) to [`MIXNET_PING_DEADLINE_RTTS`] × the median returned ping
/// - healthy fetch through an exit and back: median 2.4 s on mainnet (2026-12-17)
pub const MIXNET_PING_DEADLINE: Duration = Duration::from_secs(10);

/// Ping deadline in median returned pings (late replies count: the median follows a slower link)
pub const MIXNET_PING_DEADLINE_RTTS: u32 = 4;

/// Self-ping not back after this = one miss; also the round trip's cap
///
/// - 2 s each way: pings dropped at the 10 s floor restarted ready clients, start after start
///   (2026-12-18)
pub const MIXNET_PING_LOST: Duration = Duration::from_secs(30);

/// Consecutive missed self-pings that restart the Nym client (= how a dead gateway socket is found)
pub const MIXNET_PING_MISSES: u32 = 2;

/// Consecutive in-time self-pings that make a client `Ready` (the second sent at once)
pub const MIXNET_READY_PINGS: u32 = 2;

/// One Nym client's teardown; past it the client is abandoned (logged)
pub const MIXNET_TEARDOWN: Duration = Duration::from_secs(10);

/// One nym-api directory query: topology, node descriptions (unbounded otherwise)
pub const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(15);

/// Empty `Send` cadence on an open mixnet stream (exits drop a stream silent for 5 min)
pub const MIXNET_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(60);

/// Replies held behind a missing one this long = stream failed (an exit resends a lost reply at
/// most 10 times, ≈ 1.6 s apart)
pub const MIXNET_REPLY_GAP: Duration = Duration::from_secs(30);

/// Exit that has replied, then sends nothing this long = stream failed (exits send an empty reply
/// every 60 s on an idle stream: two missed + margin)
pub const MIXNET_EXIT_SILENCE: Duration = Duration::from_secs(150);

/// Routed dial attempt, in client round trips; timed out or failed with no verdict on the server
/// (exit refused, silent, or closed mid-handshake) → next attempt on a fresh exit
///
/// - a silent exit fails its stream after one round trip: this bounds the handshake after it
pub const ROUTED_DIAL_ATTEMPT_DEADLINES: u32 = 2;

/// Routed connect (incl. TLS, HTTP/2), all attempts, in client round trips
pub const ROUTED_CONNECT_DEADLINES: u32 = 6;

/// Least deadline of one routed RPC, in client round trips (a caller's shorter one raised to it)
pub const ROUTED_RPC_DEADLINES: u32 = 3;

/// Connect over a routed connector with no round trip of its own (`indexer_channel_over`)
pub const ROUTED_CONNECT_TIMEOUT: Duration =
    Duration::from_secs(MIXNET_PING_DEADLINE.as_secs() * ROUTED_CONNECT_DEADLINES as u64);

/// One dial attempt of [`ROUTED_CONNECT_TIMEOUT`]
pub const ROUTED_DIAL_ATTEMPT: Duration =
    Duration::from_secs(MIXNET_PING_DEADLINE.as_secs() * ROUTED_DIAL_ATTEMPT_DEADLINES as u64);

/// One unary RPC over a routed connector with no round trip of its own (mixnet round trip tails ≫
/// [`UNARY_RPC_TIMEOUT`])
pub const ROUTED_RPC_TIMEOUT: Duration =
    Duration::from_secs(MIXNET_PING_DEADLINE.as_secs() * ROUTED_RPC_DEADLINES as u64);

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

/// Pause before racing every price source again, once all failed (fresh exits each race)
pub const PRICE_RACE_RETRY_INTERVAL: Duration = Duration::from_secs(1);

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
/// downstream crates' test code opts in through the `experimental`
/// feature (declared in their dev-dependencies, so the gate never leaks into
/// a production build).
#[cfg(any(test, feature = "experimental"))]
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
