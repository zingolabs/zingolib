//! In-process Nym client: TCP streams to any `host:port` through public exits, kept up by one
//! supervisor task from [`crate::NetworkAccess::start`] to [`NymClient::disconnect`]
//!
//! - one start = directory (cache, else nym-api) → one client, ephemeral identity →
//!   [`MIXNET_READY_PINGS`] self-pings in a row back within [`MIXNET_PING_DEADLINE`] →
//!   [`NymStatus::Ready`]
//! - `Ready` kept by self-pings: one late = [`NymStatus::Stalled`], [`MIXNET_PING_MISSES`] lost = restart
//! - client gone or pings missed → [`NymStatus::Reconnecting`], restarted under capped backoff
//! - rate-hidden + gateway acknowledging under 60% of the stream for a minute: restarted at the
//!   [`MIXNET_SEND_DELAYS`] step the link carries (no failure), faster again later
//! - OS path: another network = restart at once; no network = no start until one

mod delivery;
mod directory;
mod exit;
#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
mod socket;

use std::collections::VecDeque;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use delivery::Delivery;
use directory::Directory;
use exit::{ExitClient, Exits};
pub use exit::{ExitError, ExitFailure, ExitStream};
use nym_sdk::DebugConfig;
use nym_sdk::mixnet::{MixnetClient, MixnetClientBuilder, NymTopology};
use nym_sdk::{ShutdownToken, ShutdownTracker};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::{Instant, MissedTickBehavior};
use tokio_util::sync::CancellationToken;

use crate::time::{
    MIXNET_ACK_WAIT, MIXNET_FASTER_RETRY_MAX, MIXNET_FASTER_RETRY_MIN, MIXNET_LOOP_COVER_INTERVAL,
    MIXNET_PING_DEADLINE, MIXNET_PING_DEADLINE_RTTS, MIXNET_PING_INTERVAL, MIXNET_PING_LOST,
    MIXNET_PING_MISSES, MIXNET_READY_PINGS, MIXNET_RESTART_BACKOFF_MAX, MIXNET_RESTART_BACKOFF_MIN,
    MIXNET_SEND_DELAYS, MIXNET_STABLE_AFTER, MIXNET_START_ATTEMPT, MIXNET_START_STRETCH,
    MIXNET_TEARDOWN, ROUTED_CONNECT_DEADLINES, ROUTED_DIAL_ATTEMPT_DEADLINES,
};
use crate::uplink::{PathStatus, PathSummary};

/// Self-pings whose median sets the client's round trip
const PING_RTT_WINDOW: usize = 8;

/// One main stream packet on the gateway socket, bytes (sphinx packet + acks + framing: 1074 kbit/s
/// measured at 20 ms, 2026-12-22)
const STREAM_PACKET_WIRE_BYTES: u64 = 2_700;

/// Share of what a link carries that the stream may take, % (the rest: resends, replies' acks, loss)
const STREAM_LINK_SHARE: u64 = 70;

/// Times nym resends one unacknowledged packet (nym default: forever, a share of every later
/// send slot on a lossy link)
const RETRANSMISSIONS: u32 = 10;

/// Directory refetched (→ exits, cache) this often while the client runs (the next rotation's
/// snapshot on disk well before the current one's cutoff)
const CACHE_REFRESH: Duration = Duration::from_secs(30 * 60);

/// Client started from the cache: its first directory refetch this long after the start
const CACHED_START_REFRESH: Duration = Duration::from_secs(2 * 60);

/// `cache`: directory for the topology + exit list snapshot (`None` = both from nym-api at every
/// start); no key or identity is ever written
///
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NymConfig {
    pub cache: Option<PathBuf>,
    pub request_timing: RequestTiming,
}

/// When a client's packets leave for its gateway
///
/// - `Hidden`: nym's constant-rate stream, cover in every gap (a global passive observer cannot
///   tell when or how much the wallet sends); rate = a [`MIXNET_SEND_DELAYS`] step (≈ 1.1 Mbit/s
///   up even idle, less on a slow link); too slow for the last step = `Stalled`, never `Immediate`
/// - `Immediate`: on arrival, no stream (idle ≈ loop cover only, full link speed; IP still hidden
///   from the server, but bursts visible to an observer of the gateway link)
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RequestTiming {
    #[default]
    Hidden,
    Immediate,
}

/// One client's send schedule: constant-rate stream at a mean packet gap, or none
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Schedule {
    Every(Duration),
    OnArrival,
}

/// `Ready` = last [`MIXNET_READY_PINGS`] self-pings (newest ≤ [`MIXNET_PING_INTERVAL`] ago) each
/// back within [`MIXNET_PING_DEADLINE`]
///
/// - `Stalled`: client up, a self-ping past [`MIXNET_PING_DEADLINE`] since (streams open only if
///   it was `Ready` before)
/// - `Starting`: first start, or a restart at another send rate
/// - `Reconnecting`: `attempt` consecutive failed starts / lost clients, the last one's `cause`
/// - `Starting`, `Reconnecting`: [`NymClient::open_exit`] waits; `Stopped`: it fails
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NymStatus {
    Starting,
    Ready,
    Stalled,
    Reconnecting { attempt: u32, cause: String },
    Stopped,
}

impl fmt::Display for NymStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Starting => f.write_str("starting"),
            Self::Ready => f.write_str("ready"),
            Self::Stalled => f.write_str("stalled"),
            Self::Reconnecting { attempt, cause } => {
                write!(f, "reconnecting, failure {attempt}: {cause}")
            }
            Self::Stopped => f.write_str("stopped"),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum NymError {
    #[error("nym client: {0}")]
    Client(Box<nym_sdk::Error>),
    #[error("nym client not up within {0:?}")]
    StartTimeout(Duration),
    #[error("nym client stopped")]
    Stopped,
    #[error("nym cache {}: {source}", path.display())]
    Cache {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("nym-api: {0}")]
    NymApi(String),
    #[error("no nym-api address for mainnet")]
    NoNymApi,
    #[error("exit path: {0}")]
    Exit(#[from] ExitError),
}

/// The wallet's connection to the mixnet, shared by every clone
#[derive(Clone)]
pub struct NymClient(Arc<Inner>);

impl fmt::Debug for NymClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        crate::uplink::fmt_with_status(f, "NymClient", &self.0.status)
    }
}

