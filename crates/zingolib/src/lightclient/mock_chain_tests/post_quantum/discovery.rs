use pepper_sync::error::SyncRecoveryObservables;
use pepper_sync::keys::transparent::TransparentScope;
use pepper_sync::wallet::traits::SyncWallet;
use pepper_sync::wallet::{TransactionRecord, TransparentOutput};
use zcash_primitives::transaction::{Transaction, TxId};
use zcash_protocol::consensus::BranchId;
use zcash_protocol::{PoolType, ShieldedPool};
use zcash_transparent::address::Script;
use zcash_transparent::bundle::{OutPoint, TxIn, TxOut};
use zl_common::status::ConfirmationStatus;

use super::*;
use crate::config::ChainType;
use crate::lightclient::mock_chain_tests::confirmed_balance;
use crate::testutils::lightclient::{from_inputs, get_base_address};
use crate::testutils::mock_indexer::{
    post_quantum_and_ironwood_funding_transaction, transparent_only_transaction,
};
use crate::testutils::synthetic_wallet;
use crate::testutils::test_vectors::seeds::ABANDON_ART_SEED;

const FIRST_ACCOUNT_ADDED: zip32::AccountId = zip32::AccountId::const_from_u32(1);
const BLOCKS_BELOW_THE_REORG_WINDOW: u32 = 1_001;
const NU7_ACTIVATION: u32 = 4;
const NU8_ACTIVATION: u32 = 5;
const NOTE: u64 = 200_000;
const LEGACY_COIN: u64 = 50_000;
const WRITER_QUEUE_ALLOWANCE: Duration = Duration::from_millis(200);

fn txid_of(activation_heights: LocalNetwork, height: u32, bytes: &[u8]) -> TxId {
    let branch_id = BranchId::for_height(
        &ChainType::Regtest(activation_heights),
        BlockHeight::from_u32(height),
    );
    Transaction::read(bytes, branch_id)
        .expect("the faucet's own transaction parses on the branch it was aimed at")
        .txid()
}

async fn replace_the_top_blocks(net: &MockNet, first_replacement: Vec<Vec<u8>>) {
    let mut chain = net.chain.write().await;
    let tip = chain.tip();
    let _discarded = chain.reorg_to(tip - REPLACED_BLOCKS);
    chain.mine_block(first_replacement);
    chain.mine_empty_blocks(REPLACED_BLOCKS - 1);
    assert_eq!(chain.tip(), tip);
}

async fn start_a_session_whose_first_scan_task_waits(net: &MockNet, client: &mut LightClient) {
    {
        let mut chain = net.chain.write().await;
        chain
            .faults
            .inject(Rpc::BlockRange, Fault::Delay(DELAYED_BLOCK_RANGE_REPLY));
    }
    client
        .sync()
        .await
        .expect("a client that is not syncing launches a session");
    wait_until_the_block_range_request_arrives(net).await;
}

async fn forget_the_scan_of(
    client: &LightClient,
    txid: TxId,
    height: u32,
    record_left: Option<TransactionRecord>,
) {
    let wallet = client.wallet();
    let mut wallet = wallet.write().await;
    wallet.wallet_transactions.remove(&txid);
    wallet
        .wallet_transactions
        .extend(record_left.map(|record| (txid, record)));
    engine::SyncStateOps::mark_pq_unread_from(
        &mut wallet.sync_state,
        BlockHeight::from_u32(height),
    );
}

#[tokio::test]
async fn a_transaction_in_a_scanned_block_that_pays_a_receiver_and_a_note_is_found() {
    let mut net = nu8_net().await;
    let mut client = net.client(HOSPITAL_MUSEUM_SEED, None).await;
    let receiver = issue_receiver(&mut client).await;
    let address = get_base_address(&client, PoolType::ORCHARD).await;
    let height = net.chain.read().await.tip() + 1;
    let funding = post_quantum_and_ironwood_funding_transaction(
        nu8_from_block_1(),
        BlockHeight::from_u32(height),
        &receiver,
        &address,
        PAYMENT,
    )
    .await;
    let txid = txid_of(nu8_from_block_1(), height, &funding);
    {
        let mut chain = net.chain.write().await;
        chain.mine_block(vec![funding]);
        chain.mine_empty_blocks(1);
    }
    let _session_scans_the_transaction = synced_transparent_balance(&mut client).await;
    forget_the_scan_of(&client, txid, height, None).await;

    let synced = client.sync_and_await().await;

    assert!(synced.is_ok(), "{synced:?}");
    assert_eq!(
        transparent_balance(&client).await,
        Some(Zatoshis::const_from_u64(PAYMENT))
    );
    assert_eq!(
        confirmed_balance(&client, ShieldedPool::Ironwood).await,
        PAYMENT
    );
}

