//! [`NetworkAccess`]: the device's way out, shared by every channel opened through it

use std::sync::{Arc, Mutex};
use std::time::Duration;

use http::Uri;
use hyper::body::Bytes;
use tokio::sync::{Notify, watch};
use tokio::task::JoinSet;
use tower::Service;

use super::watch::PathWatch;
use super::{Dial, IndexerChannel, PathReport, PathStatus, ServerRecorder};
use crate::GetClientError;
use crate::time::INDEXER_CONNECT_TIMEOUT;

#[cfg(feature = "nym")]
pub use crate::nym::{NymClient, NymConfig, NymStatus, RequestTiming};

/// Uninhabited: a build without `nym` cannot ask for the mixnet
#[cfg(not(feature = "nym"))]
#[derive(Debug, Clone, PartialEq, Eq)]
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

/// What every channel shares: the device's path and the Nym client (`None` = mixnet off).
/// A server's own status = its channel's ([`IndexerChannel::status`])
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkStatus {
    pub path: PathStatus,
    pub nym: Option<NymStatus>,
}

/// Caller's bounds on one [`NetworkAccess::get`] / [`NetworkAccess::post`], taken as given
///
/// - `timeout`: whole call (exit, TLS, request, body), never stretched on a slow link (a fetch at
///   the README's design floor takes 30–90 s)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HttpLimits {
    pub timeout: Duration,
    pub max_body: usize,
}

/// Answer as sent: redirects not followed, `body` ≤ [`HttpLimits::max_body`]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: http::StatusCode,
    pub body: Bytes,
}

/// - `Unreached`: nothing sent (no exit, dial or TLS failed)
/// - `Lost`: sent, connection gone before the whole response (host may have acted)
#[derive(Debug, thiserror::Error)]
pub enum HttpError {
    #[error("only https URLs are fetched")]
    NotHttps,
    #[error("refused: mixnet off, the host would see the wallet's IP")]
    SenderExposed,
    #[error("invalid request: {0}")]
    Request(#[from] http::Error),
    #[error("host not reached: {0}")]
    Unreached(hyper_util::client::legacy::Error),
    #[error("connection lost mid-request: {0}")]
    Lost(tower::BoxError),
    #[error("response body over {0} bytes")]
    BodyTooLarge(usize),
    #[error("no answer within {0:?}")]
    Deadline(Duration),
}

/// `path`: OS's word, read by every [`NetworkAccess::grpc`] channel (redial) and the Nym client
/// (restart, wait while down)
struct Inner {
    #[cfg(feature = "nym")]
    nym: Option<NymClient>,
    path: watch::Sender<PathReport>,
    resolver: crate::dns::NetworkResolver,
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
        let path = watch::Sender::new(PathReport {
            status: PathStatus::Unknown,
            changes: 0,
        });
        let os_changed = Arc::new(Notify::new());
        let mut tasks = JoinSet::new();
        #[cfg(feature = "nym")]
        let nym = nym.map(|config| NymClient::start(config, path.subscribe()));
        #[cfg(feature = "nym")]
        let nym_status = nym.as_ref().map(NymClient::status);
        #[cfg(not(feature = "nym"))]
        let nym_status = match nym {
            Some(unconstructible) => match unconstructible {},
            None => None::<watch::Receiver<NymStatus>>,
        };
        let first = NetworkStatus {
            path: PathStatus::Unknown,
            nym: nym_status.as_ref().map(|nym| nym.borrow().clone()),
        };
        let (status_tx, status) = watch::channel(first);
        tasks.spawn(watch_path(path.clone(), os_changed.clone()));
        tasks.spawn(publish(path.subscribe(), nym_status, status_tx));
        let resolver = crate::dns::NetworkResolver::new(path.subscribe());
        Self(Arc::new(Inner {
            #[cfg(feature = "nym")]
            nym,
            path,
            resolver,
            status,
            os_changed,
            tasks: Mutex::new(tasks),
        }))
    }

    pub fn status(&self) -> watch::Receiver<NetworkStatus> {
        self.0.status.clone()
    }

    /// Lazy hardened nakednet channel to `uri`, observed: its dials and calls → its own
    /// [`IndexerChannel::status`]
    ///
    /// - OS path change → its connection dropped, the next call resolves and dials on the new network
    pub fn grpc(&self, uri: Uri) -> Result<IndexerChannel, GetClientError> {
        let server = ServerRecorder::default();
        let (endpoint, mut dial) = crate::indexer_endpoint_over(
            uri,
            crate::mozilla_roots(),
            crate::indexer_connector(self.0.resolver.clone().hyper()),
            || (INDEXER_CONNECT_TIMEOUT, INDEXER_CONNECT_TIMEOUT),
        )?;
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
        // Mutex: `dial` = `Send` only, `make` must be `Sync` (shared by every clone)
        let dial = Mutex::new(dial);
        let make = move || {
            let dial = dial
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            endpoint.connect_with_connector_lazy(dial)
        };
        Ok(IndexerChannel::redialled(
            make,
            self.0.path.subscribe(),
            server,
        ))
    }