/// `exit`: `Some` from a client's first returned self-ping until that client is given up
struct Inner {
    status: watch::Receiver<NymStatus>,
    exit: watch::Receiver<Option<ExitClient>>,
    stop: CancellationToken,
    supervisor: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for Inner {
    /// Last clone gone without [`NymClient::disconnect`]: the supervisor still takes the client down
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

/// Ephemeral client routing on `topology` first, all its nym-api calls through `api`, its tasks
/// cancelled with `tasks`
///
/// - main stream = `schedule` (its rate = upload throughput)
/// - loop cover = [`MIXNET_LOOP_COVER_INTERVAL`] (never carries requests)
/// - gateway socket = OS defaults (a dead one is found by the self-pings; nym reconnects one the
///   OS resets); its delivered bytes → `acked` (Windows: `None` for good, rate never adapts)
async fn connect(
    topology: NymTopology,
    api: nym_http_api_client::Client,
    schedule: Schedule,
    tasks: ShutdownTracker,
    acked: watch::Sender<Option<u64>>,
) -> Result<MixnetClient, NymError> {
    let boxed = |error: nym_sdk::Error| NymError::Client(Box::new(error));
    let mut debug = DebugConfig::default();
    debug.cover_traffic.loop_cover_traffic_average_delay = MIXNET_LOOP_COVER_INTERVAL;
    debug.acknowledgements.ack_wait_addition = MIXNET_ACK_WAIT;
    debug.traffic.maximum_number_of_retransmissions = Some(RETRANSMISSIONS);
    match schedule {
        Schedule::Every(gap) => debug.traffic.message_sending_average_delay = gap,
        Schedule::OnArrival => debug.traffic.disable_main_poisson_packet_distribution = true,
    }
    let builder = MixnetClientBuilder::new_ephemeral()
        .debug_config(debug)
        .custom_topology_provider(directory::provider(topology, api.clone()))
        .with_nym_api_client(api)
        .custom_shutdown(tasks);
    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    let builder = {
        let gateway = socket::GatewaySocket::default();
        tokio::spawn(socket::sample(gateway.clone(), acked));
        builder.with_connection_fd_callback(Arc::new(move |fd| gateway.track(fd)))
    };
    #[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
    drop(acked);
    let client = builder.build().map_err(boxed)?;
    client.connect_to_mixnet().await.map_err(boxed)
}

/// One start: directory (`cache` within its rotation, else nym-api) → client → reply router
///
/// - cached snapshot = first topology only (client's own refresh from nym-api follows)
/// - failed or dropped before the client is up: `abandoned` cancels every task it had spawned
///   (no client to `disconnect` yet)
async fn bring_up(cache: Option<&Path>, schedule: Schedule) -> Result<ExitClient, NymError> {
    crate::ensure_default_crypto_provider();
    // one per start (= per network): never a pool from before a move
    let api = directory::nym_api()?;
    let cached = match cache {
        Some(dir) => directory::load(dir).await,
        None => None,
    };
    let (directory, fetched) = match cached {
        Some(directory) => (directory, false),
        None => (directory::fetch(&api).await?, true),
    };
    let exits = Exits::new(directory.exits.clone(), rand::make_rng()).ok_or(ExitError::NoExits)?;
    let abandoned = CancellationToken::new();
    let cancelled_with = ShutdownToken::new_from_tokio_token(abandoned.clone());
    let tasks = ShutdownTracker::new_from_external_shutdown_token(cancelled_with);
    let abandoned = abandoned.drop_guard();
    let (readings, acked) = watch::channel(None);
    let topology = directory.topology.clone();
    let client = connect(topology, api.clone(), schedule, tasks, readings).await?;
    abandoned.disarm();
    let exit = ExitClient::start(client, exits, acked);
    let unstored = fetched.then_some(directory);
    tokio::spawn(keep_directory(
        exit.clone(),
        api,
        cache.map(Path::to_owned),
        unstored,
    ));
    Ok(exit)
}

/// Until `exit`'s client is gone: `unstored` → `cache` at once, then a refetch from `api` (→
/// `exit`'s exits, `cache`) every [`CACHE_REFRESH`]
///
/// - started from the cache (`unstored` = `None`): first refetch after [`CACHED_START_REFRESH`]
///   (≈ 1 MB = 16 s of a 500 kbit/s link, left to the start's own traffic; exits = up to a
///   rotation old until then)
async fn keep_directory(
    exit: ExitClient,
    api: nym_http_api_client::Client,
    cache: Option<PathBuf>,
    unstored: Option<Directory>,
) {
    let mut unstored = unstored;
    if unstored.is_none() {
        tokio::select! {
            () = exit.ended() => return,
            () = tokio::time::sleep(CACHED_START_REFRESH) => {}
        }
    }
    loop {
        let directory = match unstored.take() {
            Some(directory) => Some(directory),
            None => match directory::fetch(&api).await {
                Ok(directory) => {
                    if let Some(exits) = Exits::new(directory.exits.clone(), rand::make_rng()) {
                        exit.set_exits(exits);
                    }
                    Some(directory)
                }
                Err(error) => {
                    tracing::debug!(%error, "nym directory not refetched");
                    None
                }
            },
        };
        if let (Some(dir), Some(directory)) = (&cache, &directory)
            && let Err(error) = directory::store(dir, directory, &api).await
        {
            tracing::debug!(%error, "nym cache not rewritten");
        }
        tokio::select! {
            () = exit.ended() => return,
            () = tokio::time::sleep(CACHE_REFRESH) => {}
        }
    }
}

/// Pause before the start that follows `failures` consecutive failures
fn backoff(failures: u32) -> Duration {
    let doublings = failures.saturating_sub(1);
    let factor = 2u32.saturating_pow(doublings);
    MIXNET_RESTART_BACKOFF_MIN
        .saturating_mul(factor)
        .min(MIXNET_RESTART_BACKOFF_MAX)
}

/// How one client's time under [`hold`] ended; `ready_for` = since its first passed self-ping
struct Held {
    ready_for: Option<Duration>,
    end: End,
}

/// `Slower` (bytes/s the link carries) / `Faster`: restart at another send rate, no failure
enum End {
    Stopped,
    NetworkChanged,
    Lost(String),
    Slower(u64),
    Faster,
}

/// `gap`-spaced main stream on the gateway socket, bytes/s
fn stream_rate(gap: Duration) -> u64 {
    let gap = u64::try_from(gap.as_millis()).unwrap_or(u64::MAX).max(1);
    STREAM_PACKET_WIRE_BYTES.saturating_mul(1000) / gap
}

/// What the supervisor knows of the network it is on; another network = [`Network::new`]
///
/// - `step`: index into [`MIXNET_SEND_DELAYS`] (`Hidden` only)
/// - `pings`: last [`PING_RTT_WINDOW`] self-pings at `step`, kept across restarts (lost =
///   [`MIXNET_PING_LOST`]): the client's round trip only, never its send rate
/// - `faster_at`: `Some` while `step` > 0; `faster_retry` = the next slowdown's wait
struct Network {
    failures: u32,
    timing: RequestTiming,
    step: usize,
    pings: VecDeque<Duration>,
    faster_at: Option<Instant>,
    faster_retry: Duration,
}

impl Network {
    fn new(timing: RequestTiming) -> Self {
        Self {
            failures: 0,
            timing,
            step: 0,
            pings: VecDeque::with_capacity(PING_RTT_WINDOW),
            faster_at: None,
            faster_retry: MIXNET_FASTER_RETRY_MIN,
        }
    }

    fn schedule(&self) -> Schedule {
        match self.timing {
            RequestTiming::Hidden => Schedule::Every(MIXNET_SEND_DELAYS[self.step]),
            RequestTiming::Immediate => Schedule::OnArrival,
        }
    }

    fn record(&mut self, ping: Duration) {
        if self.pings.len() == PING_RTT_WINDOW {
            self.pings.pop_front();
        }
        self.pings.push_back(ping);
    }

    /// Current stream's bytes/s, while a slower step is left to judge it against (`None`: no
    /// stream, or the last step: a link too slow for that = `Stalled`)
    fn judged_rate(&self) -> Option<u64> {
        let slower_left = self.step + 1 < MIXNET_SEND_DELAYS.len();
        let hidden = self.timing == RequestTiming::Hidden;
        (hidden && slower_left).then(|| stream_rate(MIXNET_SEND_DELAYS[self.step]))
    }

    /// Fastest slower step taking at most [`STREAM_LINK_SHARE`] of a link that carries `carried`
    /// bytes/s, else the last; faster tried after `faster_retry`, doubled for the next slowdown here
    fn slow_down(&mut self, carried: u64) {
        let budget = carried.saturating_mul(STREAM_LINK_SHARE) / 100;
        let last = MIXNET_SEND_DELAYS.len() - 1;
        self.step = (self.step + 1..last)
            .find(|&step| stream_rate(MIXNET_SEND_DELAYS[step]) <= budget)
            .unwrap_or(last);
        self.pings.clear();
        self.faster_at = Some(Instant::now() + self.faster_retry);
        self.faster_retry = self
            .faster_retry
            .saturating_mul(2)
            .min(MIXNET_FASTER_RETRY_MAX);
    }

    fn speed_up(&mut self) {
        self.step -= 1;
        self.pings.clear();
        self.faster_at = (self.step > 0).then(|| Instant::now() + self.faster_retry);
    }
}

/// Client's round trip: [`MIXNET_PING_DEADLINE`], or [`MIXNET_PING_DEADLINE_RTTS`] × the median of
/// `returned` if longer, never past [`MIXNET_PING_LOST`] (ever-slower replies ≠ a link)
fn round_trip(returned: &VecDeque<Duration>) -> Duration {
    let stretched =
        MIXNET_PING_DEADLINE.max(median(returned).saturating_mul(MIXNET_PING_DEADLINE_RTTS));
    stretched.min(MIXNET_PING_LOST)
}

/// Upper median; zero when empty
fn median(returned: &VecDeque<Duration>) -> Duration {
    let mut sorted: Vec<Duration> = returned.iter().copied().collect();
    sorted.sort();
    sorted.get(sorted.len() / 2).copied().unwrap_or_default()
}

/// Device no longer on network `on` (a later OS report) or on none (its sockets lead nowhere)
fn off_network(path: &PathSummary, on: u64) -> bool {
    path.changes != on || path.status == PathStatus::Down
}

/// Whatever ends a client's time under [`hold`] besides its pings
async fn interrupted(
    up: &ExitClient,
    stop: &CancellationToken,
    path: &mut watch::Receiver<PathSummary>,
    on: u64,
) -> End {
    tokio::select! {
        () = stop.cancelled() => End::Stopped,
        () = up.ended() => End::Lost("nym client stopped".to_owned()),
        off = path.wait_for(|path| off_network(path, on)) => match off {
            Ok(_) => End::NetworkChanged,
            Err(_access_gone) => End::Stopped,
        },
    }
}

/// Resolves (bytes/s the link carries) once `acked`'s readings show `delivery`'s stream too fast
///
/// - `delivery` = `None`, or no readings on this OS: never
async fn too_fast(
    acked: &mut watch::Receiver<Option<u64>>,
    delivery: &mut Option<Delivery>,
) -> u64 {
    let Some(delivery) = delivery else {
        return std::future::pending().await;
    };
    loop {
        if acked.changed().await.is_err() {
            return std::future::pending().await;
        }
        let Some(reading) = *acked.borrow_and_update() else {
            continue;
        };
        if let Some(carried) = delivery.sample(reading) {
            return carried;
        }
    }
}

/// One self-ping's fate: back within [`MIXNET_PING_DEADLINE`], back later, never back
#[derive(Clone, Copy)]
enum Ping {
    Passed(Duration),
    Late(Duration),
    Lost,
}

/// `up` (started on network `on`) for as long as it proves a round trip: self-ping at once, then
/// every [`MIXNET_PING_INTERVAL`]
///
/// - [`MIXNET_READY_PINGS`] passed in a row: `Ready` (first time: `up` → `exit`, streams open from
///   here); short of that, the next ping at once
/// - ping past [`MIXNET_PING_DEADLINE`]: `Stalled`, still awaited (late reply = no miss, no `Ready`)
/// - every ping stretches `up`'s round trip ([`round_trip`]: its exits, dials, RPCs wait as long),
///   a lost one as [`MIXNET_PING_LOST`]
/// - not back within [`MIXNET_PING_LOST`] = one miss; [`MIXNET_PING_MISSES`] in a row: lost
/// - gateway acknowledging too little of the stream ([`too_fast`], whatever the pings say): ended
///   for a slower send rate, streams open or not
/// - `network.faster_at` reached, `Ready`, no stream open: ended for a faster one
async fn hold(
    up: &ExitClient,
    network: &mut Network,
    stop: &CancellationToken,
    path: &mut watch::Receiver<PathSummary>,
    on: u64,
    status: &watch::Sender<NymStatus>,
    exit: &watch::Sender<Option<ExitClient>>,
) -> Held {
    let mut ready_since: Option<Instant> = None;
    let mut passed = 0;
    let mut misses = 0;
    let mut acked = up.acked();
    let mut delivery = network.judged_rate().map(Delivery::new);
    let mut pings = tokio::time::interval(MIXNET_PING_INTERVAL);
    pings.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let end = loop {
        up.set_round_trip(round_trip(&network.pings));
        // `None` = `up` gone mid-ping
        let pinged = async {
            pings.tick().await;
            let sent = Instant::now();
            let ping = up.ping();
            tokio::pin!(ping);
            if let Ok(answer) = tokio::time::timeout(MIXNET_PING_DEADLINE, &mut ping).await {
                return answer.ok().map(|()| Ping::Passed(sent.elapsed()));
            }
            status.send_if_modified(|status| {
                std::mem::replace(status, NymStatus::Stalled) != NymStatus::Stalled
            });
            match tokio::time::timeout_at(sent + MIXNET_PING_LOST, &mut ping).await {
                Ok(answer) => answer.ok().map(|()| Ping::Late(sent.elapsed())),
                Err(_lost) => Some(Ping::Lost),
            }
        };
        let pinged = tokio::select! {
            end = interrupted(up, stop, path, on) => break end,
            carried = too_fast(&mut acked, &mut delivery) => break End::Slower(carried),
            pinged = pinged => pinged,
        };
        let Some(pinged) = pinged else {
            break End::Lost("nym client stopped".to_owned());
        };
        let took = match pinged {
            Ping::Passed(took) => took,
            Ping::Late(took) => took,
            Ping::Lost => MIXNET_PING_LOST,
        };
        tracing::debug!(?took, "nym self-ping judged");
        network.record(took);
        if matches!(pinged, Ping::Lost) {
            passed = 0;
            misses += 1;
            if misses == MIXNET_PING_MISSES {
                break End::Lost(format!(
                    "{misses} self-pings unanswered, {MIXNET_PING_LOST:?} each"
                ));
            }
            continue;
        }
        misses = 0;
        if matches!(pinged, Ping::Late(_)) {
            passed = 0;
            continue;
        }
        passed += 1;
        if passed < MIXNET_READY_PINGS {
            pings.reset_immediately();
            continue;
        }
        let faster_due = network.faster_at.is_some_and(|at| at <= Instant::now());
        if faster_due && up.idle() {
            break End::Faster;
        }
        if ready_since.is_none() {
            ready_since = Some(Instant::now());
            exit.send_replace(Some(up.clone()));
        }
        status.send_if_modified(|status| {
            std::mem::replace(status, NymStatus::Ready) != NymStatus::Ready
        });
    };
    Held {
        ready_for: ready_since.map(|since| since.elapsed()),
        end,
    }
}

/// Bounded: a client that will not stop is abandoned, its tasks already told to end
async fn disconnect(client: ExitClient) {
    if tokio::time::timeout(MIXNET_TEARDOWN, client.disconnect())
        .await
        .is_err()
    {
        tracing::warn!("nym client still stopping after {MIXNET_TEARDOWN:?}, abandoned");
    }
}

/// Until `stop`: `start` → [`hold`] → `Reconnecting` → [`backoff`] → `start` again
///
/// How one `start` ended (`Changed` = the network moved under it: started on the old one)
enum Started {
    Stopped,
    Changed,
    Up(ExitClient),
    TimedOut(Duration),
    Failed(String),
}

/// Why the next start follows: `Failure` = counted + backed off (`Reconnecting`), `Rate` = neither
/// (`Starting`)
enum Restart {
    Failure(String),
    Rate(String),
}

/// - a failed or timed-out `start` = `Reconnecting` too; nothing here gives up
/// - each timed-out `start` in a row: next one waits [`MIXNET_START_ATTEMPT`] longer, up to
///   [`MIXNET_START_STRETCH`] × (slow link ≠ dead gateway)
/// - `path` down: no start (it could only fail) until the OS reports a network
/// - [`End::Slower`]: starts on this network = the [`MIXNET_SEND_DELAYS`] step its link carries, for
///   [`MIXNET_FASTER_RETRY_MIN`] (doubled per slowdown, up to [`MIXNET_FASTER_RETRY_MAX`]), then
///   [`End::Faster`]
/// - another network: start aborted / client replaced, no pause, a new [`Network`]
/// - failure count also cleared by a client ready for [`MIXNET_STABLE_AFTER`]
async fn supervise<S, F>(
    mut start: S,
    timing: RequestTiming,
    mut path: watch::Receiver<PathSummary>,
    stop: CancellationToken,
    status: watch::Sender<NymStatus>,
    exit: watch::Sender<Option<ExitClient>>,
) where
    S: FnMut(Schedule) -> F,
    F: Future<Output = Result<ExitClient, NymError>>,
{
    let mut network = Network::new(timing);
    let mut timed_out = 0;
    loop {
        let on = tokio::select! {
            () = stop.cancelled() => break,
            online = path.wait_for(|path| path.status != PathStatus::Down) => match online {
                Ok(online) => online.changes,
                Err(_access_gone) => break,
            },
        };
        let attempt =
            MIXNET_START_ATTEMPT.saturating_mul((timed_out + 1).min(MIXNET_START_STRETCH));
        let starting = tokio::time::timeout(attempt, start(network.schedule()));
        let started = tokio::select! {
            () = stop.cancelled() => Started::Stopped,
            off = path.wait_for(|path| off_network(path, on)) => match off {
                Ok(_) => Started::Changed,
                Err(_access_gone) => Started::Stopped,
            },
            started = starting => match started {
                Err(_elapsed) => Started::TimedOut(attempt),
                Ok(Err(error)) => Started::Failed(error.to_string()),
                Ok(Ok(up)) => Started::Up(up),
            },
        };
        if matches!(started, Started::TimedOut(_)) {
            timed_out += 1;
        } else {
            timed_out = 0;
        }
        let (restart, lost) = match started {
            Started::Stopped => break,
            Started::Changed => (Restart::Failure("network changed".to_owned()), None),
            Started::TimedOut(attempt) => (
                Restart::Failure(NymError::StartTimeout(attempt).to_string()),
                None,
            ),
            Started::Failed(cause) => (Restart::Failure(cause), None),
            Started::Up(up) => {
                let held = hold(&up, &mut network, &stop, &mut path, on, &status, &exit).await;
                exit.send_replace(None);
                if held.ready_for >= Some(MIXNET_STABLE_AFTER) {
                    network.failures = 0;
                }
                let restart = match held.end {
                    End::Stopped => {
                        disconnect(up).await;
                        break;
                    }
                    End::NetworkChanged => Restart::Failure("network changed".to_owned()),
                    End::Lost(cause) => Restart::Failure(cause),
                    End::Slower(carried) => {
                        network.slow_down(carried);
                        let kbit = carried.saturating_mul(8) / 1000;
                        Restart::Rate(format!("link carries {kbit} kbit/s: sending slower"))
                    }
                    End::Faster => {
                        network.speed_up();
                        Restart::Rate("link idle: sending faster again".to_owned())
                    }
                };
                (restart, Some(up))
            }
        };
        let moved = off_network(&path.borrow(), on);
        if moved {
            network = Network::new(timing);
        }
        let cause = match restart {
            Restart::Failure(cause) => cause,
            Restart::Rate(cause) => {
                tracing::info!(%cause, schedule = ?network.schedule(), "nym client restarting");
                status.send_replace(NymStatus::Starting);
                if let Some(up) = lost {
                    disconnect(up).await;
                }
                continue;
            }
        };
        network.failures += 1;
        let failures = network.failures;
        tracing::warn!(attempt = failures, %cause, "nym client down, restarting");
        status.send_replace(NymStatus::Reconnecting {
            attempt: failures,
            cause,
        });
        if let Some(up) = lost {
            disconnect(up).await;
        }
        tokio::select! {
            () = stop.cancelled() => break,
            // another network, before the pause or during it: no pause (failures = old network's)
            off = path.wait_for(|path| off_network(path, on)) => match off {
                Ok(_) => network = Network::new(timing),
                Err(_access_gone) => break,
            },
            () = tokio::time::sleep(backoff(failures)) => {}
        }
    }
    status.send_replace(NymStatus::Stopped);
}

impl NymClient {
    /// Returns at once (within a tokio runtime): the client starts in the background and is
    /// restarted whenever it is lost, until [`Self::disconnect`]
    ///
    /// - `path`: OS reports (another network = restart at once, none = no start); sender dropped =
    ///   client stopped
    pub(crate) fn start(config: NymConfig, path: watch::Receiver<PathSummary>) -> Self {
        let timing = config.request_timing;
        let start = move |schedule| {
            let cache = config.cache.clone();
            async move { bring_up(cache.as_deref(), schedule).await }
        };
        Self::supervised(start, timing, path)
    }

    fn supervised<S, F>(start: S, timing: RequestTiming, path: watch::Receiver<PathSummary>) -> Self
    where
        S: FnMut(Schedule) -> F + Send + 'static,
        F: Future<Output = Result<ExitClient, NymError>> + Send + 'static,
    {
        let (status_tx, status) = watch::channel(NymStatus::Starting);
        let (exit_tx, exit) = watch::channel(None);
        let stop = CancellationToken::new();
        let supervising = supervise(start, timing, path, stop.clone(), status_tx, exit_tx);
        Self(Arc::new(Inner {
            status,
            exit,
            stop,
            supervisor: Mutex::new(Some(tokio::spawn(supervising))),
        }))
    }

    pub fn status(&self) -> watch::Receiver<NymStatus> {
        self.0.status.clone()
    }

    /// Resolves at `Ready`, however many restarts that takes; `Err` = stopped
    pub async fn ready(&self) -> Result<(), NymError> {
        let mut status = self.0.status.clone();
        let settled = |status: &NymStatus| matches!(status, NymStatus::Ready | NymStatus::Stopped);
        match status.wait_for(settled).await {
            Ok(status) if *status == NymStatus::Ready => Ok(()),
            _ => Err(NymError::Stopped),
        }
    }

    /// Proven exit client; a start or restart waited out (the caller's deadline bounds the wait)
    async fn exit(&self) -> Result<ExitClient, NymError> {
        let mut exit = self.0.exit.clone();
        match exit.wait_for(Option::is_some).await {
            Ok(running) => (*running).clone().ok_or(NymError::Stopped),
            Err(_supervisor_ended) => Err(NymError::Stopped),
        }
    }

    /// Current client's round trip (its floor while none is up)
    pub(crate) fn round_trip(&self) -> Duration {
        match &*self.0.exit.borrow() {
            Some(exit) => exit.round_trip(),
            None => MIXNET_PING_DEADLINE,
        }
    }

    /// (whole routed connect, one dial attempt) in [`Self::round_trip`]s
    pub(crate) fn routed_deadlines(&self) -> (Duration, Duration) {
        let round_trip = self.round_trip();
        (
            round_trip.saturating_mul(ROUTED_CONNECT_DEADLINES),
            round_trip.saturating_mul(ROUTED_DIAL_ATTEMPT_DEADLINES),
        )
    }

    /// TCP byte stream to `uri`'s `host:port` (scheme default port) through a public exit, a fresh
    /// exit per stream
    pub async fn open_exit(&self, uri: http::Uri) -> Result<ExitStream, NymError> {
        Ok(self.exit().await?.open(uri).await?)
    }

    /// [`Self::open_exit`] as a tonic / hyper connector
    pub fn exit_connector(
        &self,
    ) -> impl tower::Service<http::Uri, Response = ExitStream, Error = NymError, Future: Send>
    + Clone
    + Send
    + Sync
    + 'static {
        let nym = self.clone();
        tower::service_fn(move |uri| {
            let nym = nym.clone();
            async move { nym.open_exit(uri).await }
        })
    }

    /// Client down, status `Stopped`: open streams end, every clone's next stream fails
    pub async fn disconnect(&self) {
        self.0.stop.cancel();
        let supervisor = self
            .0
            .supervisor
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(supervisor) = supervisor
            && let Err(error) = supervisor.await
        {
            tracing::warn!(%error, "nym supervisor ended abnormally");
        }
    }
}

/// One live Nym test at a time (clients started side by side lose their gateway connections)
#[cfg(test)]
pub(crate) static LIVE_TEST: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use nym_sdk::mixnet::InputMessage;
    use tokio::sync::{mpsc, watch};

