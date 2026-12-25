//! Any unary lightwallet-protocol method over the mixnet, request and answer as proto3 JSON
//!
//! - method + message types looked up by name in the descriptors `build.rs` embeds (none named here)
//! - JSON mapping = proto3's: camelCase names, 64-bit integers as strings, bytes as base64; answers
//!   carry every field, defaults included

use std::time::Duration;

use http::Uri;
use http::uri::PathAndQuery;
use prost::Message as _;
use prost::bytes::{Buf as _, BufMut as _, Bytes};
use prost_reflect::{DescriptorPool, DynamicMessage, MethodDescriptor, SerializeOptions};
use tonic::Status;
use tonic::codec::{Codec, DecodeBuf, Decoder, EncodeBuf, Encoder};

use crate::uplink::{IndexerChannel, NymClient};
use crate::{GetClientError, IndexerError};

const DESCRIPTORS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/walletrpc.fds"));

/// - `Unreached` / `Lost` / `Answered`: as [`IndexerError`]'s (`Answered` = the server's
///   `grpc-status`)
/// - `Deadline`: the caller's whole-call bound, taken as given
#[derive(Debug, thiserror::Error)]
pub enum JsonCallError {
    #[error("refused: mixnet off, the server would see the wallet's IP")]
    SenderExposed,
    #[error("no method {0} in the lightwallet protocol")]
    UnknownMethod(String),
    #[error("{0} streams: only unary methods are called")]
    Streaming(String),
    #[error("request is not the method's JSON: {0}")]
    Request(serde_json::Error),
    #[error(transparent)]
    Server(#[from] GetClientError),
    #[error("server not reached: {0}")]
    Unreached(Status),
    #[error("connection lost mid-call: {0}")]
    Lost(Status),
    #[error("server answered: {0}")]
    Answered(Status),
    #[error("no answer within {0:?}")]
    Deadline(Duration),
    #[error("answer not decoded: {0}")]
    Answer(String),
}

impl NymClient {
    /// One unary call to `server` through a fresh Nym exit
    ///
    /// - `method`: full gRPC path (`/cash.z.wallet.sdk.rpc.CompactTxStreamer/GetLightdInfo`)
    /// - `timeout`: whole call (client start or restart waited out, exit, TLS, request, answer),
    ///   never stretched on a slow link
    pub async fn unary_json(
        &self,
        server: Uri,
        method: &str,
        request: &str,
        timeout: Duration,
    ) -> Result<String, JsonCallError> {
        let channel = self.exit_channel(server)?.into_channel();
        unary_json_over(channel, method, request, timeout).await
    }
}

pub(crate) async fn unary_json_over(
    channel: IndexerChannel,
    method: &str,
    request: &str,
    timeout: Duration,
) -> Result<String, JsonCallError> {
    let called = unary_method(method)?;
    let path = PathAndQuery::try_from(method)
        .map_err(|_not_a_path| JsonCallError::UnknownMethod(method.to_owned()))?;

    let mut json = serde_json::Deserializer::from_str(request);
    let message =
        DynamicMessage::deserialize(called.input(), &mut json).map_err(JsonCallError::Request)?;
    json.end().map_err(JsonCallError::Request)?;
    let message = Bytes::from(message.encode_to_vec());

    let call = raw_unary(channel, path, message, timeout);
    let Ok(answered) = tokio::time::timeout(timeout, call).await else {
        return Err(JsonCallError::Deadline(timeout));
    };
    let answer = match answered {
        Ok(answer) => answer,
        Err(IndexerError::Unreached(status)) => return Err(JsonCallError::Unreached(status)),
        Err(IndexerError::Lost(status)) => return Err(JsonCallError::Lost(status)),
        Err(IndexerError::Answered(status)) => return Err(JsonCallError::Answered(status)),
        // tonic's own timer (`timeout` again, as `grpc-timeout`) fired before ours
        Err(IndexerError::Deadline(_)) => return Err(JsonCallError::Deadline(timeout)),
    };

    let answer = DynamicMessage::decode(called.output(), answer)
        .map_err(|undecoded| JsonCallError::Answer(undecoded.to_string()))?;
    let every_field = SerializeOptions::new().skip_default_fields(false);
    let mut json = serde_json::Serializer::new(Vec::new());
    answer
        .serialize_with_options(&mut json, &every_field)
        .map_err(|unwritten| JsonCallError::Answer(unwritten.to_string()))?;
    String::from_utf8(json.into_inner())
        .map_err(|not_utf8| JsonCallError::Answer(not_utf8.to_string()))
}

/// One encoded `message` to `path`, the encoded answer back
async fn raw_unary(
    channel: IndexerChannel,
    path: PathAndQuery,
    message: Bytes,
    timeout: Duration,
) -> Result<Bytes, IndexerError> {
    let mut grpc = tonic::client::Grpc::new(channel.0);
    let ready = grpc.ready().await;
    ready.map_err(|unready| IndexerError::of(Status::from_error(unready.into())))?;
    let answer = grpc.unary(crate::rpc::timed(message, timeout), path, RawMessages);
    crate::rpc::reply(answer).await
}

/// `path` = `/package.Service/Method` of a unary method in [`DESCRIPTORS`]
fn unary_method(path: &str) -> Result<MethodDescriptor, JsonCallError> {
    let unknown = || JsonCallError::UnknownMethod(path.to_owned());
    let pool = DescriptorPool::decode(DESCRIPTORS)
        .map_err(|undecoded| JsonCallError::Answer(undecoded.to_string()))?;
    let (service, method) = path
        .strip_prefix('/')
        .and_then(|path| path.split_once('/'))
        .ok_or_else(unknown)?;
    let service = pool.get_service_by_name(service).ok_or_else(unknown)?;
    let method = service
        .methods()
        .find(|candidate| candidate.name() == method)
        .ok_or_else(unknown)?;
    if method.is_client_streaming() || method.is_server_streaming() {
        return Err(JsonCallError::Streaming(path.to_owned()));
    }
    Ok(method)
}

/// Messages on the wire as already-encoded bytes (encoding and decoding = `prost_reflect`'s, by
/// descriptor: tonic's own codec wants `Default` message types)
struct RawMessages;

impl Codec for RawMessages {
    type Encode = Bytes;
    type Decode = Bytes;
    type Encoder = Self;
    type Decoder = Self;