#[tokio::test]
async fn the_session_that_finds_a_reorg_finds_the_payment_in_its_replacement_blocks() {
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

    assert_eq!(
        synced_transparent_balance(&mut client).await,
        Some(Zatoshis::const_from_u64(PAYMENT))
    );
}

#[tokio::test]
async fn an_unscanned_payment_survives_the_reopening_of_a_pool_history() {
    let activation_heights = LocalNetwork::new(&[
        (NetworkUpgrade::Nu6_2, BlockHeight::from_u32(1)),
        (NetworkUpgrade::Nu7, BlockHeight::from_u32(NU7_ACTIVATION)),
        (NetworkUpgrade::Nu8, BlockHeight::from_u32(NU8_ACTIVATION)),
    ])
    .expect("the activation steps are in order");
    let mut net =
        MockNet::launch_with(MockChain::with_activation_heights(activation_heights)).await;
    net.chain
        .write()
        .await
        .mine_empty_blocks(NU8_ACTIVATION + 1);
    let mut client = net.client(HOSPITAL_MUSEUM_SEED, None).await;
    let receiver = issue_receiver(&mut client).await;
    let address = get_base_address(&client, PoolType::ORCHARD).await;
    let note = net.funding_transaction(vec![(&address, NOTE, None)]).await;
    net.chain.write().await.mine_block(vec![note]);
    let _first_session_scans_to_the_tip = synced_transparent_balance(&mut client).await;
    pepper_sync::wallet::strip_pool_tracking_for_test(
        &mut *client.wallet().write().await,
        ShieldedPool::Ironwood,
    )
    .expect("stripping a local wallet is infallible");
    {
        let mut chain = net.chain.write().await;
        chain.mine_empty_blocks(2 * engine::VERIFY_BLOCK_RANGE_SIZE);
        let payment = post_quantum_funding_transaction(
            activation_heights,
            chain.next_height(),
            &receiver,
            PAYMENT,
        );
        chain.mine_block(vec![payment]);
        chain.mine_empty_blocks(BLOCKS_BELOW_THE_REORG_WINDOW);
    }
    let reopened = client.sync_and_await().await;
    assert!(
        matches!(
            reopened,
            Err(LightClientError::SyncError(
                SyncError::PoolHistoryReopened { .. }
            ))
        ),
        "{reopened:?}"
    );

    assert_eq!(
        synced_transparent_balance(&mut client).await,
        Some(Zatoshis::const_from_u64(PAYMENT))
    );
}

#[tokio::test]
async fn every_transaction_of_the_block_that_pays_the_wallet_is_requested() {
    let mut net = nu8_net().await;
    let mut client = net.client(HOSPITAL_MUSEUM_SEED, None).await;
    let mut stranger = net.client(ABANDON_ART_SEED, None).await;
    let receiver = issue_receiver(&mut client).await;
    let receiver_of_the_stranger = issue_receiver(&mut stranger).await;
    let _first_session_scans_to_the_tip = synced_transparent_balance(&mut client).await;
    let height = net.chain.read().await.tip() + 1;
    let to_the_wallet = payment_at(height, &receiver);
    let to_the_stranger = payment_at(height, &receiver_of_the_stranger);
    let txids =
        [&to_the_wallet, &to_the_stranger].map(|bytes| txid_of(nu8_from_block_1(), height, bytes));
    {
        let mut chain = net.chain.write().await;
        chain.mine_block(vec![to_the_wallet, to_the_stranger]);
        chain.mine_empty_blocks(1);
    }

    assert_eq!(
        synced_transparent_balance(&mut client).await,
        Some(Zatoshis::const_from_u64(PAYMENT))
    );
    let chain = net.chain.read().await;
    let requested = chain.transaction_request_log();
    assert!(
        txids.iter().all(|txid| requested.contains(txid)),
        "{requested:?} must hold {txids:?}"
    );
}