    use super::exit::tests::{fake_client, pong};
    use super::{
        ExitClient, ExitError, NymClient, NymConfig, NymError, NymStatus, RequestTiming, Schedule,
        backoff,
    };
    use crate::uplink::{PathStatus, PathSummary};

    /// Next self-ping a fake client sends (open streams' keepalives skipped)
    async fn next_ping(requests: &mut mpsc::Receiver<InputMessage>) -> InputMessage {
        loop {
            let request = requests.recv().await.expect("fake client's input open");
            if matches!(request, InputMessage::Regular { .. }) {
                return request;
            }
        }
    }

    /// Supervisor over scripted starts (paused clock, fake clients): the whole life of one client
    ///
    /// - start never answers → timed out, the next one given longer; start fails → retried
    /// - up ≠ ready until two self-pings in a row pass, the second sent at once; a late one =
    ///   stalled, the next at its 30 s cadence (slow link ≠ lost client, ≠ ready)
    /// - ready: one lost ping = stalled (streams still open); two = replaced
    /// - OS path: another network = replaced at once; none = no start until one
    /// - `started` = one message per start
    #[tokio::test(start_paused = true)]
    async fn ready_is_earned_by_self_pings_and_a_client_that_stops_proving_itself_is_replaced() {
        let (starts, scripted) = mpsc::unbounded_channel::<Result<ExitClient, NymError>>();
        let scripted = Arc::new(tokio::sync::Mutex::new(scripted));
        let (starting, mut started) = mpsc::unbounded_channel::<Schedule>();
        let (path, path_summaries) = watch::channel(PathSummary {
            status: PathStatus::Up,
            changes: 0,
        });
        let start = move |schedule| {
            starting.send(schedule).expect("test holds the receiver");
            let scripted = scripted.clone();
            async move {
                scripted
                    .lock()
                    .await
                    .recv()
                    .await
                    .expect("a scripted start")
            }
        };
        // Immediate: no send rate to step, every start = `OnArrival`
        let nym = NymClient::supervised(start, RequestTiming::Immediate, path_summaries);
        let mut status = nym.status();
        let uri = http::Uri::from_static("https://indexer.example:443");

        assert_eq!(*status.borrow_and_update(), NymStatus::Starting);
        let early = tokio::time::timeout(Duration::from_secs(30), nym.open_exit(uri.clone()));
        assert!(
            early.await.is_err(),
            "a stream waits for the start, up to its caller's deadline"
        );

        // start 1: never answers
        status.changed().await.expect("supervisor runs");
        assert_eq!(
            *status.borrow_and_update(),
            NymStatus::Reconnecting {
                attempt: 1,
                cause: "nym client not up within 60s".into(),
            }
        );
        assert_eq!(started.recv().await, Some(Schedule::OnArrival), "start 1");

        // start 2: never answers either → given twice as long
        status.changed().await.expect("supervisor runs");
        assert_eq!(
            *status.borrow_and_update(),
            NymStatus::Reconnecting {
                attempt: 2,
                cause: "nym client not up within 120s".into(),
            }
        );
        assert_eq!(started.recv().await, Some(Schedule::OnArrival), "start 2");

        // start 3: fails
        starts
            .send(Err(NymError::Exit(ExitError::NoExits)))
            .expect("supervisor runs");
        status.changed().await.expect("supervisor runs");
        assert_eq!(
            *status.borrow_and_update(),
            NymStatus::Reconnecting {
                attempt: 3,
                cause: "exit path: no network requester behind a gateway of the current topology"
                    .into(),
            }
        );
        assert_eq!(started.recv().await, Some(Schedule::OnArrival), "start 3");

        // start 4: client A up; first ping back late (15 s) = stalled, no stream; next ping (30 s
        // cadence) in time = still stalled, a second sent at once; that one in time = ready
        let (exit_a, mut requests_a, _no_readings) = fake_client(1);
        starts.send(Ok(exit_a.clone())).expect("supervisor runs");
        let ping = requests_a.recv().await.expect("A's first self-ping");
        let first_sent = tokio::time::Instant::now();
        assert!(
            matches!(*status.borrow(), NymStatus::Reconnecting { attempt: 3, .. }),
            "up without a returned ping is not ready: {:?}",
            *status.borrow()
        );
        status.changed().await.expect("supervisor runs");
        assert_eq!(*status.borrow_and_update(), NymStatus::Stalled);
        tokio::time::sleep(Duration::from_secs(5)).await;
        pong(&exit_a, ping);
        let next = next_ping(&mut requests_a).await;
        assert_eq!(
            first_sent.elapsed(),
            Duration::from_secs(30),
            "late ping → the next at its cadence"
        );
        pong(&exit_a, next);
        let second = next_ping(&mut requests_a).await;
        assert_eq!(
            first_sent.elapsed(),
            Duration::from_secs(30),
            "one ping in time → the second at once"
        );
        assert_eq!(
            *status.borrow(),
            NymStatus::Stalled,
            "one ping in time ≠ ready"
        );
        let early = tokio::time::timeout(Duration::from_secs(1), nym.open_exit(uri.clone()));
        assert!(early.await.is_err(), "no stream before two pings pass");
        pong(&exit_a, second);
        nym.ready()
            .await
            .expect("ready after A's second ping in time");
        assert_eq!(*status.borrow_and_update(), NymStatus::Ready);
        assert_eq!(started.recv().await, Some(Schedule::OnArrival), "start 4");
        let _stream_a = nym
            .open_exit(uri.clone())
            .await
            .expect("stream while ready");
        assert!(
            requests_a.recv().await.is_some(),
            "Connect sent through client A"
        );

        // A's next ping late: stalled at 10 s; its reply at 25 s = still stalled; the next two in
        // time = ready
        let late = next_ping(&mut requests_a).await;
        let sent = tokio::time::Instant::now();
        status.changed().await.expect("supervisor runs");
        assert_eq!(*status.borrow_and_update(), NymStatus::Stalled);
        assert_eq!(
            sent.elapsed(),
            Duration::from_secs(10),
            "stalled at the deadline"
        );
        tokio::time::sleep(Duration::from_secs(15)).await;
        pong(&exit_a, late);
        let next = next_ping(&mut requests_a).await;
        assert_eq!(*status.borrow(), NymStatus::Stalled, "late reply ≠ ready");
        pong(&exit_a, next);
        let second = next_ping(&mut requests_a).await;
        pong(&exit_a, second);
        status.changed().await.expect("supervisor runs");
        assert_eq!(*status.borrow_and_update(), NymStatus::Ready);

        // A's next ping lost (30 s): stalled, streams still open; the next two answered: ready again
        let _lost = next_ping(&mut requests_a).await;
        status.changed().await.expect("supervisor runs");
        assert_eq!(*status.borrow_and_update(), NymStatus::Stalled);
        let next = next_ping(&mut requests_a).await;
        let _stalled_stream = nym
            .open_exit(uri.clone())
            .await
            .expect("stream while stalled");
        assert!(
            matches!(
                requests_a.recv().await,
                Some(InputMessage::Anonymous { .. })
            ),
            "Connect sent through client A"
        );
        pong(&exit_a, next);
        let second = next_ping(&mut requests_a).await;
        pong(&exit_a, second);
        status.changed().await.expect("supervisor runs");
        assert_eq!(*status.borrow_and_update(), NymStatus::Ready);

        // two pings in a row unanswered: A replaced (ready > 60 s before that: failure count cleared)
        let _unanswered = next_ping(&mut requests_a).await;
        status.changed().await.expect("supervisor runs");
        assert_eq!(*status.borrow_and_update(), NymStatus::Stalled);
        let _unanswered = next_ping(&mut requests_a).await;
        status.changed().await.expect("supervisor runs");
        assert_eq!(
            *status.borrow_and_update(),
            NymStatus::Reconnecting {
                attempt: 1,
                cause: "2 self-pings unanswered, 30s each".into(),
            }
        );

        // start 5: client B ready, then gone within the minute: the failure count stands
        assert_eq!(started.recv().await, Some(Schedule::OnArrival), "start 5");
        let (exit_b, mut requests_b, _no_readings) = fake_client(2);
        starts.send(Ok(exit_b.clone())).expect("supervisor runs");
        let ping = requests_b.recv().await.expect("B's first self-ping");
        pong(&exit_b, ping);
        let ping = requests_b.recv().await.expect("B's second self-ping");
        pong(&exit_b, ping);
        nym.ready().await.expect("ready after B's second pong");
        assert_eq!(*status.borrow_and_update(), NymStatus::Ready);
        drop(requests_b);
        status.changed().await.expect("supervisor runs");
        assert_eq!(
            *status.borrow_and_update(),
            NymStatus::Reconnecting {
                attempt: 2,
                cause: "nym client stopped".into(),
            }
        );

        // start 6: client C ready, then the network changes: replaced at once, count cleared
        assert_eq!(started.recv().await, Some(Schedule::OnArrival), "start 6");
        let (exit_c, mut requests_c, _no_readings) = fake_client(3);
        starts.send(Ok(exit_c.clone())).expect("supervisor runs");
        let ping = requests_c.recv().await.expect("C's first self-ping");
        pong(&exit_c, ping);
        let ping = requests_c.recv().await.expect("C's second self-ping");
        pong(&exit_c, ping);
        nym.ready().await.expect("ready after C's second pong");
        assert_eq!(*status.borrow_and_update(), NymStatus::Ready);
        path.send_modify(|path| path.changes += 1);
        status.changed().await.expect("supervisor runs");
        assert_eq!(
            *status.borrow_and_update(),
            NymStatus::Reconnecting {
                attempt: 1,
                cause: "network changed".into(),
            }
        );

        // start 7: the network changes mid-start → aborted at once (started on the old network)
        assert_eq!(started.recv().await, Some(Schedule::OnArrival), "start 7");
        path.send_modify(|path| path.changes += 1);
        status.changed().await.expect("supervisor runs");
        assert_eq!(
            *status.borrow_and_update(),
            NymStatus::Reconnecting {
                attempt: 1,
                cause: "network changed".into(),
            }
        );

        // start 8: client D ready; OS reports no network → D replaced at once, no start while none
        assert_eq!(started.recv().await, Some(Schedule::OnArrival), "start 8");
        let (exit_d, mut requests_d, _no_readings) = fake_client(4);
        starts.send(Ok(exit_d.clone())).expect("supervisor runs");
        let ping = requests_d.recv().await.expect("D's first self-ping");
        pong(&exit_d, ping);
        let ping = requests_d.recv().await.expect("D's second self-ping");
        pong(&exit_d, ping);
        nym.ready().await.expect("ready after D's second pong");
        assert_eq!(*status.borrow_and_update(), NymStatus::Ready);
        path.send_modify(|path| {
            path.status = PathStatus::Down;
            path.changes += 1;
        });
        status.changed().await.expect("supervisor runs");
        assert_eq!(
            *status.borrow_and_update(),
            NymStatus::Reconnecting {
                attempt: 1,
                cause: "network changed".into(),
            }
        );
        tokio::time::sleep(Duration::from_secs(600)).await;
        assert!(
            started.try_recv().is_err(),
            "no start in 10 min without a network"
        );

        // network back → start 9 at once
        let back = tokio::time::Instant::now();
        path.send_modify(|path| {
            path.status = PathStatus::Up;
            path.changes += 1;
        });
        assert_eq!(started.recv().await, Some(Schedule::OnArrival), "start 9");
        assert_eq!(back.elapsed(), Duration::ZERO, "no pause on a new network");

        // start 9 fails: count from zero on this network, 1 s pause; another network mid-pause →
        // start 10 at once
        starts
            .send(Err(NymError::Exit(ExitError::NoExits)))
            .expect("supervisor runs");
        status.changed().await.expect("supervisor runs");
        assert!(
            matches!(
                *status.borrow_and_update(),
                NymStatus::Reconnecting { attempt: 1, .. }
            ),
            "count from zero on a new network"
        );
        let failed = tokio::time::Instant::now();
        path.send_modify(|path| path.changes += 1);
        assert_eq!(started.recv().await, Some(Schedule::OnArrival), "start 10");
        assert_eq!(failed.elapsed(), Duration::ZERO, "change cut the 1 s pause");

        nym.disconnect().await;
        assert_eq!(*status.borrow_and_update(), NymStatus::Stopped);
        let ready = nym.ready().await;
        assert!(matches!(ready, Err(NymError::Stopped)), "{ready:?}");
        let late = nym.open_exit(uri).await.map(|_stream| ());
        assert!(matches!(late, Err(NymError::Stopped)), "{late:?}");
    }

