//! [`Uplink`]: every connection the wallet opens, and the samplers that watch them

use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use http::Uri;
use hyper::body::Bytes;
use hyper_rustls::MaybeHttpsStream;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::connect::dns::Name;
use tokio::sync::{Notify, watch};
use tokio::task::JoinSet;
use tonic::transport::Endpoint;
use tower::{Service, ServiceExt};

use super::diagnostics::{self, REFERENCES};
use super::watch::PathWatch;
use super::{Dial, IndexerChannel, Limits, Recorder, UplinkStatus};
use crate::time::INDEXER_CONNECT_TIMEOUT;
use crate::{GetClientError, GrpcIndexer, H2NotNegotiated, IndexerDialError, IndexerHttps};

const GET_BODY_LIMIT: usize = 1 << 20;

/// - `nym`: `Some` = mixnet on (user's setting: an uplink never changes it on its own)
#[derive(Debug, Clone)]
pub struct UplinkConfig {
    pub indexer: Uri,
    pub nym: Option<NymConfig>,
}

#[cfg(feature = "nym")]
pub use crate::nym::{NymConfig, NymStatus};

/// Uninhabited: a build without `nym` cannot ask for the mixnet
#[cfg(not(feature = "nym"))]
#[derive(Debug, Clone)]
pub enum NymConfig {}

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

/// Wire one transmission travels, fixed when its [`Transmitter`] is built
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendRoute {
    Clearnet,
    NymExit,
}

/// Indexer client for one transmission
#[derive(Debug, Clone)]
pub struct Transmitter {
    pub indexer: GrpcIndexer,
    pub route: SendRoute,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: http::StatusCode,
    pub body: Bytes,
}

#[derive(Debug, thiserror::Error)]
pub enum UplinkError {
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
    indexer: Uri,
    #[cfg(feature = "nym")]
    nym: Option<crate::nym::NymClient>,
    recorder: Recorder,
    os_changed: Arc<Notify>,
    tasks: Mutex<JoinSet<()>>,
}

#[derive(Clone)]
pub struct Uplink(Arc<Inner>);

impl Uplink {
    /// Returns at once: dials nothing until the first call. Needs a tokio runtime (samplers spawned)
    pub fn start(config: UplinkConfig) -> Self {
        Self::start_referring_to(config, REFERENCES.to_vec())
    }

    pub(super) fn start_referring_to(config: UplinkConfig, references: Vec<SocketAddr>) -> Self {
        let recorder = Recorder::new(Limits::CLEARNET);
        let os_changed = Arc::new(Notify::new());
        let mut tasks = JoinSet::new();
        tasks.spawn(watch_path(recorder.clone(), os_changed.clone()));
        tasks.spawn(diagnostics::refer(recorder.clone(), references));
        #[cfg(feature = "nym")]
        let nym = config.nym.map(crate::nym::NymClient::start);
        Self(Arc::new(Inner {
            indexer: config.indexer,
            #[cfg(feature = "nym")]
            nym,
            recorder,
            os_changed,
            tasks: Mutex::new(tasks),
        }))
    }

    pub fn status(&self) -> watch::Receiver<UplinkStatus> {
        self.0.recorder.status()
    }

    /// Nym client's state, `None` = mixnet off ([`Self::status`] covers the clearnet link only)
    pub fn nym_status(&self) -> Option<watch::Receiver<NymStatus>> {
        #[cfg(feature = "nym")]
        return self.0.nym.as_ref().map(crate::nym::NymClient::status);
        #[cfg(not(feature = "nym"))]
        None
    }

    /// Lazy hardened clearnet channel to the indexer: its dials and calls feed [`Self::status`]
    pub fn channel(&self) -> Result<IndexerChannel, GetClientError> {
        let recorder = self.0.recorder.clone();
        let tcp = timed(recorder.clone(), tcp_timing_dns);
        let (endpoint, dial) = self.endpoint_over(tcp, INDEXER_CONNECT_TIMEOUT)?;
        let channel = endpoint.connect_with_connector_lazy(dial);
        Ok(IndexerChannel::observed(channel, recorder))
    }

    /// [`Self::channel`], dialled before it returns (unreachable indexer = an error here)
    pub async fn connect(&self) -> Result<IndexerChannel, GetClientError> {
        let recorder = self.0.recorder.clone();
        let tcp = timed(recorder.clone(), tcp_timing_dns);
        let (endpoint, dial) = self.endpoint_over(tcp, INDEXER_CONNECT_TIMEOUT)?;
        let connected = endpoint.connect_with_connector(dial).await;
        let channel = connected.map_err(GetClientError::Transport)?;
        Ok(IndexerChannel::observed(channel, recorder))
    }