#[tokio::test]
async fn a_payment_removed_by_a_reorg_after_it_was_read_fails_no_later_sync() {
    let mut net = nu8_net().await;
    let mut client = net.client(HOSPITAL_MUSEUM_SEED, None).await;
    let receiver = issue_receiver(&mut client).await;
    let _first_session_scans_to_the_tip = synced_transparent_balance(&mut client).await;
    net.chain.write().await.mine_empty_blocks(REPLACED_BLOCKS);
    pay(&net, &receiver, 0).await;
    start_a_session_whose_first_scan_task_waits(&net, &mut client).await;
    replace_the_top_blocks(&net, vec![]).await;
    let _session_that_read_the_removed_payment = client.await_sync().await;

    let next_session = client.sync_and_await().await;

    assert!(next_session.is_ok(), "{next_session:?}");
    assert_eq!(
        transparent_balance(&client).await,
        Some(Zatoshis::const_from_u64(0))
    );
}

#[tokio::test]
async fn a_spend_in_a_block_that_replaces_a_read_block_is_found_in_the_same_session() {
    let mut net = nu8_net().await;
    let mut client = net.client(HOSPITAL_MUSEUM_SEED, None).await;
    issue_and_pay(&net, &mut client, 1).await;
    assert_eq!(
        synced_transparent_balance(&mut client).await,
        Some(Zatoshis::const_from_u64(PAYMENT))
    );
    net.chain
        .write()
        .await
        .mine_empty_blocks(REPLACED_BLOCKS + 1);
    let spend_height = net.chain.read().await.tip() - REPLACED_BLOCKS + 1;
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
    start_a_session_whose_first_scan_task_waits(&net, &mut client).await;
    replace_the_top_blocks(&net, vec![spend]).await;
    client
        .await_sync()
        .await
        .expect("the replacement blocks extend the last block the wallet holds");

    assert_eq!(
        transparent_balance(&client).await,
        Some(Zatoshis::const_from_u64(PAYMENT - SPEND - SPEND_FEE))
    );
}

#[tokio::test]
async fn a_payment_in_a_transaction_recorded_without_its_output_is_found() {
    let mut net = nu8_net().await;
    let mut client = net.client(HOSPITAL_MUSEUM_SEED, None).await;
    let receiver = issue_receiver(&mut client).await;
    let height = net.chain.read().await.tip() + 1;
    let payment = payment_at(height, &receiver);
    let txid = txid_of(nu8_from_block_1(), height, &payment);
    {
        let mut chain = net.chain.write().await;
        chain.mine_block(vec![payment]);
        chain.mine_empty_blocks(1);
    }
    assert_eq!(
        synced_transparent_balance(&mut client).await,
        Some(Zatoshis::const_from_u64(PAYMENT))
    );
    let without_outputs = TransactionRecord::new_for_test(
        txid,
        ConfirmationStatus::Confirmed(BlockHeight::from_u32(height)),
    );
    forget_the_scan_of(&client, txid, height, Some(without_outputs)).await;

    assert_eq!(
        synced_transparent_balance(&mut client).await,
        Some(Zatoshis::const_from_u64(PAYMENT))
    );
}

async fn receiver_of_the_added_account(net: &mut MockNet) -> unified::PqP2shReceiver {
    let mut issuer = net.client(HOSPITAL_MUSEUM_SEED, None).await;
    add_an_account(&issuer).await;
    let (_address_id, address) = issuer
        .generate_post_quantum_address(FIRST_ACCOUNT_ADDED)
        .await
        .expect("a seeded wallet on an NU8 chain issues a post-quantum address inside its window");
    *address
        .pq_p2sh()
        .expect("a post-quantum address holds a post-quantum receiver")
}

async fn add_an_account(client: &LightClient) {
    client
        .wallet()
        .write()
        .await
        .create_new_account()
        .expect("a seeded wallet creates its second account");
}

