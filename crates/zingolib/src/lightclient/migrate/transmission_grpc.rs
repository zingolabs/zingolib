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
use zl_netutils::uplink::SendRoute;

use crate::wallet::migration::transmission::{
    PartTransmissionError, TransmissionClient, TransmissionReceipt, TransmissionRoute,
};

pub(super) use zl_netutils::time::MIGRATION_SUBMIT_TIMEOUT;

/// Submits parts over gRPC and can do nothing else.
pub struct GrpcTransmissionClient {
    uplink: zl_netutils::uplink::Uplink,
    uri: http::Uri,
}

impl GrpcTransmissionClient {
    /// Submits to `uplink`'s indexer (`uri` = its name in receipts)
    pub fn new(uplink: zl_netutils::uplink::Uplink, uri: http::Uri) -> Self {
        GrpcTransmissionClient { uplink, uri }
    }
}

impl TransmissionClient for GrpcTransmissionClient {
    async fn submit(
        &self,
        raw_tx: Vec<u8>,
        expiry_height: BlockHeight,
    ) -> Result<TransmissionReceipt, PartTransmissionError> {
        let mut transmitter = self
            .uplink
            .transmitter()
            .map_err(|e| PartTransmissionError::Transport(e.to_string()))?;
        let txid_hex = transmitter
            .indexer
            .send_transaction(
                RawTransaction {
                    data: raw_tx,
                    height: u64::from(u32::from(expiry_height)),
                },
                MIGRATION_SUBMIT_TIMEOUT,
            )
            .await
            .map_err(|failure| {
                PartTransmissionError::Rejected(zl_netutils::Status::from(failure).to_string())
            })?;
        let txid: TxId =
            crate::utils::conversion::txid_from_hex_encoded_str(&txid_hex).map_err(|e| {
                PartTransmissionError::Rejected(format!("endpoint returned an invalid txid: {e}"))
            })?;
        let host = host_of(&self.uri);
        Ok(TransmissionReceipt {
            txid,
            route: match transmitter.route {
                SendRoute::NymExit => TransmissionRoute::Mixnet { destination: host },
                SendRoute::Clearnet => TransmissionRoute::Nakednet { endpoint: host },
            },
        })
    }
}

/// An endpoint's host, the identity a route record names; the whole URI
/// when it carries no host.
pub(super) fn host_of(uri: &http::Uri) -> String {
    uri.host().map_or_else(|| uri.to_string(), str::to_string)
}
