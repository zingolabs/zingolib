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

const FIRST_HEIGHT: u32 = 1;
// above the height that confirms the funding
const IRONWOOD_AFTER_FUNDING: u32 = 8;
const BLOCKS_BEFORE_FUNDING: u32 = 2;
const NU8_ACTIVATION: u32 = 12;
const BLOCKS_PAST_ACTIVATION: u32 = 2;
const FUNDS: u64 = 1_000_000;
const PAYMENT: u64 = 20_000;

async fn net_before_nu8(ironwood_activation: u32) -> MockNet {
    let heights = LocalNetwork::new(&[
        (NetworkUpgrade::Nu6_2, BlockHeight::from_u32(FIRST_HEIGHT)),
        (
            NetworkUpgrade::Nu6_3,
            BlockHeight::from_u32(ironwood_activation),
        ),
        (
            NetworkUpgrade::Nu7,
            BlockHeight::from_u32(ironwood_activation) + 1,
        ),
        (NetworkUpgrade::Nu8, BlockHeight::from_u32(NU8_ACTIVATION)),
    ])
    .expect("the steps activate the upgrades in order");
    let net = MockNet::launch_with(MockChain::with_activation_heights(heights)).await;
    net.chain
        .write()
        .await
        .mine_empty_blocks(BLOCKS_BEFORE_FUNDING);
    net
}

async fn client_funded_before_nu8(funds: &[(PoolType, u64)]) -> (MockNet, LightClient) {
    let holds_orchard = funds.iter().any(|(pool, _)| *pool == PoolType::ORCHARD);
    let ironwood_activation = if holds_orchard {
        IRONWOOD_AFTER_FUNDING
    } else {
        FIRST_HEIGHT
    };
    let mut net = net_before_nu8(ironwood_activation).await;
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

#[tokio::test]
async fn every_route_out_of_a_funded_pool_still_sends_after_nu8() {
    let ironwood = synthetic_wallet::external_address(PoolType::ORCHARD);
    let transparent = synthetic_wallet::external_address(PoolType::Transparent);
    let tex = synthetic_wallet::external_tex_address();

    for (source, recipient, change, fee) in [
        (
            ShieldedPool::Ironwood,
            &ironwood,
            ShieldedPool::Ironwood,
            10_000,
        ),
        (
            ShieldedPool::Ironwood,
            &transparent,
            ShieldedPool::Ironwood,
            15_000,
        ),
        (ShieldedPool::Ironwood, &tex, ShieldedPool::Ironwood, 25_000),
        (
            ShieldedPool::Orchard,
            &ironwood,
            ShieldedPool::Orchard,
            20_000,
        ),
        (
            ShieldedPool::Orchard,
            &transparent,
            ShieldedPool::Orchard,
            15_000,
        ),
        (ShieldedPool::Orchard, &tex, ShieldedPool::Orchard, 25_000),
        (
            ShieldedPool::Sapling,
            &ironwood,
            ShieldedPool::Ironwood,
            20_000,
        ),
        (
            ShieldedPool::Sapling,
            &transparent,
            ShieldedPool::Sapling,
            15_000,
        ),
        (ShieldedPool::Sapling, &tex, ShieldedPool::Sapling, 25_000),
    ] {
        let (net, mut client) =
            client_funded_before_nu8(&[(PoolType::Shielded(source), FUNDS)]).await;
        assert_eq!(
            confirmed_balance(&client, source).await,
            FUNDS,
            "{source:?} to {recipient}"
        );

        let sent = from_inputs::quick_send(&mut client, vec![(recipient, PAYMENT, None)]).await;
        assert!(sent.is_ok(), "{source:?} to {recipient}: {sent:?}");
        mine_and_sync(&net, &mut client).await;

        for pool in [
            ShieldedPool::Ironwood,
            ShieldedPool::Orchard,
            ShieldedPool::Sapling,
        ] {
            let expected = if pool == change {
                FUNDS - PAYMENT - fee
            } else {
                0
            };
            assert_eq!(
                confirmed_balance(&client, pool).await,
                expected,
                "{source:?} to {recipient}: {pool:?} balance"
            );
        }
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

fn fundings() -> [Vec<(PoolType, u64)>; 3] {
    [
        vec![(PoolType::IRONWOOD, FUNDS)],
        vec![(PoolType::SAPLING, FUNDS)],
        vec![(PoolType::IRONWOOD, FUNDS), (PoolType::SAPLING, FUNDS)],
    ]
}

fn is_refused<T>(outcome: &Result<T, ProposeSendError>) -> bool {
    matches!(outcome, Err(ProposeSendError::SaplingPoolClosed))
}

#[tokio::test]
async fn a_payment_to_sapling_is_refused_after_nu8_whatever_the_wallet_holds() {
    let sapling = synthetic_wallet::external_address(PoolType::SAPLING);
    let orchard = synthetic_wallet::external_address(PoolType::ORCHARD);
    for funds in fundings() {
        let (_net, mut client) = client_funded_before_nu8(&funds).await;
        for request in [
            vec![(&*sapling, PAYMENT, None)],
            vec![(&*orchard, PAYMENT, None), (&*sapling, PAYMENT, None)],
        ] {
            let proposed = from_inputs::propose(&mut client, request.clone()).await;
            assert!(is_refused(&proposed), "{funds:?}: {proposed:?}");

            let sent = from_inputs::quick_send(&mut client, request).await;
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
}

#[tokio::test]
async fn a_send_all_to_sapling_is_refused_after_nu8_whatever_the_wallet_holds() {
    let account = zip32::AccountId::ZERO;
    let address = synthetic_wallet::external_zcash_address(PoolType::SAPLING);
    for funds in fundings() {
        let (_net, mut client) = client_funded_before_nu8(&funds).await;

        let max = client.max_send_value(address.clone(), account).await;
        assert!(is_refused(&max), "{funds:?}: {max:?}");
        let preview = client
            .preview_send_all(address.clone(), None, account)
            .await;
        assert!(is_refused(&preview), "{funds:?}: {preview:?}");
        let proposed = client
            .propose_send_all(address.clone(), None, account)
            .await;
        assert!(is_refused(&proposed), "{funds:?}: {proposed:?}");
    }
}

#[tokio::test]
async fn ironwood_funds_pay_a_sapling_recipient_up_to_the_last_block_before_nu8() {
    let mut net = net_before_nu8(FIRST_HEIGHT).await;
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
