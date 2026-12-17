//! In-process Nym client: TCP streams to any `host:port` through public exits, kept up by one
//! supervisor task from [`NymClient::start`] to [`NymClient::disconnect`]
//!
//! - one start = directory (cache, else nym-api) → one client, ephemeral identity → its first
//!   self-ping back → [`NymStatus::Ready`]
//! - `Ready` kept by self-pings: one missed = [`NymStatus::Stalled`], [`MIXNET_PING_MISSES`] = restart
//! - client gone, pings missed or network changed → [`NymStatus::Reconnecting`], restarted under
//!   capped backoff

mod directory;
mod exit;
#[cfg(any(target_os = "linux", target_os = "android"))]
mod socket;

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use directory::Directory;
use exit::{ExitClient, Exits};
pub use exit::{ExitError, ExitFailure, ExitStream};
use nym_sdk::mixnet::{MixnetClient, MixnetClientBuilder, NymTopology};
use nym_sdk::{ShutdownToken, ShutdownTracker};
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, MissedTickBehavior};
use tokio_util::sync::CancellationToken;

use crate::time::{
    MIXNET_PING_DEADLINE, MIXNET_PING_INTERVAL, MIXNET_PING_MISSES, MIXNET_RESTART_BACKOFF_MAX,
    MIXNET_RESTART_BACKOFF_MIN, MIXNET_STABLE_AFTER, MIXNET_START_ATTEMPT, MIXNET_TEARDOWN,
};

/// Directory refetched (→ exits, cache) this often while the client runs (the next rotation's
/// snapshot on disk well before the current one's cutoff)
const CACHE_REFRESH: Duration = Duration::from_secs(30 * 60);

/// `cache`: directory for the topology + exit list snapshot (`None` = both from nym-api at every
/// start); no key or identity is ever written
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NymConfig {
    pub cache: Option<PathBuf>,
}

/// `Ready` = a self-ping crossed the mixnet and came back within the last [`MIXNET_PING_INTERVAL`]
///
/// - `Stalled`: the last self-ping is overdue; streams still open, a restart follows the next miss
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
        let status = self.0.status.borrow().clone();
        f.debug_tuple("NymClient").field(&status).finish()
    }
}

