//! In-process Nym client: TCP streams to any `host:port` through public exits, kept up by one
//! supervisor task from [`NymClient::start`] to [`NymClient::disconnect`]
//!
//! - one start = session client (keys, gateway registration + topology snapshot on disk), then exit
//!   client (ephemeral identity, carries every stream) on its topology → [`NymStatus::Ready`]
//! - either client gone → [`NymStatus::Reconnecting`], both restarted under capped backoff

mod cache;
mod exit;

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

pub use exit::{ExitError, ExitFailure, ExitStream};
use nym_sdk::mixnet::{MixnetClient, MixnetClientBuilder, NymTopology, StoragePaths};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_util::sync::{CancellationToken, DropGuard};

use crate::time::{MIXNET_RESTART_BACKOFF_MAX, MIXNET_RESTART_BACKOFF_MIN, MIXNET_START_ATTEMPT};

/// Cache rewritten this often while the client runs (a snapshot of the next rotation on disk well
/// before the current one's cutoff)
const CACHE_REFRESH: Duration = Duration::from_secs(30 * 60);

/// Keys + gateway registration under `NymConfig.cache` (nym-sdk's own on-disk storage)
const IDENTITY_DIR: &str = "identity";

/// `cache`: directory for keys, gateway registration + topology snapshot (`None` = nothing on disk,
/// cold start every time)
#[derive(Debug, Clone, Default)]
pub struct NymConfig {
    pub cache: Option<PathBuf>,
}

/// `Ready` = a stream opens now; every other state = [`NymClient::open_exit`] waits or fails
///
/// - `Reconnecting`: `attempt` consecutive failed starts / lost clients, the last one's `cause`
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NymStatus {
    Starting,
    Ready,
    Reconnecting { attempt: u32, cause: String },
    Stopped,
}

impl fmt::Display for NymStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Starting => f.write_str("starting"),
            Self::Ready => f.write_str("ready"),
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