    #[test]
    fn the_round_trip_stretches_to_four_median_pings_between_its_floor_and_cap() {
        let deadline = |returned: &[u64]| {
            let returned = returned.iter().copied().map(Duration::from_secs).collect();
            super::round_trip(&returned).as_secs()
        };
        let deadlines = [&[][..], &[2, 2, 3], &[2, 5, 6], &[1, 30, 6], &[20, 25, 28]].map(deadline);
        assert_eq!(
            deadlines,
            [10, 10, 20, 24, 30],
            "floor, floor, 4 × 5 s, 4 × 6 s (median), capped at the 30 s lost limit"
        );
    }

    /// `Hidden` on one network, the gateway's acknowledged bytes read once a second: a link
    /// acknowledging the stream keeps its rate; one acknowledging under 60% of it for 60 s restarts
    /// the client at the step that link carries; the last step is kept; an idle link is tried one
    /// step faster
    #[tokio::test(start_paused = true)]
    async fn a_slow_link_is_sent_to_at_a_slower_constant_rate_and_an_idle_one_faster_again() {
        let (starts, scripted) = mpsc::unbounded_channel::<Result<ExitClient, NymError>>();
        let scripted = Arc::new(tokio::sync::Mutex::new(scripted));
        let (starting, mut started) = mpsc::unbounded_channel::<Schedule>();
        let (_path, path_summaries) = watch::channel(PathSummary {
            status: PathStatus::Up,
            changes: 0,
        });
        let start = move |schedule| {
            starting.send(schedule).expect("test holds the receiver");
            let scripted = scripted.clone();
            async move {
                scripted
                    .lock()
                    .await
                    .recv()
                    .await
                    .expect("a scripted start")
            }
        };
        let nym = NymClient::supervised(start, RequestTiming::Hidden, path_summaries);
        let status = nym.status();
        let uri = http::Uri::from_static("https://indexer.example:443");

        // start 1, 20 ms = 135 kB/s on the wire: A ready on two pings; 100 s acknowledging
        // 121.5 kB/s (90%): kept. Every ping answered within the second throughout
        assert_eq!(
            started.recv().await,
            Some(Schedule::Every(Duration::from_millis(20))),
            "start 1"
        );
        let (exit_a, mut requests_a, acked_a) = fake_client(1);
        starts.send(Ok(exit_a.clone())).expect("supervisor runs");
        for _ in 0..2 {
            let ping = next_ping(&mut requests_a).await;
            pong(&exit_a, ping);
        }
        nym.ready().await.expect("ready on A");
        let one_second = Duration::from_secs(1);
        for second in 0..100 {
            acked_a.send_replace(Some(second * 121_500));
            tokio::time::sleep(one_second).await;
            while let Ok(request) = requests_a.try_recv() {
                if matches!(request, InputMessage::Regular { .. }) {
                    pong(&exit_a, request);
                }
            }
        }
        assert!(started.try_recv().is_err(), "A kept: no start after it");

        // link now carrying 60 kB/s: 39 s on, the last 60 s still average over 60% (81 kB/s); the
        // 40th: 80.5 kB/s → 70% of it ≥ the 80 ms stream (33.75 kB/s) → restarted at 80 ms at once,
        // as a start (no failure)
        for second in 1..=39 {
            acked_a.send_replace(Some(99 * 121_500 + second * 60_000));
            tokio::time::sleep(one_second).await;
            while let Ok(request) = requests_a.try_recv() {
                if matches!(request, InputMessage::Regular { .. }) {
                    pong(&exit_a, request);
                }
            }
        }
        assert!(started.try_recv().is_err(), "39 s slow: A kept");
        assert_eq!(*status.borrow(), NymStatus::Ready);
        acked_a.send_replace(Some(99 * 121_500 + 40 * 60_000));
        assert_eq!(
            started.recv().await,
            Some(Schedule::Every(Duration::from_millis(80))),
            "start 2"
        );
        assert_eq!(
            *status.borrow(),
            NymStatus::Starting,
            "slower start ≠ failure"
        );

        // start 2, 80 ms: B acknowledging 10 kB/s; 30 readings skipped (new socket), 60 s judged at
        // the 91st → 70% of 10 kB/s < the 160 ms stream → the last step all the same
        let (exit_b, mut requests_b, acked_b) = fake_client(2);
        starts.send(Ok(exit_b.clone())).expect("supervisor runs");
        for _ in 0..2 {
            let ping = next_ping(&mut requests_b).await;
            pong(&exit_b, ping);
        }
        nym.ready().await.expect("ready on B");
        for second in 0..90 {
            acked_b.send_replace(Some(second * 10_000));
            tokio::time::sleep(one_second).await;
            while let Ok(request) = requests_b.try_recv() {
                if matches!(request, InputMessage::Regular { .. }) {
                    pong(&exit_b, request);
                }
            }
        }
        assert!(started.try_recv().is_err(), "90 readings: B kept");
        acked_b.send_replace(Some(90 * 10_000));
        assert_eq!(
            started.recv().await,
            Some(Schedule::Every(Duration::from_millis(160))),
            "start 3"
        );
        let slowed_twice = tokio::time::Instant::now();

        // start 3, 160 ms = the last step: C acknowledging 1 kB/s: kept
        let (exit_c, mut requests_c, acked_c) = fake_client(3);
        starts.send(Ok(exit_c.clone())).expect("supervisor runs");
        for _ in 0..2 {
            let ping = next_ping(&mut requests_c).await;
            pong(&exit_c, ping);
        }
        nym.ready().await.expect("ready on C");
        for second in 0..120 {
            acked_c.send_replace(Some(second * 1_000));
            tokio::time::sleep(one_second).await;
            while let Ok(request) = requests_c.try_recv() {
                if matches!(request, InputMessage::Regular { .. }) {
                    pong(&exit_c, request);
                }
            }
        }
        assert!(started.try_recv().is_err(), "C kept: no slower step");

        // 20 min after the second slowdown (10 min, doubled), a stream open: C kept; stream closed:
        // next ping in time → restarted at 80 ms
        let stream = nym.open_exit(uri).await.expect("stream while ready");
        while slowed_twice.elapsed() < Duration::from_secs(21 * 60) {
            let ping = next_ping(&mut requests_c).await;
            pong(&exit_c, ping);
        }
        assert!(started.try_recv().is_err(), "stream open: C kept");
        drop(stream);
        let ping = next_ping(&mut requests_c).await;
        pong(&exit_c, ping);
        assert_eq!(
            started.recv().await,
            Some(Schedule::Every(Duration::from_millis(80))),
            "start 4"
        );
        assert_eq!(
            *status.borrow(),
            NymStatus::Starting,
            "faster start ≠ failure"
        );

        nym.disconnect().await;
    }

