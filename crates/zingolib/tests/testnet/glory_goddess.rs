use zcash_protocol::PoolType;
use zingolib::lightclient::LightClient;
use zingolib::testutils::chain_generics::conduct_chain::ConductChain;
use zingolib::testutils::chain_generics::networked::NetworkedTestEnvironment;
use zingolib::testutils::chain_generics::with_assertions;
use zingolib::testutils::lightclient::{from_inputs, get_base_address};
use zingolib::wallet::error::ProposeSendError;

use super::SELF_SEND_VALUE;

const TRANSPARENT_SELF_SEND_THEN_SHIELD: u64 = 100_001;
const OPEN_POOLS_ORCHARD: u64 = 14_000;
const OPEN_POOLS_TRANSPARENT: u64 = 100_000;
const TEST_MEMPOOL: bool = true;

async fn self_send(
    environment: &mut NetworkedTestEnvironment,
    client: &mut LightClient,
    pool: PoolType,
    value: u64,
) {
    let client_addr = get_base_address(client, pool).await;
    with_assertions::assure_propose_send_bump_sync_all_recipients(
        environment,
        client,
        vec![(&client_addr, value, None)],
        vec![],
        TEST_MEMPOOL,
    )
    .await
    .expect("the self-send proposes, transmits and confirms on testnet");
}

async fn shield(environment: &mut NetworkedTestEnvironment, client: &mut LightClient) {
    with_assertions::assure_propose_shield_bump_sync(environment, client, TEST_MEMPOOL)
        .await
        .expect("the shield proposes, transmits and confirms on testnet");
}

async fn faucet_self_send(pool: PoolType, value: u64) -> (NetworkedTestEnvironment, LightClient) {
    let mut environment = NetworkedTestEnvironment::setup().await;
    let mut client = environment.create_faucet().await;
    self_send(&mut environment, &mut client, pool, value).await;
    (environment, client)
}

#[tokio::test]
async fn testnet_send_to_self_orchard_glory_goddess() {
    tracing_subscriber::fmt().init();
    faucet_self_send(PoolType::ORCHARD, SELF_SEND_VALUE).await;
}

#[tokio::test]
async fn testnet_refuses_to_move_ironwood_funds_into_sapling_glory_goddess() {
    tracing_subscriber::fmt().init();
    let mut environment = NetworkedTestEnvironment::setup().await;
    let mut client = environment.create_faucet().await;
    let sapling_address = get_base_address(&client, PoolType::SAPLING).await;

    let proposed =
        from_inputs::propose(&mut client, vec![(&sapling_address, SELF_SEND_VALUE, None)]).await;
    assert!(
        matches!(proposed, Err(ProposeSendError::SaplingPoolClosed)),
        "{proposed:?}"
    );
}

#[tokio::test]
async fn testnet_send_to_self_transparent_and_then_shield_glory_goddess() {
    tracing_subscriber::fmt().init();
    let (mut environment, mut client) =
        faucet_self_send(PoolType::Transparent, TRANSPARENT_SELF_SEND_THEN_SHIELD).await;
    shield(&mut environment, &mut client).await;
}

#[tokio::test]
async fn testnet_send_to_self_open_pools_glory_goddess() {
    tracing_subscriber::fmt().init();
    let mut environment = NetworkedTestEnvironment::setup().await;
    let mut client = environment.create_faucet().await;
    for (pool, value) in [
        (PoolType::ORCHARD, OPEN_POOLS_ORCHARD),
        (PoolType::Transparent, OPEN_POOLS_TRANSPARENT),
    ] {
        self_send(&mut environment, &mut client, pool, value).await;
    }
    shield(&mut environment, &mut client).await;
}
