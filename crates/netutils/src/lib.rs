//! A complete [`Indexer`] abstraction for communicating with Zcash chain
//! indexers (`zingod`).
//!
//! # Organizing principle
//!
//! The [`Indexer`] trait is the sole interface a Zcash wallet or tool needs
//! to query, sync, and transmit against a chain indexer. It is
//! implementation-agnostic: production code uses the provided [`GrpcIndexer`]
//! (gRPC over tonic), while tests can supply a mock implementor with no
//! network dependency.
//!
//! All proto types are generated at build time from the definitions of
//! [`zcash/lightwallet-protocol`](https://github.com/zcash/lightwallet-protocol)
//! in `proto/walletrpc`, and are public in [`lightwallet_protocol`].
//!
//! # Feature gates
//!
//! All features are **off by default**.
//!
//! | Feature | What it enables |
//! |---|---|
//! | `globally-public-transparent` | `TransparentIndexer` sub-trait for t-address balance, transaction history, and UTXO queries. Pulls in `tokio-stream`. |
//! | `nym` | [`nym::NymClient`]: in-process Nym client (nym-sdk 4.0): TCP streams through public exits; Nym transports of [`uplink::NetworkAccess`]. |
//!

use std::fmt;
use std::future::Future;
use std::marker::PhantomData;
use std::time::Duration;

use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder, MaybeHttpsStream};
use hyper_util::client::legacy::connect::HttpConnector;
use tonic::Request;
use tonic::transport::Endpoint;
use tower::ServiceExt;

use lightwallet_protocol::{
    BlockId, BlockRange, ChainSpec, CompactBlock, CompactTx, CompactTxStreamerClient, Empty,
    GetMempoolTxRequest, GetSubtreeRootsArg, LightdInfo, RawTransaction, StandardFee, SubtreeRoot,
    TxFilter,
};

pub mod crypto;
pub mod default_indexer;
pub mod diag;
pub mod dns;
pub mod error;
mod json_call;
pub mod uplink;
pub use json_call::JsonCallError;

pub use crypto::ensure_default_crypto_provider;

pub mod request;
mod rpc;
pub use rpc::IndexerStream;
// The temporal parameters of every crate that can see this one, including
// the values owned by tests (`time::test`). See the module's registry.
pub mod time;
pub mod wire;
pub use error::*;

/// gRPC bindings of the lightwallet protocol (package `cash.z.wallet.sdk.rpc`).
pub mod lightwallet_protocol {
    tonic::include_proto!("cash.z.wallet.sdk.rpc");

    pub use compact_tx_streamer_client::CompactTxStreamerClient;
    #[cfg(feature = "experimental")]
    pub use compact_tx_streamer_server::{CompactTxStreamer, CompactTxStreamerServer};
}
pub use tonic::Status;
use uplink::IndexerChannel;
pub use uplink::{NetworkAccess, NetworkStatus};

#[cfg(feature = "globally-public-transparent")]
mod globally_public;
#[cfg(feature = "globally-public-transparent")]
pub use globally_public::TransparentIndexer;

pub mod nym;

/// The committed localhost certificate and key.
#[cfg(any(test, feature = "experimental"))]
pub mod test_tls {
    /// The self-signed `localhost` certificate.
    pub const LOCALHOST_CERT_PEM: &[u8] = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/test-data/localhost.pem"
    ));
    /// Its private key.
    pub const LOCALHOST_KEY_PEM: &[u8] = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/test-data/localhost.key"
    ));
}

/// The TCP half of a connection to an indexer, built here rather than left to
/// tonic so that [`crate::time::INDEXER_CONNECT_TIMEOUT`] covers the TLS
/// handshake as well.
///
/// tonic applies `Endpoint::connect_timeout` in one of two places. Through
/// `connect` and `connect_lazy` it reaches only the TCP connector, so a path
/// that accepts the connection and then goes silent stalls the handshake with
/// no bound at all. Through `connect_with_connector` it wraps the whole
/// connector, TLS included. This one is configured the way tonic's own would be
/// for these endpoints.
fn indexer_connector<R>(resolver: R) -> HttpConnector<R> {
    let mut http = HttpConnector::new_with_resolver(resolver);
    http.enforce_http(false);
    http.set_nodelay(true);
    // half-open connection (NAT rebind, network left behind) dropped by the kernel, not kept
    let (idle, interval, retries) = crate::time::INDEXER_TCP_KEEPALIVE;
    http.set_keepalive(Some(idle));
    http.set_keepalive_interval(Some(interval));
    http.set_keepalive_retries(Some(retries));
    #[cfg(any(target_os = "android", target_os = "linux"))]
    http.set_tcp_user_timeout(Some(crate::time::INDEXER_TCP_UNACKED));
    http
}

fn mozilla_roots() -> rustls::RootCertStore {
    rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned())
}

fn client_config_trusting(roots: rustls::RootCertStore) -> rustls::ClientConfig {
    rustls::ClientConfig::builder_with_provider(crypto::process_crypto_provider())
        .with_safe_default_protocol_versions()
        .expect("the process crypto provider holds a cipher suite for a default TLS version")
        .with_root_certificates(roots)
        .with_no_client_auth()
}

fn client_tls_config(roots: rustls::RootCertStore) -> rustls::ClientConfig {
    let mut config = client_config_trusting(roots);

    // Resumption MUST be set to disabled to stop us from resending
    // tracking tokens to server when switching from wifi->cellular backhaul
    config.resumption = rustls::client::Resumption::disabled();
    config
}

/// TLS over transport `C` (`HttpConnector` = direct TCP, [`nym::NymClient::exit_connector`] = a mixnet exit)
type IndexerHttps<C = HttpConnector> = HttpsConnector<C>;
#[cfg(test)]
type IndexerConnection = <IndexerHttps as tower::Service<http::Uri>>::Response;
type IndexerDialError<C = HttpConnector> = <IndexerHttps<C> as tower::Service<http::Uri>>::Error;

const ALPN_H2: &[u8] = b"h2";

#[derive(Debug, thiserror::Error)]
#[error("HTTP/2 was not negotiated.")]
struct H2NotNegotiated;

fn require_h2<T>(stream: MaybeHttpsStream<T>) -> Result<MaybeHttpsStream<T>, H2NotNegotiated> {
    let refused = match &stream {
        MaybeHttpsStream::Https(tls) => tls.inner().get_ref().1.alpn_protocol() != Some(ALPN_H2),
        MaybeHttpsStream::Http(_) => false,
    };
    match refused {
        true => Err(H2NotNegotiated),
        false => Ok(stream),
    }
}

/// Attempt ended before the handshake finished with no verdict on the server, anywhere in
/// `error`'s chain
///
/// - peer closed the stream: EOF, reset, abort
/// - routed: the stream's exit refused (`ConnectionRefused`) or stayed silent (`TimedOut`)
fn no_verdict_on_server(error: &(dyn std::error::Error + 'static)) -> bool {
    use std::io::ErrorKind::{
        BrokenPipe, ConnectionAborted, ConnectionRefused, ConnectionReset, TimedOut, UnexpectedEof,
    };
    let mut source = Some(error);
    while let Some(error) = source {
        let Some(io) = error.downcast_ref::<std::io::Error>() else {
            source = error.source();
            continue;
        };
        if matches!(
            io.kind(),
            UnexpectedEof
                | ConnectionReset
                | ConnectionAborted
                | BrokenPipe
                | ConnectionRefused
                | TimedOut
        ) {
            return true;
        }
        // io::Error::source() skips its own wrapped error (hyper wraps a reset as `Other`)
        source = match io.get_ref() {
            Some(wrapped) => Some(wrapped),
            None => error.source(),
        };
    }
    false
}

/// tonic endpoint for `uri` (`http` / `https` with an authority)
fn indexer_endpoint(uri: &http::Uri) -> Result<Endpoint, GetClientError> {
    if !matches!(uri.scheme_str(), Some("http" | "https")) {
        return Err(GetClientError::InvalidScheme);
    }
    let authority = uri.authority().ok_or(GetClientError::InvalidAuthority)?;
    Ok(Endpoint::from_shared(format!("http://{authority}"))?.origin(uri.clone()))
}

/// `https` dial of `uri`, a fresh attempt after each one stalled past `attempt` or ended by
/// [`no_verdict_on_server`] (routed: fresh exit); nothing of a request sent yet, caller's deadline
/// ends it
pub(crate) async fn dial_until_verdict<C, T>(
    https: IndexerHttps<C>,
    uri: http::Uri,
    attempt: Duration,
) -> Result<MaybeHttpsStream<T>, IndexerDialError<C>>
where
    IndexerHttps<C>: tower::Service<http::Uri, Response = MaybeHttpsStream<T>> + Clone,
    IndexerDialError<C>: std::ops::Deref<Target = dyn std::error::Error + Send + Sync>,
{
    loop {
        let dialing = https.clone().oneshot(uri.clone());
        match tokio::time::timeout(attempt, dialing).await {
            Ok(Ok(dialed)) => return Ok(dialed),
            Ok(Err(error)) if !no_verdict_on_server(&*error) => return Err(error),
            Ok(Err(_no_verdict)) => {}
            Err(_stalled) => {}
        }
    }
}

/// Dial for `uri` over `transport`: TLS (resumption off, h2 required) wraps whatever byte stream
/// `transport` yields
/// - `deadlines()`, read at each dial = (whole dial, one attempt)
/// - attempt < whole dial: [`dial_until_verdict`]; else one attempt, its error the dial's
fn indexer_dial_over<C, T>(
    uri: http::Uri,
    roots: rustls::RootCertStore,
    transport: C,
    deadlines: impl Fn() -> (Duration, Duration) + Clone + Send + Sync + 'static,
) -> impl tower::Service<
    http::Uri,
    Response = MaybeHttpsStream<T>,
    Error = IndexerDialError<C>,
    Future: Send,
> + Clone
+ Send
+ 'static
where
    IndexerHttps<C>: tower::Service<http::Uri, Response = MaybeHttpsStream<T>, Future: Send>
        + Clone
        + Send
        + 'static,
    IndexerDialError<C>: From<H2NotNegotiated>
        + From<std::io::Error>
        + std::ops::Deref<Target = dyn std::error::Error + Send + Sync>,
{
    let https = HttpsConnectorBuilder::new()
        .with_tls_config(client_tls_config(roots))
        .https_or_http() // plaintext only for `http://` URIs, never a fallback
        .enable_http2()
        .wrap_connector(transport);
    tower::service_fn(move |_tonic_dial: http::Uri| {
        let (https, uri) = (https.clone(), uri.clone());
        let (connect, attempt) = deadlines();
        let attempts = async move {
            let dialed = match attempt < connect {
                true => dial_until_verdict(https, uri, attempt).await?,
                false => https.oneshot(uri).await?,
            };
            Ok(require_h2(dialed)?)
        };
        async move {
            match tokio::time::timeout(connect, attempts).await {
                Ok(dialed) => dialed,
                // `TimedOut` kind = what callers classify a dial timeout by
                Err(_elapsed) => Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("no connection within {connect:?}"),
                )
                .into()),
            }
        }
    })
}