struct Inner {
    status: watch::Receiver<NymStatus>,
    /// `Some` exactly while `Ready`
    exit: watch::Receiver<Option<exit::ExitClient>>,
    stop: CancellationToken,
    supervisor: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for Inner {
    /// Last clone gone without [`NymClient::disconnect`]: the supervisor still takes both clients down
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

/// Both clients of one start
struct Up {
    exit: exit::ExitClient,
    session: Session,
}

/// Task owning the session client: `halt` dropped → it disconnects, `gone` = it has (or it died)
struct Session {
    halt: DropGuard,
    gone: CancellationToken,
}

impl Up {
    /// Resolves once either client is gone, with which
    async fn lost(&self) -> &'static str {
        tokio::select! {
            () = self.session.gone.cancelled() => "session client stopped",
            () = self.exit.ended() => "exit client stopped",
        }
    }

    async fn disconnect(self) {
        drop(self.session.halt);
        self.session.gone.cancelled().await;
        self.exit.disconnect().await;
    }
}

/// Client up: persistent identity under `identity` (`None` = ephemeral), routes from `snapshot`
/// first (`None` = topology fetched from nym-api)
async fn connect(
    identity: Option<&Path>,
    snapshot: Option<NymTopology>,
) -> Result<MixnetClient, NymError> {
    let boxed = |error: nym_sdk::Error| NymError::Client(Box::new(error));
    // one body per storage type (the builder = generic over it)
    macro_rules! up {
        ($builder:expr) => {{
            let mut builder = $builder;
            if let Some(snapshot) = snapshot {
                builder = builder.custom_topology_provider(cache::provider(snapshot)?);
            }
            builder
                .build()
                .map_err(boxed)?
                .connect_to_mixnet()
                .await
                .map_err(boxed)
        }};
    }
    match identity {
        Some(dir) => {
            let paths = StoragePaths::new_from_dir(dir).map_err(boxed)?;
            up!(MixnetClientBuilder::new_with_default_storage(paths)
                .await
                .map_err(boxed)?)
        }
        None => up!(MixnetClientBuilder::new_ephemeral()),
    }
}

/// One start: cache → session client → exit client on the session client's topology
async fn bring_up(cache: Option<&Path>) -> Result<Up, NymError> {
    crate::ensure_default_crypto_provider();
    let snapshot = match cache {
        Some(dir) => cache::load(dir).await,
        None => None,
    };
    let identity = cache.map(|dir| dir.join(IDENTITY_DIR));
    if let Some(dir) = &identity {
        cache::ensure_dir(dir).await?;
    }
    let client = connect(identity.as_deref(), snapshot).await?;
    let topology = client
        .read_current_route_provider()
        .map(|routes| routes.topology);
    // session client in its task from here on: a failed or dropped start still disconnects it
    let (halt, gone) = (CancellationToken::new(), CancellationToken::new());
    tokio::spawn(hold_session(
        client,
        cache.map(Path::to_owned),
        halt.clone(),
        gone.clone().drop_guard(),
    ));
    let session = Session {
        halt: halt.drop_guard(),
        gone,
    };
    match start_exit(topology).await {
        Ok(exit) => Ok(Up { exit, session }),
        Err(error) => {
            drop(session.halt);
            session.gone.cancelled().await;
            Err(error)
        }
    }
}

/// Exit client routing on `topology` (the session client's: no second topology fetch)
async fn start_exit(topology: Option<Arc<NymTopology>>) -> Result<exit::ExitClient, NymError> {
    let topology = topology.ok_or(ExitError::NoTopology)?;
    let client = connect(None, Some((*topology).clone())).await?;
    Ok(exit::ExitClient::start(client).await?)
}

/// Owns the session client until `halt` or its own death, then disconnects it and drops `gone`
///
/// - `cache` rewritten at once + every [`CACHE_REFRESH`] (detached: a slow nym-api delays nothing)
async fn hold_session(
    client: MixnetClient,
    cache: Option<PathBuf>,
    halt: CancellationToken,
    gone: DropGuard,
) {
    let died = client.cancellation_token();
    let mut refresh = tokio::time::interval(CACHE_REFRESH);
    loop {
        tokio::select! {
            () = halt.cancelled() => break,
            () = died.cancelled() => break,
            _ = refresh.tick(), if cache.is_some() => {
                let topology = client.read_current_route_provider().map(|routes| routes.topology);
                if let (Some(dir), Some(topology)) = (cache.clone(), topology) {
                    tokio::spawn(async move {
                        if let Err(error) = cache::store(&dir, &topology).await {
                            tracing::debug!(%error, "nym cache not rewritten");
                        }
                    });
                }
            }
        }
    }
    client.disconnect().await;
    drop(gone);
}

/// Pause before the start that follows `failures` consecutive failures
fn backoff(failures: u32) -> Duration {
    let doublings = failures.saturating_sub(1);
    let factor = 2u32.saturating_pow(doublings);
    MIXNET_RESTART_BACKOFF_MIN
        .saturating_mul(factor)
        .min(MIXNET_RESTART_BACKOFF_MAX)
}

/// Until `stop`: `start` → `Ready` → a client lost → `Reconnecting` → [`backoff`] → `start` again
///
/// - a failed or timed-out `start` = `Reconnecting` too; nothing here gives up
async fn supervise<S, F>(
    mut start: S,
    stop: CancellationToken,
    status: watch::Sender<NymStatus>,
    exit: watch::Sender<Option<exit::ExitClient>>,
) where
    S: FnMut() -> F,
    F: Future<Output = Result<Up, NymError>>,
{
    let mut failures = 0;
    loop {
        let starting = tokio::time::timeout(MIXNET_START_ATTEMPT, start());
        let (cause, lost) = match stop.run_until_cancelled(starting).await {
            None => break,
            Some(Err(_elapsed)) => (
                NymError::StartTimeout(MIXNET_START_ATTEMPT).to_string(),
                None,
            ),
            Some(Ok(Err(error))) => (error.to_string(), None),
            Some(Ok(Ok(up))) => {
                failures = 0;
                exit.send_replace(Some(up.exit.clone()));
                status.send_replace(NymStatus::Ready);
                let lost = stop.run_until_cancelled(up.lost()).await;
                exit.send_replace(None);
                match lost {
                    None => {
                        up.disconnect().await;
                        break;
                    }
                    Some(cause) => (cause.to_owned(), Some(up)),
                }
            }
        };
        failures += 1;
        tracing::warn!(attempt = failures, %cause, "nym client down, restarting");
        status.send_replace(NymStatus::Reconnecting {
            attempt: failures,
            cause,
        });
        if let Some(up) = lost {
            up.disconnect().await;
        }
        let paused = tokio::time::sleep(backoff(failures));
        if stop.run_until_cancelled(paused).await.is_none() {
            break;
        }
    }
    status.send_replace(NymStatus::Stopped);
}

impl NymClient {
    /// Returns at once (within a tokio runtime): both clients start in the background and are
    /// restarted whenever one is lost, until [`Self::disconnect`]
    pub fn start(config: NymConfig) -> Self {
        let cache = config.cache;
        Self::supervised(move || {
            let cache = cache.clone();
            async move { bring_up(cache.as_deref()).await }
        })
    }

