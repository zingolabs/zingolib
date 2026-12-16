mod discovery;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use pepper_sync::config::TransparentAddressDiscovery;
use pepper_sync::error::SyncError;
use pepper_sync::wallet::traits::SyncWallet as _;
use zcash_address::unified;
use zcash_keys::address::TransparentReceiver;
use zcash_keys::keys::transparent::{NonHardenedChildIndex, window};
use zcash_protocol::consensus::{BlockHeight, NetworkUpgrade};
use zcash_protocol::local_consensus::LocalNetwork;
use zcash_protocol::value::Zatoshis;
use zcash_transparent::address::TransparentAddress;
use zl_common::engine;
use zl_common::keys::transparent::{TransparentAddressId, TransparentScope};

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

fn payment_at(height: impl Into<BlockHeight>, receiver: &unified::PqP2shReceiver) -> Vec<u8> {
    post_quantum_funding_transaction(nu8_from_block_1(), height.into(), receiver, PAYMENT)
}

async fn pay(net: &MockNet, receiver: &unified::PqP2shReceiver, blocks_on_top: u32) {
    let mut chain = net.chain.write().await;
    let funding = payment_at(chain.next_height(), receiver);
    chain.mine_block(vec![funding]);
    chain.mine_empty_blocks(blocks_on_top);
}