    fn encoder(&mut self) -> Self {
        Self
    }

    fn decoder(&mut self) -> Self {
        Self
    }
}

impl Encoder for RawMessages {
    type Item = Bytes;
    type Error = Status;

    fn encode(&mut self, message: Bytes, wire: &mut EncodeBuf<'_>) -> Result<(), Status> {
        wire.put(message);
        Ok(())
    }
}

impl Decoder for RawMessages {
    type Item = Bytes;
    type Error = Status;

    fn decode(&mut self, wire: &mut DecodeBuf<'_>) -> Result<Option<Bytes>, Status> {
        Ok(Some(wire.copy_to_bytes(wire.remaining())))
    }
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;
    use std::time::Duration;

    use http_body_util::{BodyExt as _, StreamBody};
    use hyper::body::{Bytes, Frame, Incoming};
    use hyper_util::rt::{TokioExecutor, TokioIo};
    use prost::Message as _;
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;
    use tokio::task::JoinSet;

    use super::{JsonCallError, unary_json_over};
    use crate::lightwallet_protocol::{BlockId, TxFilter};
    use crate::uplink::{NetworkAccess, Route};

    /// Loopback h2c indexer: `GetLatestBlock` answers a block id, `GetTransaction` `NOT_FOUND`,
    /// `GetLightdInfo` never; every call it receives is recorded as (path, message bytes)
    #[tokio::test]
    async fn a_unary_method_is_called_by_name_with_json_in_and_out() {
        let server = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let server_address = server.local_addr().expect("bound");
        let (received, mut calls) = mpsc::unbounded_channel::<(String, Vec<u8>)>();
        let mut serving = JoinSet::new();
        serving.spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                let (socket, _) = server.accept().await.expect("accept");
                let received = received.clone();
                let answer = hyper::service::service_fn(move |call: http::Request<Incoming>| {
                    let received = received.clone();
                    async move {
                        let path = call.uri().path().to_owned();
                        let framed = call.into_body().collect().await.expect("request body");
                        // 5-byte gRPC frame header, then the message
                        let message = framed.to_bytes().slice(5..).to_vec();
                        received
                            .send((path.clone(), message))
                            .expect("test listens");
                        let mut trailers = http::HeaderMap::new();
                        let frames = match path.as_str() {
                            "/cash.z.wallet.sdk.rpc.CompactTxStreamer/GetLatestBlock" => {
                                let block = BlockId {
                                    height: 2_500_000,
                                    hash: vec![0xab, 0xcd],
                                };
                                let block = block.encode_to_vec();
                                let mut framed = vec![0, 0, 0, 0, block.len() as u8];
                                framed.extend(block);
                                trailers.insert("grpc-status", http::HeaderValue::from_static("0"));
                                vec![Frame::data(Bytes::from(framed)), Frame::trailers(trailers)]
                            }
                            "/cash.z.wallet.sdk.rpc.CompactTxStreamer/GetTransaction" => {
                                trailers.insert("grpc-status", http::HeaderValue::from_static("5"));
                                vec![Frame::trailers(trailers)]
                            }
                            _ => std::future::pending().await,
                        };
                        let frames = frames.into_iter().map(Ok::<_, Infallible>);
                        let mut response =
                            http::Response::new(StreamBody::new(tokio_stream::iter(frames)));
                        response.headers_mut().insert(
                            "content-type",
                            http::HeaderValue::from_static("application/grpc"),
                        );
                        Ok::<_, Infallible>(response)
                    }
                });
                connections.spawn(
                    hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                        .serve_connection(TokioIo::new(socket), answer),
                );
            }
        });
        let indexer: http::Uri = format!("http://{server_address}").parse().expect("uri");
        let access = NetworkAccess::start(Route::Nakednet);
        let channel = || access.grpc(indexer.clone()).expect("http URI");
        let bound = Duration::from_secs(5);

        // answer: 64-bit integer as a string, bytes as base64, camelCase names
        let latest = "/cash.z.wallet.sdk.rpc.CompactTxStreamer/GetLatestBlock";
        let answer = unary_json_over(channel(), latest, "{}", bound).await;
        assert_eq!(
            answer.expect("answered"),
            r#"{"height":"2500000","hash":"q80="}"#
        );
        assert_eq!(calls.recv().await, Some((latest.to_owned(), vec![])));

        // request: JSON → the method's input message; server's own status = `Answered`
        let transaction = "/cash.z.wallet.sdk.rpc.CompactTxStreamer/GetTransaction";
        let refused = unary_json_over(channel(), transaction, r#"{"hash":"q80="}"#, bound).await;
        assert!(
            matches!(&refused, Err(JsonCallError::Answered(status)) if status.code() == tonic::Code::NotFound),
            "{refused:?}"
        );
        let sent = TxFilter {
            block: None,
            index: 0,
            hash: vec![0xab, 0xcd],
        };
        assert_eq!(
            calls.recv().await,
            Some((transaction.to_owned(), sent.encode_to_vec()))
        );

        // caller's bound taken as given
        let info = "/cash.z.wallet.sdk.rpc.CompactTxStreamer/GetLightdInfo";
        let brief = Duration::from_millis(300);
        let unanswered = unary_json_over(channel(), info, "{}", brief).await;
        assert!(
            matches!(unanswered, Err(JsonCallError::Deadline(after)) if after == brief),
            "{unanswered:?}"
        );
        assert_eq!(calls.recv().await, Some((info.to_owned(), vec![])));

        // refused before anything is sent
        let unknown = "/cash.z.wallet.sdk.rpc.CompactTxStreamer/Nope";
        let streaming = "/cash.z.wallet.sdk.rpc.CompactTxStreamer/GetBlockRange";
        let no_method = unary_json_over(channel(), unknown, "{}", bound).await;
        let not_unary = unary_json_over(channel(), streaming, "{}", bound).await;
        let no_path = unary_json_over(channel(), "GetLightdInfo", "{}", bound).await;
        let not_its_json = unary_json_over(channel(), latest, r#"{"height":1}"#, bound).await;
        let trailing = unary_json_over(channel(), latest, "{} {}", bound).await;
        assert!(
            matches!(&no_method, Err(JsonCallError::UnknownMethod(method)) if method == unknown),
            "{no_method:?}"
        );
        assert!(
            matches!(&not_unary, Err(JsonCallError::Streaming(method)) if method == streaming),
            "{not_unary:?}"
        );
        assert!(
            matches!(no_path, Err(JsonCallError::UnknownMethod(_))),
            "{no_path:?}"
        );
        assert!(
            matches!(not_its_json, Err(JsonCallError::Request(_))),
            "{not_its_json:?}"
        );
        assert!(
            matches!(trailing, Err(JsonCallError::Request(_))),
            "{trailing:?}"
        );
        assert!(calls.try_recv().is_err(), "nothing sent for a refused call");

        access.shutdown().await;
    }
}
