use std::time::Duration;

use pepper_sync::error::SyncModeError;
use pepper_sync::sync;
use zcash_protocol::PoolType;
use zcash_protocol::value::Zatoshis;

use super::{
    HOSPITAL_MUSEUM, continuous_sync_wallet_settings, fund_transparent_under_continuous_sync,
    wait_until_scanned_to,
};
use crate::data::receivers;
use crate::lightclient::LightClient;
use crate::lightclient::error::LightClientError;
use crate::testutils::mock_indexer::MockNet;
use crate::testutils::synthetic_wallet;

const BLOCKS_BEFORE_THE_SWITCH: u32 = 10;
const BLOCKS_AFTER_THE_SWITCH: u32 = 2;
const NEW_BLOCK_CHECKS_WAITED: u32 = 3;
const NOTE_VALUE: u64 = 100_000;
const PAYMENT: u64 = 10_000;

async fn client_under_continuous_sync(net: &mut MockNet) -> LightClient {
    net.chain
        .write()
        .await
        .mine_empty_blocks(BLOCKS_BEFORE_THE_SWITCH);
    let mut client = net
        .client(HOSPITAL_MUSEUM, Some(continuous_sync_wallet_settings()))
        .await;
    client
        .sync()
        .await
        .expect("a new client over the mock indexer has no session, so one launches");
    client
}

#[tokio::test]
async fn a_sync_reported_running_after_a_switch_during_a_stop_scans_new_blocks() {
    let mut net = MockNet::launch().await;
    let mut client = client_under_continuous_sync(&mut net).await;
    let tip = net.chain.read().await.tip();
    wait_until_scanned_to(&client, tip).await;

    client
        .stop_sync()
        .expect("the continuous session was launched and never stopped, so it is stoppable");
    client
        .set_indexer_uri(net.indexer_uri())
        .await
        .expect("the mock indexer answers GetLightdInfo");
    let launch = client.sync().await;
    let reported_running = matches!(
        launch,
        Ok(())
            | Err(LightClientError::SyncModeError(
                SyncModeError::SyncAlreadyRunning
            ))
    );

    let one_check = Duration::from_secs(sync::CHECK_NEW_BLOCKS_INTERVAL);
    let _stopped_session_ended = tokio::time::timeout(one_check, client.wait_for_sync()).await;
    net.chain
        .write()
        .await
        .mine_empty_blocks(BLOCKS_AFTER_THE_SWITCH);
    let tip = net.chain.read().await.tip();
    let scanned = tokio::time::timeout(
        one_check * NEW_BLOCK_CHECKS_WAITED,
        wait_until_scanned_to(&client, tip),
    )
    .await
    .is_ok();

    assert!(
        !reported_running || scanned,
        "the launch after the switch answered {launch:?}, which run_sync reports as a running \
         sync, yet no session scanned the new blocks (mode {:?})",
        client.sync_mode()
    );
}

#[tokio::test]
async fn reselecting_the_connected_indexer_keeps_the_stored_proposal() {
    let mut net = MockNet::launch().await;
    let mut client = client_under_continuous_sync(&mut net).await;
    fund_transparent_under_continuous_sync(&net, &client).await;
    client
        .propose_shield(zip32::AccountId::ZERO)
        .await
        .expect("the confirmed transparent funds can be shielded");
    let connected = client
        .connected_indexer_uri()
        .expect("the client synced over the mock indexer, so it is connected");

    client
        .set_indexer_uri(connected)
        .await
        .expect("the mock indexer answers GetLightdInfo");

    let proposal = client.wallet().write().await.take_proposal();
    assert!(
        proposal.is_some(),
        "re-selecting the indexer already in use dropped the stored proposal"
    );

    client.shutdown_sync().await;
}

#[tokio::test]
async fn attaching_the_first_indexer_keeps_a_proposal_made_indexerless() {
    let net = MockNet::launch().await;
    let wallet = synthetic_wallet::SyntheticWalletBuilder::new(HOSPITAL_MUSEUM)
        .orchard_note(NOTE_VALUE)
        .build();
    let mut client = LightClient::new_for_test(wallet).await;
    assert_eq!(client.indexer_uri(), None);
    let request = receivers::transaction_request_from_receivers(vec![receivers::Receiver::new(
        synthetic_wallet::external_zcash_address(PoolType::ORCHARD),
        Zatoshis::const_from_u64(PAYMENT),
        None,
    )])
    .expect("one payment to a valid address is a valid request");
    client
        .propose_send(request, zip32::AccountId::ZERO)
        .await
        .expect("the synthetic note covers the payment and its fee");

    client
        .set_indexer_uri(net.indexer_uri())
        .await
        .expect("the mock indexer answers GetLightdInfo");

    let proposal = client.wallet().write().await.take_proposal();
    assert!(
        proposal.is_some(),
        "attaching the first indexer dropped the proposal made while Indexerless"
    );
}
