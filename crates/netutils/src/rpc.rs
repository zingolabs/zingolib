#![forbid(unsafe_code)]

use std::future::Future;
use std::time::Duration;

use crate::IndexerError;

/// Server stream of `T`, every failure an [`IndexerError`]
#[derive(Debug)]
pub struct IndexerStream<T>(tonic::Streaming<T>);

impl<T> IndexerStream<T> {
    /// Next message; `Ok(None)` = the server ended the stream with `grpc-status: OK` (a cut stream
    /// = `Err(Lost)`, never `None`)
    pub async fn next(&mut self) -> Result<Option<T>, IndexerError> {
        self.0.message().await.map_err(IndexerError::of)
    }
}

pub(crate) fn timed<Message>(message: Message, timeout: Duration) -> tonic::Request<Message> {
    let mut request = tonic::Request::new(message);
    request.set_timeout(timeout);
    request
}

pub(crate) async fn reply<Reply>(
    response: impl Future<Output = Result<tonic::Response<Reply>, tonic::Status>>,
) -> Result<Reply, IndexerError> {
    let response = response.await.map_err(IndexerError::of)?;
    Ok(response.into_inner())
}

pub(crate) async fn stream<T>(
    response: impl Future<Output = Result<tonic::Response<tonic::Streaming<T>>, tonic::Status>>,
) -> Result<IndexerStream<T>, IndexerError> {
    reply(response).await.map(IndexerStream)
}

pub(crate) async fn call<Message, Reply, Response>(
    message: Message,
    timeout: Duration,
    method: impl FnOnce(tonic::Request<Message>) -> Response,
) -> Result<Reply, IndexerError>
where
    Response: Future<Output = Result<tonic::Response<Reply>, tonic::Status>>,
{
    reply(method(timed(message, timeout))).await
}

pub(crate) async fn call_stream<Message, T, Response>(
    message: Message,
    timeout: Duration,
    method: impl FnOnce(tonic::Request<Message>) -> Response,
) -> Result<IndexerStream<T>, IndexerError>
where
    Response: Future<Output = Result<tonic::Response<tonic::Streaming<T>>, tonic::Status>>,
{
    call(message, timeout, method).await.map(IndexerStream)
}
