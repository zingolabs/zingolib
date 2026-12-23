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
use crate::GetClientError;
use crate::time::INDEXER_CONNECT_TIMEOUT;

const GET_BODY_LIMIT: usize = 1 << 20;
/// Тело POST-запроса: JSON-RPC ZNS умещается с запасом, больше — ошибка вызывающего
pub const POST_REQUEST_LIMIT: usize = 64 << 10;
/// Ответ на POST и потолок `max_bytes` у [`NetworkAccess::get_with_timeout`]
pub const RESPONSE_LIMIT: usize = GET_BODY_LIMIT;

#[cfg(feature = "nym")]
pub use crate::nym::{NymClient, NymConfig, NymStatus};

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: http::StatusCode,
    /// `Content-Type` as sent (`None` = absent or not visible ASCII)
    pub content_type: Option<String>,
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
    #[error("request body over {0} bytes")]
    RequestTooLarge(usize),
    #[error("response body over {0} bytes")]
    BodyTooLarge(usize),
    #[error("redirect ({0}) refused")]
    Redirect(http::StatusCode),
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
                crate::time::ROUTED_CONNECT_TIMEOUT,
                crate::time::ROUTED_DIAL_ATTEMPT,
            )?;
            let channel = endpoint.connect_with_connector_lazy(dial);
            return Ok(IndexerChannel::unobserved(channel));
        }
        Err(GetClientError::MixnetOff)
    }

    /// `GET url` through a fresh Nym exit per call (calls stay unlinkable)
    /// - mixnet off: refused (the host would see the wallet's IP)
    pub async fn get(&self, url: Uri) -> Result<HttpResponse, HttpGetError> {
        if url.scheme_str() != Some("https") {
            return Err(HttpGetError::NotHttps);
        }
        #[cfg(feature = "nym")]
        if let Some(nym) = &self.0.nym {
            let deadline = crate::time::ROUTED_CONNECT_TIMEOUT;
            let request = request(http::Method::GET, url, Bytes::new(), None)?;
            return fetch(crate::nym_transport(nym), request, GET_BODY_LIMIT, deadline).await;
        }
        Err(HttpGetError::SenderExposed)
    }

    /// [`Self::get`] with the caller's `deadline` and body cap (`max_bytes`, at most
    /// [`RESPONSE_LIMIT`]); any 3xx = [`HttpGetError::Redirect`]
    #[cfg_attr(not(feature = "nym"), expect(unused_variables))]
    pub async fn get_with_timeout(
        &self,
        url: Uri,
        deadline: Duration,
        max_bytes: usize,
    ) -> Result<HttpResponse, HttpGetError> {
        if url.scheme_str() != Some("https") {
            return Err(HttpGetError::NotHttps);
        }
        #[cfg(feature = "nym")]
        if let Some(nym) = &self.0.nym {
            let request = request(http::Method::GET, url, Bytes::new(), None)?;
            let limit = max_bytes.min(RESPONSE_LIMIT);
            let response = fetch(crate::nym_transport(nym), request, limit, deadline).await?;
            return refuse_redirect(response);
        }
        Err(HttpGetError::SenderExposed)
    }

    /// `POST url` (`body` ≤ [`POST_REQUEST_LIMIT`], answer ≤ [`RESPONSE_LIMIT`]) through a fresh
    /// Nym exit per call; any 3xx = [`HttpGetError::Redirect`]
    /// - mixnet off: refused (the host would see the wallet's IP)
    #[cfg_attr(not(feature = "nym"), expect(unused_variables))]
    pub async fn post_with_timeout(
        &self,
        url: Uri,
        body: Bytes,
        content_type: &str,
        deadline: Duration,
    ) -> Result<HttpResponse, HttpGetError> {
        if url.scheme_str() != Some("https") {
            return Err(HttpGetError::NotHttps);
        }
        if body.len() > POST_REQUEST_LIMIT {
            return Err(HttpGetError::RequestTooLarge(POST_REQUEST_LIMIT));
        }
        #[cfg(feature = "nym")]
        if let Some(nym) = &self.0.nym {
            let request = request(http::Method::POST, url, body, Some(content_type))?;
            let response =
                fetch(crate::nym_transport(nym), request, RESPONSE_LIMIT, deadline).await?;
            return refuse_redirect(response);
        }
        Err(HttpGetError::SenderExposed)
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

/// hyper не следует за редиректами сам; 3xx отвергаем, чтобы вызывающий не пошёл по `Location`
/// на хост вне своего allowlist
#[cfg(feature = "nym")]
fn refuse_redirect(response: HttpResponse) -> Result<HttpResponse, HttpGetError> {
    match response.status.is_redirection() {
        true => Err(HttpGetError::Redirect(response.status)),
        false => Ok(response),
    }
}

#[cfg(feature = "nym")]
fn request(
    method: http::Method,
    url: Uri,
    body: Bytes,
    content_type: Option<&str>,
) -> Result<http::Request<http_body_util::Full<Bytes>>, http::Error> {
    let mut request = http::Request::builder().method(method).uri(url);
    if let Some(content_type) = content_type {
        request = request.header(http::header::CONTENT_TYPE, content_type);
    }
    request.body(http_body_util::Full::new(body))
}

/// `response` → [`HttpResponse`], its body cut off past `limit` ([`HttpGetError::BodyTooLarge`])
#[cfg(feature = "nym")]
async fn read<B>(response: http::Response<B>, limit: usize) -> Result<HttpResponse, HttpGetError>
where
    B: hyper::body::Body,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    use http_body_util::{BodyExt, LengthLimitError, Limited};

    let status = response.status();
    let content_type = response
        .headers()
        .get(http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let body = Limited::new(response.into_body(), limit).collect().await;
    let body = body
        .map_err(|error| match error.is::<LengthLimitError>() {
            true => HttpGetError::BodyTooLarge(limit),
            false => HttpGetError::Body,
        })?
        .to_bytes();
    Ok(HttpResponse {
        status,
        content_type,
        body,
    })
}

#[cfg(feature = "nym")]
async fn fetch<C>(
    transport: C,
    request: http::Request<http_body_util::Full<Bytes>>,
    limit: usize,
    deadline: Duration,
) -> Result<HttpResponse, HttpGetError>
where
    hyper_rustls::HttpsConnector<C>:
        hyper_util::client::legacy::connect::Connect + Clone + Send + Sync + 'static,
{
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
    let answer = async { read(client.request(request).await?, limit).await };
    let answered = tokio::time::timeout(deadline, answer).await;
    answered.map_err(|_| HttpGetError::Deadline(deadline))?
}

#[cfg(all(test, feature = "nym"))]
mod tests {
    use http_body_util::Full;
    use hyper::body::Bytes;

    use super::{HttpGetError, RESPONSE_LIMIT, read, refuse_redirect, request};
    #[tokio::test]
    async fn a_post_carries_its_method_type_and_body() {
        use http_body_util::BodyExt;

        let url: http::Uri = "https://light.zcash.me/zns-testnet".parse().expect("uri");
        let body = Bytes::from_static(br#"{"jsonrpc":"2.0","method":"status","id":1}"#);
        let built = request(
            http::Method::POST,
            url.clone(),
            body.clone(),
            Some("application/json"),
        )
        .expect("valid request");
        assert_eq!(built.method(), http::Method::POST);
        assert_eq!(built.uri(), &url);
        assert_eq!(
            built.headers()[http::header::CONTENT_TYPE],
            "application/json"
        );
        let sent = built.into_body().collect().await.expect("infallible");
        assert_eq!(sent.to_bytes(), body);
    }

    #[test]
    fn a_content_type_with_a_line_break_is_refused() {
        let url: http::Uri = "https://zcash.me/".parse().expect("uri");
        let built = request(
            http::Method::POST,
            url,
            Bytes::new(),
            Some("text/plain\r\nX-Injected: 1"),
        );
        assert!(built.is_err(), "header injection refused");
    }

    #[tokio::test]
    async fn an_answer_over_the_limit_is_too_large_and_one_at_it_is_read_whole() {
        let at_limit = http::Response::builder()
            .header(http::header::CONTENT_TYPE, "image/png")
            .body(Full::new(Bytes::from(vec![0x89; RESPONSE_LIMIT])))
            .expect("response");
        let read_whole = read(at_limit, RESPONSE_LIMIT).await.expect("at the limit");
        assert_eq!(read_whole.body.len(), RESPONSE_LIMIT);
        assert_eq!(read_whole.content_type.as_deref(), Some("image/png"));

        let over = http::Response::new(Full::new(Bytes::from(vec![0; RESPONSE_LIMIT + 1])));
        assert!(matches!(
            read(over, RESPONSE_LIMIT).await,
            Err(HttpGetError::BodyTooLarge(RESPONSE_LIMIT))
        ));
    }

    #[tokio::test]
    async fn a_redirect_is_refused() {
        let moved = http::Response::builder()
            .status(http::StatusCode::FOUND)
            .header(http::header::LOCATION, "https://evil.example/")
            .body(Full::new(Bytes::new()))
            .expect("response");
        let moved = read(moved, RESPONSE_LIMIT).await.expect("read");
        assert!(matches!(
            refuse_redirect(moved),
            Err(HttpGetError::Redirect(http::StatusCode::FOUND))
        ));
        let ok = http::Response::new(Full::new(Bytes::new()));
        let ok = read(ok, RESPONSE_LIMIT).await.expect("read");
        assert!(refuse_redirect(ok).is_ok());
    }
}
