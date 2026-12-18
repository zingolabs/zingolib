//! The production [`TransmissionClient`]: a dedicated gRPC connection for part
//! submission.
//!
//! - outside `wallet::migration` (migration modules must not depend on the network stack)
//! - fresh connection per submit from the uplink's sending route (own Nym exit where the transport
//!   has one): parts never on the synchronization channel

use zcash_primitives::transaction::TxId;
use zcash_protocol::consensus::BlockHeight;
use zl_netutils::lightwallet_protocol::RawTransaction;
use zl_netutils::uplink::NymClient;

#[cfg(any(test, feature = "testutils"))]
use crate::testutils::mock_indexer::InProcessIndexer;

use crate::wallet::migration::transmission::{
    PartTransmissionError, TransmissionClient, TransmissionReceipt, TransmissionRoute,
};

pub(super) use zl_netutils::time::MIGRATION_SUBMIT_TIMEOUT;

/// Submits parts over gRPC and can do nothing else.
pub struct GrpcTransmissionClient {
    route: PartRoute,
    uri: http::Uri,
}

pub(super) enum PartRoute {
    Mixnet(NymClient),
    #[cfg(any(test, feature = "testutils"))]
    InProcess(InProcessIndexer),
}

impl GrpcTransmissionClient {
    pub(super) fn new(route: PartRoute, uri: http::Uri) -> Self {
        GrpcTransmissionClient { route, uri }
    }

    #[cfg(test)]
    fn submits_over_the_mixnet(&self) -> bool {
        matches!(self.route, PartRoute::Mixnet(_))
    }
}

impl TransmissionClient for GrpcTransmissionClient {
    async fn submit(
        &self,
        raw_tx: Vec<u8>,
        expiry_height: BlockHeight,
    ) -> Result<TransmissionReceipt, PartTransmissionError> {
        let transaction = RawTransaction {
            data: raw_tx,
            height: u64::from(u32::from(expiry_height)),
        };
        let submitted = match &self.route {
            PartRoute::Mixnet(nym) => {
                nym.transmitter(self.uri.clone())
                    .map_err(|e| PartTransmissionError::Transport(e.to_string()))?
                    .send_transaction(transaction, MIGRATION_SUBMIT_TIMEOUT)
                    .await
            }
            #[cfg(any(test, feature = "testutils"))]
            PartRoute::InProcess(indexer) => {
                indexer
                    .send_transaction(transaction, MIGRATION_SUBMIT_TIMEOUT)
                    .await
            }
        };
        let txid_hex = submitted.map_err(|failure| {
            PartTransmissionError::Rejected(zl_netutils::Status::from(failure).to_string())
        })?;
        let txid: TxId =
            crate::utils::conversion::txid_from_hex_encoded_str(&txid_hex).map_err(|e| {
                PartTransmissionError::Rejected(format!("endpoint returned an invalid txid: {e}"))
            })?;
        let host = host_of(&self.uri);
        Ok(TransmissionReceipt {
            txid,
            route: match self.route {
                PartRoute::Mixnet(_) => TransmissionRoute::Mixnet { destination: host },
                #[cfg(any(test, feature = "testutils"))]
                PartRoute::InProcess(_) => TransmissionRoute::Nakednet { endpoint: host },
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

        let part_client = client.migration_transmission_client();
        assert!(part_client.is_ok_and(|part_client| part_client.submits_over_the_mixnet()));
    }
}
