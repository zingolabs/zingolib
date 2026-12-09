//! `zcash.lightclient.v2.IndexService` access
//!
//! - [`Index`]: session RPCs over one channel (gRPC in production, in-memory fake in tests)
//! - [`BlockTransport`]: `GetBlock` retrievals, each request its own route

use std::future::Future;
use std::ops::Range;
use std::time::Duration;

use hyper_util::client::legacy::connect::Connection;
use rand::seq::IndexedRandom as _;
use tokio::io::{AsyncRead, AsyncWrite};
use tonic::{Request, Streaming};
use tower::Service;
use zcash_protocol::{ShieldedPool, consensus::BlockHeight};
use zl_netutils::time::{FINITE_STREAM_TIMEOUT, ROUTED_RPC_TIMEOUT, UNARY_RPC_TIMEOUT};
use zl_netutils::uplink::IndexerChannel;
use zl_netutils::{GetClientError, indexer_channel, indexer_channel_over};

use crate::{
    error::SyncError,
    proto::{
        Block, BlockId, CompactBlock, GetBlockRequest, GetCompactBlockRangeRequest,
        GetCompactBlockRangeResponse, GetServerInfoRequest, GetServerInfoResponse,
        GetStandardFeeRequest, GetStandardFeeResponse, GetSubtreeRootsRequest,
        GetSubtreeRootsResponse, Pool, StreamTipRequest, StreamTipResponse,
        index_service_client::IndexServiceClient,
    },
    tree::NodeBytes,
};

const HTTPS_SCHEME: &str = "https";
const BLOCK_HASH_BYTES: usize = 32;
/// Consecutive failures of one request or stream before sync gives up
pub(crate) const MAX_ATTEMPTS: u32 = 3;
pub(crate) const RETRY_PAUSE: Duration = Duration::from_secs(3);

/// Status a retry cannot change (ZIP "Errors")
pub(crate) fn permanent(code: tonic::Code) -> bool {
    matches!(
        code,
        tonic::Code::InvalidArgument
            | tonic::Code::NotFound
            | tonic::Code::OutOfRange
            | tonic::Code::Unimplemented
    )
}

/// Server-streamed messages, `None` at the end of the stream
pub(crate) trait MessageStream<T>: Send + 'static {
    fn message(&mut self) -> impl Future<Output = Result<Option<T>, tonic::Status>> + Send;
}

/// Session RPCs of one sync
pub(crate) trait Index: Send + 'static {
    type Blocks: MessageStream<CompactBlock>;
    type Tip: MessageStream<StreamTipResponse>;

    fn server_info(
        &mut self,
    ) -> impl Future<Output = Result<GetServerInfoResponse, SyncError>> + Send;
    fn standard_fee(
        &mut self,
    ) -> impl Future<Output = Result<GetStandardFeeResponse, SyncError>> + Send;
    /// `pool`'s complete level-16 roots from index `held` up
    ///
    /// - `held` = roots the wallet stores for `pool`, 0 for all (ZIP: `start_index` never note-dependent)
    fn subtree_roots(
        &mut self,
        pool: ShieldedPool,
        held: u32,
    ) -> impl Future<Output = Result<Vec<SubtreeRoot>, SyncError>> + Send;
    /// `heights` end exclusive
    fn compact_block_range(
        &mut self,
        heights: Range<u64>,
    ) -> impl Future<Output = Result<Self::Blocks, tonic::Status>> + Send;
    fn stream_tip(
        &mut self,
        from: BlockId,
    ) -> impl Future<Output = Result<Self::Tip, tonic::Status>> + Send;
}

/// One `GetBlock` per call, each on its own route to an independently drawn server (ZIP "Retrieval")
///
/// - block named by `height` alone: the server's best-chain block there (caller compares its hash)
pub trait BlockTransport: Clone + Send + Sync + 'static {
    fn get_block(&self, height: u64) -> impl Future<Output = Result<Block, tonic::Status>> + Send;
}

/// Plain network route: netutils' hardened dial (TLS for `https` servers), no anonymity network
#[derive(Debug, Clone, Copy)]
pub struct Direct;