#[tokio::test]
async fn an_account_added_after_a_sync_finds_its_older_payment() {
    let mut net = nu8_net().await;
    let receiver = receiver_of_the_added_account(&mut net).await;
    pay(&net, &receiver, 1).await;
    let mut client = net.client(HOSPITAL_MUSEUM_SEED, None).await;
    let address = get_base_address(&client, PoolType::ORCHARD).await;
    let note = net.funding_transaction(vec![(&address, NOTE, None)]).await;
    {
        let mut chain = net.chain.write().await;
        chain.mine_block(vec![note]);
        chain.mine_empty_blocks(BLOCKS_BELOW_THE_REORG_WINDOW);
    }
    let _session_without_the_account = synced_transparent_balance(&mut client).await;
    assert_eq!(
        confirmed_balance(&client, ShieldedPool::Ironwood).await,
        NOTE
    );
    add_an_account(&client).await;

    client
        .sync_and_await()
        .await
        .expect("the mock indexer serves every request of a sync");

    let balance = client
        .account_balance(FIRST_ACCOUNT_ADDED)
        .await
        .expect("the added account exists in the wallet")
        .confirmed_transparent_balance;
    assert_eq!(balance, Some(Zatoshis::const_from_u64(PAYMENT)));
    assert_eq!(
        confirmed_balance(&client, ShieldedPool::Ironwood).await,
        NOTE
    );

    let next_session = client.sync_and_await().await;
    assert!(next_session.is_ok(), "{next_session:?}");
    assert_eq!(
        confirmed_balance(&client, ShieldedPool::Ironwood).await,
        NOTE
    );
}

#[tokio::test]
async fn the_wallet_is_readable_behind_a_writer_while_a_transaction_is_awaited() {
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

    let writer = tokio::spawn({
        let wallet = client.wallet().clone();
        async move { drop(wallet.write().await) }
    });
    tokio::time::sleep(WRITER_QUEUE_ALLOWANCE).await;
    let wallet_was_readable = {
        let wallet = client.wallet();
        tokio::time::timeout(WALLET_READ_ALLOWANCE, wallet.read())
            .await
            .is_ok()
    };
    stop_session(&mut client).await;
    writer.await.expect("the writer only takes the lock");

    assert!(wallet_was_readable);
}

#[tokio::test]
async fn a_tip_rolled_back_during_discovery_recommends_syncing_again() {
    let mut net = nu8_net().await;
    let mut client = net.client(HOSPITAL_MUSEUM_SEED, None).await;
    net.chain
        .write()
        .await
        .faults
        .inject(Rpc::BlockRange, Fault::Delay(DELAYED_BLOCK_RANGE_REPLY));
    client
        .sync()
        .await
        .expect("a client that is not syncing launches a session");
    wait_until_the_block_range_request_arrives(&net).await;
    {
        let mut chain = net.chain.write().await;
        let lower_tip = chain.tip() - 1;
        let _no_transaction_is_discarded = chain.reorg_to(lower_tip);
    }

    let synced = client.await_sync().await;

    let Err(LightClientError::SyncError(error)) = synced else {
        panic!("the session asks for a block that no longer exists: {synced:?}");
    };
    assert_eq!(
        error.recovery_recommendation(),
        SyncRecoveryObservables::MaybeRecoverableServer
    );
}

async fn synced_balance_of_the_added_account(client: &mut LightClient) -> Option<Zatoshis> {
    client
        .sync_and_await()
        .await
        .expect("the mock indexer serves every request of a sync");
    client
        .account_balance(FIRST_ACCOUNT_ADDED)
        .await
        .expect("the added account exists in the wallet")
        .confirmed_transparent_balance
}

#[tokio::test]
async fn an_account_added_while_a_scan_task_waits_finds_its_older_payment() {
    let mut net = nu8_net().await;
    let receiver = receiver_of_the_added_account(&mut net).await;
    pay(&net, &receiver, 1).await;
    let mut client = net.client(HOSPITAL_MUSEUM_SEED, None).await;
    let _session_scans_the_payment_without_the_account =
        synced_transparent_balance(&mut client).await;
    net.chain.write().await.mine_empty_blocks(1);
    start_a_session_whose_first_scan_task_waits(&net, &mut client).await;
    add_an_account(&client).await;
    client
        .await_sync()
        .await
        .expect("the delayed reply still arrives");

    assert_eq!(
        synced_balance_of_the_added_account(&mut client).await,
        Some(Zatoshis::const_from_u64(PAYMENT))
    );
}