async fn issue_and_pay(
    net: &MockNet,
    client: &mut LightClient,
    blocks_on_top: u32,
) -> unified::PqP2shReceiver {
    let receiver = issue_receiver(client).await;
    pay(net, &receiver, blocks_on_top).await;

    receiver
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
    let key_index_0 = issue_and_pay(&net, &mut issuer, BLOCKS_TO_SETTLE).await;
    let _settles_key_index_0 = synced_transparent_balance(&mut issuer).await;

    [key_index_0, issue_receiver(&mut issuer).await]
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
    client
        .sync()
        .await
        .expect("a client that is not syncing launches a session");
    super::wait_until_scanned_to(&client, initial_tip).await;

    let tip = {
        let mut chain = net.chain.write().await;
        chain.mine_empty_blocks(engine::VERIFY_BLOCK_RANGE_SIZE);
        let first_payment = payment_at(chain.next_height(), &key_index_0);
        chain.mine_block(vec![first_payment]);
        chain.mine_empty_blocks(BLOCKS_TO_SETTLE);
        let second_payment = payment_at(chain.next_height(), &key_index_1);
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
async fn a_wallet_restored_from_its_seed_finds_the_payments_to_two_post_quantum_receivers() {
    let mut net = nu8_net().await;
    let mut issuer = net.client(HOSPITAL_MUSEUM_SEED, None).await;
    // key index 1 is issued only after the payment to key index 0 settles
    let _receiver = issue_and_pay(&net, &mut issuer, BLOCKS_TO_SETTLE).await;
    assert_eq!(
        synced_transparent_balance(&mut issuer).await,
        Some(Zatoshis::const_from_u64(PAYMENT))
    );
    let _receiver = issue_and_pay(&net, &mut issuer, BLOCKS_TO_SETTLE).await;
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

    let _receiver = issue_and_pay(&net, &mut client, 1).await;

    assert_eq!(
        synced_transparent_balance(&mut client).await,
        Some(Zatoshis::const_from_u64(PAYMENT))
    );
}

#[tokio::test]
async fn a_post_quantum_payment_mined_between_sessions_is_found() {
    let mut net = nu8_net().await;
    let mut client = net.client(HOSPITAL_MUSEUM_SEED, None).await;
    let _first_session_sets_the_scan_floor = synced_transparent_balance(&mut client).await;

    issue_and_pay(&net, &mut client, 1).await;

    assert_eq!(
        synced_transparent_balance(&mut client).await,
        Some(Zatoshis::const_from_u64(PAYMENT))
    );
}

#[tokio::test]
async fn a_post_quantum_payment_mined_during_a_session_is_found() {
    let mut net = nu8_net().await;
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

#[tokio::test]
async fn watching_ahead_asks_the_server_about_no_more_addresses() {
    let mut net = nu8_net().await;
    let mut client = net.client(HOSPITAL_MUSEUM_SEED, None).await;

    let _first_session = synced_transparent_balance(&mut client).await;
    let first_session_requests = net.chain.read().await.taddr_request_log().len();
    let _second_session = synced_transparent_balance(&mut client).await;
    let all_requests = net.chain.read().await.taddr_request_log().len();

    assert_eq!(all_requests, 2 * first_session_requests);
}

async fn time_to_derive_one_key(client: &LightClient) -> Duration {
    let mut book = client
        .wallet()
        .read()
        .await
        .get_transparent_address_book()
        .expect("a wallet always holds its transparent address book")
        .clone();
    let key_index_0 = TransparentAddressId::new(
        zip32::AccountId::ZERO,
        TransparentScope::PQExternal,
        NonHardenedChildIndex::ZERO,
    );
    let started = Instant::now();
    let newly_watched = book
        .record_settled(key_index_0)
        .expect("a seeded wallet derives the receiver of key index 1");
    let elapsed = started.elapsed();
    assert_eq!(newly_watched.into_iter().count(), 1);

    elapsed
}

async fn longest_wait_for_the_wallet_during_a_sync(client: &mut LightClient) -> Duration {
    let wallet = client.wallet().clone();
    let sync_is_over = Arc::new(AtomicBool::new(false));
    let probe = std::thread::spawn({
        let sync_is_over = sync_is_over.clone();
        move || {
            let mut longest_wait = Duration::ZERO;
            while !sync_is_over.load(Ordering::Acquire) {
                let asked = Instant::now();
                drop(wallet.blocking_write());
                longest_wait = longest_wait.max(asked.elapsed());
                std::thread::sleep(PROBE_INTERVAL);
            }
            longest_wait
        }
    });
    let _balance = synced_transparent_balance(client).await;
    sync_is_over.store(true, Ordering::Release);

    probe
        .join()
        .expect("the probe runs on its own thread, where a blocking lock request cannot panic")
}

const PROBE_INTERVAL: Duration = Duration::from_millis(1);
const SESSIONS_PROBED: usize = 3;

async fn assert_the_best_of_the_sessions_is_shorter_than_one_key(
    longest_during_a_sync: impl AsyncFn(&mut LightClient) -> Duration,
) {
    let mut one_key = Duration::MAX;
    let mut longest = Duration::MAX;
    for _session in 0..SESSIONS_PROBED {
        let mut net = nu8_net().await;
        let mut client = net.client(HOSPITAL_MUSEUM_SEED, None).await;
        one_key = one_key.min(time_to_derive_one_key(&client).await);
        longest = longest.min(longest_during_a_sync(&mut client).await);
    }

    assert!(
        longest < one_key,
        "each sync made the probe wait for {longest:?} or longer, and one key takes {one_key:?}"
    );
}

#[tokio::test]
async fn a_sync_derives_no_post_quantum_key_under_the_wallet_lock() {
    assert_the_best_of_the_sessions_is_shorter_than_one_key(
        longest_wait_for_the_wallet_during_a_sync,
    )
    .await;
}

async fn longest_stall_of_the_runtime_during_a_sync(client: &mut LightClient) -> Duration {
    let sync_is_over = Arc::new(AtomicBool::new(false));
    let probe = tokio::spawn({
        let sync_is_over = sync_is_over.clone();
        async move {
            let mut longest_stall = Duration::ZERO;
            while !sync_is_over.load(Ordering::Acquire) {
                let asleep = Instant::now();
                tokio::time::sleep(PROBE_INTERVAL).await;
                longest_stall = longest_stall.max(asleep.elapsed());
            }
            longest_stall
        }
    });
    let _balance = synced_transparent_balance(client).await;
    sync_is_over.store(true, Ordering::Release);

    probe
        .await
        .expect("the probe makes no fallible call, and its task is never aborted")
}

#[tokio::test(flavor = "current_thread")]
async fn a_sync_derives_no_post_quantum_key_on_the_async_runtime() {
    assert_the_best_of_the_sessions_is_shorter_than_one_key(
        longest_stall_of_the_runtime_during_a_sync,
    )
    .await;
}

const SPEND: u64 = 100_000;
const SPEND_FEE: u64 = 55_000;
const DELAYED_BLOCK_RANGE_REPLY: Duration = Duration::from_secs(1);
const REQUEST_ALLOWANCE: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(20);
const REPLACED_BLOCKS: u32 = 3;
const HELD_TRANSACTION_REPLY: Duration = Duration::from_secs(20);
const WALLET_READ_ALLOWANCE: Duration = Duration::from_secs(2);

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
