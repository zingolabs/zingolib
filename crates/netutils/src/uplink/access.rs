//! [`NetworkAccess`]: the device's way out, shared by every channel opened through it

use std::sync::{Arc, Mutex};
use std::time::Duration;

use http::Uri;
use hyper::body::Bytes;
use tokio::sync::{Notify, watch};
use tokio::task::JoinSet;

use super::LeastDeadline;
use super::headers;
use super::trust::TrustedRoots;
use super::watch::PathWatch;
use super::{IndexerChannel, PathStatus, PathSummary};
use crate::{GetClientError, Transmitter};

pub use crate::nym::{NymClient, NymConfig, NymStatus, RequestTiming};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route<N> {
    Mixnet(N),
    #[cfg(any(test, feature = "experimental"))]
    Nakednet,
}

pub type SendRoute = Route<NymConfig>;

impl<N> Route<N> {
    pub fn mixnet(&self) -> Option<&N> {
        match self {
            Route::Mixnet(mixnet) => Some(mixnet),
            #[cfg(any(test, feature = "experimental"))]
            Route::Nakednet => None,
        }
    }

    pub fn map<M>(self, mixnet: impl FnOnce(N) -> M) -> Route<M> {
        match self {
            Route::Mixnet(current) => Route::Mixnet(mixnet(current)),
            #[cfg(any(test, feature = "experimental"))]
            Route::Nakednet => Route::Nakednet,
        }
    }

    pub fn sends_over_nakednet(&self) -> bool {
        self.mixnet().is_none()
    }
}

impl SendRoute {
    #[must_use]
    pub fn with_nym(self, nym: NymConfig) -> Self {
        self.map(|_| nym)
    }
}

impl<N: Default> Default for Route<N> {
    fn default() -> Self {
        Route::Mixnet(N::default())
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ExitChannel(IndexerChannel);

impl ExitChannel {
    pub(crate) fn into_channel(self) -> IndexerChannel {
        self.0
    }
}

impl NymClient {
    pub fn transmitter(&self, uri: Uri) -> Result<Transmitter, GetClientError> {
        Ok(Transmitter::over_channel(self.exit_channel(uri)?))
    }

    pub(crate) fn exit_channel(&self, uri: Uri) -> Result<ExitChannel, GetClientError> {
        let endpoint = crate::indexer_endpoint(&uri)?;
        let transport = crate::nym_indexer_transport(&uri, self)?;
        let deadlines = {
            let nym = self.clone();
            move || nym.routed_deadlines()
        };
        let dial = crate::indexer_dial_over(uri, crate::mozilla_roots(), transport, deadlines);
        let channel = endpoint.connect_with_connector_lazy(dial);
        let least_deadline = LeastDeadline::RoundTrips(self.clone());
        Ok(ExitChannel(IndexerChannel::routed(channel, least_deadline)))
    }

    /// - Sends one `GET` request through a fresh Nym exit: exits that stay silent, refuse or close
    ///   before it is sent are replaced within `limits.timeout`.
    pub async fn get(
        &self,
        url: Uri,
        headers: http::HeaderMap,
        limits: HttpLimits,
    ) -> Result<HttpResponse, HttpError> {
        self.send(http::Method::GET, url, headers, Bytes::new(), limits)
            .await
    }

    /// - Sends one `POST` request through a fresh Nym exit, as [`Self::get`]: never sent twice.
    pub async fn post(
        &self,
        url: Uri,
        headers: http::HeaderMap,
        body: Bytes,
        limits: HttpLimits,
    ) -> Result<HttpResponse, HttpError> {
        self.send(http::Method::POST, url, headers, body, limits)
            .await
    }

    async fn send(
        &self,
        method: http::Method,
        url: Uri,
        headers: http::HeaderMap,
        body: Bytes,
        limits: HttpLimits,
    ) -> Result<HttpResponse, HttpError> {
        let request = request(method, url, headers, body)?;
        let https = fetch_tls(crate::nym_transport(self), TrustedRoots::mozilla());
        let nym = self.clone();
        let dial = tower::service_fn(move |uri: Uri| {
            let (_whole_dial, attempt) = nym.routed_deadlines();
            Box::pin(crate::dial_until_verdict(https.clone(), uri, attempt))
        });
        fetch(dial, request, limits).await
    }
}

pub(crate) fn request(
    method: http::Method,
    url: Uri,
    headers: http::HeaderMap,
    body: Bytes,
) -> Result<http::Request<http_body_util::Full<Bytes>>, HttpError> {
    if url.scheme_str() != Some("https") {
        return Err(HttpError::NotHttps);
    }
    check_content_length(&headers, body.len())?;
    let mut request = http::Request::new(http_body_util::Full::new(body));
    *request.method_mut() = method;
    *request.uri_mut() = url;
    *request.headers_mut() = headers::hidden_from_debug(headers);
    Ok(request)
}

/// What every channel shares: the device's path and the Nym client (`None` = mixnet off).
/// A server's own status = its channel's ([`IndexerChannel::status`])
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkStatus {
    pub path: PathStatus,
    pub nym: Option<NymStatus>,
}

/// Caller's bounds on one [`NymClient::get`] / [`NymClient::post`], taken as given
///
/// - `timeout`: whole call (exit, TLS, request, body), never stretched on a slow link (a fetch at
///   the README's design floor takes 30–90 s)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HttpLimits {
    pub timeout: Duration,
    pub max_headers: usize,
    pub max_body: usize,
}

/// Answer as sent: redirects not followed, `body` ≤ [`HttpLimits::max_body`]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: http::StatusCode,
    pub headers: http::HeaderMap,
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
    #[error("content-length header says {declared:?} bytes, the body has {actual}")]
    ContentLengthMismatch {
        declared: Option<u64>,
        actual: usize,
    },
    #[error("host not reached: {0}")]
    Unreached(hyper_util::client::legacy::Error),
    #[error("connection lost mid-request: {0}")]
    Lost(tower::BoxError),
    #[error("response headers over {limit} bytes, status {status}")]
    HeadersTooLarge {
        limit: usize,
        status: http::StatusCode,
    },
    #[error("response body over {limit} bytes, status {status}")]
    BodyTooLarge {
        limit: usize,
        status: http::StatusCode,
    },
    #[error("no answer within {0:?}")]
    Deadline(Duration),
}

