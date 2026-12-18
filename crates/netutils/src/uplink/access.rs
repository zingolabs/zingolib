//! [`NetworkAccess`]: the device's way out, shared by every channel opened through it

use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use http::Uri;
use hyper::body::Bytes;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::connect::dns::Name;
use tokio::sync::{Notify, watch};
use tokio::task::JoinSet;
use tower::{Service, ServiceExt};

use super::diagnostics::REFERENCES;
use super::watch::PathWatch;
use super::{Dial, IndexerChannel, Limits, PathRecorder, PathStatus, ServerRecorder};
use crate::time::INDEXER_CONNECT_TIMEOUT;
use crate::{GetClientError, NAKEDNET_SENDS, Transmitter, TransmitterRoute};

const GET_BODY_LIMIT: usize = 1 << 20;

#[cfg(feature = "nym")]
pub use crate::nym::{NymClient, NymConfig, NymStatus};

/// Uninhabited: a build without `nym` cannot ask for the mixnet
#[cfg(not(feature = "nym"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NymConfig {}

#[cfg(not(feature = "nym"))]
#[derive(Debug, Clone)]
pub struct NymClient(std::convert::Infallible);

enum Sending<'a> {
    Mixnet(&'a NymClient),
    Nakednet,
}

#[cfg(not(feature = "nym"))]
impl NymClient {
    pub fn transmitter(&self, _uri: Uri) -> Result<Transmitter, GetClientError> {
        match self.0 {}
    }

    pub async fn get(&self, _url: Uri) -> Result<HttpResponse, HttpGetError> {
        match self.0 {}
    }
}

#[cfg(feature = "nym")]
impl NymClient {
    pub fn transmitter(&self, uri: Uri) -> Result<Transmitter, GetClientError> {
        let channel = self.exit_channel(uri)?;
        Ok(Transmitter::over(channel, TransmitterRoute::Mixnet))
    }

    pub(crate) fn exit_channel(&self, uri: Uri) -> Result<IndexerChannel, GetClientError> {
        let (endpoint, dial) = crate::indexer_endpoint_over(
            uri.clone(),
            crate::mozilla_roots(),
            crate::nym_indexer_transport(&uri, self)?,
            crate::time::ROUTED_CONNECT_TIMEOUT,
            crate::time::ROUTED_DIAL_ATTEMPT,
        )?;
        let channel = endpoint.connect_with_connector_lazy(dial);
        Ok(IndexerChannel::unobserved(channel))
    }

    /// - Opens one fresh Nym exit and sends one `GET` request through it.
    pub async fn get(&self, url: Uri) -> Result<HttpResponse, HttpGetError> {
        let deadline = crate::time::ROUTED_CONNECT_TIMEOUT;
        fetch(crate::nym_transport(self), url, deadline).await
    }
}

/// Uninhabited: a build without `nym` has no mixnet to report on
#[cfg(not(feature = "nym"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NymStatus {}

#[cfg(not(feature = "nym"))]
impl std::fmt::Display for NymStatus {
    fn fmt(&self, _: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {}
    }
}

/// What every channel shares: the device's path and the Nym client (`None` = mixnet off).
/// A server's own status = its channel's ([`IndexerChannel::status`])
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkStatus {
    pub path: PathStatus,
    pub nym: Option<NymStatus>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: http::StatusCode,
    pub body: Bytes,
}

#[derive(Debug, thiserror::Error)]
pub enum HttpGetError {
    #[error("only https URLs are fetched")]
    NotHttps,
    #[error("GET refused: mixnet off, the host would see the wallet's IP")]
    SenderExposed,
    #[error("invalid request: {0}")]
    Request(#[from] http::Error),
    #[error("fetch: {0}")]
    Fetch(#[from] hyper_util::client::legacy::Error),
    #[error("response body unreadable or over {GET_BODY_LIMIT} bytes")]
    Body,
    #[error("no answer within {0:?}")]
    Deadline(Duration),
}

struct Inner {
    #[cfg(feature = "nym")]
    nym: Option<NymClient>,
    path: PathRecorder,
    status: watch::Receiver<NetworkStatus>,
    os_changed: Arc<Notify>,
    tasks: Mutex<JoinSet<()>>,
}

/// One per online session: owns the path watch and the Nym client, opens channels to any server
/// (another server = another [`Self::grpc`], same Nym client)
#[derive(Clone)]
pub struct NetworkAccess(Arc<Inner>);

impl std::fmt::Debug for NetworkAccess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        super::fmt_with_status(f, "NetworkAccess", &self.0.status)
    }
}

impl NetworkAccess {
    /// Returns at once, dials nothing. `nym`: `Some` = mixnet on, its client started here.
    /// Needs a tokio runtime
    pub fn start(nym: Option<NymConfig>) -> Self {
        Self::start_referring_to(nym, REFERENCES.to_vec())
    }