    fn supervised<S, F>(start: S) -> Self
    where
        S: FnMut() -> F + Send + 'static,
        F: Future<Output = Result<Up, NymError>> + Send + 'static,
    {
        let (status_tx, status) = watch::channel(NymStatus::Starting);
        let (exit_tx, exit) = watch::channel(None);
        let stop = CancellationToken::new();
        let supervisor = tokio::spawn(supervise(start, stop.clone(), status_tx, exit_tx));
        Self(Arc::new(Inner {
            status,
            exit,
            stop,
            supervisor: Mutex::new(Some(supervisor)),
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

    /// Running exit client; a start or restart waited out (the caller's deadline bounds the wait)
    async fn exit(&self) -> Result<exit::ExitClient, NymError> {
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

    /// Both clients down, status `Stopped`: open streams end, every clone's next stream fails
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

    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    use super::{ExitError, NymClient, NymConfig, NymError, NymStatus, Session, Up, backoff};

    /// Supervisor over scripted starts (paused clock, fake clients): the whole life of one client
    ///
    /// - start never answers → timed out; start fails → retried; client lost → replaced
    /// - streams: wait out a start, open through the running exit client only, fail once stopped
    #[tokio::test(start_paused = true)]
    async fn a_failed_start_is_retried_and_a_lost_client_replaced_until_disconnect() {
        let (starts, scripted) = mpsc::unbounded_channel::<Result<Up, NymError>>();
        let scripted = Arc::new(tokio::sync::Mutex::new(scripted));
        let nym = NymClient::supervised(move || {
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

        // start 3: both clients up
        let (exit_a, mut requests_a) = super::exit::tests::fake_client(1);
        let session_a = CancellationToken::new();
        let up = Up {
            exit: exit_a,
            session: Session {
                halt: session_a.clone().drop_guard(),
                gone: session_a.clone(),
            },
        };
        starts.send(Ok(up)).expect("supervisor runs");
        nym.ready().await.expect("ready after start 3");
        assert_eq!(*status.borrow_and_update(), NymStatus::Ready);
        let _stream_a = nym
            .open_exit(uri.clone())
            .await
            .expect("stream while ready");
        assert!(
            requests_a.recv().await.is_some(),
            "Connect sent through exit client A"
        );

        // exit client A lost: the surviving session client taken down with it
        drop(requests_a);
        status.changed().await.expect("supervisor runs");
        assert_eq!(
            *status.borrow_and_update(),
            NymStatus::Reconnecting {
                attempt: 1,
                cause: "exit client stopped".into(),
            }
        );
        session_a.cancelled().await;

        // start 4: both clients up again, streams go through the new exit client
        let (exit_b, mut requests_b) = super::exit::tests::fake_client(2);
        let session_b = CancellationToken::new();
        let up = Up {
            exit: exit_b,
            session: Session {
                halt: session_b.clone().drop_guard(),
                gone: session_b.clone(),
            },
        };
        starts.send(Ok(up)).expect("supervisor runs");
        nym.ready().await.expect("ready after start 4");
        assert_eq!(*status.borrow_and_update(), NymStatus::Ready);
        let _stream_b = nym
            .open_exit(uri.clone())
            .await
            .expect("stream while ready");
        assert!(
            requests_b.recv().await.is_some(),
            "Connect sent through exit client B"
        );

        // session client B lost
        session_b.cancel();
        status.changed().await.expect("supervisor runs");
        assert_eq!(
            *status.borrow_and_update(),
            NymStatus::Reconnecting {
                attempt: 1,
                cause: "session client stopped".into(),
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
    /// - run 1 = cold: identity + gateway registered, topology snapshot + cutoff written
    /// - run 2 = the same identity keys (read from disk, not regenerated), started from the snapshot
    #[tokio::test(flavor = "multi_thread")]
    async fn live_nym_cache_keeps_the_identity_across_runs() {
        let _one_at_a_time = super::LIVE_TEST.lock().await;

        let dir = tempfile::tempdir().expect("temp dir");
        let config = NymConfig {
            cache: Some(dir.path().to_owned()),
        };
        let public_keys = || {
            let mut keys: Vec<(std::ffi::OsString, Vec<u8>)> =
                std::fs::read_dir(dir.path().join("identity"))
                    .expect("identity directory")
                    .map(|entry| entry.expect("directory entry"))
                    .filter(|entry| entry.file_name().to_string_lossy().starts_with("public_"))
                    .map(|entry| {
                        let key = std::fs::read(entry.path()).expect("public key file");
                        (entry.file_name(), key)
                    })
                    .collect();
            keys.sort();
            keys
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
        let cached: Vec<bool> = ["topology.json", "topology.until", "identity"]
            .map(|name| dir.path().join(name).exists())
            .to_vec();
        assert_eq!(cached, [true; 3], "snapshot, cutoff, identity on disk");
        assert!(
            super::cache::load(dir.path()).await.is_some(),
            "snapshot inside its cutoff"
        );
        let session = public_keys();
        assert!(!session.is_empty(), "public keys on disk");
        first.disconnect().await;
        assert_eq!(*first.status().borrow(), NymStatus::Stopped);

        let warm = std::time::Instant::now();
        let second = NymClient::start(config);
        second.ready().await.expect("warm start");
        let warm = warm.elapsed();
        assert_eq!(public_keys(), session, "same identity from the cache");
        second.disconnect().await;
        eprintln!("cold start {cold:?}, warm start {warm:?}");
    }
}
