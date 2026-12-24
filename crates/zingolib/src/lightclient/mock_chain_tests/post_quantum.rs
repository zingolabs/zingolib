use pepper_sync::config::TransparentAddressDiscovery;
use zcash_address::unified;
use zcash_client_backend::proposal::MaxTransactionSize;
use zcash_protocol::consensus::{BlockHeight, NetworkUpgrade};
use zcash_protocol::local_consensus::LocalNetwork;
use zcash_protocol::value::Zatoshis;
use zcash_protocol::{PoolType, ShieldedPool};
use zl_common::engine;

use super::{confirmed_balance, fund_client};
use crate::data::proposal::ProportionalFeeShieldProposal;
use crate::lightclient::LightClient;
use crate::lightclient::error::{LightClientError, SendError};
use crate::testutils::default_test_wallet_settings;
use crate::testutils::lightclient::from_inputs;
use crate::testutils::mock_indexer::{
    MockChain, MockNet, Rejection, post_quantum_funding_transaction,
};
use crate::testutils::synthetic_wallet;
use crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED;
use crate::wallet::error::ProposeSendError;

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

    // the wallet signs a shield of the payment and does not send it yet
    let proposed = client.propose_shield(zip32::AccountId::ZERO).await;
    assert!(proposed.is_ok(), "{proposed:?}");
    let shield_txids = client
        .calculate_stored_proposal()
        .await
        .expect("the wallet holds the seed that signs the post-quantum input");
    let mut shield = vec![];
    client
        .wallet()
        .read()
        .await
        .wallet_transactions
        .get(shield_txids.first())
        .expect("the wallet records the transaction it calculated")
        .transaction()
        .write(&mut shield)
        .expect("in-memory serialization is infallible");

    // the chain refuses the shield with the last byte of its signature flipped
    // (input script = 3-byte push prefix + 7_812-byte signature + revealed body)
    let signature_start = shield
        .windows(3)
        .position(|bytes| bytes == [0x4d, 0x84, 0x1e])
        .expect("the input script opens with the push of a 7_812-byte signature")
        + 3;
    let mut altered = shield.clone();
    altered[signature_start + 7_811] ^= 1;
    let refused = net.chain.read().await.validate(&altered);
    assert!(
        matches!(refused, Err(Rejection::InvalidPostQuantumSpend(_))),
        "{refused:?}"
    );

    // the chain admits the shield as signed, and mines it
    let admitted = client.transmit_calculated(shield_txids).await;
    assert!(admitted.is_ok(), "{admitted:?}");
    {
        let mut chain = net.chain.write().await;
        chain.mine_mempool();
        chain.mine_empty_blocks(1);
    }

    // sync sees the payment spent and the shielded note: 1_000_000 - fee of 60_000
    // (10 ZIP 317 Revision 3 actions for the post-quantum input and 2 Ironwood actions, at 5_000 zatoshis each)
    client
        .sync_and_await()
        .await
        .expect("the mock indexer serves every request of a sync");
    let balance_after_shielding = client
        .account_balance(zip32::AccountId::ZERO)
        .await
        .expect("account zero exists in the wallet");
    assert_eq!(
        balance_after_shielding.confirmed_transparent_balance,
        Some(Zatoshis::ZERO)
    );
    assert_eq!(
        balance_after_shielding.confirmed_ironwood_balance,
        Some(Zatoshis::const_from_u64(940_000))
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
async fn a_send_spends_no_post_quantum_output_and_pays_from_it_once_it_is_shielded() {
    let mut net = nu8_net().await;
    let mut client = net.client(HOSPITAL_MUSEUM_SEED, None).await;
    let recipient = synthetic_wallet::external_address(PoolType::Transparent);
    let receiver = post_quantum_receiver(&client).await;

    // wallet holds one post-quantum output of 1_000_000 zatoshis and no shielded note
    {
        let mut chain = net.chain.write().await;
        let funding = post_quantum_funding_transaction(
            nu8_from_block_1(),
            chain.next_height(),
            &receiver,
            1_000_000,
        );
        chain.mine_block(vec![funding]);
        chain.mine_empty_blocks(1);
    }
    assert_eq!(
        synced_transparent_balance(&mut client).await,
        Some(Zatoshis::const_from_u64(1_000_000))
    );

    // send of 100_000: refused, the output is not offered to a send
    let refused = from_inputs::quick_send(&mut client, vec![(&recipient, 100_000, None)]).await;
    let Err(LightClientError::SendError(SendError::ProposeSendError(ProposeSendError::Proposal(
        refusal,
    )))) = refused
    else {
        panic!("expected a refused proposal, got {refused:?}")
    };
    let zcash_client_backend::data_api::error::Error::InsufficientFunds { available, .. } =
        *refusal
    else {
        panic!("expected InsufficientFunds, got {refusal:?}")
    };
    assert_eq!(available, Zatoshis::ZERO);
    assert_eq!(
        synced_transparent_balance(&mut client).await,
        Some(Zatoshis::const_from_u64(1_000_000))
    );

    // shield: fee = 12 actions at 5_000 (10 for the post-quantum input, 2 Ironwood actions)
    shield_and_mine(&net, &mut client).await;
    assert_eq!(
        synced_transparent_balance(&mut client).await,
        Some(Zatoshis::ZERO)
    );
    assert_eq!(
        confirmed_balance(&client, ShieldedPool::Ironwood).await,
        940_000
    );

    // the same send of 100_000: the shielded note pays it, at a fee of 3 actions
    let paid = from_inputs::quick_send(&mut client, vec![(&recipient, 100_000, None)]).await;
    assert!(paid.is_ok(), "{paid:?}");
    {
        let mut chain = net.chain.write().await;
        chain.mine_mempool();
        chain.mine_empty_blocks(1);
    }
    assert_eq!(
        synced_transparent_balance(&mut client).await,
        Some(Zatoshis::ZERO)
    );
    assert_eq!(
        confirmed_balance(&client, ShieldedPool::Ironwood).await,
        825_000
    );
}

const ACTION_FEE: u64 = 5_000;
const POST_QUANTUM_INPUT_ACTIONS: u64 = 10;
const SHIELDED_OUTPUT_ACTIONS: u64 = 2;

async fn mine_payments_of(net: &MockNet, receiver: &unified::PqP2shReceiver, values: &[u64]) {
    let mut chain = net.chain.write().await;
    for value in values {
        let funding = post_quantum_funding_transaction(
            nu8_from_block_1(),
            chain.next_height(),
            receiver,
            *value,
        );
        chain.mine_block(vec![funding]);
    }
    chain.mine_empty_blocks(1);
}

fn source_values(proposal: &ProportionalFeeShieldProposal) -> Vec<u64> {
    proposal
        .steps()
        .first()
        .transparent_inputs()
        .iter()
        .map(|input| input.value().into_u64())
        .collect()
}

async fn shield_and_mine(net: &MockNet, client: &mut LightClient) {
    let shielded = client.quick_shield(zip32::AccountId::ZERO).await;
    assert!(shielded.is_ok(), "{shielded:?}");
    let mut chain = net.chain.write().await;
    chain.mine_mempool();
    chain.mine_empty_blocks(1);
}

#[tokio::test]
async fn a_shield_moves_a_post_quantum_output_into_the_shielded_pool() {
    let mut net = nu8_net().await;
    let mut client = net.client(HOSPITAL_MUSEUM_SEED, None).await;
    let receiver = post_quantum_receiver(&client).await;
    mine_payments_of(&net, &receiver, &[PAYMENT]).await;
    synced_transparent_balance(&mut client).await;

    shield_and_mine(&net, &mut client).await;

    assert_eq!(
        synced_transparent_balance(&mut client).await,
        Some(Zatoshis::ZERO)
    );
    let fee = (POST_QUANTUM_INPUT_ACTIONS + SHIELDED_OUTPUT_ACTIONS) * ACTION_FEE;
    assert_eq!(
        confirmed_balance(&client, ShieldedPool::Ironwood).await,
        PAYMENT - fee
    );
}

#[tokio::test]
async fn one_shield_moves_post_quantum_and_legacy_outputs_together() {
    const LEGACY_PAYMENT: u64 = 500_000;
    let mut net = nu8_net().await;
    let mut client = net.client(HOSPITAL_MUSEUM_SEED, None).await;
    let receiver = post_quantum_receiver(&client).await;
    fund_client(&net, &client, &[(PoolType::Transparent, LEGACY_PAYMENT)], 1).await;
    mine_payments_of(&net, &receiver, &[PAYMENT]).await;
    assert_eq!(
        synced_transparent_balance(&mut client).await,
        Some(Zatoshis::const_from_u64(LEGACY_PAYMENT + PAYMENT))
    );

    shield_and_mine(&net, &mut client).await;

    assert_eq!(
        synced_transparent_balance(&mut client).await,
        Some(Zatoshis::ZERO)
    );
    // inputs = ceil((5 * 151 legacy bytes + 7_903 post-quantum bytes) / 800) = 11 actions, 2 Ironwood actions
    let fee = 13 * ACTION_FEE;
    assert_eq!(
        confirmed_balance(&client, ShieldedPool::Ironwood).await,
        LEGACY_PAYMENT + PAYMENT - fee
    );
}

#[tokio::test]
async fn a_shield_leaves_a_post_quantum_output_worth_less_than_the_fee_of_its_input() {
    const WORTHLESS: u64 = POST_QUANTUM_INPUT_ACTIONS * ACTION_FEE - 1;
    let mut net = nu8_net().await;
    let mut client = net.client(HOSPITAL_MUSEUM_SEED, None).await;
    let receiver = post_quantum_receiver(&client).await;

    mine_payments_of(&net, &receiver, &[WORTHLESS]).await;
    synced_transparent_balance(&mut client).await;
    let worthless_alone = client.preview_shield(zip32::AccountId::ZERO).await;
    assert!(worthless_alone.is_err(), "{worthless_alone:?}");

    mine_payments_of(&net, &receiver, &[PAYMENT]).await;
    synced_transparent_balance(&mut client).await;
    let proposal = client
        .preview_shield(zip32::AccountId::ZERO)
        .await
        .expect("an output worth more than its fee can be shielded");
    let sources = source_values(&proposal);
    assert_eq!(sources, vec![PAYMENT]);
}

#[tokio::test]
async fn a_shield_of_many_post_quantum_outputs_takes_the_most_valuable_that_fit() {
    const PAYMENTS: u64 = 40;
    let mut net = nu8_net().await;
    let mut client = net.client(HOSPITAL_MUSEUM_SEED, None).await;
    let receiver = post_quantum_receiver(&client).await;
    let ascending: Vec<u64> = (1..=PAYMENTS).map(|rank| rank * PAYMENT).collect();
    mine_payments_of(&net, &receiver, &ascending).await;
    synced_transparent_balance(&mut client).await;

    let proposal = client
        .preview_shield(zip32::AccountId::ZERO)
        .await
        .expect("the most valuable outputs that fit cover their fee");

    let size =
        proposal.check_transaction_size(&client.chain_type(), MaxTransactionSize::ZIP_273_DEFAULT);
    assert!(size.is_ok(), "{size:?}");
    let mut sources = source_values(&proposal);
    sources.sort_unstable();
    assert!(!sources.is_empty() && sources.len() < ascending.len());
    assert_eq!(sources, ascending[ascending.len() - sources.len()..]);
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
