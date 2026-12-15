use zcash_address::ZcashAddress;
use zcash_protocol::consensus::{BlockHeight, NetworkUpgrade};
use zcash_protocol::local_consensus::LocalNetwork;
use zcash_protocol::{PoolType, ShieldedPool};

use super::{confirmed_balance, funded_client};
use crate::lightclient::LightClient;
use crate::lightclient::error::{LightClientError, SendError};
use crate::testutils::lightclient::from_inputs;
use crate::testutils::mock_indexer::{MockChain, MockNet};
use crate::testutils::synthetic_wallet;
use crate::wallet::error::ProposeSendError;

const IRONWOOD_ACTIVATION: u32 = 1;
const NU7_ACTIVATION: u32 = 2;
const NU8_ACTIVATION: u32 = 12;
const BLOCKS_PAST_ACTIVATION: u32 = 2;
const FUNDS: u64 = 1_000_000;
const PAYMENT: u64 = 20_000;
// above PAYMENT, below PAYMENT and the fee
const SAPLING_SHORT_OF_THE_FEE: u64 = 25_000;

async fn net_before_nu8() -> MockNet {
    let heights = LocalNetwork::new(&[
        (
            NetworkUpgrade::Nu6_3,
            BlockHeight::from_u32(IRONWOOD_ACTIVATION),
        ),
        (NetworkUpgrade::Nu7, BlockHeight::from_u32(NU7_ACTIVATION)),
        (NetworkUpgrade::Nu8, BlockHeight::from_u32(NU8_ACTIVATION)),
    ])
    .expect("the steps activate the upgrades in order");
    let net = MockNet::launch_with(MockChain::with_activation_heights(heights)).await;
    net.chain.write().await.mine_empty_blocks(NU7_ACTIVATION);
    net
}

async fn client_funded_before_nu8(funds: &[(PoolType, u64)]) -> (MockNet, LightClient) {
    let mut net = net_before_nu8().await;
    let mut client = funded_client(&mut net, funds, 1).await;
    {
        let mut chain = net.chain.write().await;
        let runway = super::blocks_to_reach(chain.tip(), NU8_ACTIVATION + BLOCKS_PAST_ACTIVATION)
            .expect("the funding confirms below the NU8 activation");
        chain.mine_empty_blocks(runway);
    }
    client
        .sync_and_await()
        .await
        .expect("the mock chain serves the blocks on both sides of the activation");
    (net, client)
}

async fn mine_and_sync(net: &MockNet, client: &mut LightClient) {
    net.chain.write().await.mine_mempool();
    client
        .sync_and_await()
        .await
        .expect("the mock chain serves the block that holds the send");
}

async fn shielded_balance(client: &LightClient) -> u64 {
    confirmed_balance(client, ShieldedPool::Ironwood).await
        + confirmed_balance(client, ShieldedPool::Sapling).await
}

#[tokio::test]
async fn every_route_out_of_a_funded_pool_still_sends_after_nu8() {
    let ironwood = synthetic_wallet::external_address(PoolType::ORCHARD);
    let sapling = synthetic_wallet::external_address(PoolType::SAPLING);
    let transparent = synthetic_wallet::external_address(PoolType::Transparent);
    let tex = synthetic_wallet::external_tex_address();

    for (source, recipient, fee) in [
        (PoolType::IRONWOOD, &ironwood, 10_000),
        (PoolType::IRONWOOD, &transparent, 15_000),
        (PoolType::IRONWOOD, &tex, 25_000),
        (PoolType::SAPLING, &sapling, 10_000),
        (PoolType::SAPLING, &ironwood, 20_000),
        (PoolType::SAPLING, &transparent, 15_000),
    ] {
        let (net, mut client) = client_funded_before_nu8(&[(source, FUNDS)]).await;

        let sent = from_inputs::quick_send(&mut client, vec![(recipient, PAYMENT, None)]).await;
        assert!(sent.is_ok(), "{source:?} to {recipient}: {sent:?}");
        mine_and_sync(&net, &mut client).await;

        assert_eq!(
            shielded_balance(&client).await,
            FUNDS - PAYMENT - fee,
            "{source:?} to {recipient}"
        );
    }
}

#[tokio::test]
async fn transparent_funds_are_shielded_into_ironwood_after_nu8() {
    const SHIELD_FEE: u64 = 15_000;
    let (net, mut client) = client_funded_before_nu8(&[(PoolType::Transparent, FUNDS)]).await;

    client
        .quick_shield(zip32::AccountId::ZERO)
        .await
        .expect("the transparent funds cover the fee");
    mine_and_sync(&net, &mut client).await;

    assert_eq!(
        confirmed_balance(&client, ShieldedPool::Ironwood).await,
        FUNDS - SHIELD_FEE
    );
}