/// gRPC retrieval: fresh connection per request to a server drawn uniformly from `servers`
///
/// - [`Direct`] ([`Self::new`]): route = new TCP/TLS connection only
/// - connector ([`Self::with_connector`]): route = one connector call per request (fresh mixnet exit)
#[derive(Debug, Clone)]
pub struct GrpcTransport<C = Direct> {
    servers: Vec<http::Uri>,
    connector: C,
}

impl GrpcTransport {
    /// `None` for an empty server list
    pub fn new(servers: Vec<http::Uri>) -> Option<Self> {
        (!servers.is_empty()).then_some(Self {
            servers,
            connector: Direct,
        })
    }
}

impl<C> GrpcTransport<C> {
    /// Every `GetBlock` over a fresh `connector` stream, TLS end to end (so `https` servers only)
    pub fn with_connector(servers: Vec<http::Uri>, connector: C) -> Result<Self, SyncError> {
        if servers.is_empty() {
            return Err(SyncError::InvalidUri("empty server list".into()));
        }
        if let Some(plain) = servers
            .iter()
            .find(|server| server.scheme_str() != Some(HTTPS_SCHEME))
        {
            return Err(SyncError::InvalidUri(format!(
                "{plain}: a routed transport needs https (TLS end to end over the route)"
            )));
        }
        Ok(Self { servers, connector })
    }

    fn draw_server(&self) -> http::Uri {
        self.servers
            .choose(&mut rand::rng())
            .expect("constructors reject an empty list")
            .clone()
    }
}

async fn get_block(
    connected: Result<IndexerChannel, GetClientError>,
    height: u64,
    timeout: Duration,
) -> Result<Block, tonic::Status> {
    let channel = connected.map_err(|error| tonic::Status::unavailable(error.to_string()))?;
    let mut client = IndexServiceClient::new(channel);
    let request = within(timeout, GetBlockRequest { height });
    client
        .get_block(request)
        .await?
        .into_inner()
        .block
        .ok_or_else(|| tonic::Status::data_loss("GetBlock response without a block"))
}

impl BlockTransport for GrpcTransport {
    async fn get_block(&self, height: u64) -> Result<Block, tonic::Status> {
        let server = self.draw_server();
        get_block(indexer_channel(server).await, height, UNARY_RPC_TIMEOUT).await
    }
}

impl<C> BlockTransport for GrpcTransport<C>
where
    C: Service<http::Uri> + Clone + Send + Sync + 'static,
    C::Response: AsyncRead + AsyncWrite + Connection + Send + Unpin + 'static,
    C::Future: Send + 'static,
    C::Error: Into<tower::BoxError>,
{
    async fn get_block(&self, height: u64) -> Result<Block, tonic::Status> {
        let server = self.draw_server();
        let connected = indexer_channel_over(server, self.connector.clone()).await;
        get_block(connected, height, ROUTED_RPC_TIMEOUT).await
    }
}

#[derive(Clone)]
pub(crate) struct GrpcIndex(IndexServiceClient<IndexerChannel>);

impl GrpcIndex {
    pub(crate) fn over(channel: IndexerChannel) -> Self {
        Self(IndexServiceClient::new(channel))
    }
}

pub(crate) struct CompactBlocks(Streaming<GetCompactBlockRangeResponse>);

impl MessageStream<CompactBlock> for CompactBlocks {
    async fn message(&mut self) -> Result<Option<CompactBlock>, tonic::Status> {
        match self.0.message().await? {
            None => Ok(None),
            Some(response) => response
                .block
                .map(Some)
                .ok_or_else(|| tonic::Status::data_loss("block range response without a block")),
        }
    }
}

impl<T: Send + 'static> MessageStream<T> for Streaming<T> {
    async fn message(&mut self) -> Result<Option<T>, tonic::Status> {
        Streaming::message(self).await
    }
}

/// Complete level-16 node of a pool's note commitment tree (ZIP "Note commitment trees")
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SubtreeRoot {
    pub(crate) root: NodeBytes,
    pub(crate) completing_height: BlockHeight,
}

