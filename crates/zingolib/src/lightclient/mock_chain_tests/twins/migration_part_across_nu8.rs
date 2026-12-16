use pepper_sync::wallet::{NoteInterface as _, OrchardNote, OutputInterface as _};
use zcash_protocol::consensus::{BlockHeight, NetworkUpgrade};
use zcash_protocol::local_consensus::LocalNetwork;
use zcash_protocol::{PoolType, ShieldedPool};

use super::{blocks_to_reach, confirmed_balance, funded_client};
use crate::lightclient::LightClient;
use crate::testutils::migration::inject_scheduled_migration;
use crate::testutils::mock_indexer::{MockChain, MockNet};
use crate::wallet::migration::{MigrationParams, PartRecord, PartState};

const IRONWOOD_ACTIVATION: u32 = 20;
const NU7_ACTIVATION: u32 = 21;
// inside the window the grid opens at 1_296 and closes at 1_728
const NU8_ACTIVATION: u32 = 1_350;
const BLOCKS_PAST_A_BOUNDARY: u32 = 2;
const DENOMINATION: u64 = 1_000_000;

async fn mine_to_and_sync(net: &MockNet, client: &mut LightClient, height: u32) {
    {
        let mut chain = net.chain.write().await;
        if let Some(blocks) = blocks_to_reach(chain.tip(), height) {
            chain.mine_empty_blocks(blocks);
        }
    }
    client
        .sync_and_await()
        .await
        .expect("the mock chain serves every block");
}

async fn part(client: &LightClient) -> PartRecord {
    client
        .wallet()
        .read()
        .await
        .migration
        .as_ref()
        .expect("the migration is in the wallet")
        .parts[0]
        .clone()
}

/// - Schedules one part in the window that NU8 activates in, and syncs to the boundary that opens the window.
async fn client_with_a_part_in_the_nu8_window() -> (MockNet, LightClient) {
    let height = BlockHeight::from_u32;
    let heights = LocalNetwork::new(&[
        (NetworkUpgrade::Nu6_2, height(1)),
        (NetworkUpgrade::Nu6_3, height(IRONWOOD_ACTIVATION)),
        (NetworkUpgrade::Nu7, height(NU7_ACTIVATION)),
        (NetworkUpgrade::Nu8, height(NU8_ACTIVATION)),
    ])
    .expect("the steps activate the upgrades in order");
    let mut net = MockNet::launch_with(MockChain::with_activation_heights(heights)).await;
    let params = MigrationParams::provisional(net.chain_type());
    let grid = params.grid(net.chain_type());
    let window = grid.index_of(height(NU8_ACTIVATION));
    let bound_value = DENOMINATION + params.part_fee;

    let mut client = funded_client(&mut net, &[(PoolType::ORCHARD, bound_value)], 0).await;
    #[cfg(feature = "nym")]
    client.set_transmit_policy(crate::mixnet::TransmitPolicy::Nakednet);
    let bound = client
        .wallet()
        .read()
        .await
        .wallet_transactions
        .values()
        .flat_map(OrchardNote::transaction_outputs)
        .map(|note| {
            let nullifier = note.nullifier().expect("scanned notes carry nullifiers");
            (DENOMINATION, note.output_id(), nullifier.to_bytes())
        })
        .collect();
    let opened = |window| u32::from(grid.boundary_of(window)) + BLOCKS_PAST_A_BOUNDARY;
    // the wallet witnesses the anchor boundary as it syncs past it
    mine_to_and_sync(&net, &mut client, opened(window - 1)).await;
    inject_scheduled_migration(
        &client,
        params.clone(),
        bound,
        Some(window),
        Some(window - 1),
    )
    .await;
    mine_to_and_sync(&net, &mut client, opened(window)).await;
    (net, client)
}

/// - Mines the mempool and reconciles.
async fn assert_the_part_confirms(net: &MockNet, client: &mut LightClient) {
    net.chain.write().await.mine_mempool();
    client
        .sync_and_await()
        .await
        .expect("the mock chain serves the block that holds the part");
    client
        .reconcile_migration()
        .await
        .expect("a synced wallet reconciles");
    let state = part(client).await.state;
    assert!(matches!(state, PartState::Confirmed { .. }), "{state:?}");
    assert_eq!(
        confirmed_balance(client, ShieldedPool::Ironwood).await,
        DENOMINATION
    );
}

#[tokio::test]
async fn a_part_sent_after_nu8_activates_inside_its_window_confirms() {
    // the next block is the first that NU8 rules validate
    for tip in [NU8_ACTIVATION - 1, NU8_ACTIVATION] {
        let (net, mut client) = client_with_a_part_in_the_nu8_window().await;
        mine_to_and_sync(&net, &mut client, tip).await;

        let sent = client
            .transmit_due_parts()
            .await
            .expect("the due part builds");

        assert_eq!(sent.len(), 1, "the server refused the part at tip {tip}");
        assert_the_part_confirms(&net, &mut client).await;
    }
}

#[tokio::test]
async fn a_part_signed_before_nu8_and_never_mined_is_rebuilt_once_nu8_activates() {
    let (net, mut client) = client_with_a_part_in_the_nu8_window().await;
    net.chain.write().await.reject_all_sends = true;
    let sent = client
        .transmit_due_parts()
        .await
        .expect("the due part builds");
    assert!(sent.is_empty());
    assert_eq!(part(&client).await.state, PartState::Signed);
    net.chain.write().await.reject_all_sends = false;

    mine_to_and_sync(&net, &mut client, NU8_ACTIVATION).await;
    assert_eq!(
        confirmed_balance(&client, ShieldedPool::Orchard).await,
        DENOMINATION + MigrationParams::provisional(net.chain_type()).part_fee,
        "the dead transaction still holds the note"
    );
    client
        .reconcile_migration()
        .await
        .expect("a synced wallet reconciles");
    let rebuilt = part(&client).await;
    assert_eq!(rebuilt.state, PartState::Assigned);

    let grid = MigrationParams::provisional(net.chain_type()).grid(net.chain_type());
    let window = rebuilt.bucket_index.expect("an assigned part has a window");
    let opened = u32::from(grid.boundary_of(window)) + BLOCKS_PAST_A_BOUNDARY;
    mine_to_and_sync(&net, &mut client, opened).await;
    let sent = client
        .transmit_due_parts()
        .await
        .expect("the rebuilt part builds");
    assert_eq!(sent.len(), 1);
    assert_the_part_confirms(&net, &mut client).await;
}
