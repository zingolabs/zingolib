use zcash_protocol::{PoolType, ShieldedPool};
use zingolib::lightclient::send::TransmitRoute;
use zingolib::testutils::chain_generics::conduct_chain::ConductChain;
use zingolib::testutils::chain_generics::networked::NetworkedTestEnvironment;
use zingolib::testutils::lightclient::{from_inputs, get_base_address};

use zl_netutils::NetworkAccess;
use zl_netutils::uplink::NymConfig;

use super::SELF_SEND_VALUE;

/// - Reopens the uplink with transmissions through Nym exits.
/// - Sends through a real exit to the testnet indexer.
#[tokio::test]
async fn a_mixnet_send_crosses_a_real_exit_to_the_node() {
    let mut environment = NetworkedTestEnvironment::setup().await;
    let mut client = environment.create_faucet().await;
    client.go_offline().await;
    client
        .go_online_over(NetworkAccess::start(Some(NymConfig::default())))
        .await
        .expect("the uplink reopens over the Nym transport");

    let own_address = get_base_address(&client, PoolType::Shielded(ShieldedPool::Orchard)).await;
    let reports =
        from_inputs::quick_send_reported(&mut client, vec![(&own_address, SELF_SEND_VALUE, None)])
            .await
            .expect("the send crosses the exit and the node accepts it");
    assert!(
        reports
            .iter()
            .all(|report| matches!(report.route, TransmitRoute::Mixnet { .. })),
        "every step must report the mixnet route, found {:?}",
        reports
            .iter()
            .map(|report| &report.route)
            .collect::<Vec<_>>()
    );
}
