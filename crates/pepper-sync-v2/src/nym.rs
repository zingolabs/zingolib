//! `IndexService` over Nym call framing (draft ZIP "Transports", `TRANSPORT_NYM`): [`IndexerServer`],
//! session RPCs and retrievals straight to an indexer's Nym addresses, one stream per call
//!
//! - retrieval = a fresh stream to a uniformly drawn address per `GetBlock` (ZIP "Retrieval")
//! - status frame code → `tonic::Status` (same handling as the gRPC route)

use std::marker::PhantomData;
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use prost::Message;
use rand::seq::IndexedRandom as _;
use zcash_protocol::ShieldedPool;
use zl_netutils::nym::{NymCall, NymClient, NymError, Recipient};
use zl_netutils::time::{FINITE_STREAM_TIMEOUT, ROUTED_RPC_TIMEOUT, UNARY_RPC_TIMEOUT};

use crate::client::{
    BlockTransport, Index, MessageStream, SubtreeRoot, collect_subtree_roots,
    compact_block_range_request, subtree_roots_request,
};
use crate::error::SyncError;
use crate::proto::{
    Block, BlockId, CompactBlock, GetBlockRequest, GetBlockResponse, GetCompactBlockRangeResponse,
    GetServerInfoRequest, GetServerInfoResponse, GetStandardFeeRequest, GetStandardFeeResponse,
    GetSubtreeRootsResponse, SendTransactionRequest, SendTransactionResponse, StreamTipRequest,
    StreamTipResponse,
};

/// Method numbers (draft ZIP "Versioning": permanent)
const GET_COMPACT_BLOCK_RANGE: u8 = 1;
const GET_BLOCK: u8 = 2;
const STREAM_TIP: u8 = 3;
const SEND_TRANSACTION: u8 = 4;
const GET_SERVER_INFO: u8 = 5;
const GET_STANDARD_FEE: u8 = 6;
const GET_SUBTREE_ROOTS: u8 = 7;

fn status(error: NymError) -> tonic::Status {
    match error {
        NymError::Status(code) => {
            tonic::Status::new(tonic::Code::from(i32::from(code)), "over nym")
        }
        NymError::Oversized(_) => tonic::Status::resource_exhausted(error.to_string()),
        other => tonic::Status::unavailable(other.to_string()),
    }
}

/// `deadline` over `future` (`None` = none)
async fn bounded<T>(
    deadline: Option<Duration>,
    future: impl Future<Output = Result<T, NymError>>,
) -> Result<T, tonic::Status> {
    match deadline {
        Some(deadline) => tokio::time::timeout(deadline, future)
            .await
            .map_err(|_| {
                tonic::Status::deadline_exceeded(format!("no answer within {deadline:?}"))
            })?
            .map_err(status),
        None => future.await.map_err(status),
    }
}

/// Messages of one call decoded as `T`, each within `deadline`
pub(crate) struct NymMessages<T> {
    call: NymCall,
    deadline: Option<Duration>,
    decoded: PhantomData<fn() -> T>,
}

impl<T: Message + Default> NymMessages<T> {
    async fn next(&mut self) -> Result<Option<T>, tonic::Status> {
        match bounded(self.deadline, self.call.message()).await? {
            None => Ok(None),
            Some(bytes) => T::decode(&bytes[..])
                .map(Some)
                .map_err(|error| tonic::Status::data_loss(error.to_string())),
        }
    }
}

impl MessageStream<StreamTipResponse> for NymMessages<StreamTipResponse> {
    async fn message(&mut self) -> Result<Option<StreamTipResponse>, tonic::Status> {
        self.next().await
    }
}

impl MessageStream<GetSubtreeRootsResponse> for NymMessages<GetSubtreeRootsResponse> {
    async fn message(&mut self) -> Result<Option<GetSubtreeRootsResponse>, tonic::Status> {
        self.next().await
    }
}

impl MessageStream<CompactBlock> for NymMessages<GetCompactBlockRangeResponse> {
    async fn message(&mut self) -> Result<Option<CompactBlock>, tonic::Status> {
        match self.next().await? {
            None => Ok(None),
            Some(response) => response
                .block
                .map(Some)
                .ok_or_else(|| tonic::Status::data_loss("block range response without a block")),
        }
    }
}

/// Indexer reached over Nym (one nym client shared by every clone)
///
/// - session RPCs → `index`, each `GetBlock` → an address drawn uniformly from `servers`
#[derive(Clone)]
pub struct IndexerServer {
    client: NymClient,
    index: Recipient,
    servers: Arc<Vec<Recipient>>,
}

impl IndexerServer {
    /// Retrieval pool = `index` + `others`
    pub fn new(nym: NymClient, index: Recipient, others: Vec<Recipient>) -> Self {
        let servers = std::iter::once(index).chain(others).collect();
        Self {
            client: nym,
            index,
            servers: Arc::new(servers),
        }
    }

