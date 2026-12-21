use pepper_sync::config::TransparentAddressDiscovery;
use pepper_sync::sync::MAX_REORG_ALLOWANCE;
use zcash_address::unified;
use zcash_keys::address::TransparentReceiver;
use zcash_protocol::consensus::{BlockHeight, NetworkUpgrade};
use zcash_protocol::local_consensus::LocalNetwork;
use zcash_protocol::value::Zatoshis;
use zcash_transparent::address::TransparentAddress;
use zl_common::engine;
use zl_common::keys::transparent::TransparentScope;

use crate::config::ChainType;
use crate::lightclient::LightClient;
use crate::testutils::default_test_wallet_settings;
use crate::testutils::mock_indexer::{
    MockChain, MockNet, Rejection, post_quantum_funding_transaction,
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

    // the wallet gives its post-quantum address, and a block pays it 1_000_000 zatoshis
    let (_address_id, address) = client
        .wallet()
        .read()
        .await
        .post_quantum_address(zip32::AccountId::ZERO)
        .expect("a seeded wallet on a regtest chain holds a post-quantum address");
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

fn nu8_from_block_1() -> LocalNetwork {
    LocalNetwork::new(&[(NetworkUpgrade::Nu8, BlockHeight::from_u32(1))])
        .expect("one activation step is in order")
}

async fn nu8_net() -> MockNet {
    let net = MockNet::launch_with(MockChain::with_activation_heights(nu8_from_block_1())).await;
    net.chain.write().await.mine_empty_blocks(10);
    net
}

async fn post_quantum_receiver(client: &LightClient) -> unified::PqP2shReceiver {
    let (_address_id, address) = client
        .wallet()
        .read()
        .await
        .post_quantum_address(zip32::AccountId::ZERO)
        .expect("a seeded wallet on a regtest chain holds a post-quantum address");
    *address
        .pq_p2sh()
        .expect("a post-quantum address holds a post-quantum receiver")
}

fn payment_at(height: BlockHeight, receiver: &unified::PqP2shReceiver) -> Vec<u8> {
    post_quantum_funding_transaction(nu8_from_block_1(), height, receiver, PAYMENT)
}

async fn mine_a_payment(net: &MockNet, receiver: &unified::PqP2shReceiver) {
    let mut chain = net.chain.write().await;
    let funding = payment_at(chain.next_height(), receiver);
    chain.mine_block(vec![funding]);
    chain.mine_empty_blocks(1);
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

#[tokio::test]
async fn two_payments_to_the_post_quantum_address_mined_during_one_session_are_both_found() {
    let mut net = nu8_net().await;
    let mut client = net
        .client(
            HOSPITAL_MUSEUM_SEED,
            Some(super::continuous_sync_wallet_settings()),
        )
        .await;
    let receiver = post_quantum_receiver(&client).await;
    let initial_tip = net.chain.read().await.tip();
    client
        .sync()
        .await
        .expect("a client that is not syncing launches a session");
    super::wait_until_scanned_to(&client, initial_tip).await;

    let tip = {
        let mut chain = net.chain.write().await;
        chain.mine_empty_blocks(engine::VERIFY_BLOCK_RANGE_SIZE);
        let first_payment = payment_at(chain.next_height(), &receiver);
        chain.mine_block(vec![first_payment]);
        let second_payment = payment_at(chain.next_height(), &receiver);
        chain.mine_block(vec![second_payment]);
        chain.mine_empty_blocks(1);
        chain.tip()
    };
    super::wait_until_scanned_to(&client, tip).await;
    let balance = transparent_balance(&client).await;
    client
        .stop_sync()
        .expect("the session launched by the test is running");
    client
        .await_sync()
        .await
        .expect("a stopped session returns its result");

    assert_eq!(balance, Some(Zatoshis::const_from_u64(2_000_000)));
}

#[tokio::test]
async fn a_wallet_restored_from_its_seed_has_the_same_address_and_finds_both_payments_to_it() {
    let mut net = nu8_net().await;
    let mut payee = net.client(HOSPITAL_MUSEUM_SEED, None).await;
    let receiver = post_quantum_receiver(&payee).await;
    mine_a_payment(&net, &receiver).await;
    mine_a_payment(&net, &receiver).await;
    assert_eq!(
        synced_transparent_balance(&mut payee).await,
        Some(Zatoshis::const_from_u64(2_000_000))
    );
    assert_eq!(post_quantum_receiver(&payee).await, receiver);

    let mut restored = net.client(HOSPITAL_MUSEUM_SEED, None).await;

    assert_eq!(post_quantum_receiver(&restored).await, receiver);
    assert_eq!(
        synced_transparent_balance(&mut restored).await,
        Some(Zatoshis::const_from_u64(2_000_000))
    );
}

#[tokio::test]
async fn sync_finds_a_post_quantum_payment_with_every_bip_44_discovery_scope_disabled() {
    let mut net = nu8_net().await;
    let mut settings = default_test_wallet_settings();
    settings.sync_config.transparent_address_discovery = TransparentAddressDiscovery::disabled();
    let mut client = net.client(HOSPITAL_MUSEUM_SEED, Some(settings)).await;
    let receiver = post_quantum_receiver(&client).await;

    mine_a_payment(&net, &receiver).await;

    assert_eq!(
        synced_transparent_balance(&mut client).await,
        Some(Zatoshis::const_from_u64(1_000_000))
    );
}

async fn unconfirmed_balance_after_a_payment_enters_the_mempool(
    net: &MockNet,
    client: &mut LightClient,
) -> Option<Zatoshis> {
    let receiver = post_quantum_receiver(client).await;
    {
        let mut chain = net.chain.write().await;
        let payment = payment_at(chain.next_height(), &receiver);
        chain.enter_mempool(payment);
    }
    let _confirmed_balance = synced_transparent_balance(client).await;

    client
        .account_balance(zip32::AccountId::ZERO)
        .await
        .expect("account zero exists in the wallet")
        .unconfirmed_transparent_balance
}

#[tokio::test]
async fn the_first_post_quantum_payment_is_seen_before_it_is_mined() {
    let mut net = nu8_net().await;
    let mut client = net.client(HOSPITAL_MUSEUM_SEED, None).await;

    assert_eq!(
        unconfirmed_balance_after_a_payment_enters_the_mempool(&net, &mut client).await,
        Some(Zatoshis::const_from_u64(PAYMENT))
    );
}

#[tokio::test]
async fn a_later_post_quantum_payment_is_seen_before_it_is_mined() {
    let mut net = nu8_net().await;
    let mut client = net.client(HOSPITAL_MUSEUM_SEED, None).await;
    let receiver = post_quantum_receiver(&client).await;
    mine_a_payment(&net, &receiver).await;
    assert_eq!(
        synced_transparent_balance(&mut client).await,
        Some(Zatoshis::const_from_u64(PAYMENT))
    );

    assert_eq!(
        unconfirmed_balance_after_a_payment_enters_the_mempool(&net, &mut client).await,
        Some(Zatoshis::const_from_u64(PAYMENT))
    );
}

#[tokio::test]
async fn a_wallet_with_address_discovery_disabled_requests_no_transparent_address_history() {
    let mut net = nu8_net().await;
    let mut settings = default_test_wallet_settings();
    settings.sync_config.transparent_address_discovery = TransparentAddressDiscovery::disabled();
    let mut client = net.client(HOSPITAL_MUSEUM_SEED, Some(settings)).await;

    client
        .sync_and_await()
        .await
        .expect("the mock indexer serves every request of a sync");

    let chain = net.chain.read().await;
    assert!(
        chain.taddr_request_log().is_empty(),
        "{:?}",
        chain.taddr_request_log()
    );
}

#[tokio::test]
async fn the_transparent_balance_is_the_value_a_shield_proposal_spends() {
    let mut net = nu8_net().await;
    let mut client = net.client(HOSPITAL_MUSEUM_SEED, None).await;
    let receiver = post_quantum_receiver(&client).await;
    mine_a_payment(&net, &receiver).await;
    let reported = synced_transparent_balance(&mut client).await;

    let shieldable = client.propose_shield(zip32::AccountId::ZERO).await.map_or(
        Some(Zatoshis::ZERO),
        |proposal| {
            proposal
                .steps()
                .first()
                .transparent_inputs()
                .iter()
                .map(|input| input.value())
                .sum::<Option<Zatoshis>>()
        },
    );

    assert_eq!(reported, shieldable);
}

const RELEASE_8_WALLET_VERSION: u64 = 45;

async fn saved_wallet_file(mut client: LightClient) -> std::path::PathBuf {
    let wallet_path = client.wallet_path();
    client.save_task().await;
    client.wait_for_save().await;
    client
        .shutdown_save_task()
        .await
        .expect("the save task launched above is running");
    wallet_path
}

fn rewrite_as_release_8_wrote_it(wallet_path: &std::path::Path, chain_type: ChainType) {
    let saved = std::fs::read(wallet_path).expect("the client saved its wallet to this path");
    let mut parts = zl_file_format::WalletFile::<zl_file_format::RawMigration>::read(
        saved.as_slice(),
        chain_type,
    )
    .expect("the bytes were written by the writer of this release")
    .into_parts();
    parts
        .transparent_address_ids
        .retain(|id| id.scope() != TransparentScope::PQExternal);
    parts.wallet_transactions.clear();

    let mut rewritten = Vec::new();
    zl_file_format::WalletFileRef {
        chain_type: parts.chain_type,
        mnemonic: parts.mnemonic.as_ref(),
        birthday: parts.birthday,
        unified_key_store: &parts.unified_key_store,
        unified_addresses: &parts.unified_addresses,
        transparent_address_ids: parts.transparent_address_ids,
        wallet_blocks: &parts.wallet_blocks,
        wallet_transactions: &parts.wallet_transactions,
        nullifier_map: &parts.nullifier_map,
        outpoint_map: &parts.outpoint_map,
        shard_trees: &mut parts.shard_trees,
        sync_state: &mut parts.sync_state,
        wallet_settings: &mut parts.wallet_settings,
        price_list: &parts.price_list,
        migration: parts.migration.as_ref(),
    }
    .write(&mut rewritten, &chain_type)
    .expect("writing into an in-memory Vec<u8> never returns an io::Error");
    rewritten.splice(..size_of::<u64>(), RELEASE_8_WALLET_VERSION.to_le_bytes());
    std::fs::write(wallet_path, rewritten).expect("the wallet directory of the test is writable");
}

#[tokio::test]
async fn a_release_8_wallet_file_finds_the_payment_mined_below_its_transparent_scan_floor() {
    let mut net = nu8_net().await;
    let mut synced_past_the_payment = net.client(HOSPITAL_MUSEUM_SEED, None).await;
    let receiver = post_quantum_receiver(&synced_past_the_payment).await;
    mine_a_payment(&net, &receiver).await;
    net.chain
        .write()
        .await
        .mine_empty_blocks(MAX_REORG_ALLOWANCE + 1);
    assert_eq!(
        synced_transparent_balance(&mut synced_past_the_payment).await,
        Some(Zatoshis::const_from_u64(PAYMENT))
    );
    let wallet_path = saved_wallet_file(synced_past_the_payment).await;
    rewrite_as_release_8_wrote_it(&wallet_path, net.chain_type());
    net.chain.write().await.mine_empty_blocks(1);

    let mut upgraded = net.client_from_file(0).await;

    assert_eq!(
        upgraded.wallet().read().await.read_version(),
        RELEASE_8_WALLET_VERSION
    );
    assert_eq!(post_quantum_receiver(&upgraded).await, receiver);
    assert_eq!(
        synced_transparent_balance(&mut upgraded).await,
        Some(Zatoshis::const_from_u64(PAYMENT))
    );
}
