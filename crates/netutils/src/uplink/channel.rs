//! tonic [`Channel`] to one server, its calls feeding that server's [`ServerRecorder`]

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, ready};
use std::time::{Duration, Instant};

use http::HeaderValue;
use tokio::sync::watch;
use tonic::body::Body;
use tonic::transport::channel::ResponseFuture;
use tonic::transport::{Channel, Endpoint, Error};

use super::{Dial, PathSummary, ServerRecorder, ServerStatus};
use crate::GetClientError;
use crate::dns::NetworkResolver;
use crate::error::StreamCut;
use crate::time::ROUTED_RPC_DEADLINES;

/// ```compile_fail
/// # use zl_netutils::lightwallet_protocol::{CompactTxStreamerClient, RawTransaction};
/// # use zl_netutils::{GetClientError, NetworkAccess};
/// # async fn send(access: NetworkAccess, uri: http::Uri) -> Result<(), GetClientError> {
/// let mut raw_client = CompactTxStreamerClient::new(access.grpc(uri)?);
/// let transaction = RawTransaction { data: vec![], height: 0 };
/// let _ = raw_client.send_transaction(transaction).await;
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone)]
pub struct IndexerChannel(pub(crate) Observed);

#[derive(Debug, Clone)]
pub(crate) struct Observed {
    channel: Channel,
    recorder: Option<ServerRecorder>,
    redial: Option<Redial>,
    least_deadline: Option<LeastDeadline>,
}

/// Routed call's least `grpc-timeout`, read per call (a caller's shorter one = a healthy direct
/// link's, past which a slow mixnet link still answers)
#[derive(Debug, Clone)]
pub(crate) enum LeastDeadline {
    Fixed(Duration),
    /// [`ROUTED_RPC_DEADLINES`] of the client's round trip
    RoundTrips(crate::nym::NymClient),
}

impl LeastDeadline {
    fn now(&self) -> Duration {
        match self {
            Self::Fixed(least) => *least,
            Self::RoundTrips(nym) => nym.round_trip().saturating_mul(ROUTED_RPC_DEADLINES),
        }
    }

    /// `request`'s deadline raised to the least one; none = left unbounded
    fn raise(&self, request: &mut http::Request<Body>) {
        let Some(asked) = request.headers().get(GRPC_TIMEOUT).and_then(grpc_timeout) else {
            return;
        };
        let least = self.now();
        if asked >= least {
            return;
        }
        let millis = HeaderValue::from_str(&format!("{}m", least.as_millis()));
        if let Ok(millis) = millis {
            request.headers_mut().insert(GRPC_TIMEOUT, millis);
        }
    }
}

const GRPC_TIMEOUT: &str = "grpc-timeout";

/// `grpc-timeout` header value (gRPC over HTTP/2 spec: ≤ 8 digits + one unit)
fn grpc_timeout(value: &HeaderValue) -> Option<Duration> {
    let value = value.to_str().ok()?;
    let digits = value.get(..value.len().checked_sub(1)?)?;
    if digits.len() > 8 {
        return None;
    }
    let amount: u64 = digits.parse().ok()?;
    match value.get(digits.len()..)? {
        "H" => Some(Duration::from_secs(amount * 3600)),
        "M" => Some(Duration::from_secs(amount * 60)),
        "S" => Some(Duration::from_secs(amount)),
        "m" => Some(Duration::from_millis(amount)),
        "u" => Some(Duration::from_micros(amount)),
        "n" => Some(Duration::from_nanos(amount)),
        _ => None,
    }
}

/// Hardened nakednet server, dialled lazily, each dial → `recorder`
#[derive(Clone)]
struct Nakednet {
    endpoint: Endpoint,
    uri: http::Uri,
    resolver: NetworkResolver,
    recorder: ServerRecorder,
}

impl Nakednet {
    fn channel(&self) -> Channel {
        let transport = crate::indexer_connector(self.resolver.clone().hyper());
        let roots = crate::mozilla_roots();
        let mut dial = crate::indexer_dial_over(
            self.uri.clone(),
            roots,
            transport,
            crate::nakednet_deadlines,
        );
        let recorder = self.recorder.clone();
        let dial = tower::service_fn(move |uri: http::Uri| {
            let dialling = tower::Service::call(&mut dial, uri);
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
        self.endpoint.connect_with_connector_lazy(dial)
    }
}

/// Fresh lazy channel per OS path change (old socket bound to old network, else stuck until
/// `TCP_USER_TIMEOUT`)
/// - `current` shared by every clone (one redial per change); `built` = change count of `channel`
#[derive(Clone)]
struct Redial {
    server: Nakednet,
    path: watch::Receiver<PathSummary>,
    current: Arc<Mutex<(u64, Channel)>>,
    built: u64,
}

impl fmt::Debug for Redial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Redial")
            .field("uri", &self.server.uri)
            .field("built", &self.built)
            .finish()
    }
}

impl Redial {
    /// Channel for the network as it is now (rebuilt here, once per change, if no clone did)
    fn channel(&mut self) -> Option<Channel> {
        let changes = self.path.borrow().changes;
        if changes == self.built {
            return None;
        }
        let mut current = self
            .current
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if current.0 != changes {
            *current = (changes, self.server.channel());
        }
        self.built = changes;
        Some(current.1.clone())
    }
}

