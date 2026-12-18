//! tonic [`Channel`] to one server, its calls feeding that server's [`ServerRecorder`]

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use std::time::Instant;

use tokio::sync::watch;
use tonic::body::Body;
use tonic::transport::channel::ResponseFuture;
use tonic::transport::{Channel, Error};

use super::{ServerRecorder, ServerStatus};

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
}

impl IndexerChannel {
    pub(crate) fn unobserved(channel: Channel) -> Self {
        Self(Observed {
            channel,
            recorder: None,
        })
    }

    pub fn observed(channel: Channel, recorder: ServerRecorder) -> Self {
        Self(Observed {
            channel,
            recorder: Some(recorder),
        })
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
        tower::Service::poll_ready(&mut self.channel, cx)
    }

    fn call(&mut self, request: http::Request<Body>) -> ObservedCall {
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
        Poll::Ready(answer)
    }
}