    pub(super) fn start_referring_to(nym: Option<NymConfig>, references: Vec<SocketAddr>) -> Self {
        let path = PathRecorder::new(Limits::NAKEDNET, references);
        let os_changed = Arc::new(Notify::new());
        let mut tasks = JoinSet::new();
        #[cfg(feature = "nym")]
        let nym = nym.map(NymClient::start);
        #[cfg(feature = "nym")]
        let (nym_status, on_change) = {
            let changed = nym.clone();
            let on_change = move || changed.iter().for_each(NymClient::network_changed);
            (nym.as_ref().map(NymClient::status), on_change)
        };
        #[cfg(not(feature = "nym"))]
        let (nym_status, on_change) = match nym {
            Some(unconstructible) => match unconstructible {},
            None => (None::<watch::Receiver<NymStatus>>, || {}),
        };
        let first = NetworkStatus {
            path: *path.status().borrow(),
            nym: nym_status.as_ref().map(|nym| nym.borrow().clone()),
        };
        let (status_tx, status) = watch::channel(first);
        tasks.spawn(watch_path(path.clone(), os_changed.clone(), on_change));
        tasks.spawn(publish(path.status(), nym_status, status_tx));
        Self(Arc::new(Inner {
            #[cfg(feature = "nym")]
            nym,
            path,
            status,
            os_changed,
            tasks: Mutex::new(tasks),
        }))
    }

    pub fn status(&self) -> watch::Receiver<NetworkStatus> {
        self.0.status.clone()
    }

    /// Lazy hardened nakednet channel to `uri`, observed: its dials and calls → its own
    /// [`IndexerChannel::status`], its failures checked against the shared path
    pub fn grpc(&self, uri: Uri) -> Result<IndexerChannel, GetClientError> {
        let tcp = timed(self.0.path.clone(), tcp_timing_dns);
        let (endpoint, mut dial) = crate::indexer_endpoint_over(
            uri,
            crate::mozilla_roots(),
            tcp,
            INDEXER_CONNECT_TIMEOUT,
            INDEXER_CONNECT_TIMEOUT,
        )?;
        let server = ServerRecorder::new(self.0.path.clone(), Limits::NAKEDNET);
        let recorder = server.clone();
        let dial = tower::service_fn(move |uri: Uri| {
            let dialling = dial.call(uri);
            let recorder = recorder.clone();
            async move {
                let dialled = dialling.await;
                recorder.dialled(match dialled {
                    Ok(_) => Dial::Connected,
                    Err(_) => Dial::Failed,
                });
                dialled
            }
        });
        let channel = endpoint.connect_with_connector_lazy(dial);
        Ok(IndexerChannel::observed(channel, server))
    }

    fn sending(&self) -> Option<Sending<'_>> {
        match self.nym() {
            Some(nym) => Some(Sending::Mixnet(nym)),
            None if NAKEDNET_SENDS => Some(Sending::Nakednet),
            None => None,
        }
    }

    pub fn can_send(&self) -> bool {
        self.sending().is_some()
    }

    pub fn transmitter(&self, uri: Uri) -> Result<Transmitter, GetClientError> {
        match self.sending().ok_or(GetClientError::MixnetOff)? {
            Sending::Mixnet(nym) => nym.transmitter(uri),
            Sending::Nakednet => {
                let channel = self.grpc(uri)?;
                Ok(Transmitter::over(channel, TransmitterRoute::Nakednet))
            }
        }
    }

    /// - Opens one connection and sends one `GET` request: through a fresh Nym exit when the
    ///   access runs a Nym client, otherwise direct.
    pub async fn get(&self, url: Uri) -> Result<HttpResponse, HttpGetError> {
        match self.sending().ok_or(HttpGetError::SenderExposed)? {
            Sending::Mixnet(nym) => nym.get(url).await,
            Sending::Nakednet => {
                let direct = tcp_timing_dns(Arc::new(OnceLock::new()));
                fetch(direct, url, INDEXER_CONNECT_TIMEOUT).await
            }
        }
    }

    pub fn nym(&self) -> Option<&NymClient> {
        #[cfg(feature = "nym")]
        let nym = self.0.nym.as_ref();
        #[cfg(not(feature = "nym"))]
        let nym = None;
        nym
    }

    /// Host's report of a network change (Android `ConnectivityManager`: no route monitor there)
    pub fn os_reported_change(&self) {
        self.0.os_changed.notify_one();
    }

    /// Stops the path watch and the Nym client; open channels keep working, unobserved by the path
    pub async fn shutdown(&self) {
        let tasks = self.0.tasks.lock();
        let mut tasks =
            std::mem::take(&mut *tasks.unwrap_or_else(|poisoned| poisoned.into_inner()));
        tasks.shutdown().await;
        #[cfg(feature = "nym")]
        if let Some(nym) = &self.0.nym {
            nym.disconnect().await;
        }
    }
}