#[tokio::test]
async fn a_rescan_for_an_added_account_still_finds_a_reorg() {
    let mut net = nu8_net().await;
    let receiver_of_the_account = receiver_of_the_added_account(&mut net).await;
    pay(&net, &receiver_of_the_account, 1).await;
    let mut client = net.client(HOSPITAL_MUSEUM_SEED, None).await;
    issue_and_pay(&net, &mut client, 1).await;
    assert_eq!(
        synced_transparent_balance(&mut client).await,
        Some(Zatoshis::const_from_u64(PAYMENT))
    );
    replace_the_top_blocks(&net, vec![]).await;
    net.chain.write().await.mine_empty_blocks(1);
    add_an_account(&client).await;

    assert_eq!(
        synced_balance_of_the_added_account(&mut client).await,
        Some(Zatoshis::const_from_u64(PAYMENT))
    );
    assert_eq!(
        transparent_balance(&client).await,
        Some(Zatoshis::const_from_u64(0))
    );
}

const RECEIVERS_PAST_ONE_BATCH: u32 = 11;

async fn receivers_past_one_batch(client: &LightClient) -> Vec<unified::PqP2shReceiver> {
    let wallet = client.wallet();
    let mut wallet = wallet.write().await;
    let book = SyncWallet::get_transparent_address_book_mut(&mut *wallet)
        .expect("a wallet in memory always holds its address book");
    (0..RECEIVERS_PAST_ONE_BATCH)
        .map(|index| {
            let reserved = book
                .reserve_next(zip32::AccountId::ZERO, TransparentScope::PQExternal)
                .expect("every lower key index is settled");
            assert_eq!(reserved.id.address_index().index(), index);
            let _next_receiver_is_issued = book
                .record_settled(reserved.id)
                .expect("the receiver is reserved");
            let TransparentReceiver::PqP2sh(receiver) = reserved.receiver else {
                panic!("the post-quantum scope holds post-quantum receivers only");
            };
            receiver
        })
        .collect()
}

#[tokio::test]
async fn a_restored_wallet_finds_a_payment_to_a_receiver_past_its_first_batch() {
    let mut net = nu8_net().await;
    let issuer = net.client(HOSPITAL_MUSEUM_SEED, None).await;
    for receiver in receivers_past_one_batch(&issuer).await {
        pay(&net, &receiver, BLOCKS_TO_SETTLE).await;
    }
    let mut restored = net.client(HOSPITAL_MUSEUM_SEED, None).await;

    assert_eq!(
        synced_transparent_balance(&mut restored).await,
        Some(Zatoshis::const_from_u64(
            u64::from(RECEIVERS_PAST_ONE_BATCH) * PAYMENT
        ))
    );
}

fn spend_of_the_legacy_coin(height: u32, funding: &[u8]) -> Vec<u8> {
    let chain_type = ChainType::Regtest(nu8_from_block_1());
    let branch_id = BranchId::for_height(&chain_type, BlockHeight::from_u32(height));
    let funding = Transaction::read(funding, branch_id)
        .expect("the faucet's own transaction parses on the branch it was aimed at");
    let coin_index = funding
        .transparent_bundle()
        .and_then(|bundle| {
            bundle
                .vout()
                .iter()
                .position(|output| output.value() == Zatoshis::const_from_u64(LEGACY_COIN))
        })
        .and_then(|index| u32::try_from(index).ok())
        .expect("the funding transaction pays the legacy coin");
    let stranger = TransparentAddress::PublicKeyHash([2; 20]);

    transparent_only_transaction(
        &chain_type,
        BlockHeight::from_u32(height),
        vec![TxIn::from_parts(
            OutPoint::new(*funding.txid().as_ref(), coin_index),
            Script::default(),
            u32::MAX,
        )],
        vec![TxOut::new(
            Zatoshis::const_from_u64(LEGACY_COIN),
            stranger.script().into(),
        )],
    )
}

async fn assert_a_rescan_leaves_a_legacy_coin_spent(blocks_above_the_spend: u32) {
    let mut net = nu8_net().await;
    let mut client = net.client(HOSPITAL_MUSEUM_SEED, None).await;
    let shielded = get_base_address(&client, PoolType::ORCHARD).await;
    let legacy = get_base_address(&client, PoolType::Transparent).await;
    let funding = net
        .funding_transaction(vec![(&shielded, NOTE, None), (&legacy, LEGACY_COIN, None)])
        .await;
    {
        let mut chain = net.chain.write().await;
        let spend = spend_of_the_legacy_coin(chain.tip() + 2, &funding);
        chain.mine_block(vec![funding]);
        chain.mine_block(vec![spend]);
        chain.mine_empty_blocks(blocks_above_the_spend);
    }
    assert_eq!(
        synced_transparent_balance(&mut client).await,
        Some(Zatoshis::ZERO)
    );
    let legacy_coins_held = client
        .wallet()
        .read()
        .await
        .wallet_outputs::<TransparentOutput>()
        .len();
    assert_eq!(legacy_coins_held, 1);
    add_an_account(&client).await;

    assert_eq!(
        synced_transparent_balance(&mut client).await,
        Some(Zatoshis::ZERO)
    );
}

