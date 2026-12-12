use zcash_keys::address::TransparentReceiver;
use zcash_protocol::consensus::BlockHeight;
use zcash_protocol::local_consensus::LocalNetwork;
use zcash_protocol::value::Zatoshis;
use zcash_transparent::address::TransparentAddress;

use crate::testutils::mock_activation_heights_with;
use crate::testutils::mock_indexer::{
    MockChain, MockNet, Rejection, post_quantum_funding_transaction,
};
use crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED;

#[tokio::test]
async fn sync_finds_a_payment_to_a_post_quantum_address_and_then_its_spend() {
    // chain with NU8 active from block 1, checking every rule on a submitted transaction
    let nu8_from_block_1 = mock_activation_heights_with(|era| LocalNetwork {
        nu8: Some(BlockHeight::from_u32(1)),
        ..era
    });
    let mut net = MockNet::launch_with(MockChain::with_activation_heights(nu8_from_block_1)).await;
    net.chain.write().await.mine_empty_blocks(10);
    let mut client = net.client(HOSPITAL_MUSEUM_SEED, None).await;

    // the wallet issues its post-quantum address, and a block pays it 1_000_000 zatoshis
    let (_address_id, address) = client
        .generate_post_quantum_address(zip32::AccountId::ZERO)
        .await
        .expect("a seeded wallet on an NU8 chain issues a post-quantum address");
    let receiver = *address
        .pq_p2sh()
        .expect("a post-quantum address holds a post-quantum receiver");
    {
        let mut chain = net.chain.write().await;
        let funding = post_quantum_funding_transaction(
            nu8_from_block_1,
            chain.next_height(),
            &receiver,
            1_000_000,
        );
        chain.mine_block(vec![funding]);
        chain.mine_empty_blocks(1);
    }

    // sync finds the payment
    client
        .sync_and_await()
        .await
        .expect("the mock indexer serves every request of a sync");
    let balance_after_receiving = client
        .account_balance(zip32::AccountId::ZERO)
        .await
        .expect("account zero exists in the wallet")
        .confirmed_transparent_balance;
    assert_eq!(
        balance_after_receiving,
        Some(Zatoshis::const_from_u64(1_000_000))
    );

    // a Bonsai-signed transaction spends the payment: 100_000 zatoshis to a legacy address, change to the receiver
    let target_height = net.chain.read().await.next_height();
    let spend = client
        .wallet()
        .read()
        .await
        .build_post_quantum_send_raw(
            zip32::AccountId::ZERO,
            &TransparentReceiver::Legacy(TransparentAddress::PublicKeyHash([2; 20])),
            Zatoshis::const_from_u64(100_000),
            target_height,
        )
        .expect("the synced wallet holds 1_000_000 zatoshis, enough for 100_000 and the fee");
    let admitted = net.chain.write().await.submit_transaction(spend);
    assert!(admitted.is_ok(), "{admitted:?}");
    {
        let mut chain = net.chain.write().await;
        chain.mine_mempool();
        chain.mine_empty_blocks(1);
    }

    // sync sees the payment spent and the change: 1_000_000 - 100_000 - fee of 265_000
    // (53 actions for the post-quantum input, at the 5_000 zatoshis the indexer reports as its standard fee)
    client
        .sync_and_await()
        .await
        .expect("the mock indexer serves every request of a sync");
    let balance_after_spending = client
        .account_balance(zip32::AccountId::ZERO)
        .await
        .expect("account zero exists in the wallet")
        .confirmed_transparent_balance;
    assert_eq!(
        balance_after_spending,
        Some(Zatoshis::const_from_u64(635_000))
    );
}

#[tokio::test]
async fn the_chain_refuses_a_post_quantum_spend_whose_signature_is_altered() {
    // chain with NU8 active from block 1, holding 1_000_000 zatoshis on the wallet's post-quantum receiver
    let nu8_from_block_1 = mock_activation_heights_with(|era| LocalNetwork {
        nu8: Some(BlockHeight::from_u32(1)),
        ..era
    });
    let mut net = MockNet::launch_with(MockChain::with_activation_heights(nu8_from_block_1)).await;
    net.chain.write().await.mine_empty_blocks(10);
    let mut client = net.client(HOSPITAL_MUSEUM_SEED, None).await;
    let (_address_id, address) = client
        .generate_post_quantum_address(zip32::AccountId::ZERO)
        .await
        .expect("a seeded wallet on an NU8 chain issues a post-quantum address");
    let receiver = *address
        .pq_p2sh()
        .expect("a post-quantum address holds a post-quantum receiver");
    {
        let mut chain = net.chain.write().await;
        let funding = post_quantum_funding_transaction(
            nu8_from_block_1,
            chain.next_height(),
            &receiver,
            1_000_000,
        );
        chain.mine_block(vec![funding]);
        chain.mine_empty_blocks(1);
    }
    client
        .sync_and_await()
        .await
        .expect("the mock indexer serves every request of a sync");

    // a valid spend, with the last byte of its signature flipped
    // (input script = 3-byte push prefix + 7_812-byte signature + revealed body)
    let target_height = net.chain.read().await.next_height();
    let mut altered = client
        .wallet()
        .read()
        .await
        .build_post_quantum_send_raw(
            zip32::AccountId::ZERO,
            &TransparentReceiver::Legacy(TransparentAddress::PublicKeyHash([2; 20])),
            Zatoshis::const_from_u64(100_000),
            target_height,
        )
        .expect("the synced wallet holds 1_000_000 zatoshis, enough for 100_000 and the fee");
    let signature_start = altered
        .windows(3)
        .position(|bytes| bytes == [0x4d, 0x84, 0x1e])
        .expect("the input script opens with the push of a 7_812-byte signature")
        + 3;
    altered[signature_start + 7_811] ^= 1;

    let refused = net.chain.write().await.submit_transaction(altered);
    assert!(
        matches!(refused, Err(Rejection::InvalidPostQuantumSpend(_))),
        "{refused:?}"
    );
}