impl IndexerChannel {
    pub(crate) fn unobserved(channel: Channel) -> Self {
        Self(Observed {
            channel,
            recorder: None,
            redial: None,
            least_deadline: None,
        })
    }

    /// Unobserved, each call's deadline at least `least_deadline`
    pub(crate) fn routed(channel: Channel, least_deadline: LeastDeadline) -> Self {
        Self(Observed {
            least_deadline: Some(least_deadline),
            ..Self::unobserved(channel).0
        })
    }

    /// Lazy hardened nakednet channel to `uri`, observed, redialled after each change of `path`
    pub(crate) fn redialled(
        uri: http::Uri,
        resolver: NetworkResolver,
        path: watch::Receiver<PathSummary>,
    ) -> Result<Self, GetClientError> {
        let recorder = ServerRecorder::default();
        let server = Nakednet {
            endpoint: crate::indexer_endpoint(&uri)?,
            uri,
            resolver,
            recorder: recorder.clone(),
        };
        let channel = server.channel();
        let built = path.borrow().changes;
        let redial = Redial {
            server,
            path,
            current: Arc::new(Mutex::new((built, channel.clone()))),
            built,
        };
        Ok(Self(Observed {
            channel,
            recorder: Some(recorder),
            redial: Some(redial),
            least_deadline: None,
        }))
    }

    /// This channel's server, `None` on an unobserved channel
    pub fn status(&self) -> Option<watch::Receiver<ServerStatus>> {
        self.0.recorder.as_ref().map(ServerRecorder::status)
    }
}

impl tower::Service<http::Request<Body>> for Observed {
    type Response = http::Response<Body>;
    type Error = Error;
    type Future = ObservedCall;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
        if let Some(fresh) = self.redial.as_mut().and_then(Redial::channel) {
            self.channel = fresh;
        }
        tower::Service::poll_ready(&mut self.channel, cx)
    }

    fn call(&mut self, mut request: http::Request<Body>) -> ObservedCall {
        if let Some(least) = &self.least_deadline {
            least.raise(&mut request);
        }
        ObservedCall {
            started: Instant::now(),
            call: tower::Service::call(&mut self.channel, request),
            recorder: self.recorder.clone(),
        }
    }
}

/// Resolves on the response headers (streamed messages follow in the body)
pub struct ObservedCall {
    started: Instant,
    call: ResponseFuture,
    recorder: Option<ServerRecorder>,
}

impl Future for ObservedCall {
    type Output = Result<http::Response<Body>, Error>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let answer = ready!(Pin::new(&mut self.call).poll(cx));
        if let Some(recorder) = &self.recorder {
            recorder.called(self.started, &answer);
        }
        Poll::Ready(answer.map(|response| {
            let answered = response.headers().contains_key(GRPC_STATUS);
            response.map(|body| Body::new(GrpcStatusRequired { body, answered }))
        }))
    }
}

const GRPC_STATUS: &str = "grpc-status";

/// Response body whose end without the server's `grpc-status` = [`StreamCut`] error
///
/// - hyper ends a stream reset with `NO_ERROR` / `CANCEL` cleanly (a cut stream read as a finished one)
/// - `answered` from trailers-only headers or the trailers frame
struct GrpcStatusRequired {
    body: Body,
    answered: bool,
}

impl http_body::Body for GrpcStatusRequired {
    type Data = <Body as http_body::Body>::Data;
    type Error = tonic::Status;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        let frame = ready!(Pin::new(&mut self.body).poll_frame(cx));
        match frame {
            Some(Ok(frame)) => {
                if frame
                    .trailers_ref()
                    .is_some_and(|trailers| trailers.contains_key(GRPC_STATUS))
                {
                    self.answered = true;
                }
                Poll::Ready(Some(Ok(frame)))
            }
            Some(Err(status)) => Poll::Ready(Some(Err(status))),
            None if self.answered => Poll::Ready(None),
            None => {
                self.answered = true;
                Poll::Ready(Some(Err(tonic::Status::from_error(Box::new(StreamCut)))))
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.answered && self.body.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.body.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tonic::body::Body;

    use super::LeastDeadline;

    #[test]
    fn a_routed_call_deadline_is_raised_to_the_least_one_never_lowered_or_added() {
        let least = LeastDeadline::Fixed(Duration::from_secs(30));
        let raised = |asked: Option<&str>| {
            let mut request = http::Request::new(Body::empty());
            if let Some(asked) = asked {
                let asked = http::HeaderValue::from_str(asked).expect("ascii");
                request.headers_mut().insert("grpc-timeout", asked);
            }
            least.raise(&mut request);
            let header = request.headers().get("grpc-timeout");
            header.map(|value| value.to_str().expect("ascii").to_owned())
        };
        let asked = [
            Some("10S"),
            Some("9999m"),
            Some("2M"),
            Some("1H"),
            Some("x"),
            None,
        ];
        assert_eq!(
            asked.map(raised),
            [
                Some("30000m".to_owned()),
                Some("30000m".to_owned()),
                Some("2M".to_owned()),
                Some("1H".to_owned()),
                Some("x".to_owned()),
                None,
            ],
            "10 s, 9.999 s → 30 s; 2 min, 1 h kept; unparsable, none left alone"
        );
    }
}