    /// Lazy channel to `uri` (`https` only) through the Nym client: one fresh exit per connection
    /// - unobserved (mixnet timings say nothing of the server); mixnet off = `MixnetOff`
    #[cfg_attr(not(feature = "nym"), expect(unused_variables))]
    pub fn nym_grpc(&self, uri: Uri) -> Result<IndexerChannel, GetClientError> {
        #[cfg(feature = "nym")]
        if let Some(nym) = &self.0.nym {
            let (endpoint, dial) = crate::indexer_endpoint_over(
                uri.clone(),
                crate::mozilla_roots(),
                crate::nym_indexer_transport(&uri, nym)?,
                {
                    let nym = nym.clone();
                    move || nym.routed_deadlines()
                },
            )?;
            let channel = endpoint.connect_with_connector_lazy(dial);
            let nym = nym.clone();
            let least_deadline = move || {
                nym.round_trip()
                    .saturating_mul(crate::time::ROUTED_RPC_DEADLINES)
            };
            return Ok(IndexerChannel::routed(channel, least_deadline));
        }
        Err(GetClientError::MixnetOff)
    }

    /// `GET url` through a fresh Nym exit per call (calls stay unlinkable)
    /// - mixnet off: refused (the host would see the wallet's IP)
    /// - never retried: [`HttpError::Unreached`] / [`HttpError::Lost`] name how far it got
    pub async fn get(&self, url: Uri, limits: HttpLimits) -> Result<HttpResponse, HttpError> {
        let request = http::Request::get(url).body(http_body_util::Full::new(Bytes::new()))?;
        self.send(request, limits).await
    }

    /// `POST url` with `body` as `content_type`, like [`Self::get`]
    pub async fn post(
        &self,
        url: Uri,
        body: Bytes,
        content_type: http::HeaderValue,
        limits: HttpLimits,
    ) -> Result<HttpResponse, HttpError> {
        let request = http::Request::post(url)
            .header(http::header::CONTENT_TYPE, content_type)
            .body(http_body_util::Full::new(body))?;
        self.send(request, limits).await
    }

    #[cfg_attr(not(feature = "nym"), expect(unused_variables))]
    async fn send(
        &self,
        request: http::Request<http_body_util::Full<Bytes>>,
        limits: HttpLimits,
    ) -> Result<HttpResponse, HttpError> {
        if request.uri().scheme_str() != Some("https") {
            return Err(HttpError::NotHttps);
        }
        #[cfg(feature = "nym")]
        if let Some(nym) = &self.0.nym {
            return fetch(crate::nym_transport(nym), request, limits).await;
        }
        Err(HttpError::SenderExposed)
    }

    /// Host's report of a network change (Android `ConnectivityManager`: no route monitor there)
    pub fn os_reported_change(&self) {
        self.0.os_changed.notify_one();
    }

    /// Stops the path watch and the Nym client; open channels keep working, no longer redialled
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
    mut path: watch::Receiver<PathReport>,
    mut nym: Option<watch::Receiver<NymStatus>>,
    to: watch::Sender<NetworkStatus>,
) {
    loop {
        let now = NetworkStatus {
            path: path.borrow_and_update().status,
            nym: nym.as_mut().map(|nym| nym.borrow_and_update().clone()),
        };
        to.send_if_modified(|published| std::mem::replace(published, now.clone()) != now);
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

/// OS path events → `path`: first report = status only, each later one = a change too
/// (monitor unavailable: `Unknown` for good)
async fn watch_path(path: watch::Sender<PathReport>, os_changed: Arc<Notify>) {
    let Ok(mut watch) = PathWatch::start().await else {
        return;
    };
    let first = watch.current();
    path.send_modify(|path| path.status = first);
    loop {
        tokio::select! {
            change = watch.changed() => match change {
                Ok(status) => path.send_modify(|path| {
                    *path = PathReport {
                        status,
                        changes: path.changes.wrapping_add(1),
                    };
                }),
                Err(_) => return,
            },
            () = os_changed.notified() => if watch.os_reported_change().await.is_err() {
                return;
            },
        }
    }
}

#[cfg(feature = "nym")]
async fn fetch<C>(
    transport: C,
    request: http::Request<http_body_util::Full<Bytes>>,
    limits: HttpLimits,
) -> Result<HttpResponse, HttpError>
where
    hyper_rustls::HttpsConnector<C>:
        hyper_util::client::legacy::connect::Connect + Clone + Send + Sync + 'static,
{
    use http_body_util::{BodyExt, LengthLimitError, Limited};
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
    let answer = async {
        let response = client
            .request(request)
            .await
            .map_err(|error| match error.is_connect() {
                true => HttpError::Unreached(error),
                false => HttpError::Lost(error.into()),
            })?;
        let status = response.status();
        let body = Limited::new(response.into_body(), limits.max_body)
            .collect()
            .await;
        let body = body.map_err(|error| match error.is::<LengthLimitError>() {
            true => HttpError::BodyTooLarge(limits.max_body),
            false => HttpError::Lost(error),
        })?;
        Ok(HttpResponse {
            status,
            body: body.to_bytes(),
        })
    };
    let answered = tokio::time::timeout(limits.timeout, answer).await;
    answered.map_err(|_| HttpError::Deadline(limits.timeout))?
}
