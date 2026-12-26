use std::time::Duration;

use futures::future::MaybeDone;
use pepper_sync::error::SyncModeError;
use pepper_sync::sync;
use pepper_sync::wallet::SyncMode;

use super::{HOSPITAL_MUSEUM, continuous_sync_wallet_settings, wait_until_scanned_to};
use crate::lightclient::LightClient;
use crate::lightclient::error::LightClientError;
use crate::testutils::mock_indexer::MockNet;

const BLOCKS_BEFORE_THE_SESSION: u32 = 10;
const BLOCKS_AFTER_THE_SWITCH: u32 = 2;
const NEW_BLOCK_CHECKS_WAITED: u32 = 3;
const ONE_NEW_BLOCK_CHECK: Duration = Duration::from_secs(sync::CHECK_NEW_BLOCKS_INTERVAL);

async fn client_scanned_to_the_tip(net: &mut MockNet) -> LightClient {
    net.chain
        .write()
        .await
        .mine_empty_blocks(BLOCKS_BEFORE_THE_SESSION);
    let mut client = net
        .client(HOSPITAL_MUSEUM, Some(continuous_sync_wallet_settings()))
        .await;
    client
        .sync()
        .await
        .expect("a new client over the mock indexer has no session, so one launches");
    let tip = net.chain.read().await.tip();
    wait_until_scanned_to(&client, tip).await;
    client
}

async fn engine_returned(client: &mut LightClient) {
    tokio::time::timeout(ONE_NEW_BLOCK_CHECK, client.wait_for_sync())
        .await
        .expect("an engine told to stop returns within one new-block check");
}

#[tokio::test]
async fn a_stopped_session_reads_not_running_once_its_engine_returns_with_no_poll() {
    let mut net = MockNet::launch().await;
    let mut client = client_scanned_to_the_tip(&mut net).await;

    client
        .stop_sync()
        .expect("the continuous session was launched and never stopped, so it is stoppable");
    engine_returned(&mut client).await;

    assert_eq!(client.sync_mode(), SyncMode::NotRunning);
}

#[tokio::test]
async fn a_session_whose_shutdown_was_dropped_reads_not_running_and_relaunches() {
    let mut net = MockNet::launch().await;
    let mut client = client_scanned_to_the_tip(&mut net).await;

    let dropped = tokio::time::timeout(Duration::ZERO, client.shutdown_sync()).await;
    assert!(
        dropped.is_err(),
        "the engine cannot return before the shutdown future is first polled"
    );
    engine_returned(&mut client).await;

    assert_eq!(client.sync_mode(), SyncMode::NotRunning);
    client
        .sync()
        .await
        .expect("no engine runs, so a session launches");
    client.shutdown_sync().await;
}

#[tokio::test]
async fn an_aborted_engine_reads_not_running() {
    let mut net = MockNet::launch().await;
    let mut client = client_scanned_to_the_tip(&mut net).await;

    let sync_task = client
        .sync_task
        .as_ref()
        .expect("the launch one call above stored the engine's task");
    let MaybeDone::Future(engine) = &sync_task.task else {
        panic!("no call has awaited the task since the launch one call above");
    };
    engine.abort();
    engine_returned(&mut client).await;

    assert_eq!(client.sync_mode(), SyncMode::NotRunning);
}

#[tokio::test]
async fn a_launch_reported_as_running_after_a_stop_and_a_switch_scans_new_blocks() {
    let mut net = MockNet::launch().await;
    let mut client = client_scanned_to_the_tip(&mut net).await;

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

    net.chain
        .write()
        .await
        .mine_empty_blocks(BLOCKS_AFTER_THE_SWITCH);
    let tip = net.chain.read().await.tip();
    let scanned = tokio::time::timeout(
        ONE_NEW_BLOCK_CHECK * NEW_BLOCK_CHECKS_WAITED,
        wait_until_scanned_to(&client, tip),
    )
    .await
    .is_ok();

    assert!(
        !reported_running || scanned,
        "the launch answered {launch:?}, which says a session runs, yet none scanned the new \
         blocks (mode {:?})",
        client.sync_mode()
    );
}

#[tokio::test]
async fn a_session_launched_with_a_given_indexer_is_the_one_session_of_an_offline_client() {
    let mut net = MockNet::launch().await;
    net.chain
        .write()
        .await
        .mine_empty_blocks(BLOCKS_BEFORE_THE_SESSION);
    let donor = net
        .client(HOSPITAL_MUSEUM, Some(continuous_sync_wallet_settings()))
        .await;
    let indexer = donor
        .require_indexer()
        .expect("a client the mock network makes is connected to the mock indexer")
        .clone()
        .with_vocabulary::<pepper_sync::vocabulary::Zcash>();
    let mut client = net
        .client(HOSPITAL_MUSEUM, Some(continuous_sync_wallet_settings()))
        .await;
    client.go_offline().await;
    let launch_without_an_indexer = client.sync().await;

    let first_launch = client.sync_with_indexer(indexer.clone()).await;
    let second_launch = client.sync_with_indexer(indexer).await;
    let tip = net.chain.read().await.tip();
    wait_until_scanned_to(&client, tip).await;
    let mode_while_scanned = client.sync_mode();
    client.shutdown_sync().await;

    assert!(matches!(
        launch_without_an_indexer,
        Err(LightClientError::Offline)
    ));
    assert!(matches!(first_launch, Ok(())));
    assert!(matches!(
        second_launch,
        Err(LightClientError::SyncModeError(
            SyncModeError::SyncAlreadyRunning
        ))
    ));
    assert_eq!(mode_while_scanned, SyncMode::Running);
    assert_eq!(client.sync_mode(), SyncMode::NotRunning);
}
