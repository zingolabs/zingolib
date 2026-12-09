//! v2 call framing over Nym streams (draft ZIP "Transports", `TRANSPORT_NYM`): one stream-mode nym
//! client, one stream per call, straight to an indexer's Nym address (no exit, no TLS)
//!
//! - stream = method byte, one Length-Prefixed-Message (sent with the stream's `Open`: no wait for
//!   its ack); network = `genesis_hash` in `GetServerInfo`, checked by the caller
//! - answer = Length-Prefixed-Messages, then a status frame (`0x80` + gRPC code)
//! - open call = a keepalive frame from the client at least every 30 s (server ends a call silent
//!   for 90 s; Nym has no stream close, so no more keepalives = the only cancel)
//! - Sphinx = end-to-end encryption to the indexer's key; the dialled address authenticates it
//! - sender tag = one per (identity, server address), never rotated by nym-sdk: an unlinkable
//!   request = a one-use identity ([`NymClient::call_unlinkable`])

mod cache;
mod exit;

use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::Duration;

pub use exit::{ExitError, ExitFailure, ExitStream};
pub use nym_sdk::mixnet::Recipient;
use nym_sdk::mixnet::{MixnetClient, MixnetClientBuilder, MixnetStream, NymTopology, StoragePaths};
use rand::RngExt as _;
use tokio::io::{AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, ReadHalf};
use tokio::sync::{Mutex, mpsc, watch};
use tokio::task::JoinHandle;

/// Status frame flag (then one byte, the gRPC code)
const STATUS_FLAG: u8 = 0x80;

/// Keepalive frame: flag `0x40`, length 0
const KEEPALIVE: [u8; 5] = [0x40, 0, 0, 0, 0];

/// Gap between a call's keepalives, drawn per frame (ZIP: at least every 30 s, each call timed
/// independently with jitter; the margin = mixnet transit)
const KEEPALIVE_GAP: RangeInclusive<Duration> = Duration::from_secs(15)..=Duration::from_secs(24);

/// Largest response message accepted (one v2 block with its tree nodes: far under this)
const MAX_MESSAGE: usize = 32 << 20;

/// Cache rewritten this often while the client runs (a snapshot of the next rotation on disk well
/// before the current one's cutoff)
const CACHE_REFRESH: Duration = Duration::from_secs(30 * 60);

/// Keys + gateway registration under `NymConfig.cache` (nym-sdk's own on-disk storage)
const IDENTITY_DIR: &str = "identity";

// TODO: upstream issue into nym (per-stream sender tag), then clean this up
// - nym-sdk = one tag per (identity, address), no rotation (nym-client-core `message_handler.rs`
//   `get_or_create_sender_tag`)
/// One-use identities started ahead of need ([`NymClient::call_unlinkable`] takes one per call)
const SPARE_IDENTITIES: usize = 4;