/// `path`: OS's word, read by every [`NetworkAccess::grpc`] channel (redial) and the Nym client
/// (restart, wait while down)
struct Inner {
    route: Route<NymClient>,
    path: watch::Sender<PathSummary>,
    resolver: crate::dns::NetworkResolver,
    status: watch::Receiver<NetworkStatus>,
    os_changed: Arc<Notify>,
    tasks: Mutex<JoinSet<()>>,
}

/// One per online session: owns the path watch and the Nym client, opens channels to any server
/// (another server = another [`Self::grpc`], same Nym client)
/// ```compile_fail
/// # use zl_netutils::NetworkAccess;
/// # async fn fetch(access: NetworkAccess, url: http::Uri) {
/// # let limits = zl_netutils::uplink::HttpLimits {
/// #     timeout: std::time::Duration::from_secs(1),
/// #     max_headers: 1,
/// #     max_body: 1,
/// # };
/// let _ = access.get(url, http::HeaderMap::new(), limits).await;
/// # }
/// ```
#[derive(Clone)]
pub struct NetworkAccess(Arc<Inner>);

impl std::fmt::Debug for NetworkAccess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        super::fmt_with_status(f, "NetworkAccess", &self.0.status)
    }
}

impl NetworkAccess {
    /// - Spawns the path watch on the current tokio runtime.
    /// - Starts the Nym client of a [`SendRoute::Mixnet`] on the current tokio runtime.
    pub fn start(route: SendRoute) -> Self {
        let path = watch::Sender::new(PathSummary {
            status: PathStatus::Unknown,
            changes: 0,
        });
        let os_changed = Arc::new(Notify::new());
        let mut tasks = JoinSet::new();
        let route = route.map(|config| NymClient::start(config, path.subscribe()));
        let nym_status = route.mixnet().map(NymClient::status);
        let first = NetworkStatus {
            path: PathStatus::Unknown,
            nym: nym_status.as_ref().map(|nym| nym.borrow().clone()),
        };
        let (status_tx, status) = watch::channel(first);
        tasks.spawn(watch_path(path.clone(), os_changed.clone()));
        tasks.spawn(publish(path.subscribe(), nym_status, status_tx));
        let resolver = crate::dns::NetworkResolver::new(path.subscribe());
        Self(Arc::new(Inner {
            route,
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
        IndexerChannel::redialled(uri, self.0.resolver.clone(), self.0.path.subscribe())
    }

    pub fn transmitter(&self, uri: Uri) -> Result<Transmitter, GetClientError> {
        match &self.0.route {
            Route::Mixnet(nym) => nym.transmitter(uri),
            #[cfg(any(test, feature = "experimental"))]
            Route::Nakednet => Ok(Transmitter::over_nakednet_channel(self.grpc(uri)?)),
        }
    }

    pub fn nym(&self) -> Option<&NymClient> {
        self.0.route.mixnet()
    }

    pub fn sends_over_nakednet(&self) -> bool {
        self.0.route.sends_over_nakednet()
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
        if let Some(nym) = self.nym() {
            nym.disconnect().await;
        }
    }
}

/// `path` + `nym` → `to`, republished whenever either changes
async fn publish(
    mut path: watch::Receiver<PathSummary>,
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
async fn watch_path(path: watch::Sender<PathSummary>, os_changed: Arc<Notify>) {
    let Ok(mut watch) = PathWatch::start().await else {
        return;
    };
    let first = watch.current();
    path.send_modify(|path| path.status = first);
    loop {
        tokio::select! {
            change = watch.changed() => match change {
                Ok(status) => path.send_modify(|path| {
                    *path = PathSummary {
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

fn declared_content_length(value: &http::HeaderValue) -> Option<u64> {
    value
        .to_str()
        .ok()
        .filter(|text| text.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|text| text.parse().ok())
}

pub(super) fn check_content_length(
    headers: &http::HeaderMap,
    body_bytes: usize,
) -> Result<(), HttpError> {
    let actual = u64::try_from(body_bytes).unwrap_or(u64::MAX);
    let contradiction = headers
        .get_all(http::header::CONTENT_LENGTH)
        .iter()
        .map(declared_content_length)
        .find(|declared| *declared != Some(actual));
    match contradiction {
        Some(declared) => Err(HttpError::ContentLengthMismatch {
            declared,
            actual: body_bytes,
        }),
        None => Ok(()),
    }
}

pub(super) fn declares_more_than(declared: &http_body::SizeHint, max_body: usize) -> bool {
    u64::try_from(max_body).is_ok_and(|max_body| declared.lower() > max_body)
}

/// [`fetch`]'s TLS over `transport` (`https` only, h1 or h2)
pub(crate) fn fetch_tls<C>(transport: C, roots: TrustedRoots) -> hyper_rustls::HttpsConnector<C> {
    hyper_rustls::HttpsConnectorBuilder::new()
        .with_tls_config(crate::client_tls_config(roots.into_store()))
        .https_only()
        .enable_http1()
        .enable_http2()
        .wrap_connector(transport)
}

/// One request over one connection from `dial`; `limits.timeout` bounds dial + answer
pub(crate) async fn fetch<D>(
    dial: D,
    request: http::Request<http_body_util::Full<Bytes>>,
    limits: HttpLimits,
) -> Result<HttpResponse, HttpError>
where
    D: hyper_util::client::legacy::connect::Connect + Clone + Send + Sync + 'static,
{
    use hyper_util::client::legacy::Client;
    use hyper_util::rt::TokioExecutor;

    let client = Client::builder(TokioExecutor::new()).build(dial);
    let answer = async {
        let response = client
            .request(request)
            .await
            .map_err(|error| match error.is_connect() {
                true => HttpError::Unreached(error),
                false => HttpError::Lost(error.into()),
            })?;
        read_size_limited_response(response, limits).await
    };
    let answered = tokio::time::timeout(limits.timeout, answer).await;
    answered.map_err(|_| HttpError::Deadline(limits.timeout))?
}

pub(super) fn check_size_limits(
    status: http::StatusCode,
    header_bytes: usize,
    body_ended: bool,
    declared: &http_body::SizeHint,
    limits: HttpLimits,
) -> Result<(), HttpError> {
    if header_bytes > limits.max_headers {
        return Err(HttpError::HeadersTooLarge {
            limit: limits.max_headers,
            status,
        });
    }
    if !body_ended && declares_more_than(declared, limits.max_body) {
        return Err(HttpError::BodyTooLarge {
            limit: limits.max_body,
            status,
        });
    }
    Ok(())
}

/// - Reads the response body from the connection.
async fn read_size_limited_response(
    response: http::Response<hyper::body::Incoming>,
    limits: HttpLimits,
) -> Result<HttpResponse, HttpError> {
    use http_body::Body as _;
    use http_body_util::{BodyExt, LengthLimitError, Limited};

    let (answer, body) = response.into_parts();
    check_size_limits(
        answer.status,
        headers::size(&answer.headers),
        body.is_end_stream(),
        &body.size_hint(),
        limits,
    )?;
    let body = Limited::new(body, limits.max_body).collect().await;
    let body = body.map_err(|error| match error.is::<LengthLimitError>() {
        true => HttpError::BodyTooLarge {
            limit: limits.max_body,
            status: answer.status,
        },
        false => HttpError::Lost(error),
    })?;
    Ok(HttpResponse {
        status: answer.status,
        headers: headers::hidden_from_debug(answer.headers),
        body: body.to_bytes(),
    })
}