/// `exit`: `Some` from a client's first returned self-ping until that client is given up
struct Inner {
    status: watch::Receiver<NymStatus>,
    exit: watch::Receiver<Option<ExitClient>>,
    stop: CancellationToken,
    network_changed: Arc<Notify>,
    supervisor: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for Inner {
    /// Last clone gone without [`NymClient::disconnect`]: the supervisor still takes the client down
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

/// Ephemeral client routing on `topology` first, its tasks cancelled with `tasks`
async fn connect(topology: NymTopology, tasks: ShutdownTracker) -> Result<MixnetClient, NymError> {
    let boxed = |error: nym_sdk::Error| NymError::Client(Box::new(error));
    let builder = MixnetClientBuilder::new_ephemeral()
        .custom_topology_provider(directory::provider(topology)?)
        .custom_shutdown(tasks);
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let builder = builder.with_connection_fd_callback(Arc::new(socket::bound_unacknowledged));
    let client = builder.build().map_err(boxed)?;
    client.connect_to_mixnet().await.map_err(boxed)
}

/// One start: directory (`cache` while `trust_cache`, else nym-api) → client → reply router
///
/// - failed or dropped before the client is up: `abandoned` cancels every task it had spawned
///   (no client to `disconnect` yet)
async fn bring_up(cache: Option<&Path>, trust_cache: bool) -> Result<ExitClient, NymError> {
    crate::ensure_default_crypto_provider();
    let cached = match cache {
        Some(dir) if trust_cache => directory::load(dir).await,
        _ => None,
    };
    let (directory, fetched) = match cached {
        Some(directory) => (directory, false),
        None => (directory::fetch().await?, true),
    };
    let exits = Exits::new(directory.exits.clone(), rand::make_rng()).ok_or(ExitError::NoExits)?;
    let abandoned = CancellationToken::new();
    let cancelled_with = ShutdownToken::new_from_tokio_token(abandoned.clone());
    let tasks = ShutdownTracker::new_from_external_shutdown_token(cancelled_with);
    let abandoned = abandoned.drop_guard();
    let client = connect(directory.topology.clone(), tasks).await?;
    abandoned.disarm();
    let exit = ExitClient::start(client, exits);
    let unstored = fetched.then_some(directory);
    tokio::spawn(keep_directory(
        exit.clone(),
        cache.map(Path::to_owned),
        unstored,
    ));
    Ok(exit)
}

/// Until `exit`'s client is gone: `unstored` → `cache` at once, then a refetch (→ `exit`'s exits,
/// `cache`) every [`CACHE_REFRESH`]
///
/// - started from the cache (`unstored` = `None`): first refetch at once (its exits = up to a rotation old)
async fn keep_directory(exit: ExitClient, cache: Option<PathBuf>, unstored: Option<Directory>) {
    let mut unstored = unstored;
    loop {
        let directory = match unstored.take() {
            Some(directory) => Some(directory),
            None => match directory::fetch().await {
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
            && let Err(error) = directory::store(dir, directory).await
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

/// How one client's time under [`hold`] ended; `ready_for` = since its first returned self-ping
struct Held {
    ready_for: Option<Duration>,
    end: End,
}

enum End {
    Stopped,
    NetworkChanged,
    Lost(String),
}

/// `up` for as long as it proves a round trip: self-ping at once, then every
/// [`MIXNET_PING_INTERVAL`], a miss retried at once
///
/// - first ping back: `up` → `exit` (streams open from here), `Ready`
/// - one miss while ready: `Stalled`; [`MIXNET_PING_MISSES`] in a row: lost
async fn hold(
    up: &ExitClient,
    stop: &CancellationToken,
    network_changed: &Notify,
    status: &watch::Sender<NymStatus>,
    exit: &watch::Sender<Option<ExitClient>>,
) -> Held {
    let mut ready_since: Option<Instant> = None;
    let mut misses = 0;
    let mut pings = tokio::time::interval(MIXNET_PING_INTERVAL);
    pings.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // registered once, up front: a change between two pings is not missed (`notify_waiters`)
    let network_changed = network_changed.notified();
    tokio::pin!(network_changed);
    network_changed.as_mut().enable();
    let end = loop {
        let pinged = async {
            pings.tick().await;
            tokio::time::timeout(MIXNET_PING_DEADLINE, up.ping()).await
        };
        let pinged = tokio::select! {
            () = stop.cancelled() => break End::Stopped,
            () = up.ended() => break End::Lost("nym client stopped".to_owned()),
            () = &mut network_changed => break End::NetworkChanged,
            pinged = pinged => pinged,
        };
        match pinged {
            Ok(Ok(())) => {
                misses = 0;
                if ready_since.is_none() {
                    ready_since = Some(Instant::now());
                    exit.send_replace(Some(up.clone()));
                }
                status.send_if_modified(|status| {
                    std::mem::replace(status, NymStatus::Ready) != NymStatus::Ready
                });
            }
            Ok(Err(_disconnected)) => break End::Lost("nym client stopped".to_owned()),
            Err(_overdue) => {
                misses += 1;
                if misses >= MIXNET_PING_MISSES {
                    let waited = MIXNET_PING_DEADLINE;
                    break End::Lost(format!("{misses} self-pings unanswered, {waited:?} each"));
                }
                if ready_since.is_some() {
                    status.send_replace(NymStatus::Stalled);
                }
                pings.reset_immediately();
            }
        }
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
/// - a failed or timed-out `start` = `Reconnecting` too; nothing here gives up
/// - `start(trust_cache)`: `false` after a start that never got ready (its directory = suspect)
/// - failure count cleared by a client ready for [`MIXNET_STABLE_AFTER`], or by a network change
///   (which also ends a backoff pause)
async fn supervise<S, F>(
    mut start: S,
    stop: CancellationToken,
    network_changed: Arc<Notify>,
    status: watch::Sender<NymStatus>,
    exit: watch::Sender<Option<ExitClient>>,
) where
    S: FnMut(bool) -> F,
    F: Future<Output = Result<ExitClient, NymError>>,
{
    let mut failures = 0;
    let mut trust_cache = true;
    loop {
        let starting = tokio::time::timeout(MIXNET_START_ATTEMPT, start(trust_cache));
        trust_cache = false;
        let (cause, lost) = match stop.run_until_cancelled(starting).await {
            None => break,
            Some(Err(_elapsed)) => (
                NymError::StartTimeout(MIXNET_START_ATTEMPT).to_string(),
                None,
            ),
            Some(Ok(Err(error))) => (error.to_string(), None),
            Some(Ok(Ok(up))) => {
                let held = hold(&up, &stop, &network_changed, &status, &exit).await;
                exit.send_replace(None);
                trust_cache = held.ready_for.is_some();
                let settled = held.ready_for >= Some(MIXNET_STABLE_AFTER);
                let cause = match held.end {
                    End::Stopped => {
                        disconnect(up).await;
                        break;
                    }
                    End::NetworkChanged => {
                        failures = 0;
                        "network changed".to_owned()
                    }
                    End::Lost(cause) => {
                        if settled {
                            failures = 0;
                        }
                        cause
                    }
                };
                (cause, Some(up))
            }
        };
        failures += 1;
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
            () = network_changed.notified() => failures = 0,
            () = tokio::time::sleep(backoff(failures)) => {}
        }
    }
    status.send_replace(NymStatus::Stopped);
}

impl NymClient {
    /// Returns at once (within a tokio runtime): the client starts in the background and is
    /// restarted whenever it is lost, until [`Self::disconnect`]
    pub fn start(config: NymConfig) -> Self {
        let cache = config.cache;
        Self::supervised(move |trust_cache| {
            let cache = cache.clone();
            async move { bring_up(cache.as_deref(), trust_cache).await }
        })
    }

    fn supervised<S, F>(start: S) -> Self
    where
        S: FnMut(bool) -> F + Send + 'static,
        F: Future<Output = Result<ExitClient, NymError>> + Send + 'static,
    {
        let (status_tx, status) = watch::channel(NymStatus::Starting);
        let (exit_tx, exit) = watch::channel(None);
        let stop = CancellationToken::new();
        let network_changed = Arc::new(Notify::new());
        let supervising = supervise(
            start,
            stop.clone(),
            network_changed.clone(),
            status_tx,
            exit_tx,
        );
        Self(Arc::new(Inner {
            status,
            exit,
            stop,
            network_changed,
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

    /// Device moved to another network: the running client's sockets belong to the old one, so it
    /// is replaced at once (no wait for a missed self-ping), any backoff pause cut short
    pub fn network_changed(&self) {
        self.0.network_changed.notify_waiters();
    }

    /// Proven exit client; a start or restart waited out (the caller's deadline bounds the wait)
    async fn exit(&self) -> Result<ExitClient, NymError> {
        let mut exit = self.0.exit.clone();
        match exit.wait_for(Option::is_some).await {
            Ok(running) => (*running).clone().ok_or(NymError::Stopped),
            Err(_supervisor_ended) => Err(NymError::Stopped),
        }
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
    use tokio::sync::mpsc;

    use super::exit::tests::{fake_client, pong};
    use super::{ExitClient, ExitError, NymClient, NymConfig, NymError, NymStatus, backoff};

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
    /// - start never answers → timed out; start fails → retried; up ≠ ready until a self-ping returns
    /// - ready: one missed ping = stalled (streams still open), two = replaced
    /// - `trusted` = each start's `trust_cache`: off after a start that never got ready
    #[tokio::test(start_paused = true)]
    async fn ready_is_earned_by_self_pings_and_a_client_that_stops_proving_itself_is_replaced() {
        let (starts, scripted) = mpsc::unbounded_channel::<Result<ExitClient, NymError>>();
        let scripted = Arc::new(tokio::sync::Mutex::new(scripted));
        let (trusts, mut trusted) = mpsc::unbounded_channel::<bool>();
        let nym = NymClient::supervised(move |trust_cache| {
            trusts.send(trust_cache).expect("test holds the receiver");
            let scripted = scripted.clone();
            async move {
                scripted
                    .lock()
                    .await
                    .recv()
                    .await
                    .expect("a scripted start")
            }
        });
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
        assert_eq!(
            trusted.recv().await,
            Some(true),
            "start 1 may use the cache"
        );

        // start 2: fails
        starts
            .send(Err(NymError::Exit(ExitError::NoExits)))
            .expect("supervisor runs");
        status.changed().await.expect("supervisor runs");
        assert_eq!(
            *status.borrow_and_update(),
            NymStatus::Reconnecting {
                attempt: 2,
                cause: "exit path: no network requester behind a gateway of the current topology"
                    .into(),
            }
        );
        assert_eq!(trusted.recv().await, Some(false), "start 2 after a failure");

        // start 3: client A up, ready only once its first self-ping is back
        let (exit_a, mut requests_a) = fake_client(1);
        starts.send(Ok(exit_a.clone())).expect("supervisor runs");
        let ping = requests_a.recv().await.expect("A's first self-ping");
        assert!(
            matches!(*status.borrow(), NymStatus::Reconnecting { attempt: 2, .. }),
            "up without a returned ping is not ready: {:?}",
            *status.borrow()
        );
        pong(&exit_a, ping);
        nym.ready().await.expect("ready after A's first pong");
        assert_eq!(*status.borrow_and_update(), NymStatus::Ready);
        assert_eq!(trusted.recv().await, Some(false), "start 3 after a failure");
        let _stream_a = nym
            .open_exit(uri.clone())
            .await
            .expect("stream while ready");
        assert!(
            requests_a.recv().await.is_some(),
            "Connect sent through client A"
        );

        // A's next ping unanswered: stalled, streams still open; its retry answered: ready again
        let _unanswered = next_ping(&mut requests_a).await;
        status.changed().await.expect("supervisor runs");
        assert_eq!(*status.borrow_and_update(), NymStatus::Stalled);
        let retry = next_ping(&mut requests_a).await;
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
        pong(&exit_a, retry);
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
                cause: "2 self-pings unanswered, 10s each".into(),
            }
        );

        // start 4: client B ready, then gone within the minute: the failure count stands
        assert_eq!(
            trusted.recv().await,
            Some(true),
            "start 4 after a ready client"
        );
        let (exit_b, mut requests_b) = fake_client(2);
        starts.send(Ok(exit_b.clone())).expect("supervisor runs");
        let ping = requests_b.recv().await.expect("B's first self-ping");
        pong(&exit_b, ping);
        nym.ready().await.expect("ready after B's first pong");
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

        // start 5: client C ready, then the network changes: replaced at once, count cleared
        assert_eq!(
            trusted.recv().await,
            Some(true),
            "start 5 after a ready client"
        );
        let (exit_c, mut requests_c) = fake_client(3);
        starts.send(Ok(exit_c.clone())).expect("supervisor runs");
        let ping = requests_c.recv().await.expect("C's first self-ping");
        pong(&exit_c, ping);
        nym.ready().await.expect("ready after C's first pong");
        assert_eq!(*status.borrow_and_update(), NymStatus::Ready);
        nym.network_changed();
        status.changed().await.expect("supervisor runs");
        assert_eq!(
            *status.borrow_and_update(),
            NymStatus::Reconnecting {
                attempt: 1,
                cause: "network changed".into(),
            }
        );

        nym.disconnect().await;
        assert_eq!(*status.borrow_and_update(), NymStatus::Stopped);
        let ready = nym.ready().await;
        assert!(matches!(ready, Err(NymError::Stopped)), "{ready:?}");
        let late = nym.open_exit(uri).await.map(|_stream| ());
        assert!(matches!(late, Err(NymError::Stopped)), "{late:?}");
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

        let cold = std::time::Instant::now();
        let first = NymClient::start(config.clone());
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
        let second = NymClient::start(config);
        second.ready().await.expect("warm start");
        let warm = warm.elapsed();
        second.disconnect().await;
        eprintln!("cold start {cold:?}, warm start {warm:?}");
    }
}