#[tokio::test]
async fn sapling_notes_pay_a_sapling_recipient_before_ironwood_notes_do_after_nu8() {
    const FEE: u64 = 10_000;
    let (net, mut client) =
        client_funded_before_nu8(&[(PoolType::IRONWOOD, FUNDS), (PoolType::SAPLING, FUNDS)]).await;
    let recipient = synthetic_wallet::external_address(PoolType::SAPLING);

    from_inputs::quick_send(&mut client, vec![(&recipient, PAYMENT, None)])
        .await
        .expect("the Sapling funds cover the payment and its fee");
    mine_and_sync(&net, &mut client).await;

    assert_eq!(
        confirmed_balance(&client, ShieldedPool::Sapling).await,
        FUNDS - PAYMENT - FEE
    );
    assert_eq!(
        confirmed_balance(&client, ShieldedPool::Ironwood).await,
        FUNDS
    );
}

#[tokio::test]
async fn a_send_that_moves_funds_into_sapling_is_refused_when_proposed_after_nu8() {
    let recipient = synthetic_wallet::external_address(PoolType::SAPLING);
    for funds in [
        vec![(PoolType::IRONWOOD, FUNDS)],
        vec![
            (PoolType::IRONWOOD, FUNDS),
            (PoolType::SAPLING, SAPLING_SHORT_OF_THE_FEE),
        ],
    ] {
        let (_net, mut client) = client_funded_before_nu8(&funds).await;

        let proposed = from_inputs::propose(&mut client, vec![(&recipient, PAYMENT, None)]).await;
        assert!(
            matches!(proposed, Err(ProposeSendError::SaplingPoolClosed)),
            "{funds:?}: {proposed:?}"
        );

        let sent = from_inputs::quick_send(&mut client, vec![(&recipient, PAYMENT, None)]).await;
        assert!(
            matches!(
                sent,
                Err(LightClientError::SendError(SendError::ProposeSendError(
                    ProposeSendError::SaplingPoolClosed
                )))
            ),
            "{funds:?}: {sent:?}"
        );
    }
}

#[tokio::test]
async fn a_send_all_to_sapling_is_refused_after_nu8_unless_every_fund_is_sapling() {
    let recipient =
        ZcashAddress::try_from_encoded(&synthetic_wallet::external_address(PoolType::SAPLING))
            .expect("the test address is valid");

    let (_net, ironwood_client) = client_funded_before_nu8(&[(PoolType::IRONWOOD, FUNDS)]).await;
    let refused = ironwood_client
        .max_send_value(recipient.clone(), zip32::AccountId::ZERO)
        .await;
    assert!(
        matches!(refused, Err(ProposeSendError::SaplingPoolClosed)),
        "{refused:?}"
    );

    let (_net, sapling_client) = client_funded_before_nu8(&[(PoolType::SAPLING, FUNDS)]).await;
    let allowed = sapling_client
        .max_send_value(recipient, zip32::AccountId::ZERO)
        .await;
    assert!(
        allowed.as_ref().is_ok_and(|value| value.into_u64() > 0),
        "{allowed:?}"
    );
}

#[tokio::test]
async fn ironwood_funds_pay_a_sapling_recipient_up_to_the_last_block_before_nu8() {
    let mut net = net_before_nu8().await;
    let mut client = funded_client(&mut net, &[(PoolType::IRONWOOD, FUNDS)], 0).await;
    let recipient = synthetic_wallet::external_address(PoolType::SAPLING);
    // tip + 1 = height the send is proposed for
    let last_open_tip = NU8_ACTIVATION - 2;

    {
        let mut chain = net.chain.write().await;
        let runway = super::blocks_to_reach(chain.tip(), last_open_tip)
            .expect("the funding confirms below the NU8 activation");
        chain.mine_empty_blocks(runway);
    }
    client
        .sync_and_await()
        .await
        .expect("the mock chain serves every block below the activation");
    let before = from_inputs::propose(&mut client, vec![(&recipient, PAYMENT, None)]).await;
    assert!(before.is_ok(), "{before:?}");
    client.clear_proposal().await;

    net.chain.write().await.mine_empty_blocks(1);
    client
        .sync_and_await()
        .await
        .expect("the mock chain serves the last block before the activation");
    let at_activation = from_inputs::propose(&mut client, vec![(&recipient, PAYMENT, None)]).await;
    assert!(
        matches!(at_activation, Err(ProposeSendError::SaplingPoolClosed)),
        "{at_activation:?}"
    );
}