#[tokio::test]
async fn a_rescan_leaves_a_spent_legacy_coin_spent() {
    assert_a_rescan_leaves_a_legacy_coin_spent(BLOCKS_BELOW_THE_REORG_WINDOW).await;
}

#[tokio::test]
async fn a_rescan_leaves_a_legacy_coin_spent_in_the_newest_blocks_spent() {
    assert_a_rescan_leaves_a_legacy_coin_spent(1).await;
}

async fn client_that_holds_a_payment_in_the_top_blocks(net: &mut MockNet) -> LightClient {
    let mut client = net.client(HOSPITAL_MUSEUM_SEED, None).await;
    issue_and_pay(net, &mut client, 1).await;
    assert_eq!(
        synced_transparent_balance(&mut client).await,
        Some(Zatoshis::const_from_u64(PAYMENT))
    );
    client
}

async fn assert_the_next_session_drops_the_payment(net: &MockNet, client: &mut LightClient) {
    net.chain.write().await.mine_empty_blocks(1);
    let next_session = client.sync_and_await().await;
    assert!(next_session.is_ok(), "{next_session:?}");
    assert_eq!(transparent_balance(client).await, Some(Zatoshis::ZERO));
}

#[tokio::test]
async fn a_reorg_while_a_rescan_reads_its_blocks_is_found() {
    let mut net = nu8_net().await;
    let mut client = client_that_holds_a_payment_in_the_top_blocks(&mut net).await;
    add_an_account(&client).await;
    start_a_session_whose_first_scan_task_waits(&net, &mut client).await;
    replace_the_top_blocks(&net, vec![]).await;
    let _session_may_report_the_reorg = client.await_sync().await;

    assert_the_next_session_drops_the_payment(&net, &mut client).await;
}

#[tokio::test]
async fn a_reorg_after_an_interrupted_rescan_is_found() {
    let mut net = nu8_net().await;
    let mut client = client_that_holds_a_payment_in_the_top_blocks(&mut net).await;
    add_an_account(&client).await;
    net.chain.write().await.faults.inject(
        Rpc::BlockRange,
        Fault::Fail(tonic::Code::NotFound, String::new()),
    );
    let interrupted_session = client.sync_and_await().await;
    assert!(interrupted_session.is_err(), "{interrupted_session:?}");
    replace_the_top_blocks(&net, vec![]).await;

    assert_the_next_session_drops_the_payment(&net, &mut client).await;
}

#[tokio::test]
async fn a_note_below_the_reorg_window_is_spendable_after_a_rescan() {
    let mut net = nu8_net().await;
    let mut client = net.client(HOSPITAL_MUSEUM_SEED, None).await;
    let address = get_base_address(&client, PoolType::ORCHARD).await;
    let note = net.funding_transaction(vec![(&address, NOTE, None)]).await;
    {
        let mut chain = net.chain.write().await;
        assert!(chain.rules.anchors);
        chain.mine_block(vec![note]);
        chain.mine_empty_blocks(BLOCKS_BELOW_THE_REORG_WINDOW);
    }
    let _session_finds_the_note = synced_transparent_balance(&mut client).await;
    add_an_account(&client).await;
    let _session_rescans = synced_transparent_balance(&mut client).await;

    let sent = from_inputs::quick_send(
        &mut client,
        vec![(
            &synthetic_wallet::external_address(PoolType::ORCHARD),
            NOTE / 2,
            None,
        )],
    )
    .await;

    assert!(sent.is_ok(), "{sent:?}");
    assert_eq!(net.chain.read().await.mempool_len(), 1);
    net.chain.write().await.mine_mempool();
    let _session_confirms_the_send = synced_transparent_balance(&mut client).await;
    let change = confirmed_balance(&client, ShieldedPool::Ironwood).await;
    assert!(0 < change && change < NOTE / 2, "{change}");
}