    /// Sync with the session and the retrievals over Nym
    pub async fn sync<P>(&self, request: crate::SyncRequest<P>) -> Result<crate::Synced, SyncError>
    where
        P: zcash_protocol::consensus::Parameters + Send + 'static,
    {
        crate::sync::run(request, self.clone(), self.clone(), rand::make_rng()).await
    }

    async fn open<T: Message + Default>(
        &self,
        method: u8,
        request: impl Message,
        deadline: Option<Duration>,
    ) -> Result<NymMessages<T>, tonic::Status> {
        let request = request.encode_to_vec();
        let opened = self.client.call(self.index, method, &request);
        let call = bounded(Some(UNARY_RPC_TIMEOUT), opened).await?;
        Ok(NymMessages {
            call,
            deadline,
            decoded: PhantomData,
        })
    }

    /// Unary: request, single response, then the status frame
    async fn unary<T: Message + Default>(
        &self,
        method: u8,
        request: impl Message,
    ) -> Result<T, tonic::Status> {
        let mut answer = self.open(method, request, Some(UNARY_RPC_TIMEOUT)).await?;
        let response = answer.next().await?;
        let response = response.ok_or_else(|| tonic::Status::data_loss("no response message"))?;
        // a non-OK status after the message = the call's error
        answer.next().await?;
        Ok(response)
    }
}

impl Index for IndexerServer {
    type Blocks = NymMessages<GetCompactBlockRangeResponse>;
    type Tip = NymMessages<StreamTipResponse>;

    async fn server_info(&mut self) -> Result<GetServerInfoResponse, SyncError> {
        Ok(self.unary(GET_SERVER_INFO, GetServerInfoRequest {}).await?)
    }

    async fn standard_fee(&mut self) -> Result<GetStandardFeeResponse, SyncError> {
        Ok(self
            .unary(GET_STANDARD_FEE, GetStandardFeeRequest {})
            .await?)
    }

    async fn subtree_roots(
        &mut self,
        pool: ShieldedPool,
        held: u32,
    ) -> Result<Vec<SubtreeRoot>, SyncError> {
        let request = subtree_roots_request(pool, held);
        let roots = self
            .open(GET_SUBTREE_ROOTS, request, Some(FINITE_STREAM_TIMEOUT))
            .await?;
        collect_subtree_roots(pool, held, roots).await
    }

    async fn compact_block_range(
        &mut self,
        heights: Range<u64>,
    ) -> Result<Self::Blocks, tonic::Status> {
        let request = compact_block_range_request(heights)?;
        self.open(
            GET_COMPACT_BLOCK_RANGE,
            request,
            Some(FINITE_STREAM_TIMEOUT),
        )
        .await
    }

    /// No deadline (stream lives as long as the session follows the tip)
    async fn stream_tip(&mut self, from: BlockId) -> Result<Self::Tip, tonic::Status> {
        self.open(STREAM_TIP, StreamTipRequest { from: Some(from) }, None)
            .await
    }
}

impl IndexerServer {
    /// Unary on a one-use identity to an address drawn uniformly from
    /// `servers` (draft ZIP "Client operation": a new sender tag per unlinkable request)
    async fn unlinkable<T: Message + Default>(
        &self,
        method: u8,
        request: impl Message,
    ) -> Result<T, tonic::Status> {
        let server = *self
            .servers
            .choose(&mut rand::rng())
            .expect("`index` always listed");
        let request = request.encode_to_vec();
        let answered = async {
            let mut call = self
                .client
                .call_unlinkable(server, method, &request)
                .await?;
            let message = call.message().await?.ok_or(NymError::Truncated)?;
            // status frame after the one message (a non-OK code = the call's error)
            call.message().await?;
            Ok(message)
        };
        let message = bounded(Some(ROUTED_RPC_TIMEOUT), answered).await?;
        T::decode(&message[..]).map_err(|error| tonic::Status::data_loss(error.to_string()))
    }

    /// `SendTransaction` of the raw `transaction`, to one address, never retried here
    pub async fn send_transaction(
        &self,
        transaction: &[u8],
    ) -> Result<SendTransactionResponse, tonic::Status> {
        let request = SendTransactionRequest {
            transaction: transaction.to_vec(),
        };
        self.unlinkable(SEND_TRANSACTION, request).await
    }
}

impl BlockTransport for IndexerServer {
    async fn get_block(&self, height: u64) -> Result<Block, tonic::Status> {
        let response: GetBlockResponse = self
            .unlinkable(GET_BLOCK, GetBlockRequest { height })
            .await?;
        response
            .block
            .ok_or_else(|| tonic::Status::data_loss("GetBlock response without a block"))
    }
}