/// `nym`'s exit path as a TCP transport (hyper IO)
fn nym_transport(
    nym: &nym::NymClient,
) -> impl tower::Service<
    http::Uri,
    Response = hyper_util::rt::TokioIo<nym::ExitStream>,
    Error = nym::NymError,
    Future: Send,
> + Clone
+ Send
+ Sync
+ 'static {
    tower::ServiceBuilder::new()
        .map_response(hyper_util::rt::TokioIo::new)
        .service(nym.exit_connector())
}

/// [`nym_transport`] for an indexer at `uri` (`https` only: the exit sees the bytes)
fn nym_indexer_transport(
    uri: &http::Uri,
    nym: &nym::NymClient,
) -> Result<
    impl tower::Service<
        http::Uri,
        Response = hyper_util::rt::TokioIo<nym::ExitStream>,
        Error = nym::NymError,
        Future: Send,
    > + Clone
    + Send
    + Sync
    + 'static,
    GetClientError,
> {
    match uri.scheme_str() {
        Some("https") => Ok(nym_transport(nym)),
        _ => Err(GetClientError::InvalidScheme),
    }
}

/// Nakednet [`indexer_dial_over`] deadlines: one attempt = the whole dial
fn nakednet_deadlines() -> (Duration, Duration) {
    (time::INDEXER_CONNECT_TIMEOUT, time::INDEXER_CONNECT_TIMEOUT)
}

/// Hardened channel to `uri`, dialled before it returns; unobserved (no [`NetworkAccess`] behind it)
pub async fn indexer_channel(uri: http::Uri) -> Result<IndexerChannel, GetClientError> {
    let endpoint = indexer_endpoint(&uri)?;
    let transport = indexer_connector(dns::hyper_resolver(dns::Resolver::Encrypted));
    let dial = indexer_dial_over(uri, mozilla_roots(), transport, nakednet_deadlines);
    let channel = endpoint.connect_with_connector(dial).await?;
    Ok(IndexerChannel::unobserved(channel))
}

/// As [`indexer_channel`], dialled on first use under `resolver`
#[cfg(test)]
fn lazy_channel(uri: http::Uri, resolver: dns::Resolver) -> Result<IndexerChannel, GetClientError> {
    let endpoint = indexer_endpoint(&uri)?;
    let transport = indexer_connector(dns::hyper_resolver(resolver));
    let dial = indexer_dial_over(uri, mozilla_roots(), transport, nakednet_deadlines);
    Ok(IndexerChannel::unobserved(
        endpoint.connect_with_connector_lazy(dial),
    ))
}

/// As [`indexer_channel`], each connection one `route` call with TLS end to end over it (`https` only)
pub async fn indexer_channel_over<C>(
    uri: http::Uri,
    route: C,
) -> Result<IndexerChannel, GetClientError>
where
    C: tower::Service<http::Uri> + Clone + Send + 'static,
    C::Response: tokio::io::AsyncRead
        + tokio::io::AsyncWrite
        + hyper_util::client::legacy::connect::Connection
        + Send
        + Unpin
        + 'static,
    C::Future: Send + 'static,
    C::Error: Into<tower::BoxError>,
{
    if uri.scheme_str() != Some("https") {
        return Err(GetClientError::InvalidScheme);
    }
    let route = tower::ServiceBuilder::new()
        .map_response(hyper_util::rt::TokioIo::new)
        .service(route);
    let deadlines = || (time::ROUTED_CONNECT_TIMEOUT, time::ROUTED_DIAL_ATTEMPT);
    let endpoint = indexer_endpoint(&uri)?;
    let dial = indexer_dial_over(uri, mozilla_roots(), route, deadlines);
    let channel = endpoint.connect_with_connector(dial).await?;
    let least_deadline = uplink::LeastDeadline::Fixed(time::ROUTED_RPC_TIMEOUT);
    Ok(IndexerChannel::routed(channel, least_deadline))
}

/// Trait for communicating with a Zcash chain indexer.
///
/// Implementors provide access to a server speaking the lightwallet gRPC protocol.
/// Callers can depend on the following guarantees:
///
/// - Each method opens a fresh connection (or reuses a pooled one) — no
///   persistent session state is assumed between calls.
pub trait Indexer {
    type TreeState;

    /// Return server metadata (chain name, block height, version, etc.).
    ///
    /// The returned [`LightdInfo`] includes the chain name, current block height,
    /// server version, and consensus branch ID. Callers should not cache this
    /// value across sync boundaries as the block height is a point-in-time snapshot.
    fn get_lightd_info(
        &mut self,
        timeout: Duration,
    ) -> impl Future<Output = Result<LightdInfo, IndexerError>> + Send;

    /// Return the backend's standard fee report.
    ///
    /// The [`StandardFee`] carries the ZIP 317 marginal fee, zatoshis per
    /// logical action, the backend's `getstandardfee` RPC reports, and the
    /// fee-estimator version (0 is the static ZIP 317 marginal fee).
    /// Backends predating the RPC answer `Unimplemented`.
    fn get_standard_fee(
        &mut self,
        timeout: Duration,
    ) -> impl Future<Output = Result<StandardFee, IndexerError>> + Send;

    /// Return the height and hash of the chain tip.
    ///
    /// The returned [`BlockId`] identifies the most recent block the server
    /// is aware of. The hash may be omitted by some implementations.
    fn get_latest_block(
        &mut self,
        timeout: Duration,
    ) -> impl Future<Output = Result<BlockId, IndexerError>> + Send;

    /// Fetch the note commitment tree state for the given block.
    ///
    /// Returns Sapling and Orchard commitment tree frontiers as of the
    /// end of the specified block. The block can be identified by height,
    /// hash, or both via [`BlockId`]. Requesting an unmined block is an error.
    fn get_tree_state(
        &mut self,
        block_id: BlockId,
        timeout: Duration,
    ) -> impl Future<Output = Result<Self::TreeState, IndexerError>> + Send;

    /// Return the compact block at the given height.
    ///
    /// The returned [`CompactBlock`] contains compact transaction data
    /// sufficient for trial decryption and nullifier detection.
    fn get_block(
        &mut self,
        block_id: BlockId,
        timeout: Duration,
    ) -> impl Future<Output = Result<CompactBlock, IndexerError>> + Send;

    /// Return the compact block at the given height, containing only nullifiers.
    ///
    /// The returned [`CompactBlock`] omits output data, retaining only
    /// spend nullifiers. Callers should migrate to [`get_block`](Indexer::get_block).
    #[deprecated(note = "use get_block instead")]
    fn get_block_nullifiers(
        &mut self,
        block_id: BlockId,
        timeout: Duration,
    ) -> impl Future<Output = Result<CompactBlock, IndexerError>> + Send;

    /// Return a stream of consecutive compact blocks for the given range.
    ///
    /// Both endpoints of the range are inclusive. If `start <= end`, blocks
    /// are yielded in ascending height order; if `start > end`, blocks are
    /// yielded in descending height order. See the test
    /// `tests::get_block_range_supports_descending_order` for a live
    /// verification of descending order against a public indexer.
    ///
    /// Callers must consume or drop the stream before the connection is reused.
    fn get_block_range(
        &mut self,
        range: BlockRange,
        timeout: Duration,
    ) -> impl Future<Output = Result<IndexerStream<CompactBlock>, IndexerError>> + Send;

    /// Return a stream of consecutive compact blocks (nullifiers only) for the given range.
    ///
    /// Same streaming guarantees as [`get_block_range`](Indexer::get_block_range)
    /// but each block contains only nullifiers.
    /// Callers should migrate to [`get_block_range`](Indexer::get_block_range).
    #[deprecated(note = "use get_block_range instead")]
    fn get_block_range_nullifiers(
        &mut self,
        range: BlockRange,
        timeout: Duration,
    ) -> impl Future<Output = Result<IndexerStream<CompactBlock>, IndexerError>> + Send;

