mod discovery;

use std::time::Duration;

use pepper_sync::config::TransparentAddressDiscovery;
use pepper_sync::error::SyncError;
use pepper_sync::sync::PqScanUnserved;
use zcash_address::unified;
use zcash_keys::address::TransparentReceiver;
use zcash_keys::keys::transparent::window;
use zcash_protocol::consensus::{BlockHeight, NetworkUpgrade};
use zcash_protocol::local_consensus::LocalNetwork;
use zcash_protocol::value::Zatoshis;
use zcash_transparent::address::TransparentAddress;
use zl_common::engine;

use crate::lightclient::LightClient;
use crate::lightclient::error::{LightClientError, PostQuantumAddressError};
use crate::testutils::default_test_wallet_settings;
use crate::testutils::mock_indexer::{
    Fault, MockChain, MockNet, Rejection, Rpc, post_quantum_funding_transaction,
};
use crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED;

#[tokio::test]
async fn sync_finds_a_post_quantum_payment_and_its_spend_once_the_chain_admits_a_valid_signature() {
    // chain with NU8 active from block 1, checking every rule on a submitted transaction
    let nu8_from_block_1 = LocalNetwork::new(&[(NetworkUpgrade::Nu8, BlockHeight::from_u32(1))])
        .expect("one activation step is in order");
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

    // the chain refuses the spend with the last byte of its signature flipped
    // (input script = 3-byte push prefix + 7_812-byte signature + revealed body)
    let signature_start = spend
        .windows(3)
        .position(|bytes| bytes == [0x4d, 0x84, 0x1e])
        .expect("the input script opens with the push of a 7_812-byte signature")
        + 3;
    let mut altered = spend.clone();
    altered[signature_start + 7_811] ^= 1;
    let refused = net.chain.write().await.submit_transaction(altered);
    assert!(
        matches!(refused, Err(Rejection::InvalidPostQuantumSpend(_))),
        "{refused:?}"
    );

    // the chain admits the spend as signed, and mines it
    let admitted = net.chain.write().await.submit_transaction(spend);
    assert!(admitted.is_ok(), "{admitted:?}");
    {
        let mut chain = net.chain.write().await;
        chain.mine_mempool();
        chain.mine_empty_blocks(1);
    }

    // sync sees the payment spent and the change: 1_000_000 - 100_000 - fee of 55_000
    // (11 ZIP 317 Revision 3 actions for the post-quantum input, at the 5_000 zatoshis the indexer reports as its standard fee)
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
        Some(Zatoshis::const_from_u64(845_000))
    );
}

const PAYMENT: u64 = 1_000_000;
// blocks mined on top of a payment's block to give it `SETTLEMENT_DEPTH` confirmations
const BLOCKS_TO_SETTLE: u32 = window::SETTLEMENT_DEPTH - 1;

fn nu8_from_block_1() -> LocalNetwork {
    LocalNetwork::new(&[(NetworkUpgrade::Nu8, BlockHeight::from_u32(1))])
        .expect("one activation step is in order")
}

async fn nu8_net() -> MockNet {
    let net = MockNet::launch_with(MockChain::with_activation_heights(nu8_from_block_1())).await;
    net.chain.write().await.mine_empty_blocks(10);
    net
}

async fn issue_receiver(client: &mut LightClient) -> unified::PqP2shReceiver {
    let (_address_id, address) = client
        .generate_post_quantum_address(zip32::AccountId::ZERO)
        .await
        .expect("a seeded wallet on an NU8 chain issues a post-quantum address inside its window");
    *address
        .pq_p2sh()
        .expect("a post-quantum address holds a post-quantum receiver")
}

fn payment_at(height: u32, receiver: &unified::PqP2shReceiver) -> Vec<u8> {
    post_quantum_funding_transaction(
        nu8_from_block_1(),
        BlockHeight::from_u32(height),
        receiver,
        PAYMENT,
    )
}

async fn pay(net: &MockNet, receiver: &unified::PqP2shReceiver, blocks_on_top: u32) {
    let mut chain = net.chain.write().await;
    let funding = payment_at(chain.tip() + 1, receiver);
    chain.mine_block(vec![funding]);
    chain.mine_empty_blocks(blocks_on_top);
}

