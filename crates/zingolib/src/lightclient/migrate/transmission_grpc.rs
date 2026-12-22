//! The production [`TransmissionClient`]: a dedicated gRPC connection for part
//! submission.
//!
//! - outside `wallet::migration` (migration modules must not depend on the network stack)
//! - fresh connection per submit from the uplink's sending route (own Nym exit where the transport
//!   has one): parts never on the synchronization channel

use zcash_primitives::transaction::TxId;
use zcash_protocol::consensus::BlockHeight;
use zl_netutils::Indexer as _;
use zl_netutils::lightwallet_protocol::RawTransaction;

use crate::lightclient::send::Wire;
use crate::lightclient::session::Route;
use crate::wallet::migration::transmission::{
    PartTransmissionError, TransmissionClient, TransmissionReceipt, TransmissionRoute,
};

pub(super) use zl_netutils::time::MIGRATION_SUBMIT_TIMEOUT;

/// Submits parts over gRPC and can do nothing else.
pub struct GrpcTransmissionClient {
    route: Route,
}

impl GrpcTransmissionClient {
    /// Submits along `route` (mixnet = a fresh Nym exit per part, never nakednet)
    pub(crate) fn new(route: Route) -> Self {
        GrpcTransmissionClient { route }
    }
}

impl TransmissionClient for GrpcTransmissionClient {
    async fn submit(
        &self,
        raw_tx: Vec<u8>,
        expiry_height: BlockHeight,
    ) -> Result<TransmissionReceipt, PartTransmissionError> {
        let mut indexer = self
            .route
            .transmitter()
            .map_err(|e| PartTransmissionError::Transport(e.to_string()))?;
        let txid_hex = indexer
            .send_transaction(
                RawTransaction {
                    data: raw_tx,
                    height: u64::from(u32::from(expiry_height)),
                },
                MIGRATION_SUBMIT_TIMEOUT,
            )
            .await
            .map_err(|failure| {
                use zl_netutils::{IndexerError, SendTransactionError};
                match failure {
                    SendTransactionError::Rejected(rejection) => {
                        PartTransmissionError::Rejected(rejection.to_string())
                    }
                    SendTransactionError::Failed(IndexerError::Answered(status)) => {
                        PartTransmissionError::Rejected(status.message().to_string())
                    }
                    SendTransactionError::Failed(
                        failed @ (IndexerError::Unreached(_)
                        | IndexerError::Lost(_)
                        | IndexerError::Deadline(_)),
                    ) => PartTransmissionError::Transport(failed.to_string()),
                }
            })?;
        let txid: TxId =
            crate::utils::conversion::txid_from_hex_encoded_str(&txid_hex).map_err(|e| {
                PartTransmissionError::Rejected(format!("endpoint returned an invalid txid: {e}"))
            })?;
        let host = host_of(self.route.uri());
        Ok(TransmissionReceipt {
            txid,
            route: match self.route.wire() {
                Wire::Mixnet => TransmissionRoute::Mixnet { destination: host },
                Wire::Nakednet => TransmissionRoute::Nakednet { endpoint: host },
            },
        })
    }
}

/// An endpoint's host, the identity a route record names; the whole URI
/// when it carries no host.
pub(super) fn host_of(uri: &http::Uri) -> String {
    uri.host().map_or_else(|| uri.to_string(), str::to_string)
}