    /// Return the full serialized transaction matching the given filter.
    ///
    /// The filter identifies a transaction by its txid hash. The returned
    /// [`RawTransaction`] contains the complete serialized bytes and the
    /// block height at which it was mined (0 if in the mempool).
    fn get_transaction(
        &mut self,
        filter: TxFilter,
        timeout: Duration,
    ) -> impl Future<Output = Result<RawTransaction, IndexerError>> + Send;

    /// Return a stream of compact transactions currently in the mempool.
    ///
    /// The request may include txid suffixes to exclude from the results,
    /// allowing the caller to avoid re-fetching known transactions.
    /// Results may be seconds out of date.
    fn get_mempool_tx(
        &mut self,
        request: GetMempoolTxRequest,
        timeout: Duration,
    ) -> impl Future<Output = Result<IndexerStream<CompactTx>, IndexerError>> + Send;

    /// Return a stream of raw mempool transactions.
    ///
    /// The stream remains open while there are mempool transactions and
    /// closes when a new block is mined. It is a subscription with no
    /// natural end time, so it carries no call deadline: the server ends it,
    /// and [`crate::time::INDEXER_CONNECT_TIMEOUT`] bounds the connection
    /// it is opened on.
    fn get_mempool_stream(
        &mut self,
    ) -> impl Future<Output = Result<IndexerStream<RawTransaction>, IndexerError>> + Send;

    /// Return the note commitment tree state at the chain tip.
    ///
    /// Equivalent to calling [`get_tree_state`](Indexer::get_tree_state) with
    /// the current tip height, but avoids the need to query the tip first.
    fn get_latest_tree_state(
        &mut self,
        timeout: Duration,
    ) -> impl Future<Output = Result<Self::TreeState, IndexerError>> + Send;

    /// Return a stream of subtree roots for the given shielded protocol.
    ///
    /// Yields roots in ascending index order starting from `start_index`.
    /// Pass `max_entries = 0` to request all available roots.
    fn get_subtree_roots(
        &mut self,
        arg: GetSubtreeRootsArg,
        timeout: Duration,
    ) -> impl Future<Output = Result<IndexerStream<SubtreeRoot>, IndexerError>> + Send;
}

/// ```compile_fail
/// # use zl_netutils::lightwallet_protocol::RawTransaction;
/// # use zl_netutils::{GetClientError, GrpcIndexer, Indexer as _, NetworkAccess};
/// # async fn send(access: NetworkAccess, uri: http::Uri) -> Result<(), GetClientError> {
/// let nakednet = GrpcIndexer::over_channel(access.grpc(uri)?);
/// let transaction = RawTransaction { data: vec![], height: 0 };
/// let _ = nakednet.clone().send_transaction(transaction, std::time::Duration::ZERO).await;
/// # Ok(())
/// # }
/// ```
pub struct GrpcIndexer<V = wire::Generated> {
    client: CompactTxStreamerClient<uplink::Observed>,
    vocabulary: PhantomData<fn() -> V>,
}

impl<V> Clone for GrpcIndexer<V> {
    fn clone(&self) -> Self {
        Self {
            client: self.client.clone(),
            vocabulary: PhantomData,
        }
    }
}

impl<V> fmt::Debug for GrpcIndexer<V> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GrpcIndexer")
            .field("client", &self.client)
            .field("vocabulary", &self.vocabulary)
            .finish()
    }
}

impl<V> GrpcIndexer<V> {
    #[must_use]
    pub fn with_vocabulary<W>(self) -> GrpcIndexer<W> {
        GrpcIndexer {
            client: self.client,
            vocabulary: PhantomData,
        }
    }
}