/// Everything about Nym a wallet sets
#[derive(Debug, Clone, Default)]
pub struct NymConfig {
    /// Directory for keys, gateway registration and topology (`None` = ephemeral, cold start)
    pub cache: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NymStatus {
    /// Cache read from disk
    Loading,
    /// Gateway connection + registration
    Connecting,
    Ready,
    /// Start failed, with its reason
    Failed(String),
}

/// The wallet's connection to the mixnet, shared by every clone; each [`Self::call`] = one stream
#[derive(Clone)]
pub struct NymClient(Arc<Inner>);

struct Inner {
    cache: Option<PathBuf>,
    status: watch::Sender<NymStatus>,
    client: Mutex<Option<MixnetClient>>,
    /// One-use identities, started ahead of need (`None` = on a one-use identity, or disconnected)
    spares: Mutex<Option<mpsc::Receiver<MixnetClient>>>,
    /// Message-mode identity of the exit path, started by the first [`NymClient::open_exit`]
    exit: Mutex<Option<exit::ExitClient>>,
    /// Start, cache refresh, spare starts
    tasks: std::sync::Mutex<Vec<JoinHandle<()>>>,
}

#[derive(Debug, thiserror::Error)]
pub enum NymError {
    #[error("nym client: {0}")]
    Client(Box<nym_sdk::Error>),
    #[error("nym client start: {0}")]
    Start(String),
    #[error("opening a stream to {to}: {source}")]
    Open {
        to: String,
        source: Box<nym_sdk::Error>,
    },
    #[error("nym stream: {0}")]
    Io(#[from] std::io::Error),
    #[error("call ended with gRPC status {0}")]
    Status(u8),
    #[error("stream ended before its status frame")]
    Truncated,
    #[error("response message of {0} bytes")]
    Oversized(usize),
    #[error("nym client disconnected")]
    Disconnected,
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

impl Inner {
    fn new(
        cache: Option<PathBuf>,
        status: NymStatus,
        client: Option<MixnetClient>,
        spares: Option<mpsc::Receiver<MixnetClient>>,
    ) -> Self {
        Self {
            cache,
            status: watch::Sender::new(status),
            client: Mutex::new(client),
            spares: Mutex::new(spares),
            exit: Mutex::new(None),
            tasks: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// Topology the running client routes on
    async fn topology(&self) -> Option<Arc<NymTopology>> {
        let client = self.client.lock().await;
        Some(client.as_ref()?.read_current_route_provider()?.topology)
    }

    async fn start(&self) -> Result<(), NymError> {
        crate::ensure_default_crypto_provider();
        let snapshot = match &self.cache {
            Some(dir) => cache::load(dir).await,
            None => None,
        };
        self.status.send_replace(NymStatus::Connecting);
        let identity = self.cache.as_ref().map(|dir| dir.join(IDENTITY_DIR));
        if let Some(dir) = &identity {
            tokio::fs::create_dir_all(dir)
                .await
                .map_err(|source| NymError::Cache {
                    path: dir.clone(),
                    source,
                })?;
        }
        let client = connect(identity.as_deref(), snapshot).await?;
        *self.client.lock().await = Some(client);
        Ok(())
    }

    async fn refresh_cache(&self) -> Result<(), NymError> {
        let Some(dir) = &self.cache else {
            return Ok(());
        };
        let topology = self.topology().await.ok_or(NymError::Disconnected)?;
        cache::store(dir, &topology).await
    }

    /// The session client + every unused spare
    fn take_clients(&mut self) -> Vec<MixnetClient> {
        let mut clients: Vec<_> = self.client.get_mut().take().into_iter().collect();
        if let Some(mut spares) = self.spares.get_mut().take() {
            spares.close();
            while let Ok(spare) = spares.try_recv() {
                clients.push(spare);
            }
        }
        clients
    }
}

impl Drop for Inner {
    /// Clients disconnected on the runtime, if one is left (a one-use identity ends here, with its
    /// last call)
    fn drop(&mut self) {
        let tasks = self
            .tasks
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        tasks.drain(..).for_each(|task| task.abort());
        let clients = self.take_clients();
        if let (false, Ok(runtime)) = (clients.is_empty(), tokio::runtime::Handle::try_current()) {
            runtime.spawn(async move {
                for client in clients {
                    client.disconnect().await;
                }
            });
        }
    }
}

/// `starting`'s cache rewritten every [`CACHE_REFRESH`], until its last clone drops
///
/// - failures left to the next round ([`NymClient::refresh_cache`] reports them)
async fn keep_cache(starting: Weak<Inner>) {
    loop {
        let Some(inner) = starting.upgrade() else {
            return;
        };
        let _ = inner.refresh_cache().await;
        drop(inner);
        tokio::time::sleep(CACHE_REFRESH).await;
    }
}

/// One-use identities into `spares`, each started once a slot frees up, on the session client's
/// current topology (no fetch of their own)
async fn start_spares(session: Weak<Inner>, spares: mpsc::Sender<MixnetClient>) {
    const RETRY: Duration = Duration::from_secs(5);
    loop {
        let Ok(slot) = spares.reserve().await else {
            return;
        };
        let Some(inner) = session.upgrade() else {
            return;
        };
        let snapshot = inner.topology().await.map(|topology| (*topology).clone());
        drop(inner);
        match connect(None, snapshot).await {
            Ok(spare) => slot.send(spare),
            Err(_) => tokio::time::sleep(RETRY).await,
        }
    }
}

impl NymClient {
    /// Returns at once: cache load, gateway connection and the spares all start in the background
    /// (within a tokio runtime)
    pub fn start(config: NymConfig) -> Self {
        let (spare_slots, spares) = mpsc::channel(SPARE_IDENTITIES);
        let inner = Arc::new(Inner::new(
            config.cache,
            NymStatus::Loading,
            None,
            Some(spares),
        ));
        let starting = Arc::downgrade(&inner);
        let start = tokio::spawn(async move {
            let Some(inner) = starting.upgrade() else {
                return;
            };
            let started = inner.start().await;
            let status = match &started {
                Ok(()) => NymStatus::Ready,
                Err(error) => NymStatus::Failed(error.to_string()),
            };
            inner.status.send_replace(status);
            if started.is_err() {
                return;
            }
            let mut tasks = Vec::new();
            if inner.cache.is_some() {
                tasks.push(tokio::spawn(keep_cache(Arc::downgrade(&inner))));
            }
            tasks.push(tokio::spawn(start_spares(
                Arc::downgrade(&inner),
                spare_slots,
            )));
            inner
                .tasks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .extend(tasks);
        });
        inner
            .tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(start);
        Self(inner)
    }

    /// Resolves once the client is up; `Err` = the start's failure
    pub async fn ready(&self) -> Result<(), NymError> {
        let mut status = self.0.status.subscribe();
        let settled =
            |status: &NymStatus| !matches!(status, NymStatus::Loading | NymStatus::Connecting);
        let status = status
            .wait_for(settled)
            .await
            .map_err(|_| NymError::Disconnected)?;
        match &*status {
            NymStatus::Failed(reason) => Err(NymError::Start(reason.clone())),
            _ => Ok(()),
        }
    }

    pub fn status(&self) -> watch::Receiver<NymStatus> {
        self.0.status.subscribe()
    }

    /// The running client's topology + its key rotation's cutoff written to the cache now (also
    /// every `CACHE_REFRESH` while running); no cache configured = nothing to do
    pub async fn refresh_cache(&self) -> Result<(), NymError> {
        self.ready().await?;
        self.0.refresh_cache().await
    }

    /// Next spare as a one-use identity (no spare pool of its own), disconnected once it and its
    /// calls drop
    async fn one_use(&self) -> Result<NymClient, NymError> {
        self.ready().await?;
        let mut spares = self.0.spares.lock().await;
        let spares = spares.as_mut().ok_or(NymError::Disconnected)?;
        let spare = spares.recv().await.ok_or(NymError::Disconnected)?;
        Ok(Self(Arc::new(Inner::new(
            None,
            NymStatus::Ready,
            Some(spare),
            None,
        ))))
    }

    /// [`Self::call`] on a one-use identity (its own sender tag), kept up until the returned call
    /// drops
    pub async fn call_unlinkable(
        &self,
        to: Recipient,
        method: u8,
        request: &[u8],
    ) -> Result<NymCall, NymError> {
        let identity = self.one_use().await?;
        identity.call(to, method, request).await
    }

    /// A stream to `to` carrying one call: `method` = its number (draft ZIP "Versioning"),
    /// `request` = the encoded request message
    pub async fn call(
        &self,
        to: Recipient,
        method: u8,
        request: &[u8],
    ) -> Result<NymCall, NymError> {
        self.ready().await?;
        let mut stream = {
            let mut client = self.0.client.lock().await;
            let client = client.as_mut().ok_or(NymError::Disconnected)?;
            client
                .open_stream(to, None)
                .await
                .map_err(|source| NymError::Open {
                    to: to.to_string(),
                    source: Box::new(source),
                })?
        };
        let length = u32::try_from(request.len()).expect("a request under 4 GiB");
        let mut head = Vec::with_capacity(6 + request.len());
        head.extend_from_slice(&[method, 0x00]);
        head.extend_from_slice(&length.to_be_bytes());
        head.extend_from_slice(request);
        stream.write_all(&head).await?;
        stream.flush().await?;
        let (stream, writer) = tokio::io::split(stream);
        Ok(NymCall {
            stream,
            keepalive: tokio::spawn(keepalive(writer)),
            done: false,
            _client: self.clone(),
        })
    }

    /// Exit identity, started on the session client's topology by the first caller
    async fn exit(&self) -> Result<exit::ExitClient, NymError> {
        self.ready().await?;
        let mut exit = self.0.exit.lock().await;
        if let Some(exit) = &*exit {
            return Ok(exit.clone());
        }
        let snapshot = self.0.topology().await.ok_or(NymError::Disconnected)?;
        let client = connect(None, Some((*snapshot).clone())).await?;
        Ok(exit.insert(exit::ExitClient::start(client).await?).clone())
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

    /// Stops the session client, the exit identity and every unused spare: every clone's next call
    /// fails, open streams end
    pub async fn disconnect(&self) {
        let tasks = std::mem::take(
            &mut *self
                .0
                .tasks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
        tasks.into_iter().for_each(|task| task.abort());
        let mut clients: Vec<_> = self.0.client.lock().await.take().into_iter().collect();
        if let Some(mut spares) = self.0.spares.lock().await.take() {
            spares.close();
            while let Ok(spare) = spares.try_recv() {
                clients.push(spare);
            }
        }
        for client in clients {
            client.disconnect().await;
        }
        if let Some(exit) = self.0.exit.lock().await.take() {
            exit.disconnect().await;
        }
    }
}

/// [`KEEPALIVE`] on `writer` after each [`KEEPALIVE_GAP`], until aborted or a write fails
async fn keepalive(mut writer: impl AsyncWrite + Unpin) {
    loop {
        let gap = rand::rng().random_range(KEEPALIVE_GAP);
        tokio::time::sleep(gap).await;
        if writer.write_all(&KEEPALIVE).await.is_err() || writer.flush().await.is_err() {
            return;
        }
    }
}

/// One call's answer, message by message; dropped = cancelled (its keepalives stop)
pub struct NymCall {
    stream: ReadHalf<MixnetStream>,
    keepalive: JoinHandle<()>,
    done: bool,
    /// Identity kept up for the call (a one-use identity = until its call drops)
    _client: NymClient,
}

impl Drop for NymCall {
    fn drop(&mut self) {
        self.keepalive.abort();
    }
}

impl NymCall {
    /// Next response message; `None` after an `OK` status frame
    pub async fn message(&mut self) -> Result<Option<Vec<u8>>, NymError> {
        if self.done {
            return Ok(None);
        }
        let truncated = |error: std::io::Error| match error.kind() {
            std::io::ErrorKind::UnexpectedEof => NymError::Truncated,
            _ => NymError::Io(error),
        };
        match self.stream.read_u8().await.map_err(truncated)? {
            0x00 => {
                let length = self.stream.read_u32().await.map_err(truncated)? as usize;
                if length > MAX_MESSAGE {
                    return Err(NymError::Oversized(length));
                }
                let mut message = vec![0u8; length];
                self.stream
                    .read_exact(&mut message)
                    .await
                    .map_err(truncated)?;
                Ok(Some(message))
            }
            STATUS_FLAG => {
                self.done = true;
                self.keepalive.abort();
                match self.stream.read_u8().await.map_err(truncated)? {
                    0 => Ok(None),
                    code => Err(NymError::Status(code)),
                }
            }
            flag => Err(NymError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("frame flag {flag:#04x}"),
            ))),
        }
    }
}

/// One live Nym test at a time (clients started side by side lose their gateway connections)
#[cfg(test)]
pub(crate) static LIVE_TEST: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(test)]
mod tests {
    use tokio::io::AsyncReadExt as _;

    use super::{KEEPALIVE, KEEPALIVE_GAP, keepalive};

    /// Open call: one `0x40` frame of length 0 per gap, every gap inside the ZIP's 30 s, then
    /// nothing once the call's task is aborted
    #[tokio::test(start_paused = true)]
    async fn an_open_call_writes_a_keepalive_frame_within_every_thirty_seconds() {
        let (writer, mut server) = tokio::io::duplex(64);
        let call = tokio::spawn(keepalive(writer));

        let mut gaps = Vec::new();
        for _ in 0..8 {
            let before = tokio::time::Instant::now();
            let mut frame = [0u8; 5];
            server
                .read_exact(&mut frame)
                .await
                .expect("a keepalive frame");
            assert_eq!(frame, KEEPALIVE, "flag 0x40, length 0");
            gaps.push(before.elapsed());
        }
        let outside: Vec<_> = gaps
            .iter()
            .filter(|gap| !KEEPALIVE_GAP.contains(*gap))
            .collect();
        assert!(
            outside.is_empty(),
            "gaps outside {KEEPALIVE_GAP:?}: {gaps:?}"
        );
        assert!(gaps.iter().any(|gap| *gap != gaps[0]), "jittered: {gaps:?}");

        call.abort();
        let mut rest = Vec::new();
        server.read_to_end(&mut rest).await.expect("writer dropped");
        assert_eq!(rest, [0u8; 0], "no frame after the call ends");
    }

    /// Live Nym mainnet (network): one cache directory across two runs
    ///
    /// - run 1 = cold: identity + gateway registered, topology snapshot + cutoff written
    /// - a one-use identity = another Nym address than the session's, and than the next one's
    /// - run 2 = the same session address (keys + registration from disk), started from the snapshot
    #[tokio::test(flavor = "multi_thread")]
    async fn live_nym_cache_keeps_the_identity_across_runs_and_one_use_identities_differ() {
        use super::{NymClient, NymConfig, NymStatus};

        let _one_at_a_time = super::LIVE_TEST.lock().await;

        async fn address(client: &NymClient) -> String {
            let client = client.0.client.lock().await;
            client
                .as_ref()
                .expect("client up")
                .nym_address()
                .to_string()
        }

        let dir = tempfile::tempdir().expect("temp dir");
        let config = NymConfig {
            cache: Some(dir.path().to_owned()),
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
        first.refresh_cache().await.expect("cache written");
        let cached: Vec<bool> = ["topology.json", "topology.until", "identity"]
            .map(|name| dir.path().join(name).exists())
            .to_vec();
        assert_eq!(cached, [true; 3], "snapshot, cutoff, identity on disk");
        assert!(
            super::cache::load(dir.path()).await.is_some(),
            "snapshot inside its cutoff"
        );

        let session = address(&first).await;
        let one = address(&first.one_use().await.expect("a spare")).await;
        let other = address(&first.one_use().await.expect("the next spare")).await;
        assert!(
            one != session && other != session && one != other,
            "{session} {one} {other}"
        );
        first.disconnect().await;

        let warm = std::time::Instant::now();
        let second = NymClient::start(config);
        second.ready().await.expect("warm start");
        let warm = warm.elapsed();
        assert_eq!(
            address(&second).await,
            session,
            "same identity from the cache"
        );
        second.disconnect().await;
        eprintln!("cold start {cold:?}, warm start {warm:?}");
    }
}
