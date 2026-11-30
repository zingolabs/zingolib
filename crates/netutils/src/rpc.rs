#![forbid(unsafe_code)]

use std::future::Future;
use std::time::Duration;

pub(crate) fn timed<Message>(message: Message, timeout: Duration) -> tonic::Request<Message> {
    let mut request = tonic::Request::new(message);
    request.set_timeout(timeout);
    request
}

pub(crate) async fn reply<Reply>(
    response: impl Future<Output = Result<tonic::Response<Reply>, tonic::Status>>,
) -> Result<Reply, tonic::Status> {
    Ok(response.await?.into_inner())
}

pub(crate) async fn call<Message, Reply, Response>(
    message: Message,
    timeout: Duration,
    method: impl FnOnce(tonic::Request<Message>) -> Response,
) -> Result<Reply, tonic::Status>
where
    Response: Future<Output = Result<tonic::Response<Reply>, tonic::Status>>,
{
    reply(method(timed(message, timeout))).await
}

/// As [`call`], boxing a server-streaming reply so the trait that names it never has to name
/// [`tonic::Streaming`] itself. A caller outside this module cannot otherwise produce one, so
/// the trait's own claim to be implementation-agnostic held only for its non-streaming methods.
pub(crate) async fn stream_call<Message, Item, Response>(
    message: Message,
    timeout: Duration,
    method: impl FnOnce(tonic::Request<Message>) -> Response,
) -> Result<tonic::codegen::BoxStream<Item>, tonic::Status>
where
    Response: Future<Output = Result<tonic::Response<tonic::Streaming<Item>>, tonic::Status>>,
    Item: Send + 'static,
{
    Ok(Box::pin(reply(method(timed(message, timeout))).await?))
}