    #[test]
    fn a_slowed_stream_takes_the_fastest_step_within_70_percent_of_what_the_link_carries() {
        // 80 ms stream = 33_750 B/s on the wire
        let cases = [
            (94_000, 1, "healthy link, queue plateaued"),
            (48_300, 1, "70% = 33_810 B/s"),
            (48_000, 2, "70% = 33_600 B/s"),
            (4_000, 2, "barely a link"),
        ];
        for (carried, step, case) in cases {
            let mut network = super::Network::new(RequestTiming::Hidden);
            network.slow_down(carried);
            assert_eq!(network.step, step, "{case}");
        }
    }

    #[test]
    fn restart_backoff_doubles_from_one_second_to_its_cap() {
        let pauses: Vec<u64> = [1, 2, 3, 4, 5, 6, 7, 1000]
            .map(|failures| backoff(failures).as_secs())
            .to_vec();
        assert_eq!(pauses, [1, 2, 4, 8, 16, 30, 30, 30]);
    }

    /// Live Nym mainnet (network): one cache directory across two runs
    ///
    /// - run 1 = cold: directory from nym-api, written to the cache; nothing else on disk (no keys)
    /// - run 2 = started from the cached directory, ready on its own self-ping
    #[tokio::test(flavor = "multi_thread")]
    async fn live_nym_cache_holds_the_directory_and_no_identity() {
        let _one_at_a_time = super::LIVE_TEST.lock().await;

        let dir = tempfile::tempdir().expect("temp dir");
        let config = NymConfig {
            cache: Some(dir.path().to_owned()),
            request_timing: RequestTiming::Hidden,
        };
        let on_disk = || {
            let mut names: Vec<String> = std::fs::read_dir(dir.path())
                .expect("cache directory")
                .map(|entry| entry.expect("directory entry").file_name())
                .map(|name| name.to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };

        let (_path, path_summaries) = watch::channel(PathSummary {
            status: PathStatus::Up,
            changes: 0,
        });
        let cold = std::time::Instant::now();
        let first = NymClient::start(config.clone(), path_summaries.clone());
        first.ready().await.expect("cold start");
        let cold = cold.elapsed();
        assert_eq!(
            *first.status().borrow(),
            NymStatus::Ready,
            "status after ready()"
        );
        // cache write = detached from the start: its last file awaited here
        let written = async {
            while !dir.path().join("topology.until").exists() {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(60), written)
            .await
            .expect("cache written within a minute of ready");
        assert_eq!(
            on_disk(),
            ["exits.json", "topology.json", "topology.until"],
            "directory snapshot and nothing else"
        );
        assert!(
            super::directory::load(dir.path()).await.is_some(),
            "directory inside its cutoff"
        );
        first.disconnect().await;
        assert_eq!(*first.status().borrow(), NymStatus::Stopped);

        let warm = std::time::Instant::now();
        let second = NymClient::start(config, path_summaries);
        second.ready().await.expect("warm start");
        let warm = warm.elapsed();
        second.disconnect().await;
        eprintln!("cold start {cold:?}, warm start {warm:?}");
    }
}