async fn issue_and_pay(net: &MockNet, client: &mut LightClient, blocks_on_top: u32) {
    let receiver = issue_receiver(client).await;
    pay(net, &receiver, blocks_on_top).await;
}

async fn transparent_balance(client: &LightClient) -> Option<Zatoshis> {
    client
        .account_balance(zip32::AccountId::ZERO)
        .await
        .expect("account zero exists in the wallet")
        .confirmed_transparent_balance
}

async fn synced_transparent_balance(client: &mut LightClient) -> Option<Zatoshis> {
    client
        .sync_and_await()
        .await
        .expect("the mock indexer serves every request of a sync");
    transparent_balance(client).await
}

async fn stop_session(client: &mut LightClient) {
    client
        .stop_sync()
        .expect("the session launched by the test is running");
    client
        .await_sync()
        .await
        .expect("a stopped session returns its result");
}

async fn receivers_of_key_indexes_0_and_1() -> [unified::PqP2shReceiver; 2] {
    let mut net = nu8_net().await;
    let mut issuer = net.client(HOSPITAL_MUSEUM_SEED, None).await;
    let key_index_0 = issue_receiver(&mut issuer).await;
    pay(&net, &key_index_0, BLOCKS_TO_SETTLE).await;
    let _settles_key_index_0 = synced_transparent_balance(&mut issuer).await;
    let key_index_1 = issue_receiver(&mut issuer).await;

    [key_index_0, key_index_1]
}

#[tokio::test]
async fn a_wallet_restored_from_its_seed_finds_the_payments_to_two_post_quantum_receivers() {
    let mut net = nu8_net().await;
    let mut issuer = net.client(HOSPITAL_MUSEUM_SEED, None).await;
    // key index 1 is issued only after the payment to key index 0 settles
    issue_and_pay(&net, &mut issuer, BLOCKS_TO_SETTLE).await;
    assert_eq!(
        synced_transparent_balance(&mut issuer).await,
        Some(Zatoshis::const_from_u64(PAYMENT))
    );
    issue_and_pay(&net, &mut issuer, BLOCKS_TO_SETTLE).await;
    assert_eq!(
        synced_transparent_balance(&mut issuer).await,
        Some(Zatoshis::const_from_u64(2 * PAYMENT))
    );

    let mut restored = net.client(HOSPITAL_MUSEUM_SEED, None).await;
    let _after_first_session = synced_transparent_balance(&mut restored).await;

    assert_eq!(
        synced_transparent_balance(&mut restored).await,
        Some(Zatoshis::const_from_u64(2 * PAYMENT))
    );
}

#[tokio::test]
async fn sync_finds_a_post_quantum_payment_with_every_bip_44_discovery_scope_disabled() {
    let mut net = nu8_net().await;
    let mut settings = default_test_wallet_settings();
    settings.sync_config.transparent_address_discovery = TransparentAddressDiscovery::disabled();
    let mut client = net.client(HOSPITAL_MUSEUM_SEED, Some(settings)).await;

    issue_and_pay(&net, &mut client, 1).await;

    assert_eq!(
        synced_transparent_balance(&mut client).await,
        Some(Zatoshis::const_from_u64(PAYMENT))
    );
}

#[tokio::test]
async fn a_post_quantum_payment_mined_between_sessions_is_found_without_address_lookups() {
    let mut net = nu8_net().await;
    net.chain.write().await.pq_transparent_support = false;
    let mut client = net.client(HOSPITAL_MUSEUM_SEED, None).await;
    let _first_session_sets_the_scan_floor = synced_transparent_balance(&mut client).await;

    issue_and_pay(&net, &mut client, 1).await;

    assert_eq!(
        synced_transparent_balance(&mut client).await,
        Some(Zatoshis::const_from_u64(PAYMENT))
    );
}