impl GrpcIndexer {
    /// Channels: [`NetworkAccess::grpc`] or a bare [`indexer_channel`]
    pub fn over_channel(channel: IndexerChannel) -> Self {
        Self {
            client: CompactTxStreamerClient::new(channel.0),
            vocabulary: PhantomData,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransmitterRoute {
    Mixnet,
    #[cfg(any(test, feature = "experimental"))]
    Nakednet,
}

impl TransmitterRoute {
    pub fn is_mixnet(self) -> bool {
        matches!(self, Self::Mixnet)
    }
}

#[derive(Debug, Clone)]
pub struct Transmitter(GrpcIndexer, TransmitterRoute);

impl Transmitter {
    pub(crate) fn over_channel(channel: uplink::ExitChannel) -> Self {
        Self(
            GrpcIndexer::over_channel(channel.into_channel()),
            TransmitterRoute::Mixnet,
        )
    }

    #[cfg(any(test, feature = "experimental"))]
    pub(crate) fn over_nakednet_channel(channel: IndexerChannel) -> Self {
        Self(
            GrpcIndexer::over_channel(channel),
            TransmitterRoute::Nakednet,
        )
    }

    pub fn route(&self) -> TransmitterRoute {
        self.1
    }

    /// - Sends one `SendTransaction` request to the indexer.
    pub async fn send_transaction(
        &mut self,
        tx: RawTransaction,
        timeout: Duration,
    ) -> Result<String, SendTransactionError> {
        let sendresponse = rpc::call(tx, timeout, |request| {
            self.0.client.send_transaction(request)
        })
        .await?;
        Ok(parse_send_response(
            sendresponse.error_code,
            sendresponse.error_message,
        )?)
    }

    /// - Sends one `GetTransaction` request to the indexer.
    pub async fn get_transaction(
        &mut self,
        filter: TxFilter,
        timeout: Duration,
    ) -> Result<RawTransaction, IndexerError> {
        self.0.get_transaction(filter, timeout).await
    }
}

/// A lightwalletd `SendResponse` rejection: the server heard the submission
/// and said no, reported with its complete data (the numeric code and the
/// message), so the caller decides what to make of it.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("code {code}: {message}")]
pub struct SendRejection {
    /// The server's nonzero `error_code`.
    pub code: i32,
    /// The server's `error_message`, verbatim.
    pub message: String,
}

#[derive(Clone, Debug, thiserror::Error)]
pub enum SendTransactionError {
    #[error(transparent)]
    Rejected(#[from] SendRejection),
    #[error(transparent)]
    Failed(#[from] IndexerError),
}

/// Interpret a lightwalletd `SendResponse`: `error_code` 0 means the
/// transaction was accepted and `error_message` carries the txid (sometimes
/// quote-wrapped, which is stripped). Any other code is a rejection carrying
/// both fields. The single definition that [`Transmitter::send_transaction`]
/// reads a reply with.
pub fn parse_send_response(
    error_code: i32,
    error_message: String,
) -> Result<String, SendRejection> {
    if error_code == 0 {
        let mut transaction_id = error_message;
        // The length guard keeps a lone `"` from satisfying both quote
        // checks with the same byte and panicking the slice below.
        if transaction_id.starts_with('\"')
            && transaction_id.ends_with('\"')
            && transaction_id.len() >= 2
        {
            transaction_id = transaction_id[1..transaction_id.len() - 1].to_string();
        }
        Ok(transaction_id)
    } else {
        Err(SendRejection {
            code: error_code,
            message: error_message,
        })
    }
}

#[cfg(test)]
mod transmitter_route {
    use super::TransmitterRoute;

    #[test]
    fn only_the_mixnet_route_is_mixnet() {
        assert!(TransmitterRoute::Mixnet.is_mixnet());
        assert!(!TransmitterRoute::Nakednet.is_mixnet());
    }
}

#[cfg(test)]
mod send_response_parsing {
    use super::*;

    #[test]
    fn acceptance_unquotes_the_txid() {
        assert_eq!(
            parse_send_response(0, "\"deadbeef\"".to_string()),
            Ok("deadbeef".to_string())
        );
    }

    #[test]
    fn acceptance_passes_a_bare_txid_through() {
        assert_eq!(
            parse_send_response(0, "deadbeef".to_string()),
            Ok("deadbeef".to_string())
        );
    }

    #[test]
    fn rejection_carries_the_code_and_the_server_message() {
        assert_eq!(
            parse_send_response(-25, "failed to validate".to_string()),
            Err(SendRejection {
                code: -25,
                message: "failed to validate".to_string()
            })
        );
    }

    /// A one-character `"` message satisfies both `starts_with('"')` and
    /// `ends_with('"')` (they see the same byte), so unquoting must not
    /// slice `[1..0]`. Pins the review's finding 4.
    #[test]
    fn a_lone_quote_acceptance_does_not_panic() {
        assert_eq!(
            parse_send_response(0, "\"".to_string()),
            Ok("\"".to_string())
        );
    }
}

impl<V: wire::Vocabulary> Indexer for GrpcIndexer<V> {
    type TreeState = V::TreeState;

    async fn get_lightd_info(&mut self, timeout: Duration) -> Result<LightdInfo, IndexerError> {
        rpc::call(Empty {}, timeout, |request| {
            self.client.get_lightd_info(request)
        })
        .await
    }

    async fn get_standard_fee(&mut self, timeout: Duration) -> Result<StandardFee, IndexerError> {
        rpc::call(Empty {}, timeout, |request| {
            self.client.get_standard_fee(request)
        })
        .await
    }

    async fn get_latest_block(&mut self, timeout: Duration) -> Result<BlockId, IndexerError> {
        rpc::call(ChainSpec {}, timeout, |request| {
            self.client.get_latest_block(request)
        })
        .await
    }

    async fn get_tree_state(
        &mut self,
        block_id: BlockId,
        timeout: Duration,
    ) -> Result<V::TreeState, IndexerError> {
        rpc::call(block_id, timeout, |request| {
            self.client.get_tree_state(request)
        })
        .await
        .map(V::tree_state)
    }

    async fn get_block(
        &mut self,
        block_id: BlockId,
        timeout: Duration,
    ) -> Result<CompactBlock, IndexerError> {
        rpc::call(block_id, timeout, |request| self.client.get_block(request)).await
    }

    #[allow(deprecated)]
    async fn get_block_nullifiers(
        &mut self,
        block_id: BlockId,
        timeout: Duration,
    ) -> Result<CompactBlock, IndexerError> {
        rpc::call(block_id, timeout, |request| {
            self.client.get_block_nullifiers(request)
        })
        .await
    }

    async fn get_block_range(
        &mut self,
        range: BlockRange,
        timeout: Duration,
    ) -> Result<IndexerStream<CompactBlock>, IndexerError> {
        rpc::call_stream(range, timeout, |request| {
            self.client.get_block_range(request)
        })
        .await
    }

    #[allow(deprecated)]
    async fn get_block_range_nullifiers(
        &mut self,
        range: BlockRange,
        timeout: Duration,
    ) -> Result<IndexerStream<CompactBlock>, IndexerError> {
        rpc::call_stream(range, timeout, |request| {
            self.client.get_block_range_nullifiers(request)
        })
        .await
    }

    async fn get_transaction(
        &mut self,
        filter: TxFilter,
        timeout: Duration,
    ) -> Result<RawTransaction, IndexerError> {
        rpc::call(filter, timeout, |request| {
            self.client.get_transaction(request)
        })
        .await
    }

    async fn get_mempool_tx(
        &mut self,
        request: GetMempoolTxRequest,
        timeout: Duration,
    ) -> Result<IndexerStream<CompactTx>, IndexerError> {
        rpc::call_stream(request, timeout, |request| {
            self.client.get_mempool_tx(request)
        })
        .await
    }

    async fn get_mempool_stream(&mut self) -> Result<IndexerStream<RawTransaction>, IndexerError> {
        let request = Request::new(Empty {});
        rpc::stream(self.client.get_mempool_stream(request)).await
    }

    async fn get_latest_tree_state(
        &mut self,
        timeout: Duration,
    ) -> Result<V::TreeState, IndexerError> {
        rpc::call(Empty {}, timeout, |request| {
            self.client.get_latest_tree_state(request)
        })
        .await
        .map(V::tree_state)
    }

    async fn get_subtree_roots(
        &mut self,
        arg: GetSubtreeRootsArg,
        timeout: Duration,
    ) -> Result<IndexerStream<SubtreeRoot>, IndexerError> {
        rpc::call_stream(arg, timeout, |request| {
            self.client.get_subtree_roots(request)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    //! Unit and integration-style tests for `zl-netutils`.
    //!
    //! These tests focus on:
    //! - TLS test asset sanity (`test-data/localhost.pem` + `.key`)
    //! - Rustls plumbing (adding a local cert to a root store)
    //! - Connector correctness (scheme validation, HTTP/2 expectations)
    //! - URI rewrite behavior (no panics; returns structured errors)
    //!
    //! Notes:
    //! - Some tests spin up an in-process TLS server and use aggressive timeouts to
    //!   avoid hangs under nextest.
    //! - We explicitly install a rustls crypto provider to avoid
    //!   provider-selection panics in test binaries.

    use crate::default_indexer;
    use http::{Request, Response};
    use hyper::{
        body::{Bytes, Incoming},
        service::service_fn,
    };
    use hyper_util::rt::TokioIo;
    use tokio::{net::TcpListener, sync::oneshot, time::timeout};
    use tokio_rustls::{TlsAcceptor, rustls};

    use super::*;

    use tokio_rustls::rustls::RootCertStore;

    use crate::time::test::LOCAL_TLS_TEST_BOUND;

    const LOCALHOST_CERT_COUNT: usize = 1;

    fn with_localhost_cert(roots: RootCertStore) -> RootCertStore {
        let mut pem = test_tls::LOCALHOST_CERT_PEM;
        rustls_pemfile::certs(&mut pem).fold(roots, |mut roots, cert| {
            let cert = cert.expect("the embedded localhost.pem is well-formed PEM");
            roots
                .add(cert)
                .expect("the embedded localhost.pem holds an X.509 certificate");
            roots
        })
    }

    struct UnderivedVocabulary;

    impl wire::Vocabulary for UnderivedVocabulary {
        type TreeState = u64;

        fn tree_state(reply: lightwallet_protocol::TreeState) -> Self::TreeState {
            reply.height
        }
    }

    fn require_clone_and_debug<T: Clone + fmt::Debug>() {}

    #[test]
    fn an_indexer_is_clone_and_debug_for_a_vocabulary_that_is_neither() {
        require_clone_and_debug::<GrpcIndexer<UnderivedVocabulary>>();
    }

    #[test]
    fn with_localhost_cert_adds_the_embedded_certificate() {
        let roots = with_localhost_cert(RootCertStore::empty());

        assert_eq!(roots.len(), LOCALHOST_CERT_COUNT);
    }

    /// Ensures the committed localhost test certificate exists and is parseable as X.509.
    ///
    /// This catches:
    /// - missing file / wrong working directory assumptions
    /// - invalid PEM encoding
    /// - accidentally committing the wrong artifact (e.g., key instead of cert)
    #[test]
    fn localhost_cert_file_exists_and_is_parseable() {
        const CERT_PATH: &str = "test-data/localhost.pem";

        let pem = std::fs::read(CERT_PATH).expect("missing test-data/localhost.pem");

        let mut cursor = std::io::BufReader::new(pem.as_slice());
        let certs = rustls_pemfile::certs(&mut cursor)
            .filter_map(Result::ok)
            .collect::<Vec<_>>();

        assert!(!certs.is_empty(), "no certs found in {CERT_PATH}");

        for cert in certs {
            let der = cert.as_ref();
            let parsed = x509_parser::parse_x509_certificate(der);
            assert!(
                parsed.is_ok(),
                "failed to parse a cert from {CERT_PATH} as X.509"
            );
        }
    }

    /// Guards against committing a CA certificate as the TLS server certificate.
    ///
    /// Rustls rejects certificates with CA constraints when used as an end-entity
    /// server certificate (e.g. `CaUsedAsEndEntity`), even if the cert is in the
    /// root store. This test ensures the committed localhost cert has `CA:FALSE`.
    #[test]
    fn localhost_cert_is_end_entity_not_ca() {
        let pem =
            std::fs::read("test-data/localhost.pem").expect("missing test-data/localhost.pem");
        let mut cursor = std::io::BufReader::new(pem.as_slice());

        let certs = rustls_pemfile::certs(&mut cursor)
            .filter_map(Result::ok)
            .collect::<Vec<_>>();

        assert!(!certs.is_empty(), "no certs found in localhost.pem");

        let der = certs[0].as_ref();
        let parsed = x509_parser::parse_x509_certificate(der).expect("failed to parse X.509");
        let x509 = parsed.1;

        let constraints = x509
            .basic_constraints()
            .expect("missing basic constraints extension");

        assert!(
            !constraints.unwrap().value.ca,
            "localhost.pem must be CA:FALSE"
        );
    }

    /// Loads a rustls `ServerConfig` for a local TLS server using the committed
    /// test certificate and private key.
    ///
    /// The cert/key pair is *test-only* and is stored under `test-data/`.
    /// This is used to verify that the client-side root-store injection
    /// (`with_localhost_cert`) actually enables successful TLS handshakes.
    fn load_test_server_config() -> std::sync::Arc<rustls::ServerConfig> {
        let cert_pem =
            std::fs::read("test-data/localhost.pem").expect("missing test-data/localhost.pem");
        let key_pem =
            std::fs::read("test-data/localhost.key").expect("missing test-data/localhost.key");

        let mut cert_cursor = std::io::BufReader::new(cert_pem.as_slice());
        let mut key_cursor = std::io::BufReader::new(key_pem.as_slice());

        let certs = rustls_pemfile::certs(&mut cert_cursor)
            .filter_map(Result::ok)
            .collect::<Vec<_>>();

        let key = rustls_pemfile::private_key(&mut key_cursor)
            .expect("failed to read private key")
            .expect("no private key found");

        let config = rustls::ServerConfig::builder_with_provider(crypto::process_crypto_provider())
            .with_safe_default_protocol_versions()
            .expect("the process crypto provider holds a cipher suite for a default TLS version")
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .expect("test-data holds a certificate and the private key that matches it");

        std::sync::Arc::new(config)
    }
    /// Smoke test: adding the committed localhost cert to a rustls root store enables
    /// a client to complete a TLS handshake and perform an HTTP request.
    ///
    /// Implementation notes:
    /// - Uses a local TLS server with the committed cert/key.
    /// - Uses strict timeouts to prevent hangs under nextest.
    /// - Explicitly drains the request body and disables keep-alive so that
    ///   `serve_connection` terminates deterministically.
    /// - Installs the rustls crypto provider to avoid provider
    ///   selection panics in test binaries.
    #[tokio::test]
    async fn with_localhost_cert_enables_tls_handshake() {
        use http_body_util::Full;
        use hyper::service::service_fn;
        use hyper_util::rt::TokioIo;
        use tokio::net::TcpListener;
        use tokio_rustls::TlsAcceptor;
        use tokio_rustls::rustls;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind failed");
        let addr = listener.local_addr().expect("local_addr failed");

        let tls_config = load_test_server_config();
        let acceptor = TlsAcceptor::from(tls_config);

        let ready = oneshot::channel::<()>();
        let ready_tx = ready.0;
        let ready_rx = ready.1;

        let server_task = tokio::spawn(async move {
            let _ = ready_tx.send(());

            let accept_res = timeout(Duration::from_secs(3), listener.accept()).await;
            let (socket, _) = accept_res
                .expect("server accept timed out")
                .expect("accept failed");

            let tls_stream = timeout(Duration::from_secs(3), acceptor.accept(socket))
                .await
                .expect("tls accept timed out")
                .expect("tls accept failed");

            let io = TokioIo::new(tls_stream);

            let svc = service_fn(|mut req: http::Request<hyper::body::Incoming>| async move {
                use http_body_util::BodyExt;

                while let Some(frame) = req.body_mut().frame().await {
                    if frame.is_err() {
                        break;
                    }
                }

                let mut resp = http::Response::new(Full::new(Bytes::from_static(b"ok")));
                resp.headers_mut().insert(
                    http::header::CONNECTION,
                    http::HeaderValue::from_static("close"),
                );
                Ok::<_, hyper::Error>(resp)
            });

            timeout(
                Duration::from_secs(3),
                hyper::server::conn::http1::Builder::new()
                    .keep_alive(false)
                    .serve_connection(io, svc),
            )
            .await
            .expect("serve_connection timed out")
            .expect("serve_connection failed");
        });

        timeout(Duration::from_secs(1), ready_rx)
            .await
            .expect("server ready signal timed out")
            .expect("server dropped before ready");

        // Build client root store and add the test cert.
        let roots = with_localhost_cert(rustls::RootCertStore::empty());

        let client_config = client_config_trusting(roots);

        // This MUST allow http1 since the server uses hyper http1 builder.
        let https = hyper_rustls::HttpsConnectorBuilder::new()
            .with_tls_config(client_config)
            .https_only()
            .enable_http1()
            .build();

        let client =
            hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
                .build(https);

        let uri: http::Uri = format!("https://127.0.0.1:{}/", addr.port())
            .parse()
            .expect("bad uri");

        let req = http::Request::builder()
            .method("GET")
            .uri(uri)
            .body(Full::<Bytes>::new(Bytes::new()))
            .expect("request build failed");

        let res = timeout(Duration::from_secs(3), client.request(req))
            .await
            .expect("client request timed out")
            .expect("TLS handshake or request failed");

        assert!(res.status().is_success());

        timeout(Duration::from_secs(3), server_task)
            .await
            .expect("server task timed out")
            .expect("server task failed");
    }

    /// Validates that the connector rejects non-HTTP(S) URIs.
    ///
    /// This test is intended to fail until production code checks for
    /// `http` and `https` schemes only, rejecting everything else (e.g. `ftp`).
    #[tokio::test]
    async fn rejects_non_http_schemes() {
        let uri: http::Uri = "ftp://example.com:1234".parse().unwrap();
        let res = indexer_channel(uri).await;

        assert!(
            matches!(res, Err(GetClientError::InvalidScheme)),
            "expected indexer_channel() to reject non-http(s) schemes, got {res:?}"
        );
    }

    /// Demonstrates the HTTPS downgrade hazard: the underlying client can successfully
    /// talk to an HTTP/1.1-only TLS server if the HTTPS branch does not enforce HTTP/2.
    ///
    /// This is intentionally written as a “should be HTTP/2” test so it fails until
    /// the HTTPS client is constructed with `http2_only(true)`.
    #[tokio::test]
    async fn https_connector_must_not_downgrade_to_http1() {
        use http_body_util::Full;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind failed");
        let addr = listener.local_addr().expect("local_addr failed");

        let tls_config = load_test_server_config();
        let acceptor = TlsAcceptor::from(tls_config);

        let server_task = tokio::spawn(async move {
            let accept_res = timeout(Duration::from_secs(3), listener.accept()).await;
            let (socket, _) = accept_res
                .expect("server accept timed out")
                .expect("accept failed");

            let tls_stream = acceptor.accept(socket).await.expect("tls accept failed");
            let io = TokioIo::new(tls_stream);

            let svc = service_fn(|_req: Request<Incoming>| async move {
                Ok::<_, hyper::Error>(Response::new(Full::new(Bytes::from_static(b"ok"))))
            });

            // This may error with VersionH2 if the client sends an h2 preface, or it may
            // simply never be reached if ALPN fails earlier. Either is fine for this test.
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(io, svc)
                .await;
        });

        let base = format!("https://127.0.0.1:{}", addr.port());
        let uri = base.parse::<http::Uri>().expect("bad base uri");

        let roots = with_localhost_cert(mozilla_roots());
        let endpoint = indexer_endpoint(&uri)
            .expect("an https URI with a host and a port has a valid scheme and authority");
        let transport = indexer_connector(dns::hyper_resolver(dns::Resolver::Encrypted));
        let dial = indexer_dial_over(uri, roots, transport, nakednet_deadlines);
        let connect_res = endpoint.connect_with_connector(dial).await;

        // A gRPC (HTTP/2) client must not succeed against an HTTP/1.1-only TLS server.
        let Err(refusal) = connect_res else {
            panic!("expected connect to fail (no downgrade to HTTP/1.1), but it succeeded");
        };
        assert!(
            diag::chain_texts(&refusal)
                .iter()
                .any(|text| text == &H2NotNegotiated.to_string()),
            "expected the ALPN refusal in the chain, got {refusal:?}"
        );

        server_task.abort();
    }

    const DIALS_PER_CONNECTOR: usize = 2;
    const POST_HANDSHAKE_BYTES: &[u8] = b"t";

    async fn localhost_h2_listener() -> (TcpListener, TlsAcceptor, http::Uri) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("the loopback interface always has a free ephemeral port");
        let port = listener
            .local_addr()
            .expect("a bound listener has a local address")
            .port();
        let uri = format!("https://127.0.0.1:{port}")
            .parse::<http::Uri>()
            .expect("an https scheme, a loopback address, and a port form a URI");

        let mut server_config = std::sync::Arc::unwrap_or_clone(load_test_server_config());
        server_config.alpn_protocols = vec![ALPN_H2.to_vec()];
        let acceptor = TlsAcceptor::from(std::sync::Arc::new(server_config));

        (listener, acceptor, uri)
    }

    const RECORDED_BODY_LIMIT: usize = 1024;
    const RECORDED_HEADER_LIMIT: usize = 4096;
    const RECORDED_LIMITS: uplink::HttpLimits = uplink::HttpLimits {
        timeout: LOCAL_TLS_TEST_BOUND,
        max_headers: RECORDED_HEADER_LIMIT,
        max_body: RECORDED_BODY_LIMIT,
    };
    const RETRY_AFTER_SECONDS: &str = "30";
    const REDIRECT_TARGET: &str = "/elsewhere";
    const HOST_ANSWERS: &str =
        "the recording host answers every request on loopback with a certificate the client trusts";

    struct RecordingHost {
        uri: http::Uri,
        received: tokio::sync::mpsc::UnboundedReceiver<http::HeaderMap>,
        task: tokio::task::JoinHandle<()>,
    }

    #[derive(Clone, Copy)]
    enum Served {
        Http1,
        Http2,
    }

    impl RecordingHost {
        /// - Spawns a task that accepts TLS connections on a loopback port until aborted.
        async fn start(answer: fn() -> Response<http_body_util::Full<Bytes>>) -> Self {
            Self::start_serving(Served::Http2, answer).await
        }

        /// - Spawns a task that accepts TLS connections on a loopback port until aborted.
        async fn start_serving(
            served: Served,
            answer: fn() -> Response<http_body_util::Full<Bytes>>,
        ) -> Self {
            use hyper_util::rt::TokioExecutor;

            let (listener, h2_acceptor, uri) = localhost_h2_listener().await;
            let acceptor = match served {
                Served::Http1 => TlsAcceptor::from(load_test_server_config()),
                Served::Http2 => h2_acceptor,
            };
            let (seen, received) = tokio::sync::mpsc::unbounded_channel();
            let task = tokio::spawn(async move {
                while let Ok((socket, _)) = listener.accept().await {
                    let Ok(stream) = acceptor.accept(socket).await else {
                        continue;
                    };
                    let seen = seen.clone();
                    let record = service_fn(move |request: Request<Incoming>| {
                        let recorded = seen.send(request.headers().clone());
                        async move { recorded.map(|()| answer()) }
                    });
                    let stream = TokioIo::new(stream);
                    match served {
                        Served::Http1 => drop(tokio::spawn(
                            hyper::server::conn::http1::Builder::new()
                                .serve_connection(stream, record),
                        )),
                        Served::Http2 => drop(tokio::spawn(
                            hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                                .serve_connection(stream, record),
                        )),
                    }
                }
            });
            Self {
                uri,
                received,
                task,
            }
        }

        async fn fetch(
            &self,
            headers: http::HeaderMap,
        ) -> Result<uplink::HttpResponse, uplink::HttpError> {
            fetch_within(self.uri.clone(), headers, RECORDED_LIMITS).await
        }

        /// - Aborts the accepting task.
        async fn stop(mut self) -> Vec<http::HeaderMap> {
            self.task.abort();
            std::iter::from_fn(|| self.received.try_recv().ok()).collect()
        }
    }

    async fn fetch_within(
        uri: http::Uri,
        headers: http::HeaderMap,
        limits: uplink::HttpLimits,
    ) -> Result<uplink::HttpResponse, uplink::HttpError> {
        let request = uplink::request(http::Method::GET, uri, headers, Bytes::new())?;
        let transport = indexer_connector(dns::hyper_resolver(dns::Resolver::Encrypted));
        let roots = uplink::TrustedRoots::for_tests(with_localhost_cert(RootCertStore::empty()));
        uplink::fetch(uplink::fetch_tls(transport, roots), request, limits).await
    }

    /// Mixnet exits gone quiet, closing mid-handshake or refusing before the host is reached:
    /// transport's 1st stream answers nothing, its 2nd is closed at once, its 3rd is refused, its
    /// 4th reaches the host
    #[tokio::test]
    async fn a_request_is_sent_once_over_the_first_stream_that_completes_its_handshake() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let host = RecordingHost::start(answer_ok).await;
        let host_address = format!("127.0.0.1:{}", host.uri.port_u16().expect("port"));
        let silent = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let silent_address = silent.local_addr().expect("bound").to_string();
        let closing = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let closing_address = closing.local_addr().expect("bound").to_string();
        let unbound = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let refusing_address = unbound.local_addr().expect("bound").to_string();
        drop(unbound);
        let exits = tokio::spawn(async move {
            let (held_silent, _) = silent.accept().await.expect("first stream");
            let (closed, _) = closing.accept().await.expect("second stream");
            drop(closed);
            std::future::pending::<()>().await;
            drop(held_silent);
        });

        let transport_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let calls = transport_calls.clone();
        let transport = tower::service_fn(move |_: http::Uri| {
            let address = match calls.fetch_add(1, Ordering::SeqCst) {
                0 => silent_address.clone(),
                1 => closing_address.clone(),
                2 => refusing_address.clone(),
                _ => host_address.clone(),
            };
            async move {
                tokio::net::TcpStream::connect(address)
                    .await
                    .map(TokioIo::new)
            }
        });
        let roots = uplink::TrustedRoots::for_tests(with_localhost_cert(RootCertStore::empty()));
        let https = uplink::fetch_tls(transport, roots);
        let dial = tower::service_fn(move |uri: http::Uri| {
            Box::pin(dial_until_verdict(
                https.clone(),
                uri,
                Duration::from_millis(200),
            ))
        });
        let request = uplink::request(
            http::Method::GET,
            host.uri.clone(),
            http::HeaderMap::new(),
            Bytes::new(),
        )
        .expect("the recording host's URI has the https scheme");

        let answered = uplink::fetch(dial, request, RECORDED_LIMITS).await;

        let answer = answered.expect("the fourth stream reaches the host");
        assert_eq!(answer.status, http::StatusCode::OK);
        assert_eq!(answer.body, Bytes::from_static(b"ok"));
        assert_eq!(transport_calls.load(Ordering::SeqCst), 4);
        assert_eq!(host.stop().await.len(), 1, "requests the host received");
        exits.abort();
    }

    #[tokio::test]
    async fn the_shipped_trust_refuses_a_certificate_outside_the_mozilla_set() {
        let host = RecordingHost::start(answer_ok).await;
        let request = uplink::request(
            http::Method::GET,
            host.uri.clone(),
            http::HeaderMap::new(),
            Bytes::new(),
        )
        .expect("the recording host's URI has the https scheme");
        let transport = indexer_connector(dns::hyper_resolver(dns::Resolver::Encrypted));
        let roots = uplink::TrustedRoots::mozilla();
        let https = uplink::fetch_tls(transport, roots);
        let answered = uplink::fetch(https, request, RECORDED_LIMITS).await;
        assert!(
            matches!(answered, Err(uplink::HttpError::Unreached(_))),
            "the shipped trust must refuse the test certificate, got {answered:?}"
        );
        assert_eq!(host.stop().await, Vec::<http::HeaderMap>::new());
    }

    fn names_and_values(headers: &http::HeaderMap) -> usize {
        headers
            .iter()
            .map(|(name, value)| name.as_str().len() + value.len())
            .sum()
    }

    const DECLARED_BODY_BYTES: usize = RECORDED_BODY_LIMIT + 1;
    const END_OF_REQUEST_HEAD: &[u8] = b"\r\n\r\n";

    /// - Spawns a task that answers one request on a loopback port with a response head that
    ///   declares `DECLARED_BODY_BYTES` of body, sends no body, and holds the connection open.
    async fn start_host_that_declares_a_body_and_sends_none()
    -> (http::Uri, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let (listener, _h2_acceptor, uri) = localhost_h2_listener().await;
        let acceptor = TlsAcceptor::from(load_test_server_config());
        let task = tokio::spawn(async move {
            let Ok((socket, _)) = listener.accept().await else {
                return;
            };
            let Ok(mut stream) = acceptor.accept(socket).await else {
                return;
            };
            let mut request = Vec::new();
            while !request.ends_with(END_OF_REQUEST_HEAD) {
                match stream.read_buf(&mut request).await {
                    Ok(read) if read > 0 => {}
                    _ => return,
                }
            }
            let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {DECLARED_BODY_BYTES}\r\n\r\n");
            if stream.write_all(head.as_bytes()).await.is_err() || stream.flush().await.is_err() {
                return;
            }
            std::future::pending::<()>().await;
        });
        (uri, task)
    }

    #[tokio::test]
    async fn a_declared_body_over_the_limit_fails_before_the_body_arrives() {
        let (uri, host) = start_host_that_declares_a_body_and_sends_none().await;
        let answered = fetch_within(uri, http::HeaderMap::new(), RECORDED_LIMITS).await;
        assert!(
            matches!(
                answered,
                Err(uplink::HttpError::BodyTooLarge {
                    limit: RECORDED_BODY_LIMIT,
                    status: http::StatusCode::OK,
                })
            ),
            "a declared length over the limit must fail without the body, got {answered:?}"
        );
        host.abort();
    }

    fn answer_not_modified() -> Response<http_body_util::Full<Bytes>> {
        let mut answer = Response::new(http_body_util::Full::new(Bytes::new()));
        *answer.status_mut() = http::StatusCode::NOT_MODIFIED;
        answer.headers_mut().insert(
            http::header::CONTENT_LENGTH,
            http::HeaderValue::from(DECLARED_BODY_BYTES),
        );
        answer
    }

    #[tokio::test]
    async fn a_response_without_a_body_is_returned_whatever_length_it_declares() {
        for served in [Served::Http1, Served::Http2] {
            let host = RecordingHost::start_serving(served, answer_not_modified).await;
            let answered = host.fetch(http::HeaderMap::new()).await;
            let answer = answered.expect(HOST_ANSWERS);
            assert_eq!(answer.status, http::StatusCode::NOT_MODIFIED);
            assert!(answer.body.is_empty());
            host.stop().await;
        }
    }

    #[tokio::test]
    async fn response_headers_at_the_limit_are_returned_and_one_byte_over_fails() {
        for served in [Served::Http1, Served::Http2] {
            let host = RecordingHost::start_serving(served, answer_throttled).await;
            let sent = host
                .fetch(http::HeaderMap::new())
                .await
                .expect(HOST_ANSWERS);
            let size = names_and_values(&sent.headers);
            let at_the_limit = uplink::HttpLimits {
                max_headers: size,
                ..RECORDED_LIMITS
            };
            let one_byte_over = uplink::HttpLimits {
                max_headers: size - 1,
                ..RECORDED_LIMITS
            };
            let fits = fetch_within(host.uri.clone(), http::HeaderMap::new(), at_the_limit).await;
            let over = fetch_within(host.uri.clone(), http::HeaderMap::new(), one_byte_over).await;
            assert_eq!(names_and_values(&fits.expect(HOST_ANSWERS).headers), size);
            assert!(
                matches!(
                    over,
                    Err(uplink::HttpError::HeadersTooLarge {
                        limit,
                        status: http::StatusCode::TOO_MANY_REQUESTS,
                    }) if limit == size - 1
                ),
                "headers one byte over the limit must fail, got {over:?}"
            );
            host.stop().await;
        }
    }

    fn callers_headers() -> http::HeaderMap {
        let mut headers = http::HeaderMap::new();
        headers.append("x-api-key", http::HeaderValue::from_static("key"));
        headers.append(
            http::header::ACCEPT,
            http::HeaderValue::from_static("application/json"),
        );
        headers
    }

    fn answer_ok() -> Response<http_body_util::Full<Bytes>> {
        Response::new(http_body_util::Full::new(Bytes::from_static(b"ok")))
    }

    fn answer_throttled() -> Response<http_body_util::Full<Bytes>> {
        let mut answer = answer_ok();
        *answer.status_mut() = http::StatusCode::TOO_MANY_REQUESTS;
        answer.headers_mut().insert(
            http::header::RETRY_AFTER,
            http::HeaderValue::from_static(RETRY_AFTER_SECONDS),
        );
        answer
    }

    const BODY_ENCODING: &str = "gzip";
    const ENCODED_BODY: &[u8] = b"\x1f\x8bbytes the client must not decode";
    const OVERSIZED_HEADER_BYTES: usize = 1 << 20;

    fn answer_encoded() -> Response<http_body_util::Full<Bytes>> {
        let mut answer = Response::new(http_body_util::Full::new(Bytes::from_static(ENCODED_BODY)));
        answer.headers_mut().insert(
            http::header::CONTENT_ENCODING,
            http::HeaderValue::from_static(BODY_ENCODING),
        );
        answer
    }

    fn answer_with_oversized_header() -> Response<http_body_util::Full<Bytes>> {
        let mut answer = answer_ok();
        answer.headers_mut().insert(
            http::header::SERVER,
            http::HeaderValue::from_bytes(&[b'a'; OVERSIZED_HEADER_BYTES])
                .expect("a run of the letter a is a legal header value"),
        );
        answer
    }

    fn answer_redirect() -> Response<http_body_util::Full<Bytes>> {
        let mut answer = answer_ok();
        *answer.status_mut() = http::StatusCode::FOUND;
        answer.headers_mut().insert(
            http::header::LOCATION,
            http::HeaderValue::from_static(REDIRECT_TARGET),
        );
        answer
    }

    #[tokio::test]
    async fn the_host_receives_the_callers_headers_and_no_other() {
        let host = RecordingHost::start(answer_ok).await;
        let answered = host.fetch(callers_headers()).await;
        assert_eq!(answered.expect(HOST_ANSWERS).status, http::StatusCode::OK);
        assert_eq!(host.stop().await, vec![callers_headers()]);
    }

    #[tokio::test]
    async fn over_http1_the_host_receives_the_callers_headers_and_the_host_of_the_url() {
        let host = RecordingHost::start_serving(Served::Http1, answer_ok).await;
        let authority = host
            .uri
            .authority()
            .expect("the recording host's URI names a loopback address and a port")
            .as_str();
        let mut expected = callers_headers();
        expected.insert(
            http::header::HOST,
            http::HeaderValue::from_str(authority)
                .expect("an address and a port are visible ASCII"),
        );
        let answered = host.fetch(callers_headers()).await;
        assert_eq!(answered.expect(HOST_ANSWERS).status, http::StatusCode::OK);
        assert_eq!(host.stop().await, vec![expected]);
    }

    #[tokio::test]
    async fn an_encoded_body_is_returned_as_the_host_sent_it() {
        let host = RecordingHost::start(answer_encoded).await;
        let answer = host
            .fetch(http::HeaderMap::new())
            .await
            .expect(HOST_ANSWERS);
        assert_eq!(answer.body, Bytes::from_static(ENCODED_BODY));
        assert_eq!(
            answer.headers.get(http::header::CONTENT_ENCODING),
            Some(&http::HeaderValue::from_static(BODY_ENCODING))
        );
        host.stop().await;
    }

    #[tokio::test]
    async fn an_oversized_response_header_block_fails_the_request() {
        for served in [Served::Http1, Served::Http2] {
            let host = RecordingHost::start_serving(served, answer_with_oversized_header).await;
            let answered = host.fetch(http::HeaderMap::new()).await;
            assert!(
                matches!(answered, Err(uplink::HttpError::Lost(_))),
                "an oversized header block must fail the request, got {answered:?}"
            );
            host.stop().await;
        }
    }

    #[tokio::test]
    async fn a_later_request_carries_no_header_of_an_earlier_one() {
        let host = RecordingHost::start(answer_ok).await;
        let first = host.fetch(callers_headers()).await;
        let second = host.fetch(http::HeaderMap::new()).await;
        assert_eq!(
            [first, second].map(|answered| answered.expect(HOST_ANSWERS).status),
            [http::StatusCode::OK, http::StatusCode::OK]
        );
        assert_eq!(
            host.stop().await,
            vec![callers_headers(), http::HeaderMap::new()]
        );
    }

    #[tokio::test]
    async fn a_redirect_is_returned_and_the_headers_reach_one_request_only() {
        let host = RecordingHost::start(answer_redirect).await;
        let answered = host.fetch(callers_headers()).await;
        let answer = answered.expect(HOST_ANSWERS);
        assert_eq!(answer.status, http::StatusCode::FOUND);
        assert_eq!(
            answer.headers.get(http::header::LOCATION),
            Some(&http::HeaderValue::from_static(REDIRECT_TARGET))
        );
        assert_eq!(host.stop().await, vec![callers_headers()]);
    }

    #[tokio::test]
    async fn a_header_that_names_the_device_reaches_the_host_as_the_caller_sent_it() {
        let host = RecordingHost::start(answer_ok).await;
        let mut headers = callers_headers();
        headers.append(
            "x-forwarded-for",
            http::HeaderValue::from_static("203.0.113.7"),
        );
        let answered = host.fetch(headers.clone()).await;
        assert_eq!(answered.expect(HOST_ANSWERS).status, http::StatusCode::OK);
        assert_eq!(host.stop().await, vec![headers]);
    }

    #[tokio::test]
    async fn the_caller_reads_the_response_headers() {
        let host = RecordingHost::start(answer_throttled).await;
        let answered = host.fetch(http::HeaderMap::new()).await;
        let answer = answered.expect(HOST_ANSWERS);
        assert_eq!(answer.status, http::StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            answer.headers.get(http::header::RETRY_AFTER),
            Some(&http::HeaderValue::from_static(RETRY_AFTER_SECONDS))
        );
        host.stop().await;
    }

    #[test]
    fn a_request_that_is_not_https_is_refused() {
        let built = uplink::request(
            http::Method::GET,
            http::Uri::from_static("http://example.com/"),
            callers_headers(),
            Bytes::new(),
        );
        assert!(matches!(built, Err(uplink::HttpError::NotHttps)));
    }

    #[test]
    fn a_content_length_that_contradicts_the_body_is_refused() {
        let mut headers = callers_headers();
        headers.append(
            http::header::CONTENT_LENGTH,
            http::HeaderValue::from_static("5"),
        );
        let built = uplink::request(
            http::Method::POST,
            http::Uri::from_static("https://example.com/"),
            headers,
            Bytes::from_static(b"abc"),
        );
        assert!(matches!(
            built,
            Err(uplink::HttpError::ContentLengthMismatch {
                declared: Some(5),
                actual: 3,
            })
        ));
    }

    #[tokio::test]
    async fn a_content_length_that_matches_the_body_reaches_the_host() {
        let host = RecordingHost::start(answer_ok).await;
        let mut headers = callers_headers();
        headers.append(
            http::header::CONTENT_LENGTH,
            http::HeaderValue::from_static("0"),
        );
        let answered = host.fetch(headers.clone()).await;
        assert_eq!(answered.expect(HOST_ANSWERS).status, http::StatusCode::OK);
        assert_eq!(host.stop().await, vec![headers]);
    }

    async fn handshake_kinds_over_redials<D>(
        mut dial: D,
        uri: http::Uri,
        listener: TcpListener,
        acceptor: TlsAcceptor,
    ) -> Vec<rustls::HandshakeKind>
    where
        D: tower::Service<http::Uri, Response = IndexerConnection>,
        D::Error: std::fmt::Debug,
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let server_task = tokio::spawn(async move {
            let mut kinds = Vec::with_capacity(DIALS_PER_CONNECTOR);
            for _ in 0..DIALS_PER_CONNECTOR {
                let (socket, _) = listener
                    .accept()
                    .await
                    .expect("the client dials this listener once per iteration");
                let mut tls_stream = acceptor
                    .accept(socket)
                    .await
                    .expect("the client trusts the localhost certificate and offers h2");
                kinds.push(
                    tls_stream
                        .get_ref()
                        .1
                        .handshake_kind()
                        .expect("an accepted TLS stream has completed its handshake"),
                );
                tls_stream
                    .write_all(POST_HANDSHAKE_BYTES)
                    .await
                    .expect("the client holds the stream open until it reads these bytes");
                let mut until_client_closes = Vec::new();
                let _ = tls_stream.read_to_end(&mut until_client_closes).await;
            }
            kinds
        });

        let redials = async {
            for _ in 0..DIALS_PER_CONNECTOR {
                let stream = dial
                    .ready()
                    .await
                    .expect("the connector is always ready")
                    .call(uri.clone())
                    .await
                    .expect("the listener serves the localhost certificate over h2");
                let mut stream = TokioIo::new(stream);
                let mut received = [0u8; POST_HANDSHAKE_BYTES.len()];
                stream
                    .read_exact(&mut received)
                    .await
                    .expect("the server writes these bytes after every handshake");
            }
        };
        timeout(LOCAL_TLS_TEST_BOUND, redials)
            .await
            .expect("loopback dials settle within the local TLS bound");

        timeout(LOCAL_TLS_TEST_BOUND, server_task)
            .await
            .expect("the server ends once the last client stream closes")
            .expect("the server task does not panic when every handshake succeeds")
    }

    #[tokio::test]
    async fn a_redial_through_the_indexer_connector_never_resumes() {
        let (listener, acceptor, uri) = localhost_h2_listener().await;

        let roots = with_localhost_cert(mozilla_roots());
        let transport = indexer_connector(dns::hyper_resolver(dns::Resolver::Encrypted));
        let dial = indexer_dial_over(uri.clone(), roots, transport, nakednet_deadlines);

        let kinds = handshake_kinds_over_redials(dial, uri, listener, acceptor).await;

        assert_eq!(kinds.len(), DIALS_PER_CONNECTOR);
        assert!(
            !kinds.contains(&rustls::HandshakeKind::Resumed),
            "the indexer connector resumed a TLS session: {kinds:?}"
        );
    }

    #[tokio::test]
    async fn a_redial_resumes_when_resumption_stays_enabled() {
        let (listener, acceptor, uri) = localhost_h2_listener().await;

        let roots = with_localhost_cert(mozilla_roots());
        let mut resuming_config = client_tls_config(roots);
        resuming_config.resumption = rustls::client::Resumption::default();
        let dial = HttpsConnectorBuilder::new()
            .with_tls_config(resuming_config)
            .https_or_http()
            .enable_http2()
            .wrap_connector(indexer_connector(dns::hyper_resolver(
                dns::Resolver::Encrypted,
            )));

        let kinds = handshake_kinds_over_redials(dial, uri, listener, acceptor).await;

        assert_eq!(
            kinds.last(),
            Some(&rustls::HandshakeKind::Resumed),
            "the control connector did not resume, so the test above proves nothing: {kinds:?}"
        );
    }

    #[tokio::test]
    async fn a_system_resolver_indexer_dials_its_host_name() -> std::io::Result<()> {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
        let port = listener.local_addr()?.port();
        let uri: http::Uri = format!("http://localhost:{port}")
            .parse()
            .expect("a localhost authority with a bound port is a valid URI");
        let mut indexer = GrpcIndexer::over_channel(
            lazy_channel(uri, dns::Resolver::System)
                .expect("an http URI with an authority passes the endpoint checks"),
        );

        let (accepted, _refused_call) = tokio::join!(
            timeout(LOCAL_TLS_TEST_BOUND, async {
                listener.accept().await.map(drop)
            }),
            indexer.get_latest_block(LOCAL_TLS_TEST_BOUND),
        );

        assert!(
            matches!(accepted, Ok(Ok(()))),
            "the listener must see the dial, got {accepted:?}"
        );
        Ok(())
    }

    /// A path that goes silent while the channel is connecting must fail the
    /// call, not hold it. This listener accepts the TCP connection and never
    /// answers, which is what a dropped network looks like to a client that is
    /// reconnecting: the TLS handshake waits for a reply that is not coming.
    ///
    /// Before `INDEXER_CONNECT_TIMEOUT` the call below never returned, whatever
    /// deadline it carried, because a request's deadline only starts once the
    /// channel has a connection to send it on.
    #[tokio::test]
    async fn a_silent_indexer_fails_the_call_instead_of_hanging() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind failed");
        let addr = listener.local_addr().expect("local_addr failed");

        // Held open and never written to.
        let silent = tokio::spawn(async move {
            let mut held = Vec::new();
            loop {
                let (socket, _) = listener.accept().await.expect("accept failed");
                held.push(socket);
            }
        });

        let uri: http::Uri = format!("https://127.0.0.1:{}", addr.port())
            .parse()
            .expect("uri");
        let mut indexer = GrpcIndexer::over_channel(
            lazy_channel(uri, dns::Resolver::Encrypted).expect("lazy indexer"),
        );

        let outcome = timeout(
            crate::time::INDEXER_CONNECT_TIMEOUT + Duration::from_secs(10),
            indexer.get_latest_block(Duration::from_secs(1)),
        )
        .await;
        silent.abort();

        assert!(
            matches!(outcome, Ok(Err(_))),
            "expected the call to fail within the connect bound, got {outcome:?}"
        );
    }

    /// Mixnet exits gone quiet, closing mid-handshake or refusing: transport's 1st stream answers
    /// nothing (stalled), its 2nd is closed at once, its 3rd is refused, its 4th answers
    ///
    /// - attempts < whole dial: each dropped for a fresh one, the 4th completes the handshake
    /// - one attempt (= whole dial, a direct dial): the close = the dial's error, no 2nd attempt
    #[tokio::test]
    async fn dial_attempts_that_give_no_verdict_on_the_server_give_way_to_fresh_ones() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (answering, acceptor, uri) = localhost_h2_listener().await;
        let answering_address = answering.local_addr().expect("bound");
        let silent = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let silent_address = silent.local_addr().expect("bound");
        let closing = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let closing_address = closing.local_addr().expect("bound");
        let unbound = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let refusing_address = unbound.local_addr().expect("bound");
        drop(unbound);
        let servers = tokio::spawn(async move {
            let (held_silent, _) = silent.accept().await.expect("first attempt");
            let (closed, _) = closing.accept().await.expect("second attempt");
            drop(closed);
            let (socket, _) = answering.accept().await.expect("fourth attempt");
            let handshaken = acceptor.accept(socket).await.expect("h2 offered");
            let (closed, _) = closing.accept().await.expect("one-attempt dial");
            drop(closed);
            (held_silent, handshaken)
        });

        let transport_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let calls = transport_calls.clone();
        let transport = tower::service_fn(move |_: http::Uri| {
            let address = match calls.fetch_add(1, Ordering::SeqCst) {
                0 => silent_address,
                2 => refusing_address,
                3 => answering_address,
                _ => closing_address,
            };
            async move {
                tokio::net::TcpStream::connect(address)
                    .await
                    .map(TokioIo::new)
            }
        });
        let mut routed = indexer_dial_over(
            uri.clone(),
            with_localhost_cert(RootCertStore::empty()),
            transport.clone(),
            || (LOCAL_TLS_TEST_BOUND, Duration::from_millis(200)),
        );
        let dialed = timeout(
            LOCAL_TLS_TEST_BOUND,
            tower::Service::call(&mut routed, uri.clone()),
        );
        let dialed = dialed.await;
        assert!(
            matches!(dialed, Ok(Ok(_))),
            "fourth attempt completes the handshake: {:?}",
            dialed.as_ref().map(|dialed| dialed.as_ref().map(|_| ()))
        );
        assert_eq!(transport_calls.load(Ordering::SeqCst), 4);

        let mut direct = indexer_dial_over(
            uri.clone(),
            with_localhost_cert(RootCertStore::empty()),
            transport,
            || (LOCAL_TLS_TEST_BOUND, LOCAL_TLS_TEST_BOUND),
        );
        let dialed = timeout(LOCAL_TLS_TEST_BOUND, tower::Service::call(&mut direct, uri)).await;
        assert!(
            matches!(dialed, Ok(Err(_))),
            "closed handshake = the dial's error"
        );
        assert_eq!(
            transport_calls.load(Ordering::SeqCst),
            5,
            "no second attempt"
        );
        servers.abort();
    }

    #[tokio::test]
    async fn connects_to_public_mainnet_indexer_and_gets_info() {
        let endpoint = default_indexer::MAINNET_DEFAULT_INDEXER.to_string();

        let uri: http::Uri = endpoint.parse().expect("bad mainnet indexer URI");

        let response =
            GrpcIndexer::over_channel(indexer_channel(uri).await.expect("URI to be valid."))
                .get_lightd_info(LOCAL_TLS_TEST_BOUND)
                .await
                .expect("to get info");
        assert!(
            !response.chain_name.is_empty(),
            "chain_name should not be empty"
        );
        assert!(
            response.block_height > 0,
            "block_height should be > 0, got {}",
            response.block_height
        );

        let chain = response.chain_name.to_ascii_lowercase();
        assert!(
            chain.contains("main"),
            "expected a mainnet server, got chain_name={:?}",
            response.chain_name
        );
    }

    /// The proto spec says:
    ///   "If range.start <= range.end, blocks are returned increasing height order;
    ///    otherwise blocks are returned in decreasing height order."
    ///
    /// Our doc for `get_block_range` currently claims ascending-only.
    /// This test requests a descending range (start > end) and asserts
    /// the server returns blocks in decreasing height order.
    #[tokio::test]
    async fn get_block_range_supports_descending_order() {
        let uri: http::Uri = default_indexer::MAINNET_DEFAULT_INDEXER
            .parse()
            .expect("MAINNET_DEFAULT_INDEXER is a literal that parses");
        let mut indexer = GrpcIndexer::over_channel(indexer_channel(uri).await.expect("valid URI"));

        let tip = indexer
            .get_latest_block(LOCAL_TLS_TEST_BOUND)
            .await
            .expect("get_latest_block");
        let start_height = tip.height;
        let end_height = start_height.saturating_sub(4);

        // start > end → proto says descending order
        let range = BlockRange {
            start: Some(BlockId {
                height: start_height,
                hash: vec![],
            }),
            end: Some(BlockId {
                height: end_height,
                hash: vec![],
            }),
            pool_types: vec![],
        };

        let mut stream = indexer
            .get_block_range(range, LOCAL_TLS_TEST_BOUND)
            .await
            .expect("get_block_range");

        let mut heights = Vec::new();
        while let Some(block) = stream.next().await.expect("stream item") {
            heights.push(block.height);
        }

        assert!(
            !heights.is_empty(),
            "expected at least one block in the descending range",
        );

        // The proto guarantees descending order when start > end.
        // If this assertion fails, the server does not support descending ranges.
        for window in heights.windows(2) {
            assert!(
                window[0] > window[1],
                "expected descending order, but got heights: {heights:?}",
            );
        }
    }
}
