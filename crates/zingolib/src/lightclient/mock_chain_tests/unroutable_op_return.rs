use zcash_address::ZcashAddress;
use zcash_protocol::PoolType;
use zcash_protocol::value::Zatoshis;
use zip32::AccountId;
use zl_netutils::GetClientError;

use super::{HOSPITAL_MUSEUM, fund_client};
use crate::config::{ClientConfig, WalletConfig};
use crate::lightclient::LightClient;
use crate::lightclient::error::{LightClientError, SendError};
use crate::testutils::default_test_wallet_settings;
use crate::testutils::mock_indexer::MockNet;
use crate::testutils::test_vectors;
use crate::wallet::transparent::OpReturnData;

const FUNDING: u64 = 500_000;
const PAYMENT: Zatoshis = Zatoshis::const_from_u64(100_000);
const PAYLOAD: &[u8] = b"zingolib op_return payload";

/// - Starts a Nym client, which dials the live Nym network in the background.
async fn mixnet_client_of(net: &MockNet, wallet_dir: &tempfile::TempDir) -> LightClient {
    let config = ClientConfig::builder()
        .set_chain_type(net.chain_type())
        .set_indexer_uri(net.indexer_uri())
        .set_wallet_dir(wallet_dir.path().to_path_buf())
        .set_wallet_config(WalletConfig::MnemonicPhrase {
            mnemonic_phrase: HOSPITAL_MUSEUM.to_string(),
            no_of_accounts: 1.try_into().expect("one is not zero"),
            birthday: MockNet::DEFAULT_BIRTHDAY,
            wallet_settings: default_test_wallet_settings(),
        })
        .build()
        .expect("a config that names a wallet directory and a mnemonic builds");
    LightClient::new(config, true)
        .await
        .expect("the mock indexer answers the first connection")
}

/// - Starts a Nym client, which dials the live Nym network in the background.
#[tokio::test]
async fn a_quick_op_return_send_without_a_route_releases_its_refund_address() {
    let net = MockNet::launch().await;
    let wallet_dir = tempfile::tempdir().expect("the temporary directory is writable");
    let mut client = mixnet_client_of(&net, &wallet_dir).await;
    fund_client(&net, &client, &[(PoolType::ORCHARD, FUNDING)], 1).await;
    client
        .sync_and_await()
        .await
        .expect("the client syncs its funding from the mock chain");
    assert!(!client.sends_over_nakednet());
    let reserved_before = client.wallet().read().await.highest_refund_address_index();

    let refused = client
        .quick_send_with_op_return(
            ZcashAddress::try_from_encoded(test_vectors::EXT_TADDR)
                .expect("the test vector is an encoded transparent address"),
            PAYMENT,
            OpReturnData::new(PAYLOAD.to_vec()).expect("the payload is under the limit"),
            AccountId::ZERO,
            true,
        )
        .await;

    assert!(
        matches!(
            refused,
            Err(LightClientError::SendError(SendError::Unroutable(
                GetClientError::InvalidScheme
            )))
        ),
        "{refused:?}"
    );
    assert_eq!(
        client.wallet().read().await.highest_refund_address_index(),
        reserved_before
    );
    assert_eq!(net.chain.read().await.mempool_len(), 0);
}
