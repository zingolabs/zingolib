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
use zl_netutils::{GrpcIndexer, NetworkAccess};

use crate::wallet::migration::transmission::{
    PartTransmissionError, TransmissionClient, TransmissionReceipt, TransmissionRoute,
};

pub(super) use zl_netutils::time::MIGRATION_SUBMIT_TIMEOUT;

/// Submits parts over gRPC and can do nothing else.
pub struct GrpcTransmissionClient {
    access: NetworkAccess,
    uri: http::Uri,
    mixnet: bool,
}

impl GrpcTransmissionClient {
    /// Submits to `uri` through `access` (`mixnet` = a fresh Nym exit per part, never nakednet)
    pub fn new(access: NetworkAccess, uri: http::Uri, mixnet: bool) -> Self {
        GrpcTransmissionClient {
            access,
            uri,
            mixnet,
        }
    }
}

impl TransmissionClient for GrpcTransmissionClient {
    async fn submit(
        &self,
        raw_tx: Vec<u8>,
        expiry_height: BlockHeight,
    ) -> Result<TransmissionReceipt, PartTransmissionError> {
        let channel = match self.mixnet {
            true => self.access.nym_grpc(self.uri.clone()),
            false => self.access.grpc(self.uri.clone()),
        };
        let channel = channel.map_err(|e| PartTransmissionError::Transport(e.to_string()))?;
        let txid_hex = GrpcIndexer::over_channel(channel)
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
            route: match self.mixnet {
                true => TransmissionRoute::Mixnet { destination: host },
                false => TransmissionRoute::Nakednet { endpoint: host },
            },
        })
    }
}

/// An endpoint's host, the identity a route record names; the whole URI
/// when it carries no host.
pub(super) fn host_of(uri: &http::Uri) -> String {
    uri.host().map_or_else(|| uri.to_string(), str::to_string)
}

#[cfg(all(test, feature = "nym"))]
mod tests {
    use zl_netutils::uplink::NymConfig;

    use crate::lightclient::LightClient;
    use crate::testutils::synthetic_wallet::SyntheticWalletBuilder;
    use crate::testutils::test_vectors::seeds;

    fn submits_over_the_mixnet(client: &LightClient) -> bool {
        client
            .migration_transmission_client()
            .expect("the session is online and names an indexer")
            .mixnet
    }

    #[tokio::test]
    async fn a_part_keeps_the_route_of_the_running_session_when_the_setting_changes() {
        let wallet = SyntheticWalletBuilder::new(seeds::HOSPITAL_MUSEUM_SEED).build();
        let mut client = LightClient::new_for_test(wallet).await;
        client.set_nym(Some(NymConfig { cache: None }));
        client
            .set_indexer_uri_lazy(
                "https://indexer.test:443"
                    .parse()
                    .expect("the literal is a well-formed URI"),
            )
            .expect("a lazy connect to an https URI dials nothing");

        client.set_nym(None);

        assert!(submits_over_the_mixnet(&client));
    }
}
