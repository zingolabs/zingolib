//! tonic [`Channel`] whose calls feed a [`Recorder`]

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use std::time::Instant;

use tonic::body::Body;
use tonic::transport::channel::ResponseFuture;
use tonic::transport::{Channel, Error};

use super::Recorder;

#[derive(Debug, Clone)]
pub struct IndexerChannel {
    channel: Channel,
    recorder: Option<Recorder>,
}

impl IndexerChannel {
    pub(crate) fn unobserved(channel: Channel) -> Self {
        Self {
            channel,
            recorder: None,
        }
    }

    pub fn observed(channel: Channel, recorder: Recorder) -> Self {
        Self {
            channel,
            recorder: Some(recorder),
        }
    }
}

impl tower::Service<http::Request<Body>> for IndexerChannel {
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
    recorder: Option<Recorder>,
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