/// `heights` end exclusive (`GetCompactBlockRange`'s `end_height` = last block)
pub(crate) fn compact_block_range_request(
    heights: Range<u64>,
) -> Result<GetCompactBlockRangeRequest, tonic::Status> {
    match heights.end.checked_sub(1) {
        Some(end_height) if heights.start <= end_height => Ok(GetCompactBlockRangeRequest {
            start_height: heights.start,
            end_height,
        }),
        _ => Err(tonic::Status::invalid_argument(format!(
            "empty block range {heights:?}"
        ))),
    }
}

/// Every complete root of `pool` from index `held` up
pub(crate) fn subtree_roots_request(pool: ShieldedPool, held: u32) -> GetSubtreeRootsRequest {
    GetSubtreeRootsRequest {
        pool: match pool {
            ShieldedPool::Sapling => Pool::Sapling,
            ShieldedPool::Orchard => Pool::Orchard,
            ShieldedPool::Ironwood => Pool::Ironwood,
        }
        .into(),
        start_index: held,
        max_entries: 0,
    }
}

/// Roots of one response stream: indices consecutive from `held`, 32-byte root and block hash
pub(crate) async fn collect_subtree_roots(
    pool: ShieldedPool,
    held: u32,
    mut stream: impl MessageStream<GetSubtreeRootsResponse>,
) -> Result<Vec<SubtreeRoot>, SyncError> {
    let mut roots = Vec::new();
    while let Some(served) = stream.message().await? {
        let invalid = SyncError::InvalidSubtreeRoot {
            pool,
            index: served.index.into(),
        };
        let expected = u32::try_from(roots.len())
            .ok()
            .and_then(|received| held.checked_add(received));
        let (Some(root), Some(completing_height)) = (
            served.root.as_slice().try_into().ok(),
            u32::try_from(served.completing_height).ok(),
        ) else {
            return Err(invalid);
        };
        if Some(served.index) != expected || served.completing_hash.len() != BLOCK_HASH_BYTES {
            return Err(invalid);
        }
        roots.push(SubtreeRoot {
            root,
            completing_height: BlockHeight::from(completing_height),
        });
    }
    Ok(roots)
}

fn within<T>(timeout: Duration, message: T) -> Request<T> {
    let mut request = Request::new(message);
    request.set_timeout(timeout);
    request
}

fn unary<T>(message: T) -> Request<T> {
    within(UNARY_RPC_TIMEOUT, message)
}

async fn answered<T>(
    call: impl Future<Output = Result<tonic::Response<T>, tonic::Status>>,
) -> Result<T, SyncError> {
    Ok(call.await?.into_inner())
}

impl Index for GrpcIndex {
    type Blocks = CompactBlocks;
    type Tip = Streaming<StreamTipResponse>;

    async fn server_info(&mut self) -> Result<GetServerInfoResponse, SyncError> {
        answered(self.0.get_server_info(unary(GetServerInfoRequest {}))).await
    }

    async fn standard_fee(&mut self) -> Result<GetStandardFeeResponse, SyncError> {
        answered(self.0.get_standard_fee(unary(GetStandardFeeRequest {}))).await
    }

    async fn subtree_roots(
        &mut self,
        pool: ShieldedPool,
        held: u32,
    ) -> Result<Vec<SubtreeRoot>, SyncError> {
        let request = within(FINITE_STREAM_TIMEOUT, subtree_roots_request(pool, held));
        let stream = self.0.get_subtree_roots(request).await?.into_inner();
        collect_subtree_roots(pool, held, stream).await
    }

    async fn compact_block_range(
        &mut self,
        heights: Range<u64>,
    ) -> Result<CompactBlocks, tonic::Status> {
        let request = within(FINITE_STREAM_TIMEOUT, compact_block_range_request(heights)?);
        Ok(CompactBlocks(
            self.0.get_compact_block_range(request).await?.into_inner(),
        ))
    }

    /// No deadline (stream lives as long as the session follows the tip)
    async fn stream_tip(
        &mut self,
        from: BlockId,
    ) -> Result<Streaming<StreamTipResponse>, tonic::Status> {
        let request = Request::new(StreamTipRequest { from: Some(from) });
        Ok(self.0.stream_tip(request).await?.into_inner())
    }
}

#[cfg(test)]
mod tests;