#[tokio::test]
async fn payments_to_two_post_quantum_receivers_mined_during_one_session_are_both_found() {
    let [key_index_0, key_index_1] = receivers_of_key_indexes_0_and_1().await;
    let mut net = nu8_net().await;
    let mut client = net
        .client(
            HOSPITAL_MUSEUM_SEED,
            Some(super::continuous_sync_wallet_settings()),
        )
        .await;
    let initial_tip = net.chain.read().await.tip();
    let first_payment_height = initial_tip + engine::VERIFY_BLOCK_RANGE_SIZE + 1;
    let second_payment_height = first_payment_height + BLOCKS_TO_SETTLE + 1;
    let first_payment = payment_at(first_payment_height, &key_index_0);
    let second_payment = payment_at(second_payment_height, &key_index_1);
    client
        .sync()
        .await
        .expect("a client that is not syncing launches a session");
    super::wait_until_scanned_to(&client, initial_tip).await;

    let tip = {
        let mut chain = net.chain.write().await;
        chain.mine_empty_blocks(engine::VERIFY_BLOCK_RANGE_SIZE);
        chain.mine_block(vec![first_payment]);
        chain.mine_empty_blocks(BLOCKS_TO_SETTLE);
        chain.mine_block(vec![second_payment]);
        chain.mine_empty_blocks(1);
        chain.tip()
    };
    super::wait_until_scanned_to(&client, tip).await;
    let balance = transparent_balance(&client).await;
    stop_session(&mut client).await;

    assert_eq!(balance, Some(Zatoshis::const_from_u64(2 * PAYMENT)));
}

#[tokio::test]
async fn a_post_quantum_payment_mined_during_a_session_is_found_without_address_lookups() {
    let mut net = nu8_net().await;
    net.chain.write().await.pq_transparent_support = false;
    let mut client = net
        .client(
            HOSPITAL_MUSEUM_SEED,
            Some(super::continuous_sync_wallet_settings()),
        )
        .await;
    let receiver = issue_receiver(&mut client).await;
    let initial_tip = net.chain.read().await.tip();
    let payment = payment_at(initial_tip + 1, &receiver);
    client
        .sync()
        .await
        .expect("a client that is not syncing launches a session");
    super::wait_until_scanned_to(&client, initial_tip).await;

    let tip = {
        let mut chain = net.chain.write().await;
        chain.mine_block(vec![payment]);
        chain.mine_empty_blocks(1);
        chain.tip()
    };
    super::wait_until_scanned_to(&client, tip).await;
    let balance = transparent_balance(&client).await;
    stop_session(&mut client).await;

    assert_eq!(balance, Some(Zatoshis::const_from_u64(PAYMENT)));
}

#[tokio::test]
async fn a_post_quantum_address_is_issued_after_a_failed_wallet_write() {
    let mut net = nu8_net().await;
    let mut client = net.client(HOSPITAL_MUSEUM_SEED, None).await;
    let wallet_path = client.wallet_path();
    let wallet_dir = wallet_path
        .parent()
        .expect("the mock net puts the wallet file inside a directory");

    std::fs::remove_dir_all(wallet_dir).expect("the test owns the wallet directory");
    let refused = client
        .generate_post_quantum_address(zip32::AccountId::ZERO)
        .await;
    assert!(
        matches!(refused, Err(PostQuantumAddressError::Save(_))),
        "{refused:?}"
    );

    std::fs::create_dir_all(wallet_dir).expect("the parent of the wallet directory still exists");
    let retried = client
        .generate_post_quantum_address(zip32::AccountId::ZERO)
        .await;
    assert!(retried.is_ok(), "{retried:?}");
}

const SPEND: u64 = 100_000;
const SPEND_FEE: u64 = 55_000;
const HELD_BLOCK_RANGE_REPLY: Duration = Duration::from_secs(20);
const DELAYED_BLOCK_RANGE_REPLY: Duration = Duration::from_secs(1);
const STOP_ALLOWANCE: Duration = Duration::from_secs(5);
const REQUEST_ALLOWANCE: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(20);
const REPLACED_BLOCKS: u32 = 3;
const HELD_TRANSACTION_REPLY: Duration = Duration::from_secs(20);
const WALLET_READ_ALLOWANCE: Duration = Duration::from_secs(2);
const BIRTHDAY: u32 = 8;