/// `path` + `nym` → `to`, republished whenever either changes
async fn publish(
    mut path: watch::Receiver<PathStatus>,
    mut nym: Option<watch::Receiver<NymStatus>>,
    to: watch::Sender<NetworkStatus>,
) {
    loop {
        to.send_replace(NetworkStatus {
            path: *path.borrow_and_update(),
            nym: nym.as_mut().map(|nym| nym.borrow_and_update().clone()),
        });
        let nym_changed = async {
            match nym.as_mut() {
                Some(nym) => nym.changed().await,
                None => std::future::pending().await,
            }
        };
        let changed = tokio::select! {
            changed = path.changed() => changed,
            changed = nym_changed => changed,
        };
        if changed.is_err() {
            return;
        }
    }
}

/// OS path events → `recorder` + `on_change` (monitor unavailable: status from traffic alone)
async fn watch_path(recorder: PathRecorder, os_changed: Arc<Notify>, on_change: impl Fn() + Send) {
    let Ok(mut watch) = PathWatch::start().await else {
        return;
    };
    recorder.path_changed(watch.current());
    loop {
        tokio::select! {
            change = watch.changed() => match change {
                Ok(change) => {
                    recorder.path_changed(change);
                    on_change();
                }
                Err(_) => return,
            },
            () = os_changed.notified() => if watch.os_reported_change().await.is_err() {
                return;
            },
        }
    }
}

/// `make(off_path)`'s transport, each dial's time → `recorder` as the path round trip, less
/// whatever the dial stored in `off_path` (name resolution)
fn timed<C, S>(
    recorder: PathRecorder,
    make: impl Fn(Arc<OnceLock<Duration>>) -> C + Clone + Send + 'static,
) -> impl Service<Uri, Response = S, Error = C::Error, Future: Send + 'static> + Clone + Send + 'static
where
    C: Service<Uri, Response = S> + Send + 'static,
    C::Future: Send,
{
    tower::service_fn(move |uri: Uri| {
        let off_path = Arc::new(OnceLock::new());
        let dialling = make(off_path.clone()).oneshot(uri);
        let recorder = recorder.clone();
        async move {
            let started = Instant::now();
            let stream = dialling.await?;
            let off_path = off_path.get().copied().unwrap_or_default();
            recorder.transport_dialled(started.elapsed().saturating_sub(off_path));
            Ok(stream)
        }
    })
}

/// [`crate::indexer_connector`] storing its name resolution's time in `dns`
fn tcp_timing_dns(
    dns: Arc<OnceLock<Duration>>,
) -> HttpConnector<
    impl Service<Name, Response = std::vec::IntoIter<SocketAddr>, Error = io::Error, Future: Send>
    + Clone
    + Send
    + Sync
    + 'static,
> {
    crate::indexer_connector(tower::service_fn(move |name: Name| {
        let resolving = crate::dns::hyper_resolver(crate::dns::Resolver::Encrypted).oneshot(name);
        let dns = dns.clone();
        async move {
            let started = Instant::now();
            let addresses = resolving.await;
            let _already_set = dns.set(started.elapsed());
            addresses
        }
    }))
}

async fn fetch<C>(transport: C, url: Uri, deadline: Duration) -> Result<HttpResponse, HttpGetError>
where
    hyper_rustls::HttpsConnector<C>:
        hyper_util::client::legacy::connect::Connect + Clone + Send + Sync + 'static,
{
    use http_body_util::{BodyExt, Empty, Limited};
    use hyper_rustls::HttpsConnectorBuilder;
    use hyper_util::client::legacy::Client;
    use hyper_util::rt::TokioExecutor;

    if url.scheme_str() != Some("https") {
        return Err(HttpGetError::NotHttps);
    }
    let https = HttpsConnectorBuilder::new()
        .with_tls_config(crate::client_tls_config(crate::mozilla_roots()))
        .https_only()
        .enable_http1()
        .enable_http2()
        .wrap_connector(transport);
    let client = Client::builder(TokioExecutor::new()).build(https);
    let request = http::Request::get(url).body(Empty::<Bytes>::new())?;
    let answer = async {
        let response = client.request(request).await?;
        let status = response.status();
        let body = Limited::new(response.into_body(), GET_BODY_LIMIT).collect();
        let body = body.await.map_err(|_| HttpGetError::Body)?.to_bytes();
        Ok(HttpResponse { status, body })
    };
    let answered = tokio::time::timeout(deadline, answer).await;
    answered.map_err(|_| HttpGetError::Deadline(deadline))?
}