    /// Hardened endpoint + its dialler over `transport`, dial outcomes → the recorder
    fn endpoint_over<C, T>(
        &self,
        transport: C,
        connect_timeout: Duration,
    ) -> Result<
        (
            Endpoint,
            impl Service<Uri, Response = MaybeHttpsStream<T>, Error = IndexerDialError<C>, Future: Send>
            + Send
            + 'static,
        ),
        GetClientError,
    >
    where
        IndexerHttps<C>:
            Service<Uri, Response = MaybeHttpsStream<T>, Future: Send> + Clone + Send + 'static,
        IndexerDialError<C>: From<H2NotNegotiated> + Send,
        MaybeHttpsStream<T>: Send,
    {
        let (endpoint, mut dial) = crate::indexer_endpoint_over(
            self.0.indexer.clone(),
            crate::mozilla_roots(),
            transport,
            connect_timeout,
            connect_timeout,
        )?;
        let recorder = self.0.recorder.clone();
        let dial = tower::service_fn(move |uri: Uri| {
            let dialling = dial.call(uri);
            let recorder = recorder.clone();
            async move {
                let dialled = dialling.await;
                recorder.server_dialled(match dialled {
                    Ok(_) => Dial::Connected,
                    Err(_) => Dial::Failed,
                });
                dialled
            }
        });
        Ok((endpoint, dial))
    }

    pub fn indexer(&self) -> Result<GrpcIndexer, GetClientError> {
        Ok(GrpcIndexer::over(self.channel()?))
    }

    /// - mixnet on: a fresh exit, unobserved (its timings say nothing of the clearnet path)
    pub fn transmitter(&self) -> Result<Transmitter, GetClientError> {
        #[cfg(feature = "nym")]
        if let Some(nym) = &self.0.nym {
            return Ok(Transmitter {
                indexer: GrpcIndexer::over_nym(self.0.indexer.clone(), nym)?,
                route: SendRoute::NymExit,
            });
        }
        Ok(Transmitter {
            indexer: self.indexer()?,
            route: SendRoute::Clearnet,
        })
    }

    /// `GET url` through a fresh Nym exit per call (calls stay unlinkable)
    /// - mixnet off: refused (the host would see the wallet's IP)
    pub async fn get(&self, url: Uri) -> Result<HttpResponse, UplinkError> {
        if url.scheme_str() != Some("https") {
            return Err(UplinkError::NotHttps);
        }
        #[cfg(feature = "nym")]
        if let Some(nym) = &self.0.nym {
            let deadline = crate::time::ROUTED_CONNECT_TIMEOUT;
            return fetch(crate::nym_transport(nym), url, deadline).await;
        }
        Err(UplinkError::SenderExposed)
    }

    /// Host's report of a network change (Android `ConnectivityManager`: no route monitor there)
    pub fn os_reported_change(&self) {
        self.0.os_changed.notify_one();
    }

    /// Stops the samplers and the Nym client: open channels of a Nym uplink end
    pub async fn shutdown(&self) {
        let mut tasks = std::mem::take(
            &mut *self
                .0
                .tasks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
        tasks.shutdown().await;
        #[cfg(feature = "nym")]
        if let Some(nym) = &self.0.nym {
            nym.disconnect().await;
        }
    }
}

/// OS path events → `recorder` (monitor unavailable: status from traffic alone)
async fn watch_path(recorder: Recorder, os_changed: Arc<Notify>) {
    let Ok(mut watch) = PathWatch::start().await else {
        return;
    };
    recorder.path_changed(watch.current());
    loop {
        tokio::select! {
            change = watch.changed() => match change {
                Ok(change) => recorder.path_changed(change),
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
    recorder: Recorder,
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

#[cfg(feature = "nym")]
async fn fetch<C>(transport: C, url: Uri, deadline: Duration) -> Result<HttpResponse, UplinkError>
where
    hyper_rustls::HttpsConnector<C>:
        hyper_util::client::legacy::connect::Connect + Clone + Send + Sync + 'static,
{
    use http_body_util::{BodyExt, Empty, Limited};
    use hyper_rustls::HttpsConnectorBuilder;
    use hyper_util::client::legacy::Client;
    use hyper_util::rt::TokioExecutor;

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
        let body = body.await.map_err(|_| UplinkError::Body)?.to_bytes();
        Ok(HttpResponse { status, body })
    };
    let answered = tokio::time::timeout(deadline, answer).await;
    answered.map_err(|_| UplinkError::Deadline(deadline))?
}