async fn wait_until_the_request_arrives(net: &MockNet, rpc: Rpc) {
    tokio::time::timeout(REQUEST_ALLOWANCE, async {
        while net.chain.read().await.faults.pending(rpc) != 0 {
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    })
    .await
    .expect("the session sends the request that the test delays");
}

async fn wait_until_the_block_range_request_arrives(net: &MockNet) {
    wait_until_the_request_arrives(net, Rpc::BlockRange).await;
}

async fn replace_the_top_blocks_with_a_payment(net: &MockNet, receiver: &unified::PqP2shReceiver) {
    let mut chain = net.chain.write().await;
    let tip = chain.tip();
    let _no_transaction_is_discarded = chain.reorg_to(tip - REPLACED_BLOCKS);
    let funding = payment_at(chain.tip() + 1, receiver);
    chain.mine_block(vec![funding]);
    chain.mine_empty_blocks(REPLACED_BLOCKS - 1);
    assert_eq!(chain.tip(), tip);
}

async fn start_a_session_whose_read_blocks_are_replaced(
    net: &MockNet,
    client: &mut LightClient,
    receiver: &unified::PqP2shReceiver,
) {
    {
        let mut chain = net.chain.write().await;
        chain.mine_empty_blocks(REPLACED_BLOCKS + 1);
        // first block range request of the session = the post-quantum scan, answered at once
        // second = a scan task, answered after the chain is replaced
        chain
            .faults
            .inject(Rpc::BlockRange, Fault::Delay(Duration::ZERO));
        chain
            .faults
            .inject(Rpc::BlockRange, Fault::Delay(DELAYED_BLOCK_RANGE_REPLY));
    }
    client
        .sync()
        .await
        .expect("a client that is not syncing launches a session");
    wait_until_the_block_range_request_arrives(net).await;
    replace_the_top_blocks_with_a_payment(net, receiver).await;
}

async fn run_a_session_whose_read_blocks_are_replaced(
    net: &MockNet,
    client: &mut LightClient,
    receiver: &unified::PqP2shReceiver,
) {
    start_a_session_whose_read_blocks_are_replaced(net, client, receiver).await;
    client
        .await_sync()
        .await
        .expect("the replacement blocks extend the last block the wallet holds");
}

// finding 1: crates/pepper-sync/src/sync.rs:541
#[tokio::test]
async fn a_session_stops_while_its_post_quantum_scan_waits_for_the_server() {
    let mut net = nu8_net().await;
    let mut client = net.client(HOSPITAL_MUSEUM_SEED, None).await;
    net.chain
        .write()
        .await
        .faults
        .inject(Rpc::BlockRange, Fault::Delay(HELD_BLOCK_RANGE_REPLY));
    client
        .sync()
        .await
        .expect("a client that is not syncing launches a session");
    wait_until_the_block_range_request_arrives(&net).await;

    client
        .stop_sync()
        .expect("the session launched by the test is running");
    let stopped = tokio::time::timeout(STOP_ALLOWANCE, client.await_sync()).await;

    assert!(stopped.is_ok(), "{stopped:?}");
}

// finding 2: crates/pepper-sync/src/sync.rs:1625
#[tokio::test]
async fn a_post_quantum_payment_in_a_block_that_replaces_a_scanned_block_is_found() {
    let mut net = nu8_net().await;
    let mut client = net.client(HOSPITAL_MUSEUM_SEED, None).await;
    let receiver = issue_receiver(&mut client).await;
    let _first_session_scans_to_the_tip = synced_transparent_balance(&mut client).await;

    {
        let mut chain = net.chain.write().await;
        let scanned_tip = chain.tip();
        let _no_transaction_is_discarded = chain.reorg_to(scanned_tip - REPLACED_BLOCKS);
        chain.mine_empty_blocks(1);
        let funding = payment_at(chain.tip() + 1, &receiver);
        chain.mine_block(vec![funding]);
        chain.mine_empty_blocks(REPLACED_BLOCKS - 1);
    }
    let _session_that_finds_the_reorg = synced_transparent_balance(&mut client).await;
    net.chain.write().await.mine_empty_blocks(1);

    assert_eq!(
        synced_transparent_balance(&mut client).await,
        Some(Zatoshis::const_from_u64(PAYMENT))
    );
}

// finding 3: crates/pepper-sync/src/sync.rs:466
#[tokio::test]
async fn a_post_quantum_payment_in_a_block_that_replaces_the_tip_between_sessions_is_found() {
    let mut net = nu8_net().await;
    let mut client = net.client(HOSPITAL_MUSEUM_SEED, None).await;
    let receiver = issue_receiver(&mut client).await;
    let _first_session_scans_to_the_tip = synced_transparent_balance(&mut client).await;

    {
        let mut chain = net.chain.write().await;
        let scanned_tip = chain.tip();
        let _no_transaction_is_discarded = chain.reorg_to(scanned_tip - 1);
        let funding = payment_at(scanned_tip, &receiver);
        chain.mine_block(vec![funding]);
    }

    assert_eq!(
        synced_transparent_balance(&mut client).await,
        Some(Zatoshis::const_from_u64(PAYMENT))
    );
}

// finding 4: crates/pepper-sync/src/sync/pq_scan.rs:278
#[tokio::test]
async fn a_post_quantum_payment_in_a_block_that_replaces_a_block_the_scan_has_read_is_found() {
    let mut net = nu8_net().await;
    let mut client = net.client(HOSPITAL_MUSEUM_SEED, None).await;
    let receiver = issue_receiver(&mut client).await;
    let _first_session_scans_to_the_tip = synced_transparent_balance(&mut client).await;
    run_a_session_whose_read_blocks_are_replaced(&net, &mut client, &receiver).await;
    net.chain.write().await.mine_empty_blocks(1);

    assert_eq!(
        synced_transparent_balance(&mut client).await,
        Some(Zatoshis::const_from_u64(PAYMENT))
    );
}

// finding 5: crates/pepper-sync/src/sync/pq_scan.rs:156
#[tokio::test]
async fn a_spend_of_a_post_quantum_output_mined_during_a_session_is_found() {
    let mut net = nu8_net().await;
    let mut client = net
        .client(
            HOSPITAL_MUSEUM_SEED,
            Some(super::continuous_sync_wallet_settings()),
        )
        .await;
    issue_and_pay(&net, &mut client, 1).await;
    let paid_tip = net.chain.read().await.tip();
    client
        .sync()
        .await
        .expect("a client that is not syncing launches a session");
    super::wait_until_scanned_to(&client, paid_tip).await;

    let spend = client
        .wallet()
        .read()
        .await
        .build_post_quantum_send_raw(
            zip32::AccountId::ZERO,
            &TransparentReceiver::Legacy(TransparentAddress::PublicKeyHash([2; 20])),
            Zatoshis::const_from_u64(SPEND),
            BlockHeight::from_u32(paid_tip + 1),
        )
        .expect("the scanned wallet holds PAYMENT zatoshis, enough for SPEND and the fee");
    let tip = {
        let mut chain = net.chain.write().await;
        let admitted = chain.submit_transaction(spend);
        assert!(admitted.is_ok(), "{admitted:?}");
        chain.mine_mempool();
        chain.mine_empty_blocks(1);
        chain.tip()
    };
    super::wait_until_scanned_to(&client, tip).await;
    let balance = transparent_balance(&client).await;
    stop_session(&mut client).await;

    assert_eq!(
        balance,
        Some(Zatoshis::const_from_u64(PAYMENT - SPEND - SPEND_FEE))
    );
}

// finding 6: crates/pepper-sync/src/sync/pq_scan.rs:254
#[tokio::test]
async fn a_sync_with_a_server_without_compact_post_quantum_data_reports_the_blocks_left_unread() {
    let mut net = nu8_net().await;
    net.chain.write().await.pq_compact_support = false;
    let mut client = net
        .client_with_birthday(HOSPITAL_MUSEUM_SEED, BIRTHDAY, None)
        .await;
    let tip = net.chain.read().await.tip();

    let synced = client
        .sync_and_await()
        .await
        .expect("the rest of the sync proceeds");

    assert_eq!(
        synced.pq_scan_unserved,
        Some(PqScanUnserved {
            first: BlockHeight::from_u32(BIRTHDAY),
            last: BlockHeight::from_u32(tip),
        })
    );
    assert_eq!(u32::from(synced.sync_end_height), tip);
}

#[tokio::test]
async fn a_payment_and_its_spend_left_unread_are_found_once_the_server_serves_them() {
    let mut net = nu8_net().await;
    let mut payer = net.client(HOSPITAL_MUSEUM_SEED, None).await;
    let mut client = net.client(HOSPITAL_MUSEUM_SEED, None).await;
    issue_and_pay(&net, &mut payer, 1).await;
    assert_eq!(
        synced_transparent_balance(&mut payer).await,
        Some(Zatoshis::const_from_u64(PAYMENT))
    );
    net.chain.write().await.pq_compact_support = false;
    assert_eq!(
        synced_transparent_balance(&mut client).await,
        Some(Zatoshis::const_from_u64(0))
    );
    net.chain.write().await.pq_compact_support = true;
    assert_eq!(
        synced_transparent_balance(&mut client).await,
        Some(Zatoshis::const_from_u64(PAYMENT))
    );

    let spend_height = net.chain.read().await.next_height();
    let spend = payer
        .wallet()
        .read()
        .await
        .build_post_quantum_send_raw(
            zip32::AccountId::ZERO,
            &TransparentReceiver::Legacy(TransparentAddress::PublicKeyHash([2; 20])),
            Zatoshis::const_from_u64(SPEND),
            spend_height,
        )
        .expect("the scanned wallet holds PAYMENT zatoshis, enough for SPEND and the fee");
    {
        let mut chain = net.chain.write().await;
        chain.mine_block(vec![spend]);
        chain.mine_empty_blocks(1);
        chain.pq_compact_support = false;
    }
    assert_eq!(
        synced_transparent_balance(&mut client).await,
        Some(Zatoshis::const_from_u64(PAYMENT))
    );
    net.chain.write().await.pq_compact_support = true;

    assert_eq!(
        synced_transparent_balance(&mut client).await,
        Some(Zatoshis::const_from_u64(PAYMENT - SPEND - SPEND_FEE))
    );
}

// finding 7: crates/pepper-sync/src/sync/pq_scan.rs:213
#[tokio::test]
async fn a_synced_wallet_that_issued_no_post_quantum_address_has_its_scan_floor_at_the_tip() {
    let mut net = nu8_net().await;
    let mut client = net.client(HOSPITAL_MUSEUM_SEED, None).await;
    let _session_scans_to_the_tip = synced_transparent_balance(&mut client).await;
    let tip = net.chain.read().await.tip();

    let floor = engine::SyncStateOps::pq_scan_floor(&client.wallet().read().await.sync_state);

    assert_eq!(floor, Some(BlockHeight::from_u32(tip)));
}

// second review: crates/pepper-sync/src/sync/pq_scan.rs:474
#[tokio::test]
async fn a_spend_in_a_block_that_replaces_a_scanned_block_is_found() {
    let mut net = nu8_net().await;
    let mut client = net.client(HOSPITAL_MUSEUM_SEED, None).await;
    issue_and_pay(&net, &mut client, REPLACED_BLOCKS + 1).await;
    assert_eq!(
        synced_transparent_balance(&mut client).await,
        Some(Zatoshis::const_from_u64(PAYMENT))
    );

    let scanned_tip = net.chain.read().await.tip();
    let spend_height = scanned_tip - REPLACED_BLOCKS + 2;
    let spend = client
        .wallet()
        .read()
        .await
        .build_post_quantum_send_raw(
            zip32::AccountId::ZERO,
            &TransparentReceiver::Legacy(TransparentAddress::PublicKeyHash([2; 20])),
            Zatoshis::const_from_u64(SPEND),
            BlockHeight::from_u32(spend_height),
        )
        .expect("the scanned wallet holds PAYMENT zatoshis, enough for SPEND and the fee");
    {
        let mut chain = net.chain.write().await;
        let _no_transaction_is_discarded = chain.reorg_to(scanned_tip - REPLACED_BLOCKS);
        chain.mine_empty_blocks(1);
        let admitted = chain.submit_transaction(spend);
        assert!(admitted.is_ok(), "{admitted:?}");
        chain.mine_mempool();
        chain.mine_empty_blocks(REPLACED_BLOCKS - 1);
    }
    let _session_that_finds_the_reorg = synced_transparent_balance(&mut client).await;
    net.chain.write().await.mine_empty_blocks(1);

    assert_eq!(
        synced_transparent_balance(&mut client).await,
        Some(Zatoshis::const_from_u64(PAYMENT - SPEND - SPEND_FEE))
    );
}

// second review: crates/pepper-sync/src/sync/pq_scan.rs:403
#[tokio::test]
async fn a_payment_in_a_block_that_replaces_a_read_block_is_found_in_a_continuous_session() {
    let mut net = nu8_net().await;
    let mut client = net
        .client(
            HOSPITAL_MUSEUM_SEED,
            Some(super::continuous_sync_wallet_settings()),
        )
        .await;
    let receiver = issue_receiver(&mut client).await;
    let initial_tip = net.chain.read().await.tip();
    client
        .sync()
        .await
        .expect("a client that is not syncing launches a session");
    super::wait_until_scanned_to(&client, initial_tip).await;

    let tip = {
        let mut chain = net.chain.write().await;
        chain.mine_empty_blocks(REPLACED_BLOCKS + 1);
        chain
            .faults
            .inject(Rpc::BlockRange, Fault::Delay(Duration::ZERO));
        chain
            .faults
            .inject(Rpc::BlockRange, Fault::Delay(DELAYED_BLOCK_RANGE_REPLY));
        chain.tip()
    };
    wait_until_the_block_range_request_arrives(&net).await;
    replace_the_top_blocks_with_a_payment(&net, &receiver).await;
    super::wait_until_scanned_to(&client, tip).await;
    net.chain.write().await.mine_empty_blocks(1);
    super::wait_until_scanned_to(&client, tip + 1).await;
    let balance = transparent_balance(&client).await;
    stop_session(&mut client).await;

    assert_eq!(balance, Some(Zatoshis::const_from_u64(PAYMENT)));
}

// second review: crates/pepper-sync/src/sync/pq_scan.rs:386
#[tokio::test]
async fn the_wallet_is_readable_while_the_post_quantum_scan_waits_for_a_transaction() {
    let mut net = nu8_net().await;
    let mut client = net.client(HOSPITAL_MUSEUM_SEED, None).await;
    let receiver = issue_receiver(&mut client).await;
    let _first_session_scans_to_the_tip = synced_transparent_balance(&mut client).await;
    net.chain
        .write()
        .await
        .faults
        .inject(Rpc::Transaction, Fault::Delay(HELD_TRANSACTION_REPLY));
    start_a_session_whose_read_blocks_are_replaced(&net, &mut client, &receiver).await;
    wait_until_the_request_arrives(&net, Rpc::Transaction).await;

    let wallet_was_readable = {
        let wallet = client.wallet();
        tokio::time::timeout(WALLET_READ_ALLOWANCE, wallet.read())
            .await
            .is_ok()
    };
    stop_session(&mut client).await;

    assert!(wallet_was_readable);
}

// second review: crates/pepper-sync/src/sync.rs:540
#[tokio::test]
async fn a_session_finds_a_payment_in_a_block_that_replaces_a_block_its_scan_has_read() {
    let mut net = nu8_net().await;
    let mut client = net.client(HOSPITAL_MUSEUM_SEED, None).await;
    let receiver = issue_receiver(&mut client).await;
    let _first_session_scans_to_the_tip = synced_transparent_balance(&mut client).await;

    run_a_session_whose_read_blocks_are_replaced(&net, &mut client, &receiver).await;

    assert_eq!(
        transparent_balance(&client).await,
        Some(Zatoshis::const_from_u64(PAYMENT))
    );
}
