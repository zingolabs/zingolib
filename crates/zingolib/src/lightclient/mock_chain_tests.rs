use pepper_sync::sync::{MAX_SHARDTREE_CHECKPOINTS, SHARDTREE_CHECKPOINT_ROLLING_WINDOW_SIZE};
use pepper_sync::wallet::{IronwoodNote, PoolActivation};
use shardtree::store::ShardStore;
use zcash_address::ZcashAddress;
use zcash_protocol::PoolType;
use zcash_protocol::ShieldedPool;
use zcash_protocol::consensus::BlockHeight;
use zcash_protocol::value::Zatoshis;
use zingo_common_components::protocol::ActivationHeights;

use crate::check_client_balances;
use crate::lightclient::LightClient;
use crate::testutils::lightclient::{from_inputs, get_base_address};
use crate::testutils::mock_activation_heights_with;
#[cfg(feature = "nym")]
use crate::testutils::mock_indexer::faucet_funding_transaction_on;
use crate::testutils::mock_indexer::{Fault, MockChain, MockNet, Rpc};
use crate::testutils::synthetic_wallet;
use crate::wallet::error::ProposeSendError;
use crate::wallet::fees::StandardFeeReport;
use crate::wallet::keys::unified::ReceiverSelection;

mod property;
mod twins;

const HOSPITAL_MUSEUM: &str = zingo_test_vectors::seeds::HOSPITAL_MUSEUM_SEED;
const FUNDING: u64 = 100_000;
const REWARD_ZATS: u64 = 625_000;
const REWARD: Zatoshis = Zatoshis::const_from_u64(REWARD_ZATS);
// Above every twin's funding height, and cheap to mine past when a twin
// crosses the activation.
const DEFERRED_NU6_3: u32 = 130;
// A few blocks past genesis, enough for a synced wallet to know the mining
// height without funding or maturity bookkeeping.
const SYNCED_TIP_HEIGHT: u32 = 10;
/// The ZIP 318 anchor bucket interval, the block count of
/// `AnchorRetentionInterval::default()`, which is not a `const fn`.
const ANCHOR_RETENTION_INTERVAL: u32 = 144;

#[test]
fn the_anchor_retention_interval_is_the_default_one() {
    use zcash_client_backend::data_api::anchor_retention::AnchorRetentionInterval;

    assert_eq!(
        ANCHOR_RETENTION_INTERVAL,
        AnchorRetentionInterval::default().block_count().get()
    );
}

fn blocks_to_reach(tip: u32, target: u32) -> Option<u32> {
    (tip < target).then(|| target - tip)
}

#[test]
fn the_blocks_to_reach_a_target_land_the_tip_on_it() {
    for (tip, target) in [(2, 131), (101, 201), (5, 7)] {
        let blocks =
            blocks_to_reach(tip, target).expect("each tip in the table sits below its target");
        assert_eq!(tip + blocks, target, "tip {tip}, target {target}");
    }
}

#[test]
fn a_tip_at_or_past_the_target_needs_no_blocks() {
    assert_eq!(blocks_to_reach(130, 130), None);
    assert_eq!(blocks_to_reach(131, 130), None);
}

fn ironwood_activation(net: &MockNet) -> PoolActivation {
    PoolActivation::of(&net.chain_type(), ShieldedPool::Ironwood)
        .expect("every mock activation schedule names an NU6.3 height")
}

/// The way a chain fails to mirror the chain one funding transaction was built for.
#[derive(Debug, PartialEq, Eq)]
enum MirrorMismatch {
    ActivationHeights,
    NextHeight,
}

fn mirror_mismatch(
    built_for: (ActivationHeights, BlockHeight),
    chain: (ActivationHeights, BlockHeight),
) -> Option<MirrorMismatch> {
    if built_for.0 != chain.0 {
        Some(MirrorMismatch::ActivationHeights)
    } else if built_for.1 != chain.1 {
        Some(MirrorMismatch::NextHeight)
    } else {
        None
    }
}

#[test]
fn a_chain_with_the_same_schedule_and_next_height_mirrors_the_first() {
    let schedule = crate::testutils::mock_activation_heights();
    let height = BlockHeight::from_u32(7);
    assert_eq!(
        mirror_mismatch((schedule, height), (schedule, height)),
        None
    );
}

#[test]
fn a_different_schedule_is_the_first_mismatch_named_and_a_different_height_the_second() {
    let schedule = crate::testutils::mock_activation_heights();
    let deferred = crate::testutils::mock_activation_heights_deferring_nu6_3(DEFERRED_NU6_3);
    let height = BlockHeight::from_u32(7);
    let later = BlockHeight::from_u32(8);
    assert_eq!(
        mirror_mismatch((schedule, height), (deferred, height)),
        Some(MirrorMismatch::ActivationHeights)
    );
    assert_eq!(
        mirror_mismatch((schedule, height), (schedule, later)),
        Some(MirrorMismatch::NextHeight)
    );
    assert_eq!(
        mirror_mismatch((schedule, height), (deferred, later)),
        Some(MirrorMismatch::ActivationHeights)
    );
}

/// - Mines one empty block into every chain in `nets`, then one block carrying a funding
///   transaction built for the first chain's era at its next height, then `extra_blocks`
///   empty blocks.
/// - Panics when a later chain's activation schedule or next height differs from the first
///   chain's.
#[cfg(feature = "nym")]
async fn fund_mirrored(
    nets: &[&MockNet],
    receivers: Vec<(&str, u64, Option<&str>)>,
    extra_blocks: u32,
) {
    let Some(first) = nets.first() else {
        return;
    };
    for net in nets {
        net.chain.write().await.mine_empty_blocks(1);
    }
    let built_for = {
        let chain = first.chain.read().await;
        (chain.activation_heights(), chain.next_height())
    };
    let funding = faucet_funding_transaction_on(built_for.0, built_for.1, receivers).await;
    for net in nets {
        let mut chain = net.chain.write().await;
        let mirrored = (chain.activation_heights(), chain.next_height());
        assert_eq!(
            mirror_mismatch(built_for, mirrored),
            None,
            "the funding was built for a chain at {built_for:?}, and this chain stands at {mirrored:?}"
        );
        chain.mine_block(vec![funding.clone()]);
        chain.mine_empty_blocks(extra_blocks);
    }
}

/// - Mines one block carrying a funding transaction built for the chain's own era at its next
///   height, then `extra_blocks` empty blocks.
async fn fund(net: &MockNet, receivers: Vec<(&str, u64, Option<&str>)>, extra_blocks: u32) {
    let funding = net.funding_transaction(receivers).await;
    let mut chain = net.chain.write().await;
    chain.mine_block(vec![funding]);
    chain.mine_empty_blocks(extra_blocks);
}

/// - Mines one empty block, one block funding each `(pool, value)` at `client`'s base address
///   for that pool, and `extra_blocks` empty blocks.
async fn fund_client(
    net: &MockNet,
    client: &LightClient,
    receivers: &[(PoolType, u64)],
    extra_blocks: u32,
) {
    let mut addresses = Vec::with_capacity(receivers.len());
    for (pool, _) in receivers {
        addresses.push(get_base_address(client, *pool).await);
    }
    let payments = addresses
        .iter()
        .zip(receivers)
        .map(|(address, (_, value))| (address.as_str(), *value, None))
        .collect();
    net.chain.write().await.mine_empty_blocks(1);
    fund(net, payments, extra_blocks).await;
}

/// - Mines one empty block, one block funding each `(pool, value)` at the new client's base
///   address for that pool, and `extra_blocks` empty blocks.
/// - Runs one sync session on the new client.
async fn funded_client(
    net: &mut MockNet,
    receivers: &[(PoolType, u64)],
    extra_blocks: u32,
) -> LightClient {
    let mut client = net.client(HOSPITAL_MUSEUM, None).await;
    fund_client(net, &client, receivers, extra_blocks).await;
    client
        .sync_and_await()
        .await
        .expect("the mock chain serves every block a freshly funded client requests");
    client
}

async fn confirmed_pool_balance(client: &LightClient, pool: PoolType) -> u64 {
    let balance = client
        .account_balance(zip32::AccountId::ZERO)
        .await
        .expect("a seed wallet holds account zero");
    match pool {
        PoolType::Transparent => balance.confirmed_transparent_balance,
        PoolType::Shielded(ShieldedPool::Orchard) => balance.confirmed_orchard_balance,
        PoolType::Shielded(ShieldedPool::Ironwood) => balance.confirmed_ironwood_balance,
        PoolType::Shielded(ShieldedPool::Sapling) => balance.confirmed_sapling_balance,
    }
    .map(Zatoshis::into_u64)
    .unwrap_or(0)
}

async fn confirmed_balance(client: &LightClient, pool: ShieldedPool) -> u64 {
    confirmed_pool_balance(client, PoolType::Shielded(pool)).await
}

#[tokio::test]
async fn go_online_rebinds_the_named_indexer_after_go_offline() {
    let mut net = MockNet::launch().await;
    let mut recipient = net.client(HOSPITAL_MUSEUM, None).await;
    let named = net.indexer_uri();
    assert!(recipient.is_online());
    assert_eq!(recipient.indexer_uri(), Some(named.clone()));

    recipient.go_offline().await;
    assert!(!recipient.is_online());
    assert_eq!(
        recipient.indexer_uri(),
        Some(named.clone()),
        "going offline keeps the URI"
    );
    fund_client(&net, &recipient, &[(PoolType::ORCHARD, 100_000)], 1).await;
    assert!(matches!(
        recipient.sync_and_await().await,
        Err(crate::lightclient::error::LightClientError::Offline)
    ));

    let bound = recipient
        .go_online()
        .await
        .expect("the mock indexer accepts the connection");
    assert_eq!(bound, named);
    assert!(recipient.is_online());
    assert_eq!(recipient.indexer_uri(), Some(named));
    recipient
        .sync_and_await()
        .await
        .expect("the rebound mock indexer serves the sync");
    check_client_balances!(recipient, i: 100_000 o: 0 s: 0 t: 0);
}

/// The mock-net proof: a funding block scans to a confirmed balance,
/// a real quick_send round-trips through the mock's mempool into the
/// next block, and the post-confirmation balance carries the exact
/// ZIP-317 arithmetic.
#[tokio::test]
async fn funded_send_confirms_on_the_mock_chain() {
    let mut net = MockNet::launch().await;
    let mut recipient = net.client(HOSPITAL_MUSEUM, None).await;
    fund_client(&net, &recipient, &[(PoolType::ORCHARD, 100_000)], 1).await;

    recipient.sync_and_await().await.unwrap();
    check_client_balances!(recipient, i: 100_000 o: 0 s: 0 t: 0);

    from_inputs::quick_send(
        &mut recipient,
        vec![(
            &synthetic_wallet::external_address(PoolType::ORCHARD),
            20_000,
            None,
        )],
    )
    .await
    .unwrap();
    net.chain.write().await.mine_mempool();
    recipient.sync_and_await().await.unwrap();

    // 100_000 funding minus the 20_000 payment and its 10_000 one-orchard-
    // spend, two-logical-action ZIP-317 fee.
    check_client_balances!(recipient, i: 70_000 o: 0 s: 0 t: 0);
}

/// Tests that max_send_value() returns a non-zero value for a wallet
/// with funds.
#[tokio::test]
async fn max_send_value_to_tex_empties_the_wallet() {
    let funding = 100_000;
    let mut net = MockNet::launch().await;
    let mut sender = net.client(HOSPITAL_MUSEUM, None).await;
    fund_client(&net, &sender, &[(PoolType::ORCHARD, funding)], 1).await;
    sender.sync_and_await().await.unwrap();
    check_client_balances!(sender, i: funding o: 0 s: 0 t: 0);

    let tex_address = synthetic_wallet::external_tex_address();
    let max_send_value = sender
        .max_send_value(
            ZcashAddress::try_from_encoded(&tex_address).unwrap(),
            zip32::AccountId::ZERO,
        )
        .await
        .unwrap();
    assert!(
        max_send_value > Zatoshis::ZERO,
        "a funded wallet can send to a TEX address"
    );

    from_inputs::quick_send(
        &mut sender,
        vec![(&tex_address, max_send_value.into_u64(), None)],
    )
    .await
    .unwrap();
    net.chain.write().await.mine_mempool();
    sender.sync_and_await().await.unwrap();

    check_client_balances!(sender, i: 0 o: 0 s: 0 t: 0);
}

#[tokio::test]
async fn max_send_value_to_shielded_empties_the_wallet() {
    let ironwood_funding = 100_000;
    let sapling_funding = 50_000;
    let mut net = MockNet::launch().await;
    let mut sender = net.client(HOSPITAL_MUSEUM, None).await;
    fund_client(
        &net,
        &sender,
        &[
            (PoolType::ORCHARD, ironwood_funding),
            (PoolType::SAPLING, sapling_funding),
        ],
        1,
    )
    .await;
    sender.sync_and_await().await.unwrap();
    check_client_balances!(sender, i: ironwood_funding o: 0 s: sapling_funding t: 0);

    let recipient = synthetic_wallet::external_address(PoolType::ORCHARD);
    let max_send_value = sender
        .max_send_value(
            ZcashAddress::try_from_encoded(&recipient).unwrap(),
            zip32::AccountId::ZERO,
        )
        .await
        .unwrap();
    assert!(
        max_send_value > Zatoshis::ZERO,
        "a funded wallet can send to a shielded address"
    );

    let one_zat = Zatoshis::const_from_u64(1);
    let past_max = (max_send_value + one_zat).unwrap();
    assert!(matches!(
        from_inputs::propose(&mut sender, vec![(&recipient, past_max.into_u64(), None)]).await,
        Err(ProposeSendError::Proposal(
            zcash_client_backend::data_api::error::Error::InsufficientFunds { .. }
        ))
    ));

    from_inputs::quick_send(
        &mut sender,
        vec![(&recipient, max_send_value.into_u64(), None)],
    )
    .await
    .unwrap();
    net.chain.write().await.mine_mempool();
    sender.sync_and_await().await.unwrap();

    check_client_balances!(sender, i: 0 o: 0 s: 0 t: 0);
}

/// Mock-chain twin of libtonode `slow::list_value_transfers_check_fees`
/// (live original kept as the control): a two-output cross-pool send to
/// the wallet's own transparent and sapling addresses costs the exact
/// composite ZIP-317 fee: 5_000 for the transparent output, 10_000 for
/// the orchard bundle view carrying the ironwood spend, 10_000 for the
/// sapling output pair, 10_000 for the ironwood change pair (ADR
/// 0007). Every pool balance lands where the arithmetic says. The
/// self-receipts arrive through real scanning of the mock blocks.
#[tokio::test]
async fn list_value_transfers_check_fees() {
    let mut net = MockNet::launch().await;
    let mut recipient = net.client(HOSPITAL_MUSEUM, None).await;
    let recipient_taddr = get_base_address(&recipient, PoolType::Transparent).await;
    let recipient_sapling =
        get_base_address(&recipient, PoolType::Shielded(ShieldedPool::Sapling)).await;
    fund_client(&net, &recipient, &[(PoolType::ORCHARD, 100_000)], 1).await;
    recipient.sync_and_await().await.unwrap();
    check_client_balances!(recipient, i: 100_000 o: 0 s: 0 t: 0);

    from_inputs::quick_send(
        &mut recipient,
        vec![
            (recipient_taddr.as_str(), 30_000, None),
            (recipient_sapling.as_str(), 30_000, None),
        ],
    )
    .await
    .unwrap();
    net.chain.write().await.mine_mempool();
    recipient.sync_and_await().await.unwrap();

    // 100_000 − 30_000 − 30_000 − 25_000 fee = 15_000 orchard change.
    check_client_balances!(recipient, i: 15_000 o: 0 s: 30_000 t: 30_000);
}

/// Mock-chain twin of libtonode
/// `slow::self_send_to_t_displays_as_one_transaction` (live original
/// kept as the control): mixed self-sends to the wallet's own
/// transparent, sapling, and orchard addresses (plus an incoming
/// mixed send mined in the same block) must each surface as ONE
/// transaction, so every transaction-summary txid is unique.
#[tokio::test]
async fn self_send_to_t_displays_as_one_transaction() {
    let mut net = MockNet::launch().await;
    let mut recipient = net.client(HOSPITAL_MUSEUM, None).await;
    let recipient_ua =
        get_base_address(&recipient, PoolType::Shielded(ShieldedPool::Orchard)).await;
    let recipient_taddr = get_base_address(&recipient, PoolType::Transparent).await;
    let recipient_zaddr =
        get_base_address(&recipient, PoolType::Shielded(ShieldedPool::Sapling)).await;

    fund_client(&net, &recipient, &[(PoolType::ORCHARD, 80_000)], 0).await;
    recipient.sync_and_await().await.unwrap();

    let sent_to_taddr_value = 5_000;
    let sent_to_zaddr_value = 11_000;
    let sent_to_self_orchard_value = 1_000;
    from_inputs::quick_send(
        &mut recipient,
        vec![(recipient_taddr.as_str(), sent_to_taddr_value, None)],
    )
    .await
    .unwrap();
    net.chain.write().await.mine_mempool();
    recipient.sync_and_await().await.unwrap();

    // The recipient's own mixed self-send and an incoming mixed send,
    // mined into the same block as on the live chain.
    from_inputs::quick_send(
        &mut recipient,
        vec![
            (recipient_taddr.as_str(), sent_to_taddr_value, None),
            (recipient_zaddr.as_str(), sent_to_zaddr_value, Some("foo")),
            (
                recipient_ua.as_str(),
                sent_to_self_orchard_value,
                Some("bar"),
            ),
        ],
    )
    .await
    .unwrap();
    let incoming = net
        .funding_transaction(vec![
            (recipient_taddr.as_str(), sent_to_taddr_value, None),
            (recipient_zaddr.as_str(), sent_to_zaddr_value, Some("foo2")),
            (
                recipient_ua.as_str(),
                sent_to_self_orchard_value,
                Some("bar2"),
            ),
        ])
        .await;
    {
        let mut chain = net.chain.write().await;
        chain.enter_mempool(incoming);
        chain.mine_mempool();
    }
    recipient.sync_and_await().await.unwrap();

    let txids: Vec<_> = recipient
        .transaction_summaries(false)
        .await
        .unwrap()
        .iter()
        .map(|summary| summary.txid)
        .collect();
    let unique: std::collections::HashSet<_> = txids.iter().collect();
    assert_eq!(
        unique.len(),
        txids.len(),
        "every self-send surfaces as exactly one transaction"
    );
}

/// Mock-chain twin of libtonode
/// `slow::send_to_transparent_and_sapling_maintain_balance` (live
/// original kept as the control): full transaction-summary pinning
/// across funding waves, cross-pool sends, and the
/// Transmitted-to-Confirmed transition of an unmined send.
///
/// One deliberate divergence from the live literals: the second
/// funding wave's fee is Some(2_000) here, not the live Some(20_000).
/// That fee belongs to the FAUCET's economics (its live note pool is
/// fragmented by earlier waves, and the live literals predate the
/// revision 2 marginal the mock chain is past. The mock faucet is fresh
/// each wave) and says nothing about the recipient behavior this test
/// protects.
#[tokio::test]
async fn send_to_transparent_and_sapling_maintain_balance() {
    use pepper_sync::keys::KeyId;
    use zcash_protocol::consensus::BlockHeight;
    use zingo_test_vectors::TEST_TXID;
    use zl_common::status::ConfirmationStatus;

    use crate::testutils::{
        assert_transaction_summary_equality, assert_transaction_summary_exists,
    };
    use crate::utils::conversion::txid_from_hex_encoded_str;
    use crate::wallet::output::SpendStatus;
    use crate::wallet::summary::data::Scope as SummaryScope;
    use crate::wallet::summary::data::{
        BasicNoteSummary, OutgoingNoteSummary, SendType, TransactionKind, TransactionSummary,
    };

    let recipient_initial_funds = 100_000_000;
    let mut net = MockNet::launch().await;
    let mut recipient = net.client(HOSPITAL_MUSEUM, None).await;
    let recipient_ua = get_base_address(&recipient, PoolType::IRONWOOD).await;
    // The external destinations: the abandon-art wallet's sapling UA and
    // first taddr, the same derivations the live faucet answers with.
    let external_sapling = synthetic_wallet::external_address(PoolType::SAPLING);
    let external_taddr = synthetic_wallet::external_address(PoolType::Transparent);

    // Funding at height 2, as in the live layout (one empty launch block).
    net.chain.write().await.mine_empty_blocks(1);
    fund(
        &net,
        vec![(&recipient_ua, recipient_initial_funds, None)],
        0,
    )
    .await;
    recipient.sync_and_await().await.unwrap();

    let placeholder_txid = txid_from_hex_encoded_str(TEST_TXID).unwrap();
    let summary_orchard_receipt = TransactionSummary {
        txid: placeholder_txid,
        datetime: 0,
        status: ConfirmationStatus::Confirmed(BlockHeight::from_u32(2)),
        blockheight: BlockHeight::from_u32(2),
        kind: TransactionKind::Received,
        value: recipient_initial_funds,
        fee: Some(2_000),
        zec_price: None,
        pools_sent_from: vec![],
        ironwood_notes: vec![BasicNoteSummary::from_parts(
            recipient_initial_funds,
            SpendStatus::Spent(placeholder_txid),
            0,
            None,
            KeyId {
                account_id: zip32::AccountId::ZERO,
                scope: zip32::Scope::External,
            },
        )],
        orchard_notes: vec![],
        sapling_notes: vec![],
        transparent_coins: vec![],
        outgoing_ironwood_notes: vec![],
        outgoing_orchard_notes: vec![],
        outgoing_sapling_notes: vec![],
        outgoing_transparent_coins: vec![],
        op_return_data: vec![],
    };

    // Send to external sapling, mined at height 3.
    let first_send_to_sapling = 20_000;
    from_inputs::quick_send(
        &mut recipient,
        vec![(&external_sapling, first_send_to_sapling, None)],
    )
    .await
    .unwrap();
    net.chain.write().await.mine_mempool();
    recipient.sync_and_await().await.unwrap();
    let summary_external_sapling = TransactionSummary {
        txid: placeholder_txid,
        datetime: 0,
        status: ConfirmationStatus::Confirmed(BlockHeight::from_u32(3)),
        blockheight: BlockHeight::from_u32(3),
        kind: TransactionKind::Sent(SendType::Send),
        value: first_send_to_sapling,
        fee: Some(20_000),
        zec_price: None,
        pools_sent_from: vec![PoolType::IRONWOOD],
        ironwood_notes: vec![BasicNoteSummary::from_parts(
            99_960_000,
            SpendStatus::TransmittedSpent(placeholder_txid),
            0,
            None,
            KeyId {
                account_id: zip32::AccountId::ZERO,
                scope: zip32::Scope::Internal,
            },
        )],
        orchard_notes: vec![],
        sapling_notes: vec![],
        transparent_coins: vec![],
        outgoing_ironwood_notes: vec![],
        outgoing_orchard_notes: vec![],
        outgoing_sapling_notes: vec![OutgoingNoteSummary {
            output_index: 0,
            value: first_send_to_sapling,
            memo: None,
            recipient: "zregtestsapling1sa4rckrf4zs6ny3l3ljnezupacvxfnjjn90lpeaa4ddtjeyww2ypzqr3jxfsta3t8dn3jk8cm4f".to_string(),
            recipient_unified_address: Some("uregtest183rtm3qhxxermx3nxwa706va0xnypt3td648tayetchlp28hue08vrcnwq02ryyk5rh3y0xhftay8a5ynjdg8kr3juq5x0d9ygd5ffht".to_string()),
            account_id: zip32::AccountId::ZERO,
            scope: SummaryScope::from(zip32::Scope::External),
        }],
        outgoing_transparent_coins: vec![],
        op_return_data: vec![],
    };

    // Send to external transparent, left in the mempool: Transmitted,
    // targeting height 4.
    let first_send_to_transparent = 20_000;
    let summary_external_transparent = TransactionSummary {
        txid: placeholder_txid,
        datetime: 0,
        status: ConfirmationStatus::Transmitted(BlockHeight::from_u32(4)),
        blockheight: BlockHeight::from_u32(4),
        kind: TransactionKind::Sent(SendType::Send),
        value: first_send_to_transparent,
        fee: Some(15_000),
        zec_price: None,
        pools_sent_from: vec![PoolType::IRONWOOD],
        ironwood_notes: vec![BasicNoteSummary::from_parts(
            99_925_000,
            SpendStatus::Unspent,
            0,
            None,
            KeyId {
                account_id: zip32::AccountId::ZERO,
                scope: zip32::Scope::Internal,
            },
        )],
        orchard_notes: vec![],
        sapling_notes: vec![],
        transparent_coins: vec![],
        outgoing_ironwood_notes: vec![],
        outgoing_orchard_notes: vec![],
        outgoing_sapling_notes: vec![],
        outgoing_transparent_coins: vec![],
        op_return_data: vec![],
    };
    from_inputs::quick_send(
        &mut recipient,
        vec![(&external_taddr, first_send_to_transparent, None)],
    )
    .await
    .unwrap();

    assert_transaction_summary_equality(
        &recipient.transaction_summaries(false).await.unwrap().0[0],
        &summary_orchard_receipt,
    );
    assert_transaction_summary_equality(
        &recipient.transaction_summaries(false).await.unwrap().0[1],
        &summary_external_sapling,
    );
    assert_transaction_summary_equality(
        &recipient.transaction_summaries(false).await.unwrap().0[2],
        &summary_external_transparent,
    );

    // Mid-flight balances: everything sits in the unmined send's change.
    let expected_funds = recipient_initial_funds
        - first_send_to_sapling
        - 20_000
        - first_send_to_transparent
        - 15_000;
    {
        let recipient_wallet = recipient.wallet();
        let recipient_wallet = recipient_wallet.read().await;
        assert_eq!(
            recipient_wallet
                .unconfirmed_balance::<IronwoodNote>(zip32::AccountId::ZERO)
                .unwrap(),
            expected_funds.try_into().unwrap()
        );
        assert_eq!(
            recipient_wallet
                .confirmed_balance::<IronwoodNote>(zip32::AccountId::ZERO)
                .unwrap(),
            0.try_into().unwrap()
        );
    }

    // The pending transparent send confirms at height 4.
    net.chain.write().await.mine_mempool();
    recipient.sync_and_await().await.unwrap();

    // Second funding wave, with a memo, at height 5.
    let recipient_second_funding = 1_000_000;
    fund(
        &net,
        vec![(
            &recipient_ua,
            recipient_second_funding,
            Some("Second wave incoming"),
        )],
        0,
    )
    .await;
    recipient.sync_and_await().await.unwrap();
    let summary_orchard_receipt_2 = TransactionSummary {
        txid: placeholder_txid,
        datetime: 0,
        status: ConfirmationStatus::Confirmed(BlockHeight::from_u32(5)),
        blockheight: BlockHeight::from_u32(5),
        kind: TransactionKind::Received,
        value: recipient_second_funding,
        // The documented divergence: the mock faucet is fresh, so its
        // funding send is the plain two-action 10_000, not the live
        // fragmented-faucet 20_000.
        fee: Some(2_000),
        zec_price: None,
        pools_sent_from: vec![],
        ironwood_notes: vec![BasicNoteSummary::from_parts(
            recipient_second_funding,
            SpendStatus::Spent(placeholder_txid),
            0,
            Some("Second wave incoming".to_string()),
            KeyId {
                account_id: zip32::AccountId::ZERO,
                scope: zip32::Scope::External,
            },
        )],
        orchard_notes: vec![],
        sapling_notes: vec![],
        transparent_coins: vec![],
        outgoing_ironwood_notes: vec![],
        outgoing_orchard_notes: vec![],
        outgoing_sapling_notes: vec![],
        outgoing_transparent_coins: vec![],
        op_return_data: vec![],
    };

    // Second wave of external sends: transparent and sapling mined into
    // the same block, height 6.
    let second_send_to_transparent = 20_000;
    let second_send_to_sapling = 20_000;
    from_inputs::quick_send(
        &mut recipient,
        vec![(&external_taddr, second_send_to_transparent, None)],
    )
    .await
    .unwrap();
    from_inputs::quick_send(
        &mut recipient,
        vec![(&external_sapling, second_send_to_sapling, None)],
    )
    .await
    .unwrap();
    net.chain.write().await.mine_mempool();
    recipient.sync_and_await().await.unwrap();
    let summary_external_transparent_2 = TransactionSummary {
        txid: placeholder_txid,
        datetime: 0,
        status: ConfirmationStatus::Confirmed(BlockHeight::from_u32(6)),
        blockheight: BlockHeight::from_u32(6),
        kind: TransactionKind::Sent(SendType::Send),
        value: second_send_to_transparent,
        fee: Some(15_000),
        zec_price: None,
        pools_sent_from: vec![PoolType::IRONWOOD],
        ironwood_notes: vec![BasicNoteSummary::from_parts(
            965_000,
            SpendStatus::Spent(placeholder_txid),
            0,
            None,
            KeyId {
                account_id: zip32::AccountId::ZERO,
                scope: zip32::Scope::Internal,
            },
        )],
        orchard_notes: vec![],
        sapling_notes: vec![],
        transparent_coins: vec![],
        outgoing_ironwood_notes: vec![],
        outgoing_orchard_notes: vec![],
        outgoing_sapling_notes: vec![],
        outgoing_transparent_coins: vec![],
        op_return_data: vec![],
    };
    let summary_external_sapling_2 = TransactionSummary {
        txid: placeholder_txid,
        datetime: 0,
        status: ConfirmationStatus::Confirmed(BlockHeight::from_u32(6)),
        blockheight: BlockHeight::from_u32(6),
        kind: TransactionKind::Sent(SendType::Send),
        value: second_send_to_sapling,
        fee: Some(20_000),
        zec_price: None,
        pools_sent_from: vec![PoolType::IRONWOOD],
        ironwood_notes: vec![BasicNoteSummary::from_parts(
            99_885_000,
            SpendStatus::Unspent,
            0,
            None,
            KeyId {
                account_id: zip32::AccountId::ZERO,
                scope: zip32::Scope::Internal,
            },
        )],
        orchard_notes: vec![],
        sapling_notes: vec![],
        transparent_coins: vec![],
        outgoing_ironwood_notes: vec![],
        outgoing_orchard_notes: vec![],
        outgoing_sapling_notes: vec![OutgoingNoteSummary {
            output_index: 0,
            value: second_send_to_sapling,
            memo: None,
            recipient: "zregtestsapling1sa4rckrf4zs6ny3l3ljnezupacvxfnjjn90lpeaa4ddtjeyww2ypzqr3jxfsta3t8dn3jk8cm4f".to_string(),
            recipient_unified_address: Some("uregtest183rtm3qhxxermx3nxwa706va0xnypt3td648tayetchlp28hue08vrcnwq02ryyk5rh3y0xhftay8a5ynjdg8kr3juq5x0d9ygd5ffht".to_string()),
            account_id: zip32::AccountId::ZERO,
            scope: SummaryScope::from(zip32::Scope::External),
        }],
        outgoing_transparent_coins: vec![],
        op_return_data: vec![],
    };

    // Third external transparent, mined at height 7.
    let external_transparent_3 = 20_000;
    from_inputs::quick_send(
        &mut recipient,
        vec![(&external_taddr, external_transparent_3, None)],
    )
    .await
    .unwrap();
    net.chain.write().await.mine_mempool();
    recipient.sync_and_await().await.unwrap();
    let summary_external_transparent_3 = TransactionSummary {
        txid: placeholder_txid,
        datetime: 0,
        status: ConfirmationStatus::Confirmed(BlockHeight::from_u32(7)),
        blockheight: BlockHeight::from_u32(7),
        kind: TransactionKind::Sent(SendType::Send),
        value: external_transparent_3,
        fee: Some(15_000),
        zec_price: None,
        pools_sent_from: vec![PoolType::IRONWOOD],
        ironwood_notes: vec![BasicNoteSummary::from_parts(
            930_000,
            SpendStatus::Unspent,
            0,
            None,
            KeyId {
                account_id: zip32::AccountId::ZERO,
                scope: zip32::Scope::Internal,
            },
        )],
        orchard_notes: vec![],
        sapling_notes: vec![],
        transparent_coins: vec![],
        outgoing_ironwood_notes: vec![],
        outgoing_orchard_notes: vec![],
        outgoing_sapling_notes: vec![],
        outgoing_transparent_coins: vec![],
        op_return_data: vec![],
    };

    assert_transaction_summary_equality(
        &recipient.transaction_summaries(false).await.unwrap().0[3],
        &summary_orchard_receipt_2,
    );
    // Two sends share height 6, so summary order within the block is
    // not pinned; assert existence as the live test does.
    assert_transaction_summary_exists(&recipient, &summary_external_transparent_2).await;
    assert_transaction_summary_exists(&recipient, &summary_external_sapling_2).await;
    assert_transaction_summary_equality(
        &recipient.transaction_summaries(false).await.unwrap().0[6],
        &summary_external_transparent_3,
    );

    let second_wave_expected_funds = expected_funds + recipient_second_funding
        - second_send_to_sapling
        - second_send_to_transparent
        - external_transparent_3
        - 50_000;
    assert_eq!(
        recipient
            .wallet()
            .read()
            .await
            .confirmed_balance::<IronwoodNote>(zip32::AccountId::ZERO)
            .unwrap(),
        second_wave_expected_funds.try_into().unwrap(),
    );
}

/// Mock-chain twin of libtonode `slow::from_t_z_o_tz_to_zo_tzo_to_orchard`
/// (live original kept as the control): the full pool-promotion ledger,
/// every funding source and self-send combination, two shields, exact
/// per-step balances, and the cumulative confirmed-fee total, driven
/// through real scanning of the mock chain.
///
/// The `darkside_test` hazard of zingolabs/zingolib#2447 is gone: that
/// subtractive feature compiled out the transparent-address discovery
/// this test's funding depends on whenever feature unification enabled
/// it in multi-package builds, and the feature and its gates are now
/// deleted. The test stays ignored for an unrelated reason: its ledger
/// predates V6 and every step needs re-deriving per ADR 0009.
#[ignore = "The ledger's fees and amounts predate V6. Re-derive every step per ADR 0009 \
            before un-ignoring (step 10 under-drains, stranding 10_000 in sapling, because \
            V6's two-bundle fees lead the planner to leave the sapling note unspent)"]
#[tokio::test]
async fn from_t_z_o_tz_to_zo_tzo_to_orchard() {
    use crate::lightclient::error::{LightClientError, SendError};
    use crate::testutils::lightclient::get_fees_paid_by_client;
    use crate::wallet::error::ProposeSendError;
    use zcash_protocol::value::Zatoshis;

    let mut net = MockNet::launch().await;
    let mut client = net.client(HOSPITAL_MUSEUM, None).await;
    let pmc_unified = get_base_address(&client, PoolType::Shielded(ShieldedPool::Orchard)).await;
    let pmc_taddr = get_base_address(&client, PoolType::Transparent).await;
    let pmc_sapling = get_base_address(&client, PoolType::Shielded(ShieldedPool::Sapling)).await;

    net.chain.write().await.mine_empty_blocks(1);

    macro_rules! bump_and_check {
        (o: $o:tt i: $i:tt s: $s:tt t: $t:tt) => {
            net.chain.write().await.mine_mempool();
            client.sync_and_await().await.unwrap();
            check_client_balances!(client, i: $i o:$o s:$s t:$t);
        };
    }

    let mut total_expected_fee = 0;
    // 1 receive 50_000 transparent. Expanded rather than using
    // bump_and_check so a failure surfaces the mock's taddr-request
    // ledger and the wallet's record count (nextest shows this stderr
    // only when the test fails).
    fund(&net, vec![(&pmc_taddr, 50_000, None)], 0).await;
    net.chain.write().await.mine_mempool();
    client.sync_and_await().await.unwrap();
    {
        let chain = net.chain.read().await;
        eprintln!("step-1 diagnostics: mock tip {}", chain.tip());
        eprintln!("taddr requests served: {:#?}", chain.taddr_request_log());
        let wallet = client.wallet();
        let wallet = wallet.read().await;
        eprintln!("wallet transactions: {}", wallet.wallet_transactions.len());
    }
    check_client_balances!(client, i: 0 o: 0 s: 0 t: 50_000);
    assert_eq!(get_fees_paid_by_client(&client).await, total_expected_fee);

    // 2 shield 50_000 transparent to orchard: 15_000 (1 t-in, 2 orchard)
    client.quick_shield(zip32::AccountId::ZERO).await.unwrap();
    bump_and_check!(o: 0 i: 35_000 s: 0 t: 0);
    total_expected_fee += 15_000;
    assert_eq!(get_fees_paid_by_client(&client).await, total_expected_fee);

    // 3 receive 50_000 sapling
    fund(&net, vec![(&pmc_sapling, 50_000, None)], 0).await;
    bump_and_check!(o: 0 i: 35_000 s: 50_000 t: 0);
    assert_eq!(get_fees_paid_by_client(&client).await, total_expected_fee);

    // 4 migrate sapling to orchard: 20_000 (2 sapling, 2 orchard)
    from_inputs::quick_send(&mut client, vec![(&pmc_unified, 30_000, None)])
        .await
        .unwrap();
    bump_and_check!(o: 0 i: 65_000 s: 0 t: 0);
    total_expected_fee += 20_000;
    assert_eq!(get_fees_paid_by_client(&client).await, total_expected_fee);

    // 5 orchard self-send: 10_000
    from_inputs::quick_send(&mut client, vec![(&pmc_unified, 55_000, None)])
        .await
        .unwrap();
    bump_and_check!(o: 0 i: 55_000 s: 0 t: 0);
    total_expected_fee += 10_000;
    assert_eq!(get_fees_paid_by_client(&client).await, total_expected_fee);

    // 6 orchard to own transparent and sapling: 25_000
    from_inputs::quick_send(
        &mut client,
        vec![(&pmc_taddr, 10_000, None), (&pmc_sapling, 10_000, None)],
    )
    .await
    .unwrap();
    bump_and_check!(o: 0 i: 10_000 s: 10_000 t: 10_000);
    total_expected_fee += 25_000;
    assert_eq!(get_fees_paid_by_client(&client).await, total_expected_fee);

    // 7 receive 500_000 transparent
    fund(&net, vec![(&pmc_taddr, 500_000, None)], 0).await;
    bump_and_check!(o: 0 i: 10_000 s: 10_000 t: 510_000);
    assert_eq!(get_fees_paid_by_client(&client).await, total_expected_fee);

    // 8 shield both coins: 20_000 (2 t-in, 2 orchard)
    client.quick_shield(zip32::AccountId::ZERO).await.unwrap();
    bump_and_check!(o: 0 i: 500_000 s: 10_000 t: 0);
    total_expected_fee += 20_000;
    assert_eq!(get_fees_paid_by_client(&client).await, total_expected_fee);

    // 9 orchard self-send: 10_000
    from_inputs::quick_send(&mut client, vec![(&pmc_unified, 30_000, None)])
        .await
        .unwrap();
    bump_and_check!(o: 0 i: 490_000 s: 10_000 t: 0);
    total_expected_fee += 10_000;
    assert_eq!(get_fees_paid_by_client(&client).await, total_expected_fee);

    // 10 ironwood demoted to own transparent, sapling stays put: 15_000
    from_inputs::quick_send(&mut client, vec![(&pmc_taddr, 465_000, None)])
        .await
        .unwrap();
    bump_and_check!(o: 0 i: 10_000 s: 10_000 t: 465_000);
    total_expected_fee += 15_000;
    assert_eq!(get_fees_paid_by_client(&client).await, total_expected_fee);

    // 10b transparent-to-transparent is refused: transparent funds are
    // not send-spendable, and the 20_000 shielded leftover cannot pay
    // the 10_000 payment plus its 25_000 fee.
    match from_inputs::quick_send(&mut client, vec![(&pmc_taddr, 10_000, None)]).await {
        Err(LightClientError::SendError(SendError::ProposeSendError(
            ProposeSendError::Proposal(
                zcash_client_backend::data_api::error::Error::InsufficientFunds {
                    available,
                    required,
                },
            ),
        ))) => {
            assert_eq!(available, Zatoshis::from_u64(20_000).unwrap());
            assert_eq!(required, Zatoshis::from_u64(35_000).unwrap());
        }
        other => panic!("expected InsufficientFunds, got {other:?}"),
    }
    bump_and_check!(o: 0 i: 10_000 s: 10_000 t: 465_000);
    assert_eq!(get_fees_paid_by_client(&client).await, total_expected_fee);

    // 11 transparent-to-sapling likewise refused.
    match from_inputs::quick_send(&mut client, vec![(&pmc_sapling, 50_000, None)]).await {
        Err(LightClientError::SendError(SendError::ProposeSendError(
            ProposeSendError::Proposal(
                zcash_client_backend::data_api::error::Error::InsufficientFunds {
                    available,
                    required,
                },
            ),
        ))) => {
            assert_eq!(available, Zatoshis::from_u64(20_000).unwrap());
            assert_eq!(required, Zatoshis::from_u64(70_000).unwrap());
        }
        other => panic!("expected InsufficientFunds, got {other:?}"),
    }
    bump_and_check!(o: 0 i: 10_000 s: 10_000 t: 465_000);
    assert_eq!(get_fees_paid_by_client(&client).await, total_expected_fee);

    // 12 shield: 15_000 (1 t-in, the ironwood pair)
    client.quick_shield(zip32::AccountId::ZERO).await.unwrap();
    bump_and_check!(o: 0 i: 460_000 s: 10_000 t: 0);
    total_expected_fee += 15_000;
    assert_eq!(get_fees_paid_by_client(&client).await, total_expected_fee);

    // 13 ironwood to own sapling: 20_000
    from_inputs::quick_send(&mut client, vec![(&pmc_sapling, 10_000, None)])
        .await
        .unwrap();
    bump_and_check!(o: 0 i: 430_000 s: 20_000 t: 0);
    total_expected_fee += 20_000;
    assert_eq!(get_fees_paid_by_client(&client).await, total_expected_fee);

    // 14 ironwood self-send: 10_000
    from_inputs::quick_send(&mut client, vec![(&pmc_unified, 20_000, None)])
        .await
        .unwrap();
    bump_and_check!(o: 0 i: 420_000 s: 20_000 t: 0);
    total_expected_fee += 10_000;
    assert_eq!(get_fees_paid_by_client(&client).await, total_expected_fee);

    // 15 sapling + ironwood to own sapling, not an exact drain: 20_000
    from_inputs::quick_send(&mut client, vec![(&pmc_sapling, 400_000, None)])
        .await
        .unwrap();
    bump_and_check!(o: 0 i: 20_000 s: 400_000 t: 0);
    total_expected_fee += 20_000;
    assert_eq!(get_fees_paid_by_client(&client).await, total_expected_fee);

    // 16 sapling self-send: 10_000
    from_inputs::quick_send(&mut client, vec![(&pmc_sapling, 350_000, None)])
        .await
        .unwrap();
    bump_and_check!(o: 0 i: 20_000 s: 390_000 t: 0);
    total_expected_fee += 10_000;
    assert_eq!(get_fees_paid_by_client(&client).await, total_expected_fee);
}

/// Deterministic reproduction of issue #2450 (no live original: the
/// live shape is a load-dependent flake, three libtonode tests
/// failing whenever a slow validator response crosses the wallet's
/// send timeout). The first submission is accepted into the mock
/// mempool but its response is lost. The wallet's retry then receives
/// the validator's duplicate rejection, verbatim as zingod surfaces it.
/// That rejection is proof of successful
/// transmission: the send must return Ok, the transaction must not be
/// marked Failed, and it must confirm with ordinary balance
/// arithmetic.
#[tokio::test]
async fn send_survives_lost_response_and_duplicate_rejection() {
    use crate::testutils::mock_indexer::LostSendDestination;
    use zl_common::status::ConfirmationStatus;

    let mut net = MockNet::launch().await;
    let mut recipient = net.client(HOSPITAL_MUSEUM, None).await;
    recipient.set_transmit_retry_interval(std::time::Duration::ZERO);
    fund_client(&net, &recipient, &[(PoolType::ORCHARD, 100_000)], 1).await;
    recipient.sync_and_await().await.unwrap();
    check_client_balances!(recipient, i: 100_000 o: 0 s: 0 t: 0);

    net.chain.write().await.lose_next_send_response = Some(LostSendDestination::Mempool);

    let txids = from_inputs::quick_send(
        &mut recipient,
        vec![(
            &synthetic_wallet::external_address(PoolType::ORCHARD),
            20_000,
            None,
        )],
    )
    .await
    .expect("a duplicate-in-mempool rejection proves transmission succeeded");

    // The wallet must not record the live transaction as Failed.
    {
        let wallet = recipient.wallet().read().await;
        for txid in txids.iter() {
            let status = wallet
                .wallet_transactions
                .get(txid)
                .expect("the transmitted transaction stays in the wallet")
                .status();
            assert!(
                !matches!(status, ConfirmationStatus::Failed(_)),
                "transaction {txid} marked Failed while live in the mempool"
            );
        }
    }

    net.chain.write().await.mine_mempool();
    recipient.sync_and_await().await.unwrap();
    // Identical arithmetic to `funded_send_confirms_on_the_mock_chain`:
    // the lost response and duplicate rejection must not perturb it.
    check_client_balances!(recipient, i: 70_000 o: 0 s: 0 t: 0);
}

/// Twin of [`send_survives_lost_response_and_duplicate_rejection`] for
/// the validator's earlier phase: the lost-response submission is
/// still in the download/verification queue when the retry arrives, so
/// the rejection reads "transaction dropped because it is already
/// queued for download" (zebra's pre-acceptance duplicate check),
/// observed live in the 2026-07-11 container runs, where verification
/// lagged the send by seconds under load. That rejection proves
/// delivery but not minability, so the wallet must hold success until
/// its probes see the storage-backed mempool rejection, and only then
/// return Ok, keeping send-Ok ⇒ minable-now. The mock answers two
/// queued rejections before promoting, so the probe loop is exercised
/// deterministically. Mining immediately after the send must therefore
/// confirm the transaction.
#[tokio::test]
async fn send_survives_lost_response_and_queued_duplicate_rejection() {
    use crate::testutils::mock_indexer::LostSendDestination;
    use zl_common::status::ConfirmationStatus;

    let mut net = MockNet::launch().await;
    let mut recipient = net.client(HOSPITAL_MUSEUM, None).await;
    recipient.set_transmit_retry_interval(std::time::Duration::ZERO);
    fund_client(&net, &recipient, &[(PoolType::ORCHARD, 100_000)], 1).await;
    recipient.sync_and_await().await.unwrap();
    check_client_balances!(recipient, i: 100_000 o: 0 s: 0 t: 0);

    {
        let mut chain = net.chain.write().await;
        chain.lose_next_send_response = Some(LostSendDestination::DownloadQueue);
        chain.queued_rejections_before_promotion = 2;
    }

    let txids = from_inputs::quick_send(
        &mut recipient,
        vec![(
            &synthetic_wallet::external_address(PoolType::ORCHARD),
            20_000,
            None,
        )],
    )
    .await
    .expect("probing resubmissions reach the storage-backed verdict");

    // The wallet must not record the delivered transaction as Failed.
    {
        let wallet = recipient.wallet().read().await;
        for txid in txids.iter() {
            let status = wallet
                .wallet_transactions
                .get(txid)
                .expect("the transmitted transaction stays in the wallet")
                .status();
            assert!(
                !matches!(status, ConfirmationStatus::Failed(_)),
                "transaction {txid} marked Failed while queued for download"
            );
        }
    }

    // send-Ok means minable NOW: mining immediately (the very race
    // that broke test_scanning_in_watch_only_mode live) must include
    // the transaction, with no verification-delay allowance.
    net.chain.write().await.mine_mempool();
    recipient.sync_and_await().await.unwrap();
    check_client_balances!(recipient, i: 70_000 o: 0 s: 0 t: 0);
}

/// A failed transmit inside a note-splitting round must not leave any
/// transaction stranded in `Calculated`. The immediate migration sibling
/// (`migrate_immediately`) fails every unsent transaction so the
/// notes it reserved become spendable again. The split round in
/// `migrate_to_ironwood` must enforce the same invariant, or the
/// transactions queued behind the failing one keep their notes marked
/// spent by transactions that never reached the network, and a replan
/// silently excludes that value until expiry self-heals it (~40 blocks
/// plus a sync).
///
/// Setup: 17 fabricated legacy-Orchard (V2) notes make the provisional
/// planner (16-action total budget) emit a first reduction round of several
/// merge transactions — more than one, so a failure of the first can strand
/// the rest. The mock indexer's lost-response fault plus an
/// effectively-infinite download-queue rejection budget makes the FIRST
/// submission fail deterministically after the wallet's probe budget. The
/// transactions behind it must not stay stranded.
#[tokio::test]
async fn failed_split_round_transmit_strands_calculated_transactions() {
    use zcash_primitives::transaction::TxId;
    use zip32::AccountId;

    use pepper_sync::wallet::{OrchardNote, OutputInterface as _};
    use zl_common::status::ConfirmationStatus;

    use crate::testutils::mock_indexer::LostSendDestination;
    use crate::testutils::synthetic_wallet::inject_confirmed_orchard_notes;

    const NOTES: u32 = 17;
    const NOTE_VALUE: u64 = 120_000;
    const TIP: u32 = 41;

    // A real mock-net client, synced over an empty chain so the wallet
    // carries genuine wallet blocks and scan state, then handed 34
    // spendable legacy-Orchard notes whose nullifiers are really derived,
    // so pepper-sync's spend detection marks them when the round spends
    // them.
    let mut net = MockNet::launch().await;
    {
        let mut chain = net.chain.write().await;
        chain.rules.anchors = false;
        chain.mine_empty_blocks(TIP);
    }
    let mut client = net.client(HOSPITAL_MUSEUM, None).await;
    client.set_transmit_retry_interval(std::time::Duration::ZERO);
    client
        .sync_and_await()
        .await
        .expect("initial sync succeeds");
    {
        let wallet_lock = client.wallet().clone();
        let mut wallet = wallet_lock.write().await;
        inject_confirmed_orchard_notes(&mut wallet, NOTES, NOTE_VALUE, TIP);
    }

    // Arm the deterministic transmit failure: the first send's response is
    // lost while the bytes sit in the validator's download queue, and the
    // queue never promotes, so every duplicate probe is rejected until the
    // wallet's probe budget is exhausted and it marks that transaction
    // Failed and errors out of transmit_transactions.
    {
        let mut chain = net.chain.write().await;
        chain.lose_next_send_response = Some(LostSendDestination::DownloadQueue);
        chain.queued_rejections_before_promotion = u8::MAX;
    }

    let err = client
        .migrate_to_ironwood(AccountId::ZERO)
        .await
        .expect_err("the first split transaction's transmit fails");
    eprintln!("migrate_to_ironwood returned: {err:?}");

    // Diagnostics and precondition: the round must have reached the
    // transmit stage (exactly one transaction Failed there).
    let wallet = client.wallet().read().await;
    let mut failed = Vec::new();
    let mut calculated = Vec::new();
    for tx in wallet.wallet_transactions.values() {
        match tx.status() {
            ConfirmationStatus::Calculated(_) => {
                let spent_inputs: Vec<(TxId, u64)> = wallet
                    .wallet_transactions
                    .values()
                    .flat_map(OrchardNote::transaction_outputs)
                    .filter(|note| note.spending_transaction() == Some(tx.txid()))
                    .map(|note| (note.output_id().txid(), note.value()))
                    .collect();
                eprintln!(
                    "stranded Calculated transaction {} spends {} notes still \
                     marked spent: {spent_inputs:?}",
                    tx.txid(),
                    spent_inputs.len(),
                );
                calculated.push(tx.txid());
            }
            ConfirmationStatus::Failed(_) => failed.push(tx.txid()),
            _ => (),
        }
    }
    assert!(
        !failed.is_empty(),
        "precondition: the transmit stage must have failed the first split \
         transaction (otherwise this test failed before transmit)"
    );

    // The invariant the immediate migration path enforces (fail_unsent_transactions) and
    // the split path must too: after a failed round, nothing may remain
    // Calculated. Its notes would stay spent by transactions that will
    // never transmit, and a replan silently excludes them.
    assert!(
        calculated.is_empty(),
        "a failed note-split round stranded {} transaction(s) in Calculated \
         with their input notes marked spent: {calculated:?}",
        calculated.len()
    );
}

/// Wallet settings for continuous sync: `shutdown_on_completion` unset.
fn continuous_sync_wallet_settings() -> crate::wallet::WalletSettings {
    let mut settings = crate::testutils::default_test_wallet_settings();
    settings.sync_config.shutdown_on_completion = false;
    settings
}

/// `sync_to_tip_and_await` returns at the chain tip when the wallet is
/// configured for continuous sync, and leaves the stored setting unchanged.
#[tokio::test]
async fn sync_to_tip_and_await_returns_under_continuous_sync() {
    let mut net = MockNet::launch().await;
    net.chain.write().await.mine_empty_blocks(10);
    let mut client = net
        .client(HOSPITAL_MUSEUM, Some(continuous_sync_wallet_settings()))
        .await;

    tokio::time::timeout(
        std::time::Duration::from_secs(60),
        client.sync_to_tip_and_await(),
    )
    .await
    .expect("sync returns at the chain tip")
    .expect("sync succeeds");

    assert_eq!(
        client.sync_mode(),
        pepper_sync::wallet::SyncMode::NotRunning
    );
    assert!(
        !client
            .wallet()
            .read()
            .await
            .wallet_settings
            .sync_config
            .shutdown_on_completion,
        "the stored sync config must not be modified"
    );
}

/// `sync_to_tip_and_await` stops a running continuous sync, then syncs to
/// the chain tip and returns.
#[tokio::test]
async fn sync_to_tip_and_await_stops_running_continuous_sync() {
    let mut net = MockNet::launch().await;
    net.chain.write().await.mine_empty_blocks(10);
    let mut client = net
        .client(HOSPITAL_MUSEUM, Some(continuous_sync_wallet_settings()))
        .await;
    client.sync().await.expect("continuous sync launches");

    tokio::time::timeout(
        std::time::Duration::from_secs(60),
        client.sync_to_tip_and_await(),
    )
    .await
    .expect("sync returns at the chain tip")
    .expect("sync succeeds");

    assert_eq!(
        client.sync_mode(),
        pepper_sync::wallet::SyncMode::NotRunning
    );
}

/// Transparent address discovery only covers blocks up to the transparent scan floor, the chain height at the start of
/// the sync session. Transparent funds received in a block mined during a continuous sync session are only detected
/// if transparent data is requested in the compact blocks above the floor, as the mock, like a real server, only
/// serves the data of the requested pools.
#[tokio::test]
async fn transparent_funds_mined_during_sync_session_are_detected() {
    let mut net = MockNet::launch().await;
    net.chain.write().await.mine_empty_blocks(10);
    let mut client = net
        .client(HOSPITAL_MUSEUM, Some(continuous_sync_wallet_settings()))
        .await;
    let taddr = get_base_address(&client, PoolType::Transparent).await;
    // built before the sync session launches, as proving blocks the test runtime's only thread and would starve the
    // session's requests past their timeouts.
    let funding = net.funding_transaction(vec![(&taddr, 50_000, None)]).await;

    client.sync().await.expect("continuous sync launches");

    // the first sync status is published after the session has fetched the chain height, setting the floor.
    tokio::time::timeout(
        std::time::Duration::from_secs(60),
        client.subscribe_sync_status().wait_for(Option::is_some),
    )
    .await
    .expect("sync publishes its status")
    .expect("sync status channel open");

    // mined directly into a block, bypassing the mempool, so the funds can only be detected from the compact block.
    {
        let mut chain = net.chain.write().await;
        chain.mine_block(vec![funding]);
        chain.mine_empty_blocks(1);
    }

    tokio::time::timeout(std::time::Duration::from_secs(60), async {
        loop {
            if let crate::data::PollReport::Ready(result) = client.poll_sync() {
                panic!("sync returned before the transparent funds were detected: {result:?}");
            }
            let transparent_balance = client
                .account_balance(zip32::AccountId::ZERO)
                .await
                .unwrap()
                .confirmed_transparent_balance
                .unwrap()
                .into_u64();
            if transparent_balance == 50_000 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("transparent funds mined during the sync session are detected");

    client.stop_sync().unwrap();
    client.await_sync().await.unwrap();
}

/// Blocks mined during a continuous sync session are above the transparent scan floor, so transparent address
/// discovery has not covered them, and the session may end before scanning them. The transparent address discovery
/// of the next session searches from the floor of the previous session, so transparent funds in those blocks are
/// detected.
///
/// The fetch of the new blocks is held so the first session is stopped before scanning them. More blocks than the
/// re-org allowance are mined above the funds, so they are below the blocks address discovery searches in case of
/// re-org.
#[tokio::test]
async fn transparent_funds_in_blocks_unscanned_by_previous_sync_session_are_detected() {
    use crate::testutils::mock_indexer::{Fault, Rpc};

    const INITIAL_CHAIN_HEIGHT: u32 = 10;
    const BLOCKS_MINED_ABOVE_FUNDS: u32 = pepper_sync::sync::MAX_REORG_ALLOWANCE + 50;
    const FETCH_HOLD: std::time::Duration = std::time::Duration::from_secs(5);

    let mut net = MockNet::launch().await;
    net.chain
        .write()
        .await
        .mine_empty_blocks(INITIAL_CHAIN_HEIGHT);
    let mut client = net
        .client(HOSPITAL_MUSEUM, Some(continuous_sync_wallet_settings()))
        .await;
    let taddr = get_base_address(&client, PoolType::Transparent).await;
    client.sync().await.expect("continuous sync launches");
    wait_until_scanned_to(&client, INITIAL_CHAIN_HEIGHT).await;

    net.chain
        .write()
        .await
        .faults
        .inject(Rpc::BlockRange, Fault::Delay(FETCH_HOLD));
    // mined directly into a block, bypassing the mempool, so the funds can only be detected by address discovery or
    // from the compact block.
    fund(&net, vec![(&taddr, 50_000, None)], BLOCKS_MINED_ABOVE_FUNDS).await;
    let chain_height = net.chain.read().await.tip();
    tokio::time::timeout(std::time::Duration::from_secs(60), async {
        while client.latest_sync_status().is_none_or(|status| {
            status.scan_ranges.last().is_none_or(|range| {
                range.block_range().end != BlockHeight::from_u32(chain_height + 1)
            })
        }) {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the sync session creates the scan range of the new blocks");
    client.stop_sync().unwrap();
    client.await_sync().await.unwrap();
    assert_eq!(
        client
            .wallet()
            .read()
            .await
            .sync_state
            .fully_scanned_height(),
        Some(BlockHeight::from_u32(INITIAL_CHAIN_HEIGHT)),
        "the sync session is stopped before the new blocks are scanned"
    );

    client.sync_to_tip_and_await().await.unwrap();

    check_client_balances!(client, i: 0 o: 0 s: 0 t: 50_000);
}

/// How a continuous sync session learns that the block at its chain tip was re-orged away.
enum ReorgDetection {
    /// The chain is extended past the wallet's height before the session next checks for new blocks. The continuity
    /// check of the new blocks detects the re-org.
    Continuity,
    /// The session checks for new blocks while the chain is shorter than the wallet's height and truncates the wallet
    /// to the chain height.
    LowerChainHeight,
}

/// Transparent funds are mined in the block at the chain height when a continuous sync session starts, so they are
/// found by transparent address discovery and their block sits at the transparent scan floor. The block is re-orged
/// away and the funding transaction is mined again at the same height.
///
/// Transparent address discovery is not performed again during the session, so the funds are only detected again if
/// the transparent scan floor is lowered for the compact block transparent data of the new block to be scanned.
///
/// Returns the client with the session stopped after scanning the new chain.
async fn transparent_funds_remined_at_transparent_scan_floor(
    reorg_detection: ReorgDetection,
) -> crate::lightclient::LightClient {
    const FUNDING_HEIGHT: u32 = 20;

    let mut net = MockNet::launch().await;
    net.chain
        .write()
        .await
        .mine_empty_blocks(FUNDING_HEIGHT - 1);
    let mut client = net
        .client(HOSPITAL_MUSEUM, Some(continuous_sync_wallet_settings()))
        .await;
    let taddr = get_base_address(&client, PoolType::Transparent).await;
    let funding = net.funding_transaction(vec![(&taddr, 50_000, None)]).await;
    net.chain.write().await.mine_block(vec![funding.clone()]);
    assert_eq!(net.chain.read().await.tip(), FUNDING_HEIGHT);

    client.sync().await.expect("continuous sync launches");
    wait_until_scanned_to(&client, FUNDING_HEIGHT).await;
    check_client_balances!(client, i: 0 o: 0 s: 0 t: 50_000);

    match reorg_detection {
        ReorgDetection::Continuity => {
            let mut chain = net.chain.write().await;
            chain.reorg_to(FUNDING_HEIGHT - 1);
            chain.mine_block(vec![funding]);
            chain.mine_empty_blocks(1);
        }
        ReorgDetection::LowerChainHeight => {
            net.chain.write().await.reorg_to(FUNDING_HEIGHT - 1);
            wait_until_scanned_to(&client, FUNDING_HEIGHT - 1).await;
            let mut chain = net.chain.write().await;
            chain.mine_block(vec![funding]);
            chain.mine_empty_blocks(1);
        }
    }
    wait_until_scanned_to(&client, FUNDING_HEIGHT + 1).await;
    client.stop_sync().unwrap();
    client.await_sync().await.unwrap();

    client
}

#[tokio::test]
async fn transparent_funds_remined_at_transparent_scan_floor_are_detected_after_continuity_reorg() {
    let client =
        transparent_funds_remined_at_transparent_scan_floor(ReorgDetection::Continuity).await;

    check_client_balances!(client, i: 0 o: 0 s: 0 t: 50_000);
}

#[tokio::test]
async fn transparent_funds_remined_at_transparent_scan_floor_are_detected_after_lower_chain_height()
{
    let client =
        transparent_funds_remined_at_transparent_scan_floor(ReorgDetection::LowerChainHeight).await;

    check_client_balances!(client, i: 0 o: 0 s: 0 t: 50_000);
}

/// The chain height drops by one block during a continuous sync session while the scan of the range up to the old
/// chain tip is in flight. The wallet truncates its scan ranges to the lower chain height, so the scan results hold
/// a block the wallet has no scan range for. They are discarded and the truncated range is scanned again.
///
/// The scan fetches the two funding transactions, and each fetch is held for longer than half the interval between
/// new block checks, so a new block check runs while the scan is in flight.
#[tokio::test]
async fn scan_results_in_flight_when_chain_height_drops_are_discarded_and_rescanned() {
    use crate::testutils::mock_indexer::{Fault, Rpc};

    const BLOCKS_BELOW_FUNDS: u32 = 10;
    const BLOCKS_ABOVE_FUNDS: u32 = 9;
    const CHAIN_HEIGHT: u32 = BLOCKS_BELOW_FUNDS + 1 + BLOCKS_ABOVE_FUNDS;
    const FUNDING_TRANSACTIONS: usize = 2;
    const FETCH_HOLD: std::time::Duration =
        std::time::Duration::from_secs(pepper_sync::sync::CHECK_NEW_BLOCKS_INTERVAL / 2 + 1);

    let mut net = MockNet::launch().await;
    net.chain
        .write()
        .await
        .mine_empty_blocks(BLOCKS_BELOW_FUNDS);
    let mut client = net
        .client(HOSPITAL_MUSEUM, Some(continuous_sync_wallet_settings()))
        .await;
    let ua = get_base_address(&client, PoolType::Shielded(ShieldedPool::Orchard)).await;
    let mut funding = Vec::new();
    for _ in 0..FUNDING_TRANSACTIONS {
        funding.push(net.funding_transaction(vec![(&ua, 100_000, None)]).await);
        net.chain
            .write()
            .await
            .faults
            .inject(Rpc::Transaction, Fault::Delay(FETCH_HOLD));
    }
    {
        let mut chain = net.chain.write().await;
        chain.mine_block(funding);
        chain.mine_empty_blocks(BLOCKS_ABOVE_FUNDS);
    }
    assert_eq!(net.chain.read().await.tip(), CHAIN_HEIGHT);

    client.sync().await.expect("continuous sync launches");
    // the scan has fetched its blocks once it fetches the funding transactions.
    tokio::time::timeout(std::time::Duration::from_secs(60), async {
        while net.chain.read().await.faults.pending(Rpc::Transaction) != 0 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the scan fetches the funding transactions");
    net.chain.write().await.reorg_to(CHAIN_HEIGHT - 1);

    tokio::time::timeout(std::time::Duration::from_secs(60), async {
        loop {
            if let crate::data::PollReport::Ready(result) = client.poll_sync() {
                panic!("sync returned before the lower chain was scanned: {result:?}");
            }
            {
                let wallet = client.wallet();
                let wallet = wallet.read().await;
                let scan_ranges = wallet.sync_state.scan_ranges();
                if scan_ranges.last().is_some_and(|range| {
                    range.block_range().end == BlockHeight::from_u32(CHAIN_HEIGHT)
                }) && scan_ranges
                    .iter()
                    .all(|range| range.priority() == pepper_sync::sync::ScanPriority::Scanned)
                {
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the wallet scans to the lower chain height");
    client.stop_sync().unwrap();
    client.await_sync().await.unwrap();

    check_client_balances!(client, i: 200_000 o: 0 s: 0 t: 0);
}

/// A re-org lowers the chain height below a newly mined block after a continuous sync session has selected it for
/// scanning and before its fetch is served. The server has no block to serve, so the session ends with an error
/// that reports the lowered chain height and recommends syncing again with the same server. The next session
/// truncates the wallet to the server's chain height and syncs to it.
#[tokio::test]
async fn fetch_under_a_lowered_chain_height_recommends_syncing_again() {
    use pepper_sync::error::{ServerError, SyncError, SyncRecoveryObservables};

    use crate::lightclient::error::LightClientError;
    use crate::testutils::mock_indexer::{Fault, Rpc};

    const CHAIN_HEIGHT: u32 = 10;
    const FETCH_HOLD: std::time::Duration = std::time::Duration::from_secs(3);

    let mut net = MockNet::launch().await;
    net.chain.write().await.mine_empty_blocks(CHAIN_HEIGHT);
    let mut client = net
        .client(HOSPITAL_MUSEUM, Some(continuous_sync_wallet_settings()))
        .await;
    client.sync().await.expect("continuous sync launches");
    wait_until_scanned_to(&client, CHAIN_HEIGHT).await;

    // holds the fetch of the new block until the re-org has removed it.
    {
        let mut chain = net.chain.write().await;
        chain
            .faults
            .inject(Rpc::BlockRange, Fault::Delay(FETCH_HOLD));
        chain.mine_empty_blocks(1);
    }
    tokio::time::timeout(std::time::Duration::from_secs(60), async {
        while client.latest_sync_status().is_none_or(|status| {
            status.scan_ranges.last().is_none_or(|range| {
                range.block_range().end != BlockHeight::from_u32(CHAIN_HEIGHT + 2)
            })
        }) {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the sync session creates the scan range of the new block");
    net.chain.write().await.reorg_to(CHAIN_HEIGHT);

    let LightClientError::SyncError(error) = client
        .await_sync()
        .await
        .expect_err("the fetch of the removed block fails")
    else {
        panic!("the sync session ends with a sync error");
    };
    assert!(
        matches!(
            error,
            SyncError::ServerError(ServerError::ChainHeightBelowScanRange {
                chain_height,
                scan_range_end,
            }) if chain_height == BlockHeight::from_u32(CHAIN_HEIGHT)
                && scan_range_end == BlockHeight::from_u32(CHAIN_HEIGHT + 1)
        ),
        "{error:?}"
    );
    assert_eq!(
        error.recovery_recommendation(),
        SyncRecoveryObservables::MaybeRecoverableServer
    );

    let sync_result = client.sync_to_tip_and_await().await.unwrap();
    assert_eq!(
        sync_result.sync_end_height,
        BlockHeight::from_u32(CHAIN_HEIGHT)
    );
}

/// A sync session makes its session-start server requests with the wallet lock released, so the wallet is read while
/// a slow server holds the tree state and then the subtree root request.
#[tokio::test]
async fn session_start_requests_release_the_wallet_lock() {
    use crate::testutils::mock_indexer::{Fault, Rpc};

    const CHAIN_HEIGHT: u32 = 10;
    const FETCH_HOLD: std::time::Duration = std::time::Duration::from_secs(5);
    const LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

    let mut net = MockNet::launch().await;
    {
        let mut chain = net.chain.write().await;
        chain.mine_empty_blocks(CHAIN_HEIGHT);
        chain
            .faults
            .inject(Rpc::TreeState, Fault::Delay(FETCH_HOLD));
        chain
            .faults
            .inject(Rpc::SubtreeRoots, Fault::Delay(FETCH_HOLD));
    }
    let mut client = net
        .client(HOSPITAL_MUSEUM, Some(continuous_sync_wallet_settings()))
        .await;
    client.sync().await.expect("continuous sync launches");

    // the session waits on the held tree state request, then on the held subtree root request.
    for held_request in ["tree state", "subtree roots"] {
        tokio::time::sleep(FETCH_HOLD / 2).await;
        let wallet = client.wallet();
        let wallet_guard = tokio::time::timeout(LOCK_WAIT, wallet.read())
            .await
            .unwrap_or_else(|_| {
                panic!("the wallet lock is held across the {held_request} request")
            });
        assert!(
            wallet_guard
                .sync_state
                .fully_scanned_height()
                .is_some_and(|height| height < BlockHeight::from_u32(CHAIN_HEIGHT)),
            "no block is scanned while the {held_request} request is held"
        );
        drop(wallet_guard);
        tokio::time::sleep(FETCH_HOLD / 2).await;
    }

    client.sync_to_tip_and_await().await.unwrap();
    assert_eq!(
        client
            .wallet()
            .read()
            .await
            .sync_state
            .fully_scanned_height(),
        Some(BlockHeight::from_u32(CHAIN_HEIGHT))
    );
}

/// A stop requested while a slow server holds a session-start request ends the session at once, without scanning,
/// instead of waiting for the server.
#[tokio::test]
async fn stop_ends_the_session_during_a_held_session_start_request() {
    use crate::testutils::mock_indexer::{Fault, Rpc};

    const CHAIN_HEIGHT: u32 = 10;
    const FETCH_HOLD: std::time::Duration = std::time::Duration::from_secs(30);
    const STOP_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

    let mut net = MockNet::launch().await;
    {
        let mut chain = net.chain.write().await;
        chain.mine_empty_blocks(CHAIN_HEIGHT);
        chain
            .faults
            .inject(Rpc::SubtreeRoots, Fault::Delay(FETCH_HOLD));
    }
    let mut client = net
        .client(HOSPITAL_MUSEUM, Some(continuous_sync_wallet_settings()))
        .await;
    client.sync().await.expect("continuous sync launches");
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;

    client.stop_sync().unwrap();
    let sync_result = tokio::time::timeout(STOP_WAIT, client.await_sync())
        .await
        .expect("the session ends while the server still holds the request")
        .expect("a stopped session returns its result");

    assert_eq!(sync_result.blocks_scanned, 0);
    assert!(
        client
            .wallet()
            .read()
            .await
            .sync_state
            .fully_scanned_height()
            .is_some_and(|height| height < BlockHeight::from_u32(CHAIN_HEIGHT)),
        "the session ended before scanning began"
    );
}

/// A re-org detected at session start truncates the wallet and resets its scan ranges before the session's tree
/// bounds are fetched, and the wallet lock is released for that request. The previous session's snapshot still
/// counts every block it scanned, so every live counter sits below the snapshot in that window. `sync_status` read
/// in the window returns a status with its session counters saturated at zero.
#[tokio::test]
async fn sync_status_holds_while_a_reorg_truncation_awaits_the_tree_bounds() {
    use pepper_sync::sync::ScanPriority;

    use crate::testutils::mock_indexer::{Fault, Rpc};

    const CHAIN_HEIGHT: u32 = 20;
    const FETCH_HOLD: std::time::Duration = std::time::Duration::from_secs(5);

    let mut net = MockNet::launch().await;
    net.chain.write().await.mine_empty_blocks(CHAIN_HEIGHT);
    let mut client = net
        .client(HOSPITAL_MUSEUM, Some(continuous_sync_wallet_settings()))
        .await;
    client.sync().await.expect("continuous sync launches");
    wait_until_scanned_to(&client, CHAIN_HEIGHT).await;
    client.stop_sync().unwrap();
    client.await_sync().await.unwrap();

    // the chain tip is replaced at the same height, so the next session detects the re-org at its start, truncates
    // the wallet below the verify range and fetches the tree bounds of the blocks it no longer holds.
    {
        let mut chain = net.chain.write().await;
        chain.reorg_to(CHAIN_HEIGHT - 1);
        chain.mine_empty_blocks(1);
        chain
            .faults
            .inject(Rpc::TreeState, Fault::Delay(FETCH_HOLD));
    }
    client.sync().await.expect("the next session launches");

    let status_in_the_window = tokio::time::timeout(FETCH_HOLD, async {
        loop {
            let wallet = client.wallet();
            let wallet_guard = wallet.read().await;
            let status = pepper_sync::sync_status(&*wallet_guard)
                .await
                .expect("the status is computable while the tree bounds are fetched");
            if status
                .scan_ranges
                .iter()
                .any(|range| range.priority() == ScanPriority::Verify)
            {
                break status;
            }
            drop(wallet_guard);
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the re-org truncation is read while the tree state request is held");
    assert!(
        status_in_the_window.total_blocks_scanned < CHAIN_HEIGHT,
        "the truncation has removed scanned blocks: {status_in_the_window:?}"
    );
    assert_eq!(
        status_in_the_window.session_blocks_scanned, 0,
        "the live count below the previous session's snapshot saturates"
    );

    wait_until_scanned_to(&client, CHAIN_HEIGHT).await;
    client.stop_sync().unwrap();
    let sync_result = client.await_sync().await.unwrap();
    assert!(
        sync_result.blocks_scanned > 0,
        "the replacing blocks are scanned"
    );
}

/// A wallet whose birthday is above sapling activation fetches its birthday frontier on its first session, after
/// the subtree roots. The session reads the wallet to decide that, then takes the write lock to insert the
/// frontier, so the read must not outlive the decision.
#[tokio::test]
async fn first_session_of_a_wallet_born_after_sapling_inserts_its_frontier_and_scans() {
    const BIRTHDAY: u32 = 5;
    const CHAIN_HEIGHT: u32 = 20;

    let mut net = MockNet::launch().await;
    net.chain.write().await.mine_empty_blocks(CHAIN_HEIGHT);
    let mut client = net
        .client_with_birthday(
            HOSPITAL_MUSEUM,
            BIRTHDAY,
            Some(continuous_sync_wallet_settings()),
        )
        .await;
    client.sync().await.expect("continuous sync launches");

    wait_until_scanned_to(&client, CHAIN_HEIGHT).await;
    client.stop_sync().unwrap();
    let sync_result = client.await_sync().await.unwrap();
    assert_eq!(
        sync_result.sync_start_height,
        BlockHeight::from_u32(BIRTHDAY)
    );
    assert_eq!(
        sync_result.blocks_scanned,
        CHAIN_HEIGHT - BIRTHDAY + 1,
        "every block from the birthday to the tip is scanned"
    );
}

/// A stop during the chain height request of a wallet's first session ends the session before its first scan range
/// exists. The shutdown tail reads the wallet as it is, with no scan range and no initial sync state, and returns a
/// result that scanned nothing.
#[tokio::test]
async fn stop_during_the_first_chain_height_request_returns_an_empty_session() {
    use crate::testutils::mock_indexer::{Fault, Rpc};

    const CHAIN_HEIGHT: u32 = 10;
    const FETCH_HOLD: std::time::Duration = std::time::Duration::from_secs(30);
    const STOP_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

    let mut net = MockNet::launch().await;
    {
        let mut chain = net.chain.write().await;
        chain.mine_empty_blocks(CHAIN_HEIGHT);
        chain
            .faults
            .inject(Rpc::LatestBlock, Fault::Delay(FETCH_HOLD));
    }
    let mut client = net
        .client(HOSPITAL_MUSEUM, Some(continuous_sync_wallet_settings()))
        .await;
    client.sync().await.expect("continuous sync launches");
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;

    client.stop_sync().unwrap();
    let sync_result = tokio::time::timeout(STOP_WAIT, client.await_sync())
        .await
        .expect("the session ends while the server still holds the request")
        .expect("a session stopped before its first scan range returns its result");

    assert_eq!(sync_result.blocks_scanned, 0);
    assert_eq!(sync_result.sync_start_height, sync_result.sync_end_height);
    assert!(
        client
            .wallet()
            .read()
            .await
            .sync_state
            .scan_ranges()
            .is_empty(),
        "no scan range was created before the stop"
    );

    client.sync_to_tip_and_await().await.unwrap();
    assert_eq!(
        client
            .wallet()
            .read()
            .await
            .sync_state
            .fully_scanned_height(),
        Some(BlockHeight::from_u32(CHAIN_HEIGHT)),
        "the next session syncs the wallet from scratch"
    );
}

/// Sync is rejected when the server's lightwallet protocol version is below v0.5.0, or not reported, as the server does
/// not serve the transparent and ironwood data sync requires. The error recommends switching servers.
#[tokio::test]
async fn sync_rejects_server_below_minimum_lightwallet_protocol_version() {
    use crate::lightclient::error::LightClientError;
    use pepper_sync::error::{ServerError, SyncError, SyncRecoveryObservables};

    for reported_version in ["v0.4.0", ""] {
        let mut net = MockNet::launch().await;
        {
            let mut chain = net.chain.write().await;
            chain.lightwallet_protocol_version = reported_version.to_string();
            chain.mine_empty_blocks(10);
        }
        let mut client = net.client(HOSPITAL_MUSEUM, None).await;

        let error = client
            .sync_and_await()
            .await
            .expect_err("sync against an old server fails");
        let LightClientError::SyncError(sync_error) = &error else {
            panic!("expected a sync error, got {error:?}");
        };
        assert!(
            matches!(
                sync_error,
                SyncError::ServerError(ServerError::UnsupportedProtocolVersion { version })
                    if version == reported_version
            ),
            "expected UnsupportedProtocolVersion for '{reported_version}', got {sync_error:?}"
        );
        assert_eq!(
            sync_error.recovery_recommendation(),
            SyncRecoveryObservables::ServerUnavailable
        );
    }
}

/// The report fetched at first contact drives the effective fee rule. A
/// backend reporting a marginal fee above the revision's standard raises
/// the rule to it; the mock chain's ZIP 317 mempool policy still accepts
/// only transactions that pay it.
#[tokio::test]
async fn a_backend_fee_above_standard_raises_the_effective_rule() {
    let mut net = MockNet::launch().await;
    net.chain.write().await.standard_fee = StandardFeeReport {
        fee_zat: 7_000,
        estimator_version: 0,
    };
    let client = net.client(HOSPITAL_MUSEUM, None).await;

    assert_eq!(
        client.standard_fee().await,
        Some(StandardFeeReport {
            fee_zat: 7_000,
            estimator_version: 0,
        })
    );
    let rule = client.wallet().read().await.effective_fee_rule();
    assert_eq!(rule.marginal_fee().into_u64(), 7_000);
    assert_eq!(
        rule.grace_actions(),
        zcash_primitives::transaction::fees::zip317::GRACE_ACTIONS
    );
}

/// The mock chain reduces at NU7, so the revision 2 band runs from 1,000
/// zatoshi: any backend report inside it prices as reported, and one below
/// the band clamps up to the reduced standard. The clients sync to the tip
/// first, the moment the wallet knows the mining height and switches
/// revisions.
#[tokio::test]
async fn a_backend_fee_in_the_revision_2_band_is_honored() {
    for fee_zat in [1_000, 5_000] {
        let mut net = MockNet::launch().await;
        net.chain.write().await.mine_empty_blocks(SYNCED_TIP_HEIGHT);
        net.chain.write().await.standard_fee = StandardFeeReport {
            fee_zat,
            estimator_version: 0,
        };
        let mut client = net
            .client(HOSPITAL_MUSEUM, Some(continuous_sync_wallet_settings()))
            .await;
        client.sync().await.expect("continuous sync launches");
        wait_until_scanned_to(&client, SYNCED_TIP_HEIGHT).await;

        let rule = client.wallet().read().await.effective_fee_rule();
        assert_eq!(rule.marginal_fee().into_u64(), fee_zat);
    }

    let mut net = MockNet::launch().await;
    net.chain.write().await.mine_empty_blocks(SYNCED_TIP_HEIGHT);
    net.chain.write().await.standard_fee = StandardFeeReport {
        fee_zat: 100,
        estimator_version: 0,
    };
    let mut client = net
        .client(HOSPITAL_MUSEUM, Some(continuous_sync_wallet_settings()))
        .await;
    client.sync().await.expect("continuous sync launches");
    wait_until_scanned_to(&client, SYNCED_TIP_HEIGHT).await;

    let rule = client.wallet().read().await.effective_fee_rule();
    assert_eq!(
        rule.marginal_fee().into_u64(),
        1_000,
        "the wallet never pays under the revision in force"
    );
}

/// An old backend answers `Unimplemented`: the connect still succeeds, no
/// report is cached, and once the wallet knows the mining height the
/// revision the chain is in prices every proposal.
#[tokio::test]
async fn an_unimplemented_standard_fee_keeps_the_standard_rule() {
    use zaino_proto::tonic::Code;

    let mut net = MockNet::launch().await;
    net.chain.write().await.mine_empty_blocks(SYNCED_TIP_HEIGHT);
    net.chain.write().await.faults.inject(
        Rpc::StandardFee,
        Fault::Fail(Code::Unimplemented, "unknown method".to_string()),
    );
    let mut client = net
        .client(HOSPITAL_MUSEUM, Some(continuous_sync_wallet_settings()))
        .await;
    client.sync().await.expect("continuous sync launches");
    wait_until_scanned_to(&client, SYNCED_TIP_HEIGHT).await;

    assert_eq!(client.standard_fee().await, None);
    let rule = client.wallet().read().await.effective_fee_rule();
    assert_eq!(
        rule.marginal_fee().into_u64(),
        1_000,
        "the mock chain is past the reduction, so its standard marginal is 1,000"
    );
}

/// A report the wallet cannot interpret — an estimator version whose
/// semantics it does not know — is cached as the backend's answer but never
/// priced: once the wallet knows the height, the revision's standard rule
/// stands.
#[tokio::test]
async fn an_unknown_estimator_version_is_never_priced() {
    let mut net = MockNet::launch().await;
    net.chain.write().await.mine_empty_blocks(SYNCED_TIP_HEIGHT);
    net.chain.write().await.standard_fee = StandardFeeReport {
        fee_zat: 7_000,
        estimator_version: 1,
    };
    let mut client = net
        .client(HOSPITAL_MUSEUM, Some(continuous_sync_wallet_settings()))
        .await;
    client.sync().await.expect("continuous sync launches");
    wait_until_scanned_to(&client, SYNCED_TIP_HEIGHT).await;

    assert_eq!(
        client.standard_fee().await,
        Some(StandardFeeReport {
            fee_zat: 7_000,
            estimator_version: 1,
        })
    );
    let rule = client.wallet().read().await.effective_fee_rule();
    assert_eq!(rule.marginal_fee().into_u64(), 1_000);
}

/// A chain that has not reached the reduction keeps the revision 1
/// parameters: a 1,000-zatoshi report clamps up to the 5,000 standard,
/// because a wallet that underpays may not relay.
#[tokio::test]
async fn a_1_000_report_never_underpays_before_the_reduction() {
    let mut net = MockNet::launch_with(MockChain::with_activation_heights(
        mock_activation_heights_with(|era| era.set_nu7(None)),
    ))
    .await;
    net.chain.write().await.standard_fee = StandardFeeReport {
        fee_zat: 1_000,
        estimator_version: 0,
    };
    let client = net.client(HOSPITAL_MUSEUM, None).await;

    let rule = client.wallet().read().await.effective_fee_rule();
    assert_eq!(rule.marginal_fee().into_u64(), 5_000);
}

/// Funds the client's transparent address during a continuous sync session
/// and waits until the funding and four blocks over it are scanned, so the
/// funds are confirmed and shieldable. Returns the scanned tip. The session
/// is scanned to the tip before the funding is built, the order the other
/// continuous sync tests fund in.
async fn fund_transparent_under_continuous_sync(net: &MockNet, client: &LightClient) -> u32 {
    // bound first: a guard in the call's argument would live across the wait and starve the engine's chain reads.
    let tip = net.chain.read().await.tip();
    wait_until_scanned_to(client, tip).await;
    let taddr = get_base_address(client, PoolType::Transparent).await;
    fund(net, vec![(&taddr, 500_000, None)], 4).await;
    let funded_tip = net.chain.read().await.tip();
    wait_until_scanned_to(client, funded_tip).await;
    funded_tip
}

/// The contract of a stored proposal (issue #3104): once transparent funds
/// received during a continuous sync session are confirmed and the consumer
/// proposes a shield, the stored proposal pauses the engine, and nothing but
/// settling the proposal resumes it. The session stops scanning and
/// publishing while `poll_sync` keeps answering "not complete". Declining
/// the proposal with `clear_proposal` resumes it.
#[tokio::test]
async fn stored_shield_proposal_pauses_continuous_sync_until_declined() {
    let mut net = MockNet::launch().await;
    net.chain.write().await.mine_empty_blocks(10);
    let mut client = net
        .client(HOSPITAL_MUSEUM, Some(continuous_sync_wallet_settings()))
        .await;
    client.sync().await.expect("continuous sync launches");
    let funded_tip = fund_transparent_under_continuous_sync(&net, &client).await;

    client
        .propose_shield(zip32::AccountId::ZERO)
        .await
        .expect("the confirmed transparent funds can be shielded");
    assert_eq!(client.sync_mode(), pepper_sync::wallet::SyncMode::Paused);
    let published_before = client
        .latest_sync_status()
        .expect("a session that scanned to the tip has published a status")
        .scan_ranges;

    net.chain.write().await.mine_empty_blocks(3);
    let new_tip = net.chain.read().await.tip();
    // longer than one continuous sync interval (CHECK_NEW_BLOCKS_INTERVAL is 10 s).
    tokio::time::sleep(std::time::Duration::from_secs(12)).await;

    assert!(
        matches!(client.poll_sync(), crate::data::PollReport::NotReady),
        "the session is still running"
    );
    assert_eq!(client.sync_mode(), pepper_sync::wallet::SyncMode::Paused);
    let scanned_end = client
        .wallet()
        .read()
        .await
        .sync_state
        .scan_ranges()
        .last()
        .map(|range| u32::from(range.block_range().end) - 1);
    assert_eq!(
        scanned_end,
        Some(funded_tip),
        "the paused engine did not even create a scan range for the new blocks"
    );
    assert_eq!(
        client
            .latest_sync_status()
            .expect("a session that scanned to the tip has published a status")
            .scan_ranges,
        published_before,
        "the paused engine publishes nothing"
    );

    client.clear_proposal().await;
    wait_until_scanned_to(&client, new_tip).await;

    client
        .stop_sync()
        .expect("the session is running, so it can be stopped");
    client
        .await_sync()
        .await
        .expect("a stopped session over the mock chain completes without error");
}

/// The previews are what a consumer calls to show a fee without proposing
/// (issue #3104): `preview_shield` and `preview_send` store no proposal and
/// leave a continuous sync session running, so the new blocks mined after
/// the preview are scanned without any further call.
#[tokio::test]
async fn previews_leave_continuous_sync_running() {
    let mut net = MockNet::launch().await;
    net.chain.write().await.mine_empty_blocks(10);
    let mut client = net
        .client(HOSPITAL_MUSEUM, Some(continuous_sync_wallet_settings()))
        .await;
    client.sync().await.expect("continuous sync launches");
    fund_transparent_under_continuous_sync(&net, &client).await;

    let shield = client
        .preview_shield(zip32::AccountId::ZERO)
        .await
        .expect("the confirmed transparent funds can be shielded");
    assert!(shield.steps().first().balance().fee_required() > Zatoshis::ZERO);
    assert_eq!(client.sync_mode(), pepper_sync::wallet::SyncMode::Running);

    // nothing shielded yet, so a send has no shielded funds to pay from.
    let request = crate::data::receivers::transaction_request_from_receivers(vec![
        crate::data::receivers::Receiver::new(
            crate::utils::conversion::address_from_str(
                &get_base_address(&client, PoolType::ORCHARD).await,
            )
            .expect("the wallet encodes its own orchard address"),
            Zatoshis::const_from_u64(10_000),
            None,
        ),
    ])
    .expect("one receiver with an amount is a valid request");
    assert!(matches!(
        client.preview_send(request, zip32::AccountId::ZERO).await,
        Err(ProposeSendError::Proposal(
            zcash_client_backend::data_api::error::Error::InsufficientFunds { .. }
        ))
    ));
    assert_eq!(client.sync_mode(), pepper_sync::wallet::SyncMode::Running);

    assert!(
        matches!(
            client.send_stored_proposal(true).await,
            Err(crate::lightclient::error::LightClientError::SendError(
                crate::lightclient::error::SendError::NoStoredProposal
            ))
        ),
        "a preview stores no proposal"
    );

    net.chain.write().await.mine_empty_blocks(3);
    let new_tip = net.chain.read().await.tip();
    wait_until_scanned_to(&client, new_tip).await;

    client
        .stop_sync()
        .expect("the session is running, so it can be stopped");
    client
        .await_sync()
        .await
        .expect("a stopped session over the mock chain completes without error");
}

/// Waits until every block up to `height` is scanned.
async fn wait_until_scanned_to(client: &crate::lightclient::LightClient, height: u32) {
    tokio::time::timeout(std::time::Duration::from_secs(60), async {
        loop {
            {
                let wallet = client.wallet();
                let wallet = wallet.read().await;
                let scan_ranges = wallet.sync_state.scan_ranges();
                if scan_ranges.last().is_some_and(|range| {
                    range.block_range().end == BlockHeight::from_u32(height + 1)
                }) && scan_ranges
                    .iter()
                    .all(|range| range.priority() == pepper_sync::sync::ScanPriority::Scanned)
                {
                    return;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("blocks up to {height} were not scanned"));
}

/// When nullifiers are not mapped (a low performance level limits the nullifier map to zero), a range scanned before a
/// lower unscanned range is set `ScannedWithoutMapping` and its nullifiers are discarded. Once all lower ranges are
/// scanned, its nullifiers are re-fetched with `GetBlockRangeNullifiers` to detect spends of notes found in the lower
/// ranges.
///
/// The note is received in the chain tip range below the session's verification range. Its spend is mined while that
/// verification range is being fetched, so the new blocks are verified, and scanned without mapping, before the chain
/// tip range containing the note. The spend is only detected from the re-fetched nullifiers.
///
/// Returns the mock net, the client left syncing continuously with every block up to height 45 scanned, and the
/// client that built the spend.
async fn continuous_sync_with_refetched_nullifiers() -> (
    MockNet,
    crate::lightclient::LightClient,
    crate::lightclient::LightClient,
) {
    use crate::testutils::mock_indexer::{Fault, Rpc};

    let mut net = MockNet::launch().await;
    net.chain.write().await.mine_empty_blocks(10);
    let mut settings = continuous_sync_wallet_settings();
    settings.sync_config.performance_level = pepper_sync::config::PerformanceLevel::Low;
    let mut client = net.client(HOSPITAL_MUSEUM, Some(settings)).await;
    client.sync_to_tip_and_await().await.unwrap();

    // a second client with the same seed builds the spend of the note.
    let mut spender = net.client(HOSPITAL_MUSEUM, None).await;
    let ua = get_base_address(&client, PoolType::Shielded(ShieldedPool::Orchard)).await;
    net.chain.write().await.mine_empty_blocks(14);
    fund(&net, vec![(&ua, 100_000, None)], 15).await;
    spender.sync_and_await().await.unwrap();
    from_inputs::quick_send(
        &mut spender,
        vec![(
            &synthetic_wallet::external_address(PoolType::ORCHARD),
            20_000,
            None,
        )],
    )
    .await
    .unwrap();
    // the spend is mined and re-orged out to hold it back until the sync session is running. it never enters the
    // mempool while the client is syncing, so the spend can only be detected by scanning.
    let spend = {
        let mut chain = net.chain.write().await;
        chain.mine_mempool();
        chain.reorg_to(40)
    };
    assert_eq!(net.chain.read().await.tip(), 40);

    // the fetch of the verification range is delayed until the continuous sync interval has flagged new blocks, so the
    // new blocks are verified before the chain tip range [21, 41) containing the note is scanned.
    net.chain.write().await.faults.inject(
        Rpc::BlockRange,
        Fault::Delay(
            std::time::Duration::from_secs(pepper_sync::sync::CHECK_NEW_BLOCKS_INTERVAL)
                + std::time::Duration::from_secs(2),
        ),
    );
    client.sync().await.expect("continuous sync launches");
    tokio::time::timeout(
        std::time::Duration::from_secs(60),
        client.subscribe_sync_status().wait_for(Option::is_some),
    )
    .await
    .expect("sync publishes its status")
    .expect("sync status channel open");
    {
        let mut chain = net.chain.write().await;
        chain.mine_block(spend);
        chain.mine_empty_blocks(4);
    }

    wait_until_scanned_to(&client, 45).await;

    (net, client, spender)
}

/// The spend of the note is detected from the nullifiers re-fetched by [`continuous_sync_with_refetched_nullifiers`].
#[tokio::test]
async fn spend_in_range_scanned_without_mapping_is_detected_from_refetched_nullifiers() {
    let (_net, mut client, _spender) = continuous_sync_with_refetched_nullifiers().await;
    client.stop_sync().unwrap();
    client.await_sync().await.unwrap();

    // 100_000 funding minus the 20_000 payment and its 10_000 fee. if the spend was not detected, the spent note would
    // also be counted.
    check_client_balances!(client, i: 70_000 o: 0 s: 0 t: 0);
}

/// Re-fetched nullifiers carry no transparent data, so their scan results leave the scanner's transparent gap
/// addresses as they are. Transparent funds received by a gap address in a block mined after the nullifiers were
/// re-fetched are detected.
#[tokio::test]
async fn gap_address_funds_are_detected_after_nullifiers_are_refetched() {
    use zcash_keys::encoding::AddressCodec;

    let (net, mut client, spender) = continuous_sync_with_refetched_nullifiers().await;

    // the client only holds the first transparent address of the seed, so the second is a gap address.
    let (_, gap_taddr) = spender
        .wallet()
        .write()
        .await
        .generate_transparent_address(zip32::AccountId::ZERO, false)
        .unwrap();
    fund(
        &net,
        vec![(&gap_taddr.encode(&client.chain_type()), 50_000, None)],
        0,
    )
    .await;
    wait_until_scanned_to(&client, 46).await;
    client.stop_sync().unwrap();
    client.await_sync().await.unwrap();

    check_client_balances!(client, i: 70_000 o: 0 s: 0 t: 50_000);
}

/// Waits until the mock indexer serves `expected` open mempool streams.
async fn wait_until_open_mempool_streams(net: &MockNet, expected: usize) {
    tokio::time::timeout(std::time::Duration::from_secs(60), async {
        while net.chain.read().await.open_mempool_streams() != expected {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the indexer never served {expected} open mempool streams"));
}

/// A sync session that returns an error stops its mempool monitor, which closes the monitor's mempool stream.
///
/// The session idles at the chain tip with its mempool stream open. No block is mined and no transaction enters the
/// mempool, so the monitor has nothing to send and only the shutdown flag can stop it.
#[tokio::test]
async fn mempool_stream_closes_when_sync_returns_an_error() {
    use zaino_proto::tonic::Code;

    use crate::testutils::mock_indexer::{Fault, Rpc};

    let mut net = MockNet::launch().await;
    net.chain.write().await.mine_empty_blocks(2);
    let mut client = net
        .client(HOSPITAL_MUSEUM, Some(continuous_sync_wallet_settings()))
        .await;
    client.sync().await.expect("continuous sync launches");
    wait_until_open_mempool_streams(&net, 1).await;

    // the chain tip request of the session's next new block check fails.
    net.chain.write().await.faults.inject(
        Rpc::LatestBlock,
        Fault::Fail(Code::Unavailable, "mock outage".to_string()),
    );
    client
        .await_sync()
        .await
        .expect_err("the failed chain tip request ends the session");

    wait_until_open_mempool_streams(&net, 0).await;
}

/// A sync session shuts down while the indexer refuses every mempool stream request. The mempool monitor is retrying
/// the request when the session ends, and sync returns once the monitor has stopped.
#[tokio::test]
async fn sync_returns_while_the_indexer_refuses_the_mempool_stream() {
    use zaino_proto::tonic::Code;

    use crate::testutils::mock_indexer::{Fault, Rpc};

    const QUEUED_REFUSALS: usize = 100;

    let mut net = MockNet::launch().await;
    let mut client = net.client(HOSPITAL_MUSEUM, None).await;
    {
        let mut chain = net.chain.write().await;
        chain.mine_empty_blocks(2);
        for _ in 0..QUEUED_REFUSALS {
            chain.faults.inject(
                Rpc::MempoolStream,
                Fault::Fail(Code::ResourceExhausted, "mock refusal".to_string()),
            );
        }
    }

    tokio::time::timeout(std::time::Duration::from_secs(30), client.sync_and_await())
        .await
        .expect("sync returns while the mempool stream is refused")
        .unwrap();
    assert!(
        net.chain.read().await.faults.pending(Rpc::MempoolStream) > 0,
        "the indexer was still refusing the mempool stream when sync returned"
    );
}

/// `migrate_to_ironwood` syncs before each round. Under continuous sync, with
/// a sync already running, that sync must still return, or the
/// migration never reaches its round. The setup mirrors `failed_split_round_transmit_strands_calculated_transactions`:
/// the first split transaction's transmit fails deterministically, so reaching
/// that failure proves the round's sync returned.
#[tokio::test]
async fn migrate_to_ironwood_returns_under_continuous_sync() {
    use zip32::AccountId;

    use zl_common::status::ConfirmationStatus;

    use crate::testutils::mock_indexer::LostSendDestination;
    use crate::testutils::synthetic_wallet::inject_confirmed_orchard_notes;

    const NOTES: u32 = 17;
    const NOTE_VALUE: u64 = 120_000;
    const TIP: u32 = 41;

    let mut net = MockNet::launch().await;
    {
        let mut chain = net.chain.write().await;
        chain.rules.anchors = false;
        chain.mine_empty_blocks(TIP);
    }
    let mut client = net
        .client(HOSPITAL_MUSEUM, Some(continuous_sync_wallet_settings()))
        .await;
    client.set_transmit_retry_interval(std::time::Duration::ZERO);
    client
        .sync_to_tip_and_await()
        .await
        .expect("initial sync succeeds");
    {
        let wallet_lock = client.wallet().clone();
        let mut wallet = wallet_lock.write().await;
        inject_confirmed_orchard_notes(&mut wallet, NOTES, NOTE_VALUE, TIP);
    }
    {
        let mut chain = net.chain.write().await;
        chain.lose_next_send_response = Some(LostSendDestination::DownloadQueue);
        chain.queued_rejections_before_promotion = u8::MAX;
    }
    client.sync().await.expect("continuous sync launches");

    tokio::time::timeout(
        std::time::Duration::from_secs(120),
        client.migrate_to_ironwood(AccountId::ZERO),
    )
    .await
    .expect("migrate_to_ironwood returns under continuous sync")
    .expect_err("the first split transaction's transmit fails");

    let wallet = client.wallet().read().await;
    assert!(
        wallet
            .wallet_transactions
            .values()
            .any(|tx| matches!(tx.status(), ConfirmationStatus::Failed(_))),
        "the round reached its transmit stage, so its sync returned"
    );
    assert!(!wallet.wallet_settings.sync_config.shutdown_on_completion);
}

/// The offline twins whose assertions read the editorial surface.
#[cfg(feature = "perspective")]
mod perspective {
    use std::num::NonZeroU32;
    use std::time::{Duration, Instant};

    use pepper_sync::config::{
        PerformanceLevel, SyncConfig, TransparentAddressDiscovery,
        TransparentAddressDiscoveryScopes,
    };
    use tracing_subscriber::EnvFilter;
    use zcash_keys::encoding::AddressCodec;
    use zip32::AccountId;

    use crate::lightclient::LightClient;
    use crate::perspective::value_transfer::{
        SelfSendValueTransfer, SentValueTransfer, ValueTransfer, ValueTransferKind, ValueTransfers,
    };
    use crate::testutils::synthetic_wallet::inject_confirmed_orchard_notes;
    use crate::wallet::WalletSettings;

    use super::*;

    const NOTE_VALUE: u64 = 1_000_000;
    const TIP: u32 = 41;

    /// A real mock-net client, synced over an empty chain, handed one
    /// spendable legacy-Orchard note whose nullifier is really derived, so
    /// pepper-sync's spend detection marks it when a migration spends it
    /// and the summary sees the transaction as Orchard-funded.
    async fn orchard_funded_client() -> (MockNet, LightClient) {
        let mut net = MockNet::launch().await;
        {
            let mut chain = net.chain.write().await;
            chain.rules.anchors = false;
            chain.mine_empty_blocks(TIP);
        }
        let mut client = net.client(HOSPITAL_MUSEUM, None).await;
        client
            .sync_and_await()
            .await
            .expect("initial sync succeeds");
        {
            let wallet_lock = client.wallet().clone();
            let mut wallet = wallet_lock.write().await;
            inject_confirmed_orchard_notes(&mut wallet, 1, NOTE_VALUE, TIP);
        }
        (net, client)
    }

    /// The first value transfer classified as an Orchard→Ironwood migration.
    fn migration_transfer(value_transfers: &ValueTransfers) -> Option<&ValueTransfer> {
        value_transfers.iter().find(|vt| {
            vt.kind
                == ValueTransferKind::Sent(SentValueTransfer::SendToSelf(
                    SelfSendValueTransfer::Migration,
                ))
        })
    }

    /// Mock-chain twin of libtonode `slow::zero_value_receipts` (live
    /// original kept as the control): a zero-value receipt must surface as
    /// exactly one Received{0, Orchard} value transfer and must not perturb
    /// spendable arithmetic across a subsequent send.
    #[tokio::test]
    async fn zero_value_receipts() {
        let mut net = MockNet::launch().await;
        let mut recipient = net.client(HOSPITAL_MUSEUM, None).await;
        let recipient_ua = get_base_address(&recipient, PoolType::IRONWOOD).await;

        super::fund_client(&net, &recipient, &[(PoolType::IRONWOOD, 100_000)], 1).await;
        // The zero-value receipt, in its own block as on the live chain.
        fund(&net, vec![(&recipient_ua, 0, None)], 1).await;

        recipient.sync_and_await().await.unwrap();
        from_inputs::quick_send(
            &mut recipient,
            vec![(
                &synthetic_wallet::external_address(PoolType::IRONWOOD),
                1_000,
                None,
            )],
        )
        .await
        .unwrap();
        net.chain.write().await.mine_mempool();
        net.chain.write().await.mine_empty_blocks(1);
        recipient.sync_and_await().await.unwrap();

        // Identical to the live pin: the recipient holds the 100_000 funding
        // note less the 1_000 payment and its 10_000 ZIP-317 fee.
        check_client_balances!(recipient, i: 89_000 o: 0 s: 0 t: 0);

        let value_transfers = recipient.value_transfers(true).await.unwrap();
        assert!(
            value_transfers
                .iter()
                .any(|vt| vt.kind == ValueTransferKind::Received && vt.value == 100_000)
        );
        assert_eq!(
            value_transfers
                .iter()
                .filter(|vt| vt.kind == ValueTransferKind::Received
                    && vt.value == 0
                    && vt.pools_received == [PoolType::IRONWOOD])
                .count(),
            1
        );
        assert!(value_transfers.iter().any(|vt| {
            vt.kind == ValueTransferKind::Sent(SentValueTransfer::Send)
                && vt.value == 1_000
                && vt.transaction_fee == Some(10_000)
        }));
    }

    /// A confirmed Orchard→Ironwood immediate migration transaction must surface in the
    /// history as a `migration` value transfer, not `memo-to-self` and not
    /// `basic`. Its self-received Ironwood output carries the canonical empty
    /// memo (`MemoBytes::empty()`), so this pins the self-send classification
    /// order in `value_transfers()`: the migration predicate must win over the
    /// received-memo check regardless of how that memo decodes.
    #[tokio::test]
    async fn immediate_migration_is_a_migration_value_transfer() {
        use zip32::AccountId;

        let (net, mut client) = orchard_funded_client().await;

        let summary = client
            .migrate_immediately(AccountId::ZERO)
            .await
            .expect("the immediate migration builds and transmits");
        assert_eq!(
            summary.txids.len(),
            1,
            "one note migrates in one transaction"
        );

        net.chain.write().await.mine_mempool();
        client.sync_and_await().await.unwrap();

        let value_transfers = client.value_transfers(false).await.unwrap();
        assert!(
            migration_transfer(&value_transfers).is_some(),
            "the immediate migration transaction must classify as a migration value transfer; got {:?}",
            value_transfers.iter().map(|vt| vt.kind).collect::<Vec<_>>(),
        );
    }

    /// An Orchard-funded self-send that lands in the Ironwood pool AND carries a
    /// received memo must still classify as `migration`, not `memo-to-self`: the
    /// migration predicate wins the self-send classification regardless of
    /// memos, and the memo itself stays on the value transfer. This is the
    /// ordering pin for `value_transfers()`: before the reorder the memo check
    /// fired first and relabeled the migration `memo-to-self`.
    #[tokio::test]
    async fn migration_with_memo_is_still_a_migration_value_transfer() {
        const MEMO: &str = "moving my own funds";

        let (_net, mut client) = orchard_funded_client().await;

        // A send to the wallet's own orchard receiver lands in the Ironwood pool
        // post-NU6.3, funded from the legacy Orchard note: an Orchard→Ironwood
        // self-send carrying a real memo. Asserted on the pending (transmitted)
        // record, the state the history shows right after transmission, and the
        // same classification path as a confirmed transaction. (Mining it would
        // conflict the injected note's fabricated orchard tree leaf with the
        // send's real orchard commitments at the same positions.)
        let own_ua = get_base_address(&client, PoolType::Shielded(ShieldedPool::Orchard)).await;
        from_inputs::quick_send(&mut client, vec![(&own_ua, 50_000, Some(MEMO))])
            .await
            .unwrap();

        let value_transfers = client.value_transfers(false).await.unwrap();
        let migration = migration_transfer(&value_transfers).unwrap_or_else(|| {
            panic!(
                "the memo-carrying Orchard→Ironwood self-send must classify as a \
                 migration value transfer; got {:?}",
                value_transfers.iter().map(|vt| vt.kind).collect::<Vec<_>>(),
            )
        });
        assert!(
            migration.memos.iter().any(|memo| memo == MEMO),
            "the migration value transfer must keep its memo; got {:?}",
            migration.memos,
        );
    }

    // TODO: this test is long due to mock chain not serving the mempoool stream correctly. if it closes the stream
    // when a block is mined the sync engine will automatically check for new blocks instead of waiting until the backup interval has passed.
    // setting the interval below the expected interval of blocks being mined will harm sync efficiency.
    #[tokio::test]
    async fn gap_address_compact_block_scanning() {
        tracing_subscriber::fmt()
            .with_env_filter(EnvFilter::from_default_env())
            .init();

        let mut net = MockNet::launch().await;
        let mut recipient = net
            .client(
                HOSPITAL_MUSEUM,
                Some(WalletSettings {
                    sync_config: SyncConfig {
                        transparent_address_discovery: TransparentAddressDiscovery {
                            gap_limit: 3,
                            scopes: TransparentAddressDiscoveryScopes::default(),
                        },
                        performance_level: PerformanceLevel::High,
                        shutdown_on_completion: false,
                    },
                    min_confirmations: NonZeroU32::try_from(1)
                        .expect("hard-coded non-zero integer"),
                }),
            )
            .await;

        // start the recipient syncing continuously and wait for the chain to be fully scanned
        net.chain.write().await.mine_empty_blocks(10);
        recipient.sync().await.unwrap();
        while recipient
            .latest_sync_status()
            .is_none_or(|status| !status.is_complete())
        {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        // generate gap_limit+2 new taddrs without adding them directly to the wallet and fund them to trigger gap
        // address scanning in the chain tip compact blocks
        let recipient_clone = net
            .client(
                HOSPITAL_MUSEUM,
                Some(WalletSettings {
                    sync_config: SyncConfig {
                        transparent_address_discovery: TransparentAddressDiscovery {
                            gap_limit: 3,
                            scopes: TransparentAddressDiscoveryScopes::default(),
                        },
                        performance_level: PerformanceLevel::High,
                        shutdown_on_completion: false,
                    },
                    min_confirmations: NonZeroU32::try_from(1)
                        .expect("hard-coded non-zero integer"),
                }),
            )
            .await;
        let mut gap_taddrs = Vec::new();
        let mut funding_txs = Vec::new();
        for _ in 0..5 {
            let gap_taddr = recipient_clone
                .wallet()
                .write()
                .await
                .generate_transparent_address(AccountId::ZERO, false)
                .unwrap();
            gap_taddrs.push(gap_taddr);

            let funding_tx = net
                .funding_transaction(vec![(
                    &gap_taddr.1.encode(&recipient.chain_type()),
                    100_000,
                    None,
                )])
                .await;
            funding_txs.push(funding_tx);
        }
        net.chain.write().await.mine_block(funding_txs);

        let timeout = Duration::from_secs(150);
        let assert_start = Instant::now();
        while !(recipient
            .latest_sync_status()
            .unwrap()
            .scan_ranges
            .last()
            .unwrap()
            .block_range()
            .end
            == 12.into()
            && recipient.latest_sync_status().unwrap().is_complete())
        {
            if assert_start.elapsed() >= timeout {
                panic!("test time exceeded expected time to scan newly mined blocks");
            }
            tokio::time::sleep(Duration::from_millis(2_000)).await;
        }

        recipient.stop_sync().unwrap();
        recipient.await_sync().await.unwrap();

        // check all funds have been received and addresses have been added to the wallet, including the addresses
        // beyond the gap limit to prove the new blocks are being rescanend until the gap limit is satisfied
        check_client_balances!(recipient, i: 0 o: 0 s: 0 t: 500_000);
        for (id, addr) in gap_taddrs {
            assert!(
                recipient
                    .wallet()
                    .read()
                    .await
                    .transparent_addresses()
                    .iter()
                    .any(|(wallet_addr_id, wallet_addr)| *wallet_addr_id == id
                        && *wallet_addr == addr.encode(&recipient.chain_type()))
            );
        }
    }
}

/// A mock-chain send travels the mixnet route and says so: the receipt
/// names the Destination that accepted the transaction and the
/// session's SOCKS5 endpoint. Mock-net clients run with Mixnet Mode
/// switched on, so the route resolution and the retry policy run for
/// real; only the bytes take the mock indexer's channel instead of the
/// tunnel.
#[cfg(feature = "nym")]
#[tokio::test]
async fn a_mock_chain_send_reports_the_mixnet_route() {
    use crate::lightclient::send::TransmitRoute;

    let mut net = MockNet::launch().await;
    let mut recipient = net.client(HOSPITAL_MUSEUM, None).await;
    fund_client(&net, &recipient, &[(PoolType::ORCHARD, 100_000)], 1).await;
    recipient.sync_and_await().await.unwrap();
    check_client_balances!(recipient, i: 100_000 o: 0 s: 0 t: 0);

    let reports = from_inputs::quick_send_reported(
        &mut recipient,
        vec![(
            &synthetic_wallet::external_address(PoolType::ORCHARD),
            20_000,
            None,
        )],
    )
    .await
    .unwrap();

    for report in &reports {
        match &report.route {
            TransmitRoute::Mixnet {
                destination,
                via_socks5,
            } => {
                assert_eq!(
                    via_socks5,
                    &crate::mocks::transmission::MOCK_SOCKS5_ADDR.to_string()
                );
                assert_eq!(
                    destination,
                    net.indexer_uri()
                        .host()
                        .expect("the mock indexer has a host"),
                    "the Session Indexer receives the send"
                );
            }
            TransmitRoute::Nakednet { destination } => {
                panic!("a mixnet-on session leaked the transmission to nakednet at {destination}")
            }
        }
    }

    net.chain.write().await.mine_mempool();
    recipient.sync_and_await().await.unwrap();

    // 100_000 funding minus the 20_000 payment and its 10_000 one-orchard-
    // spend, two-logical-action ZIP-317 fee.
    check_client_balances!(recipient, i: 70_000 o: 0 s: 0 t: 0);
}

/// The falsifier for [`a_mock_chain_send_reports_the_mixnet_route`]: the
/// nakednet transmit policy routes a transmission over nakednet even while
/// the mixnet stands ready, and its receipt names the Session Indexer over
/// nakednet.
#[cfg(feature = "nym")]
#[tokio::test]
async fn the_nakednet_policy_reports_the_nakednet_route_over_a_ready_mixnet() {
    use crate::lightclient::send::TransmitRoute;

    let mut net = MockNet::launch().await;
    let mut recipient = net.client(HOSPITAL_MUSEUM, None).await;
    fund_client(&net, &recipient, &[(PoolType::ORCHARD, 100_000)], 1).await;
    recipient.sync_and_await().await.unwrap();

    assert!(recipient.read_mixnet_indicator().is_ready());
    recipient.set_transmit_policy(crate::mixnet::TransmitPolicy::Nakednet);

    let reports = from_inputs::quick_send_reported(
        &mut recipient,
        vec![(
            &synthetic_wallet::external_address(PoolType::ORCHARD),
            20_000,
            None,
        )],
    )
    .await
    .unwrap();

    for report in &reports {
        assert!(
            matches!(report.route, TransmitRoute::Nakednet { .. }),
            "a nakednet-policy session reported {:?} instead of nakednet",
            report.route
        );
    }
}

fn checkpoint_exists<S>(store: &S, height: u32) -> bool
where
    S: ShardStore<CheckpointId = BlockHeight>,
{
    store
        .get_checkpoint(&BlockHeight::from_u32(height))
        .expect("infallible")
        .is_some()
}

/// The rolling window's checkpoints and the pinned anchor boundaries survive a save and a reload, and the
/// reloaded wallet's first sync prunes against the restored retained set.
#[tokio::test]
async fn shardtree_roundtrip_restores_retained_checkpoints() {
    // the boundaries below the rolling window are pruned, so the retained set is the policy's pinned grid
    // rather than every boundary of the chain
    const BOUNDARIES_BELOW_THE_WINDOW: u32 = 3;
    // the pinned anchor boundaries are the checkpoints a tree holds beyond its rolling window
    const PINNED_BOUNDARIES: u32 =
        MAX_SHARDTREE_CHECKPOINTS - SHARDTREE_CHECKPOINT_ROLLING_WINDOW_SIZE;

    fn all_checkpoints_stored<S>(store: &S, chain_height: u32) -> bool
    where
        S: ShardStore<CheckpointId = BlockHeight>,
    {
        ((chain_height - SHARDTREE_CHECKPOINT_ROLLING_WINDOW_SIZE + 1)..=chain_height)
            .all(|height| checkpoint_exists(store, height))
    }

    /// The retained set is the pinned grid as of `chain_height`: the boundaries of the chain's
    /// ZIP 318 grid within `PINNED_BOUNDARIES` intervals below it, the interval measured in
    /// reference blocks (three blocks each on this chain, which activates NU7 at its second
    /// block).
    fn pinned_boundaries_retained<S>(
        store: &S,
        chain_height: u32,
        retention: &zcash_client_backend::data_api::anchor_retention::AnchorRetention,
    ) -> bool
    where
        S: ShardStore<CheckpointId = BlockHeight>,
    {
        let as_of = BlockHeight::from_u32(chain_height);
        let reference_blocks = PINNED_BOUNDARIES * ANCHOR_RETENTION_INTERVAL;
        let oldest = (0..=chain_height)
            .rev()
            .map(BlockHeight::from_u32)
            .find(|start| retention.spacing().advance(*start, reference_blocks) <= as_of)
            .unwrap_or(BlockHeight::from_u32(0));
        let expected: std::collections::BTreeSet<BlockHeight> = retention
            .retained_in_range(oldest..=as_of)
            .into_iter()
            .collect();
        store.retained_checkpoints().unwrap() == expected
    }

    let mut net = MockNet::launch().await;
    let spacing = zcash_protocol::zip318::BlockSpacing::for_network(&net.chain_type());
    let retention = zcash_client_backend::data_api::anchor_retention::AnchorRetention::new(
        ironwood_activation(&net).height(),
        spacing,
        zcash_client_backend::data_api::anchor_retention::AnchorRetentionInterval::default(),
    );
    let grid = zcash_protocol::zip318::AnchorGrid::new(
        zcash_pool_migration::scheduling::AnchorBucketInterval::ZIP_318,
        spacing,
    );
    let third_boundary = (0..BOUNDARIES_BELOW_THE_WINDOW)
        .fold(BlockHeight::from_u32(0), |boundary, _| {
            grid.boundary_after(boundary)
        });
    let mut chain_height = u32::from(third_boundary) + SHARDTREE_CHECKPOINT_ROLLING_WINDOW_SIZE + 1;
    let mut recipient = net.client(HOSPITAL_MUSEUM, None).await;

    net.chain.write().await.mine_empty_blocks(chain_height - 2);
    recipient.sync_and_await().await.unwrap();

    // create shielded note commitments to trigger checkpoint pruning
    let recipient_ua =
        get_base_address(&recipient, PoolType::Shielded(ShieldedPool::Orchard)).await;
    fund(&net, vec![(&recipient_ua, 100_000, None)], 1).await;
    recipient.sync_and_await().await.unwrap();

    {
        let shard_trees = &recipient.wallet().read().await.shard_trees;
        assert!(all_checkpoints_stored(
            shard_trees.sapling.store(),
            chain_height
        ));
        assert!(all_checkpoints_stored(
            shard_trees.orchard.store(),
            chain_height
        ));
        assert!(all_checkpoints_stored(
            shard_trees.ironwood.store(),
            chain_height
        ));
        assert!(pinned_boundaries_retained(
            shard_trees.sapling.store(),
            chain_height,
            &retention
        ));
        assert!(pinned_boundaries_retained(
            shard_trees.orchard.store(),
            chain_height,
            &retention
        ));
        assert!(pinned_boundaries_retained(
            shard_trees.ironwood.store(),
            chain_height,
            &retention
        ));
    }

    recipient.save_task().await;
    recipient.wait_for_save().await;
    recipient.shutdown_save_task().await.unwrap();
    drop(recipient);

    let mut reloaded_recipient = net.client_from_file(0).await;
    // create shielded note commitments to trigger checkpoint pruning on first sync of reloaded client
    fund(&net, vec![(&recipient_ua, 100_000, None)], 1).await;
    chain_height += 2;
    reloaded_recipient.sync_and_await().await.unwrap();
    {
        let shard_trees = &reloaded_recipient.wallet().read().await.shard_trees;
        assert!(all_checkpoints_stored(
            shard_trees.sapling.store(),
            chain_height
        ));
        assert!(all_checkpoints_stored(
            shard_trees.orchard.store(),
            chain_height
        ));
        assert!(all_checkpoints_stored(
            shard_trees.ironwood.store(),
            chain_height
        ));
        assert!(pinned_boundaries_retained(
            shard_trees.sapling.store(),
            chain_height,
            &retention
        ));
        assert!(pinned_boundaries_retained(
            shard_trees.orchard.store(),
            chain_height,
            &retention
        ));
        assert!(pinned_boundaries_retained(
            shard_trees.ironwood.store(),
            chain_height,
            &retention
        ));
    }
}

#[tokio::test]
async fn store_all_checkpoints_in_verification_window_on_the_mock_chain() {
    const PAYMENT: u64 = 10_000;
    const DENSE_CYCLES: u32 = 3;
    const EMPTY_MIDDLE_BLOCKS: u32 = 86;

    async fn dense_cycle(net: &MockNet, orchard_address: &str, sapling_address: &str) {
        fund(net, vec![(orchard_address, PAYMENT, None)], 0).await;
        fund(net, vec![(sapling_address, PAYMENT, None)], 0).await;
        fund(
            net,
            vec![
                (orchard_address, PAYMENT, None),
                (sapling_address, PAYMENT, None),
            ],
            1,
        )
        .await;
    }

    let mut net = MockNet::launch().await;
    let mut recipient = net.client(HOSPITAL_MUSEUM, None).await;
    let orchard_address =
        get_base_address(&recipient, PoolType::Shielded(ShieldedPool::Orchard)).await;
    let sapling_address =
        get_base_address(&recipient, PoolType::Shielded(ShieldedPool::Sapling)).await;

    net.chain.write().await.mine_empty_blocks(1);
    for _ in 0..DENSE_CYCLES {
        dense_cycle(&net, &orchard_address, &sapling_address).await;
    }
    net.chain
        .write()
        .await
        .mine_empty_blocks(EMPTY_MIDDLE_BLOCKS);
    for _ in 0..DENSE_CYCLES {
        dense_cycle(&net, &orchard_address, &sapling_address).await;
    }
    recipient.sync_and_await().await.unwrap();

    let tip = net.chain.read().await.tip();
    // the chain is shorter than the re-org allowance, so the window reaches the birthday
    let window_start = tip
        .saturating_sub(pepper_sync::sync::MAX_REORG_ALLOWANCE - 1)
        .max(MockNet::DEFAULT_BIRTHDAY);
    let wallet = recipient.wallet().read().await;
    let shard_trees = &wallet.shard_trees;
    for height in window_start..=tip {
        assert!(
            checkpoint_exists(shard_trees.sapling.store(), height),
            "missing sapling checkpoint at height {height}"
        );
        assert!(
            checkpoint_exists(shard_trees.orchard.store(), height),
            "missing orchard checkpoint at height {height}"
        );
        assert!(
            checkpoint_exists(shard_trees.ironwood.store(), height),
            "missing ironwood checkpoint at height {height}"
        );
    }
}

/// A session stopped between the loads of one scan task leaves the wallet able to spend: the last processed load
/// placed a checkpoint on its last block in every pool, the proposal anchors there, and the next session completes
/// the task.
#[tokio::test]
async fn a_session_stopped_between_the_loads_of_a_task_spends_from_the_last_load() {
    // at the lowest performance level a load holds 2048 outputs, so four filler blocks fill a load and the rest of
    // the chain splits into further loads whose scan outlasts the stop
    const FILLER_ACTIONS_PER_BLOCK: usize = 512;
    const FILLER_BLOCKS: u32 = 48;
    const FUNDING: u64 = 100_000;
    const PAYMENT: u64 = 20_000;
    // the funding minus the payment and its 10_000 one-orchard-spend, two-logical-action ZIP-317 fee
    const REMAINING: u64 = FUNDING - PAYMENT - 10_000;

    let mut net = MockNet::launch().await;
    let mut settings = crate::testutils::default_test_wallet_settings();
    settings.sync_config.performance_level = pepper_sync::config::PerformanceLevel::Low;
    let mut recipient = net.client(HOSPITAL_MUSEUM, Some(settings)).await;
    fund_client(&net, &recipient, &[(PoolType::ORCHARD, FUNDING)], 0).await;
    {
        let mut chain = net.chain.write().await;
        for _ in 0..FILLER_BLOCKS {
            chain.mine_filler_orchard_block(FILLER_ACTIONS_PER_BLOCK);
        }
    }
    let tip = net.chain.read().await.tip();

    recipient.sync().await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(60), async {
        loop {
            if recipient
                .wallet()
                .read()
                .await
                .sync_state
                .scan_ranges()
                .iter()
                .any(|range| range.priority() == pepper_sync::sync::ScanPriority::Scanned)
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the first load is processed");
    recipient.stop_sync().unwrap();
    recipient.await_sync().await.unwrap();

    let highest_scanned_height = recipient
        .wallet()
        .read()
        .await
        .sync_state
        .highest_scanned_height()
        .unwrap();
    assert!(
        highest_scanned_height < BlockHeight::from_u32(tip),
        "the session must stop before the task completes, raise FILLER_BLOCKS if it does not"
    );
    {
        let wallet = recipient.wallet().read().await;
        let shard_trees = &wallet.shard_trees;
        let last_scanned = u32::from(highest_scanned_height);
        assert!(checkpoint_exists(shard_trees.sapling.store(), last_scanned));
        assert!(checkpoint_exists(shard_trees.orchard.store(), last_scanned));
        assert!(checkpoint_exists(
            shard_trees.ironwood.store(),
            last_scanned
        ));
    }

    from_inputs::quick_send(
        &mut recipient,
        vec![(
            &synthetic_wallet::external_address(PoolType::ORCHARD),
            PAYMENT,
            None,
        )],
    )
    .await
    .expect("the stopped wallet spends from the last processed load");

    net.chain.write().await.mine_mempool();
    recipient.sync_and_await().await.unwrap();
    check_client_balances!(recipient, i: REMAINING o: 0 s: 0 t: 0);
}

mod strict_chain {
    use std::time::Duration;

    use zaino_proto::tonic::Code;
    use zcash_protocol::consensus::COINBASE_MATURITY_BLOCKS;
    use zcash_protocol::value::Zatoshis;
    use zl_common::status::ConfirmationStatus;

    use pepper_sync::wallet::KeyIdInterface;
    use pepper_sync::wallet::traits::SyncWallet;

    use crate::lightclient::LightClient;
    use crate::testutils::chain_generics::fixtures;
    use crate::testutils::mock_indexer::{self, Fault, LostSendDestination, Rpc};

    use super::*;

    const PAYMENT: u64 = 10_000;
    const REWARD_ZATS: u64 = 1_000_000;
    const REWARD: Zatoshis = Zatoshis::const_from_u64(REWARD_ZATS);

    async fn funded_sender(net: &mut MockNet) -> LightClient {
        let mut sender = funded_client(net, &[(PoolType::ORCHARD, FUNDING)], 1).await;
        sender.set_transmit_retry_interval(Duration::ZERO);
        check_client_balances!(sender, i: FUNDING o: 0 s: 0 t: 0);
        sender
    }

    #[tokio::test]
    async fn rejected_transaction_gets_failed_status() {
        let mut net = MockNet::launch().await;
        let mut sender = funded_sender(&mut net).await;
        from_inputs::propose(
            &mut sender,
            vec![(
                &synthetic_wallet::external_address(PoolType::ORCHARD),
                PAYMENT,
                None,
            )],
        )
        .await
        .unwrap();
        let calculated = sender.calculate_stored_proposal().await.unwrap();
        let expiry = {
            let wallet = sender.wallet().read().await;
            wallet
                .wallet_transactions
                .get(&calculated[0])
                .unwrap()
                .transaction()
                .expiry_height()
        };
        {
            let mut chain = net.chain.write().await;
            let tip = chain.tip();
            chain.mine_empty_blocks(u32::from(expiry) - tip);
        }

        let err = sender
            .transmit_calculated(calculated.clone())
            .await
            .unwrap_err();
        assert!(format!("{err:?}").contains("expired"), "{err:?}");
        let wallet = sender.wallet().read().await;
        assert!(matches!(
            wallet
                .wallet_transactions
                .get(&calculated[0])
                .unwrap()
                .status(),
            ConfirmationStatus::Failed(_)
        ));
        assert_eq!(net.chain.read().await.mempool_len(), 0);
    }

    #[tokio::test]
    async fn transmitted_transaction_has_mempool_status_before_mining() {
        let mut net = MockNet::launch().await;
        let mut sender = funded_sender(&mut net).await;
        let txids = from_inputs::quick_send(
            &mut sender,
            vec![(
                &synthetic_wallet::external_address(PoolType::ORCHARD),
                PAYMENT,
                None,
            )],
        )
        .await
        .unwrap();
        assert_eq!(net.chain.read().await.mempool_len(), 1);

        sender.sync_and_await().await.unwrap();
        let summaries = sender.transaction_summaries(false).await.unwrap();
        let sent = summaries
            .iter()
            .find(|summary| summary.txid == txids[0])
            .unwrap();
        assert!(
            matches!(sent.status, ConfirmationStatus::Mempool(_)),
            "{:?}",
            sent.status
        );

        net.chain.write().await.mine_mempool();
        sender.sync_and_await().await.unwrap();
        let summaries = sender.transaction_summaries(false).await.unwrap();
        let sent = summaries
            .iter()
            .find(|summary| summary.txid == txids[0])
            .unwrap();
        assert!(matches!(sent.status, ConfirmationStatus::Confirmed(_)));
    }

    #[tokio::test]
    async fn sync_recovers_from_a_truncated_block_stream() {
        let mut net = MockNet::launch().await;
        let mut recipient = net.client(HOSPITAL_MUSEUM, None).await;
        let recipient_ua =
            get_base_address(&recipient, PoolType::Shielded(ShieldedPool::Orchard)).await;
        fund(&net, vec![(&recipient_ua, FUNDING, None)], 3).await;
        net.chain
            .write()
            .await
            .faults
            .inject(Rpc::BlockRange, Fault::TruncateStream { after: 1 });

        recipient.sync_and_await().await.unwrap();
        assert_eq!(net.chain.read().await.faults.pending(Rpc::BlockRange), 0);
        check_client_balances!(recipient, i: FUNDING o: 0 s: 0 t: 0);
    }

    #[tokio::test]
    async fn wait_for_sync_on_a_shared_reference_closes_the_status_channel() {
        let mut net = MockNet::launch().await;
        let mut client = net.client(HOSPITAL_MUSEUM, None).await;
        net.chain.write().await.mine_empty_blocks(2);

        client.sync().await.unwrap();
        let mut status = client.subscribe_sync_status();
        let shared = &client;
        shared.wait_for_sync().await;

        assert!(
            status.changed().await.is_ok(),
            "the sync engine pushed a status update"
        );
        assert!(status.borrow_and_update().is_some());
        assert!(
            status.changed().await.is_err(),
            "the watch channel closed when sync finished"
        );
        client.await_sync().await.unwrap();
        assert_eq!(
            client.sync_mode(),
            pepper_sync::wallet::SyncMode::NotRunning
        );
    }

    #[tokio::test]
    async fn sync_fails_while_the_indexer_is_unavailable() {
        let mut net = MockNet::launch().await;
        let mut client = net.client(HOSPITAL_MUSEUM, None).await;
        net.chain.write().await.mine_empty_blocks(2);
        {
            let mut chain = net.chain.write().await;
            for _ in 0..5 {
                chain.faults.inject(
                    Rpc::LatestBlock,
                    Fault::Fail(Code::Unavailable, "mock outage".to_string()),
                );
            }
        }
        assert!(client.sync_and_await().await.is_err());
    }

    #[tokio::test]
    async fn coinbase_reward_becomes_spendable_after_maturity() {
        let mut net = MockNet::launch().await;
        let mut miner = net.client(HOSPITAL_MUSEUM, None).await;
        miner.set_transmit_retry_interval(Duration::ZERO);
        let miner_taddr = get_base_address(&miner, PoolType::Transparent).await;
        let coinbase = {
            let mut chain = net.chain.write().await;
            let coinbase = chain.mine_block_rewarding(&miner_taddr, REWARD, vec![]);
            chain.mine_empty_blocks(1);
            coinbase
        };
        miner.sync_and_await().await.unwrap();
        check_client_balances!(miner, i: 0 o: 0 s: 0 t: 0);
        let summaries = miner.transaction_summaries(false).await.unwrap();
        assert!(summaries.iter().any(|summary| summary.value == REWARD_ZATS
            && summary.status == ConfirmationStatus::Confirmed(BlockHeight::from_u32(1))));
        assert!(!coinbase.is_empty());

        net.chain
            .write()
            .await
            .mine_empty_blocks(COINBASE_MATURITY_BLOCKS);
        miner.sync_and_await().await.unwrap();
        check_client_balances!(miner, i: 0 o: 0 s: 0 t: REWARD_ZATS);

        miner.quick_shield(zip32::AccountId::ZERO).await.unwrap();
        assert_eq!(net.chain.read().await.mempool_len(), 1);
        net.chain.write().await.mine_mempool();
        miner.sync_and_await().await.unwrap();
        let balance = miner.account_balance(zip32::AccountId::ZERO).await.unwrap();
        assert_eq!(balance.confirmed_transparent_balance.unwrap().into_u64(), 0);
        assert!(balance.total_ironwood_balance.unwrap().into_u64() > 0);
    }

    #[tokio::test]
    async fn generate_a_range_of_value_transfers_on_the_mock_chain() {
        fixtures::create_various_value_transfers::<MockNet>().await;
    }

    #[tokio::test]
    async fn send_shield_cycle_on_the_mock_chain() {
        fixtures::send_shield_cycle::<MockNet>(1).await;
    }

    use nonempty::NonEmpty;
    use pepper_sync::keys::transparent::TransparentScope;
    use pepper_sync::wallet::OutputInterface;
    use zcash_client_backend::data_api::OutputLockStore;
    use zcash_client_backend::zip321::{Payment, TransactionRequest};
    use zcash_primitives::transaction::TxId;

    use crate::wallet::LightWallet;

    const RETRIES_BEFORE_DELIVERY_CHECK: usize = 4;
    const ONE_INPUT_SEND_FEE: u64 = 10_000;
    const QUEUED_REJECTIONS: usize = 40;

    fn expected_after_one_send() -> u64 {
        FUNDING - PAYMENT - ONE_INPUT_SEND_FEE
    }

    fn ironwood_notes_unspent(wallet: &LightWallet) -> bool {
        let pending_spends = pepper_sync::pending_spends(&wallet.wallet_transactions);
        wallet
            .wallet_transactions
            .values()
            .flat_map(IronwoodNote::transaction_outputs)
            .all(|note| {
                note.spending_transaction().is_none()
                    && !pending_spends.contains_key(&note.output_id())
            })
    }

    fn refund_address_count(wallet: &LightWallet) -> usize {
        wallet
            .transparent_addresses()
            .keys()
            .filter(|id| id.scope() == TransparentScope::Refund)
            .count()
    }

    async fn status_of(client: &LightClient, txid: &TxId) -> ConfirmationStatus {
        client
            .wallet()
            .read()
            .await
            .wallet_transactions
            .get(txid)
            .unwrap()
            .status()
    }

    async fn calculated_send(sender: &mut LightClient) -> NonEmpty<TxId> {
        from_inputs::propose(
            sender,
            vec![(
                &synthetic_wallet::external_address(PoolType::ORCHARD),
                PAYMENT,
                None,
            )],
        )
        .await
        .unwrap();
        sender.calculate_stored_proposal().await.unwrap()
    }

    async fn expiry_of(sender: &LightClient, txid: &TxId) -> BlockHeight {
        sender
            .wallet()
            .read()
            .await
            .wallet_transactions
            .get(txid)
            .unwrap()
            .transaction()
            .expiry_height()
    }

    async fn transmit_after_expiry(net: &MockNet, sender: &mut LightClient) -> NonEmpty<TxId> {
        let calculated = calculated_send(sender).await;
        let expiry = expiry_of(sender, &calculated[0]).await;
        {
            let mut chain = net.chain.write().await;
            let tip = chain.tip();
            chain.mine_empty_blocks(u32::from(expiry) - tip);
        }
        sender
            .transmit_calculated(calculated.clone())
            .await
            .unwrap_err();
        assert!(matches!(
            status_of(sender, &calculated[0]).await,
            ConfirmationStatus::Failed(_)
        ));
        calculated
    }

    fn tex_request() -> TransactionRequest {
        let tex_address = synthetic_wallet::external_tex_address();
        TransactionRequest::new(vec![Payment::without_memo(
            zcash_address::ZcashAddress::try_from_encoded(&tex_address).unwrap(),
            Zatoshis::const_from_u64(PAYMENT),
        )])
        .unwrap()
    }

    async fn calculated_tex_send(sender: &mut LightClient) -> NonEmpty<TxId> {
        sender
            .propose_send(tex_request(), zip32::AccountId::ZERO)
            .await
            .unwrap();
        let calculated = sender.calculate_stored_proposal().await.unwrap();
        assert_eq!(calculated.len(), 2);
        calculated
    }

    fn inject_send_failures(chain: &mut crate::testutils::mock_indexer::MockChain, count: usize) {
        for _ in 0..count {
            chain.faults.inject(
                Rpc::SendTransaction,
                Fault::Fail(Code::Unavailable, "mock outage".to_string()),
            );
        }
    }

    #[tokio::test]
    async fn accepted_send_marked_failed_is_confirmed_after_mining() {
        let mut net = MockNet::launch().await;
        let mut sender = funded_sender(&mut net).await;
        let calculated = calculated_send(&mut sender).await;
        {
            let mut chain = net.chain.write().await;
            chain.lose_next_send_response = Some(LostSendDestination::Mempool);
            chain
                .faults
                .inject(Rpc::SendTransaction, Fault::Delay(Duration::ZERO));
            inject_send_failures(&mut chain, QUEUED_REJECTIONS);
        }

        sender
            .transmit_calculated(calculated.clone())
            .await
            .unwrap_err();
        assert!(matches!(
            status_of(&sender, &calculated[0]).await,
            ConfirmationStatus::Failed(_)
        ));
        assert_eq!(net.chain.read().await.mempool_len(), 1);
        assert!(ironwood_notes_unspent(&*sender.wallet().read().await));

        net.chain.write().await.mine_mempool();
        sender.sync_and_await().await.unwrap();
        assert!(matches!(
            status_of(&sender, &calculated[0]).await,
            ConfirmationStatus::Confirmed(_)
        ));
        let expected = expected_after_one_send();
        check_client_balances!(sender, i: expected o: 0 s: 0 t: 0);
    }

    #[tokio::test]
    async fn released_inputs_are_reselected_after_a_rejection() {
        let mut net = MockNet::launch().await;
        let mut sender = funded_sender(&mut net).await;
        transmit_after_expiry(&net, &mut sender).await;
        assert!(ironwood_notes_unspent(&*sender.wallet().read().await));

        sender.sync_and_await().await.unwrap();
        let resent = from_inputs::quick_send(
            &mut sender,
            vec![(
                &synthetic_wallet::external_address(PoolType::ORCHARD),
                PAYMENT,
                None,
            )],
        )
        .await
        .unwrap();
        assert_eq!(net.chain.read().await.mempool_len(), 1);
        net.chain.write().await.mine_mempool();
        sender.sync_and_await().await.unwrap();
        assert!(matches!(
            status_of(&sender, &resent[0]).await,
            ConfirmationStatus::Confirmed(_)
        ));
        let expected = expected_after_one_send();
        check_client_balances!(sender, i: expected o: 0 s: 0 t: 0);
    }

    #[tokio::test]
    async fn later_step_rejected_leaves_earlier_step_transmitted() {
        let mut net = MockNet::launch().await;
        let mut sender = funded_sender(&mut net).await;
        let calculated = calculated_tex_send(&mut sender).await;
        {
            let mut chain = net.chain.write().await;
            chain
                .faults
                .inject(Rpc::SendTransaction, Fault::Delay(Duration::ZERO));
            inject_send_failures(&mut chain, QUEUED_REJECTIONS);
        }

        sender
            .transmit_calculated(calculated.clone())
            .await
            .unwrap_err();
        assert!(matches!(
            status_of(&sender, &calculated[0]).await,
            ConfirmationStatus::Transmitted(_)
        ));
        assert!(matches!(
            status_of(&sender, &calculated[1]).await,
            ConfirmationStatus::Failed(_)
        ));
        assert_eq!(net.chain.read().await.mempool_len(), 1);

        net.chain.write().await.mine_mempool();
        sender.sync_and_await().await.unwrap();
        assert!(matches!(
            status_of(&sender, &calculated[0]).await,
            ConfirmationStatus::Confirmed(_)
        ));
        assert!(matches!(
            status_of(&sender, &calculated[1]).await,
            ConfirmationStatus::Failed(_)
        ));
        let balance = sender
            .account_balance(zip32::AccountId::ZERO)
            .await
            .unwrap();
        assert!(balance.confirmed_transparent_balance.unwrap().into_u64() > 0);
    }

    async fn failed_first_step_via_quick_send(net: &MockNet, sender: &mut LightClient) {
        inject_send_failures(&mut *net.chain.write().await, QUEUED_REJECTIONS);
        sender
            .quick_send(tex_request(), zip32::AccountId::ZERO, true)
            .await
            .unwrap_err();
    }

    fn steps_by_status(wallet: &LightWallet) -> (Vec<TxId>, Vec<TxId>) {
        let mut failed = Vec::new();
        let mut calculated = Vec::new();
        for transaction in wallet.wallet_transactions.values() {
            match transaction.status() {
                ConfirmationStatus::Failed(_) => failed.push(transaction.txid()),
                ConfirmationStatus::Calculated(_) => calculated.push(transaction.txid()),
                _ => (),
            }
        }
        (failed, calculated)
    }

    fn refund_address_ids(
        wallet: &LightWallet,
        account_id: zip32::AccountId,
    ) -> Vec<pepper_sync::keys::transparent::TransparentAddressId> {
        wallet
            .transparent_addresses()
            .keys()
            .filter(|id| id.scope() == TransparentScope::Refund && id.account_id() == account_id)
            .copied()
            .collect()
    }

    async fn confirmed_tex_send(net: &MockNet, sender: &mut LightClient) -> NonEmpty<TxId> {
        let steps = sender
            .quick_send(tex_request(), zip32::AccountId::ZERO, true)
            .await
            .unwrap();
        assert_eq!(steps.len(), 2);
        assert_eq!(net.chain.read().await.mempool_len(), 2);
        net.chain.write().await.mine_mempool();
        sender.sync_and_await().await.unwrap();
        steps
    }

    #[tokio::test]
    async fn tex_send_confirms_on_the_strict_mock_chain() {
        let mut net = MockNet::launch().await;
        let mut sender = funded_sender(&mut net).await;
        let steps = confirmed_tex_send(&net, &mut sender).await;
        for txid in &steps {
            assert!(matches!(
                status_of(&sender, txid).await,
                ConfirmationStatus::Confirmed(_)
            ));
        }
        let wallet = sender.wallet().read().await;
        assert_eq!(refund_address_ids(&wallet, zip32::AccountId::ZERO).len(), 1);
        assert_eq!(net.chain.read().await.mempool_len(), 0);
    }

    async fn outgoing_coin_recipients(sender: &LightClient, txid: &TxId) -> Vec<String> {
        sender
            .transaction_summaries(false)
            .await
            .unwrap()
            .iter()
            .find(|summary| summary.txid == *txid)
            .unwrap()
            .outgoing_transparent_coins
            .iter()
            .map(|coin| coin.recipient.clone())
            .collect()
    }

    #[tokio::test]
    async fn tex_send_shows_the_tex_recipient_across_a_rescan() {
        let mut net = MockNet::launch().await;
        let mut sender = funded_sender(&mut net).await;
        let steps = confirmed_tex_send(&net, &mut sender).await;
        let tex_recipient = vec![synthetic_wallet::external_tex_address()];
        assert_eq!(
            outgoing_coin_recipients(&sender, steps.last()).await,
            tex_recipient
        );

        sender.rescan_and_await().await.unwrap();
        assert_eq!(
            outgoing_coin_recipients(&sender, steps.last()).await,
            tex_recipient
        );
    }

    #[cfg(feature = "perspective")]
    #[tokio::test]
    async fn tex_send_to_own_key_beside_a_stranger_is_one_send() {
        use crate::perspective::value_transfer;

        let mut net = MockNet::launch().await;
        let mut sender = funded_sender(&mut net).await;
        let (_, own_address) = sender
            .generate_transparent_address(zip32::AccountId::ZERO, false)
            .await
            .expect("a seed wallet holds the transparent keys of account zero");
        let zcash_transparent::address::TransparentAddress::PublicKeyHash(own_hash) = own_address
        else {
            panic!("a wallet derives only P2PKH transparent addresses")
        };
        let own_tex_address = crate::testutils::interpret_taddr_as_tex_addr(
            own_hash,
            &sender.wallet().read().await.chain_type(),
        );
        let stranger_tex_address = synthetic_wallet::external_tex_address();
        let payments = [&own_tex_address, &stranger_tex_address]
            .map(|tex_address| {
                Payment::without_memo(
                    zcash_address::ZcashAddress::try_from_encoded(tex_address)
                        .expect("a TEX address this test just encoded parses"),
                    Zatoshis::const_from_u64(PAYMENT),
                )
            })
            .to_vec();
        let request = TransactionRequest::new(payments)
            .expect("two payments to distinct addresses form a request");

        let steps = sender
            .quick_send(request, zip32::AccountId::ZERO, true)
            .await
            .expect("the funded sender covers two TEX payments and both fees");
        net.chain.write().await.mine_mempool();
        sender
            .sync_and_await()
            .await
            .expect("the mock indexer serves the mined block");

        let send_recipients = sender
            .value_transfers(false)
            .await
            .expect("every recipient of a confirmed transaction decodes")
            .iter()
            .filter(|transfer| {
                transfer.txid == *steps.last()
                    && transfer.kind
                        == value_transfer::ValueTransferKind::Sent(
                            value_transfer::SentValueTransfer::Send,
                        )
            })
            .map(|transfer| transfer.recipient_address.clone())
            .collect::<Vec<_>>();
        assert_eq!(send_recipients, [Some(stranger_tex_address)]);
    }

    #[tokio::test]
    async fn failed_send_in_one_account_keeps_refund_addresses_of_other_accounts() {
        let mut net = MockNet::launch().await;
        let mut sender = funded_sender(&mut net).await;
        confirmed_tex_send(&net, &mut sender).await;
        let other_account = zip32::AccountId::try_from(1).unwrap();
        let other_ua = {
            let mut wallet = sender.wallet().write().await;
            wallet.create_new_account().unwrap();
            let (_, address) = wallet
                .generate_unified_address(ReceiverSelection::all_shielded(), other_account)
                .unwrap();
            address.encode(&wallet.chain_type())
        };
        fund(&net, vec![(&other_ua, FUNDING, None)], 1).await;
        sender.sync_and_await().await.unwrap();
        assert_eq!(
            sender
                .account_balance(other_account)
                .await
                .unwrap()
                .confirmed_ironwood_balance
                .unwrap()
                .into_u64(),
            FUNDING
        );
        let first_account_refunds_before =
            refund_address_ids(&*sender.wallet().read().await, zip32::AccountId::ZERO);
        assert_eq!(first_account_refunds_before.len(), 1);

        inject_send_failures(&mut *net.chain.write().await, QUEUED_REJECTIONS);
        sender
            .quick_send(tex_request(), other_account, true)
            .await
            .unwrap_err();

        let wallet = sender.wallet().read().await;
        assert_eq!(
            refund_address_ids(&wallet, zip32::AccountId::ZERO),
            first_account_refunds_before
        );
        assert!(refund_address_ids(&wallet, other_account).is_empty());
    }

    #[tokio::test]
    async fn failed_first_step_via_quick_send_truncates_refund_addresses() {
        let mut net = MockNet::launch().await;
        let mut sender = funded_sender(&mut net).await;
        let refund_addresses_before = refund_address_count(&*sender.wallet().read().await);
        failed_first_step_via_quick_send(&net, &mut sender).await;
        let wallet = sender.wallet().read().await;
        assert!(ironwood_notes_unspent(&wallet));
        assert_eq!(refund_address_count(&wallet), refund_addresses_before);
        assert_eq!(net.chain.read().await.mempool_len(), 0);
    }

    #[tokio::test]
    async fn failed_first_step_via_quick_send_fails_the_second_step() {
        let mut net = MockNet::launch().await;
        let mut sender = funded_sender(&mut net).await;
        failed_first_step_via_quick_send(&net, &mut sender).await;
        let (failed, calculated) = steps_by_status(&*sender.wallet().read().await);
        assert_eq!(failed.len(), 2);
        assert!(
            calculated.is_empty(),
            "the second step must not stay Calculated after the first step failed: {calculated:?}"
        );
    }

    #[tokio::test]
    async fn failed_first_step_via_transmit_calculated_truncates_refund_addresses() {
        let mut net = MockNet::launch().await;
        let mut sender = funded_sender(&mut net).await;
        let refund_addresses_before = refund_address_count(&*sender.wallet().read().await);
        let calculated = calculated_tex_send(&mut sender).await;
        inject_send_failures(&mut *net.chain.write().await, QUEUED_REJECTIONS);
        sender
            .transmit_calculated(calculated.clone())
            .await
            .unwrap_err();
        assert!(matches!(
            status_of(&sender, &calculated[0]).await,
            ConfirmationStatus::Failed(_)
        ));
        let wallet = sender.wallet().read().await;
        assert!(ironwood_notes_unspent(&wallet));
        assert_eq!(refund_address_count(&wallet), refund_addresses_before);
    }

    #[tokio::test]
    async fn output_locks_are_released_after_a_rejection() {
        let mut net = MockNet::launch().await;
        let mut sender = funded_sender(&mut net).await;
        transmit_after_expiry(&net, &mut sender).await;
        let wallet = sender.wallet().read().await;
        assert!(
            wallet
                .get_locked_outputs(zip32::AccountId::ZERO)
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn failed_send_survives_a_wallet_file_round_trip() {
        let mut net = MockNet::launch().await;
        let mut sender = funded_sender(&mut net).await;
        let calculated = transmit_after_expiry(&net, &mut sender).await;
        sender.save_task().await;
        sender.wait_for_save().await;
        sender.shutdown_save_task().await.unwrap();
        drop(sender);

        let mut reloaded = net.client_from_file(0).await;
        reloaded.set_transmit_retry_interval(Duration::ZERO);
        assert!(matches!(
            status_of(&reloaded, &calculated[0]).await,
            ConfirmationStatus::Failed(_)
        ));
        assert!(ironwood_notes_unspent(&*reloaded.wallet().read().await));

        reloaded.sync_and_await().await.unwrap();
        from_inputs::quick_send(
            &mut reloaded,
            vec![(
                &synthetic_wallet::external_address(PoolType::ORCHARD),
                PAYMENT,
                None,
            )],
        )
        .await
        .unwrap();
        net.chain.write().await.mine_mempool();
        reloaded.sync_and_await().await.unwrap();
        let expected = expected_after_one_send();
        check_client_balances!(reloaded, i: expected o: 0 s: 0 t: 0);
    }

    #[tokio::test]
    async fn a_rejection_is_retried_three_times_before_failing() {
        let mut net = MockNet::launch().await;
        let mut sender = funded_sender(&mut net).await;
        let calculated = calculated_send(&mut sender).await;
        net.chain.write().await.answer_sends_with_error_code =
            Some(mock_indexer::VALIDATOR_VERIFY_CODE);

        sender
            .transmit_calculated(calculated.clone())
            .await
            .unwrap_err();
        let attempts = usize::try_from(net.chain.read().await.rejected_sends);
        assert!(attempts.is_ok_and(|attempts| attempts > 0));
        assert_eq!(
            attempts.map(|attempts| attempts % RETRIES_BEFORE_DELIVERY_CHECK),
            Ok(0)
        );
        assert!(matches!(
            status_of(&sender, &calculated[0]).await,
            ConfirmationStatus::Failed(_)
        ));
    }

    use zcash_primitives::transaction::Transaction;
    use zcash_protocol::consensus::BranchId;

    const BLOCK_FETCH_FAILURES: usize = 8;

    fn expiry_of_bytes(net: &MockNet, bytes: &[u8]) -> BlockHeight {
        Transaction::read(
            bytes,
            BranchId::for_height(&net.chain_type(), BlockHeight::from_u32(1)),
        )
        .unwrap()
        .expiry_height()
    }

    async fn pending_txid(client: &LightClient) -> TxId {
        client
            .wallet()
            .read()
            .await
            .wallet_transactions
            .values()
            .find(|transaction| transaction.status().is_pending())
            .unwrap()
            .txid()
    }

    async fn mine_past_expiry(net: &MockNet, expiry: BlockHeight) {
        let mut chain = net.chain.write().await;
        chain.mine_mempool();
        let tip = chain.tip();
        chain.mine_empty_blocks(u32::from(expiry) - tip);
    }

    async fn fail_next_block_fetches(net: &MockNet) {
        let mut chain = net.chain.write().await;
        for _ in 0..BLOCK_FETCH_FAILURES {
            chain.faults.inject(
                Rpc::BlockRange,
                Fault::Fail(Code::Unavailable, "mock outage".to_string()),
            );
        }
    }

    #[tokio::test]
    async fn received_transaction_is_not_failed_by_a_session_that_never_scans_its_block() {
        let mut net = MockNet::launch().await;
        let mut recipient = net.client(HOSPITAL_MUSEUM, None).await;
        let recipient_ua =
            get_base_address(&recipient, PoolType::Shielded(ShieldedPool::Orchard)).await;
        net.chain.write().await.mine_empty_blocks(1);
        recipient.sync_and_await().await.unwrap();

        let funding = net
            .funding_transaction(vec![(&recipient_ua, FUNDING, None)])
            .await;
        let expiry = expiry_of_bytes(&net, &funding);
        net.chain.write().await.enter_mempool(funding);
        recipient.sync_and_await().await.unwrap();
        let txid = pending_txid(&recipient).await;
        assert!(matches!(
            status_of(&recipient, &txid).await,
            ConfirmationStatus::Mempool(_)
        ));

        mine_past_expiry(&net, expiry).await;
        fail_next_block_fetches(&net).await;
        assert!(recipient.sync_and_await().await.is_err());
        assert!(
            !matches!(
                status_of(&recipient, &txid).await,
                ConfirmationStatus::Failed(_)
            ),
            "a received transaction mined in an unscanned block was marked Failed"
        );

        net.chain.write().await.faults.clear(Rpc::BlockRange);
        recipient.sync_and_await().await.unwrap();
        assert!(matches!(
            status_of(&recipient, &txid).await,
            ConfirmationStatus::Confirmed(_)
        ));
        check_client_balances!(recipient, i: FUNDING o: 0 s: 0 t: 0);
    }

    #[tokio::test]
    async fn received_transaction_that_expires_unmined_is_failed() {
        let mut net = MockNet::launch().await;
        let mut recipient = net.client(HOSPITAL_MUSEUM, None).await;
        let recipient_ua =
            get_base_address(&recipient, PoolType::Shielded(ShieldedPool::Orchard)).await;
        net.chain.write().await.mine_empty_blocks(1);
        recipient.sync_and_await().await.unwrap();

        let funding = net
            .funding_transaction(vec![(&recipient_ua, FUNDING, None)])
            .await;
        let expiry = expiry_of_bytes(&net, &funding);
        net.chain.write().await.enter_mempool(funding);
        recipient.sync_and_await().await.unwrap();
        let txid = pending_txid(&recipient).await;
        assert!(matches!(
            status_of(&recipient, &txid).await,
            ConfirmationStatus::Mempool(_)
        ));

        {
            let mut chain = net.chain.write().await;
            let tip = chain.tip();
            chain.mine_empty_blocks(u32::from(expiry) - tip);
            assert_eq!(chain.mempool_len(), 0);
        }
        recipient.sync_and_await().await.unwrap();
        assert!(matches!(
            status_of(&recipient, &txid).await,
            ConfirmationStatus::Failed(_)
        ));
        check_client_balances!(recipient, i: 0 o: 0 s: 0 t: 0);

        net.chain.write().await.mine_empty_blocks(1);
        recipient.sync_and_await().await.unwrap();
        assert!(matches!(
            status_of(&recipient, &txid).await,
            ConfirmationStatus::Failed(_)
        ));
    }

    #[tokio::test]
    async fn mined_send_inputs_stay_spent_through_a_session_that_never_scans_its_block() {
        let mut net = MockNet::launch().await;
        let mut sender = funded_sender(&mut net).await;
        let sent = from_inputs::quick_send(
            &mut sender,
            vec![(
                &synthetic_wallet::external_address(PoolType::ORCHARD),
                PAYMENT,
                None,
            )],
        )
        .await
        .unwrap();
        let expiry = expiry_of(&sender, &sent[0]).await;

        mine_past_expiry(&net, expiry).await;
        fail_next_block_fetches(&net).await;
        assert!(sender.sync_and_await().await.is_err());
        assert!(
            !matches!(
                status_of(&sender, &sent[0]).await,
                ConfirmationStatus::Failed(_)
            ),
            "a mined send in an unscanned block was marked Failed"
        );
        assert!(!ironwood_notes_unspent(&*sender.wallet().read().await));
        let expected = expected_after_one_send();
        check_client_balances!(sender, i: expected o: 0 s: 0 t: 0);

        net.chain.write().await.faults.clear(Rpc::BlockRange);
        sender.sync_and_await().await.unwrap();
        assert!(matches!(
            status_of(&sender, &sent[0]).await,
            ConfirmationStatus::Confirmed(_)
        ));
        check_client_balances!(sender, i: expected o: 0 s: 0 t: 0);
    }

    #[tokio::test]
    async fn failed_pending_send_releases_its_inputs_until_its_block_is_scanned() {
        let mut net = MockNet::launch().await;
        let mut sender = funded_sender(&mut net).await;
        let sent = from_inputs::quick_send(
            &mut sender,
            vec![(
                &synthetic_wallet::external_address(PoolType::ORCHARD),
                PAYMENT,
                None,
            )],
        )
        .await
        .unwrap();
        let expected = expected_after_one_send();

        {
            let mut wallet = sender.wallet().write().await;
            pepper_sync::set_transactions_failed(&mut wallet.wallet_transactions, vec![sent[0]]);
        }
        assert!(matches!(
            status_of(&sender, &sent[0]).await,
            ConfirmationStatus::Failed(_)
        ));
        check_client_balances!(sender, i: FUNDING o: 0 s: 0 t: 0);
        assert!(ironwood_notes_unspent(&*sender.wallet().read().await));

        net.chain.write().await.mine_mempool();
        sender.sync_and_await().await.unwrap();
        assert!(matches!(
            status_of(&sender, &sent[0]).await,
            ConfirmationStatus::Confirmed(_)
        ));
        check_client_balances!(sender, i: expected o: 0 s: 0 t: 0);
        assert!(!ironwood_notes_unspent(&*sender.wallet().read().await));
    }

    /// A pending send the wallet declares failed, whose transaction
    /// reappears in the mempool and then mines: the failure releases the
    /// inputs, the mempool re-reserves them through the re-scanned record,
    /// and the mined block records the spend.
    #[tokio::test]
    async fn failed_send_that_reappears_in_the_mempool_re_reserves_its_inputs() {
        let mut net = MockNet::launch().await;
        let mut sender = funded_sender(&mut net).await;
        let sent = from_inputs::quick_send(
            &mut sender,
            vec![(
                &synthetic_wallet::external_address(PoolType::ORCHARD),
                PAYMENT,
                None,
            )],
        )
        .await
        .unwrap();

        {
            let mut wallet = sender.wallet().write().await;
            pepper_sync::set_transactions_failed(&mut wallet.wallet_transactions, vec![sent[0]]);
        }
        assert!(matches!(
            status_of(&sender, &sent[0]).await,
            ConfirmationStatus::Failed(_)
        ));
        check_client_balances!(sender, i: FUNDING o: 0 s: 0 t: 0);

        sender.sync_and_await().await.unwrap();
        assert!(matches!(
            status_of(&sender, &sent[0]).await,
            ConfirmationStatus::Mempool(_)
        ));
        let expected = expected_after_one_send();
        check_client_balances!(sender, i: expected o: 0 s: 0 t: 0);

        net.chain.write().await.mine_mempool();
        sender.sync_and_await().await.unwrap();
        assert!(matches!(
            status_of(&sender, &sent[0]).await,
            ConfirmationStatus::Confirmed(_)
        ));
        check_client_balances!(sender, i: expected o: 0 s: 0 t: 0);
        assert!(!ironwood_notes_unspent(&*sender.wallet().read().await));
    }

    use crate::wallet::summary::data::{SendType, TransactionKind, TransactionSummary};

    async fn summary_of(client: &LightClient, txid: &TxId) -> TransactionSummary {
        client
            .transaction_summaries(false)
            .await
            .unwrap()
            .iter()
            .find(|summary| summary.txid == *txid)
            .unwrap()
            .clone()
    }

    /// Failing a transaction releases its inputs, so the wallet no longer
    /// records any spend in it. Its outgoing note already keeps it out of
    /// `Received`, so what this guards is the rest of the sent shape: the
    /// funding pool and the fee stay attributed to the failed send.
    #[tokio::test]
    async fn failed_send_reads_as_sent() {
        let mut net = MockNet::launch().await;
        let mut sender = funded_sender(&mut net).await;
        let calculated = transmit_after_expiry(&net, &mut sender).await;
        assert!(ironwood_notes_unspent(&*sender.wallet().read().await));

        let failed = summary_of(&sender, &calculated[0]).await;
        assert!(matches!(failed.status, ConfirmationStatus::Failed(_)));
        assert_eq!(failed.kind, TransactionKind::Sent(SendType::Send));
        assert_eq!(failed.value, PAYMENT);
        assert_eq!(failed.fee, Some(ONE_INPUT_SEND_FEE));
        assert_eq!(failed.pools_sent_from, vec![PoolType::IRONWOOD]);

        // Sync releases nothing further and does not reclassify the failure.
        sender.sync_and_await().await.unwrap();
        let failed = summary_of(&sender, &calculated[0]).await;
        assert_eq!(failed.kind, TransactionKind::Sent(SendType::Send));
    }

    /// The report in issue #2756: a wallet holding only transparent funds
    /// shields, the shield fails, and history shows a receipt that paid a
    /// fee. The failed shield must read as a shield.
    #[tokio::test]
    async fn failed_shield_reads_as_shield() {
        let mut net = MockNet::launch().await;
        let mut shielder = net.client(HOSPITAL_MUSEUM, None).await;
        shielder.set_transmit_retry_interval(Duration::ZERO);
        let taddr = get_base_address(&shielder, PoolType::Transparent).await;
        fund(&net, vec![(&taddr, FUNDING, None)], 1).await;
        shielder.sync_and_await().await.unwrap();
        check_client_balances!(shielder, i: 0 o: 0 s: 0 t: FUNDING);

        shielder
            .propose_shield(zip32::AccountId::ZERO)
            .await
            .unwrap();
        let calculated = shielder.calculate_stored_proposal().await.unwrap();
        let expiry = expiry_of(&shielder, &calculated[0]).await;
        mine_past_expiry(&net, expiry).await;
        shielder
            .transmit_calculated(calculated.clone())
            .await
            .unwrap_err();

        let failed = summary_of(&shielder, &calculated[0]).await;
        assert!(matches!(failed.status, ConfirmationStatus::Failed(_)));
        assert_eq!(failed.kind, TransactionKind::Sent(SendType::Shield));
        assert!(failed.fee.is_some());
        assert_eq!(failed.pools_sent_from, vec![PoolType::TRANSPARENT]);
        assert_eq!(failed.outgoing_transparent_coins, vec![]);

        // The released coin is still the wallet's whole transparent balance.
        shielder.sync_and_await().await.unwrap();
        check_client_balances!(shielder, i: 0 o: 0 s: 0 t: FUNDING);
    }

    const HELD_FETCH: Duration = Duration::from_secs(8);
    const TRANSACTION_FETCH_FAILURES: usize = 8;
    const HOLD_POLL: Duration = Duration::from_millis(10);
    const HOLD_WAIT_LIMIT: Duration = Duration::from_secs(4);
    const BLOCKS_BELOW_EXPIRY_AT_LAST_SYNC: u32 = 5;
    const REORG_VERIFY_BLOCKS: u32 = 10;

    async fn fully_scanned_height(client: &LightClient) -> BlockHeight {
        client
            .wallet()
            .read()
            .await
            .get_sync_state()
            .unwrap()
            .fully_scanned_height()
            .unwrap()
    }

    async fn wait_until_scanned_through(client: &LightClient, height: BlockHeight) {
        let started = tokio::time::Instant::now();
        while fully_scanned_height(client).await < height {
            assert!(
                started.elapsed() < HOLD_WAIT_LIMIT,
                "the sync engine did not scan through {height} in time"
            );
            tokio::time::sleep(HOLD_POLL).await;
        }
    }

    async fn wait_until_fetch_is_held(net: &MockNet) {
        let started = tokio::time::Instant::now();
        while net.chain.read().await.faults.pending(Rpc::Transaction) > 0 {
            assert!(
                started.elapsed() < HOLD_WAIT_LIMIT,
                "the sync engine did not request the transaction in time"
            );
            tokio::time::sleep(HOLD_POLL).await;
        }
    }

    /// Syncs a recipient whose last known chain height is a few blocks below
    /// the expiry of a funding transaction that is still in the mempool.
    async fn mempool_transaction_near_expiry(
        net: &mut MockNet,
    ) -> (LightClient, String, TxId, BlockHeight) {
        let mut recipient = net.client(HOSPITAL_MUSEUM, None).await;
        let recipient_ua =
            get_base_address(&recipient, PoolType::Shielded(ShieldedPool::Orchard)).await;
        net.chain.write().await.mine_empty_blocks(1);
        recipient.sync_and_await().await.unwrap();

        let funding = net
            .funding_transaction(vec![(&recipient_ua, FUNDING, None)])
            .await;
        let expiry = expiry_of_bytes(net, &funding);
        {
            let mut chain = net.chain.write().await;
            chain.enter_mempool(funding);
            let last_sync_height = u32::from(expiry) - BLOCKS_BELOW_EXPIRY_AT_LAST_SYNC;
            let tip = chain.tip();
            assert!(last_sync_height > tip);
            chain.mine_empty_blocks(last_sync_height - tip);
        }
        recipient.sync_and_await().await.unwrap();
        let txid = pending_txid(&recipient).await;
        assert!(matches!(
            status_of(&recipient, &txid).await,
            ConfirmationStatus::Mempool(_)
        ));
        (recipient, recipient_ua, txid, expiry)
    }

    /// Mines past `expiry`, then funds `recipient_ua` in a block above the
    /// reorg verification range so that block is scanned by a separate task
    /// after the expiry height is already scanned.
    async fn mine_past_expiry_and_fund_above_verify_range(
        net: &MockNet,
        recipient_ua: &str,
        expiry: BlockHeight,
    ) {
        {
            let mut chain = net.chain.write().await;
            let verify_end =
                u32::from(expiry) - BLOCKS_BELOW_EXPIRY_AT_LAST_SYNC + REORG_VERIFY_BLOCKS;
            let tip = chain.tip();
            chain.mine_empty_blocks(verify_end - tip);
            assert_eq!(chain.mempool_len(), 0);
        }
        fund(net, vec![(recipient_ua, FUNDING, None)], 0).await;
    }

    #[tokio::test]
    async fn stopped_session_that_scanned_past_expiry_fails_the_transaction() {
        let mut net = MockNet::launch().await;
        let (mut recipient, recipient_ua, txid, expiry) =
            mempool_transaction_near_expiry(&mut net).await;
        mine_past_expiry_and_fund_above_verify_range(&net, &recipient_ua, expiry).await;
        net.chain
            .write()
            .await
            .faults
            .inject(Rpc::Transaction, Fault::Delay(HELD_FETCH));

        recipient.sync().await.unwrap();
        wait_until_scanned_through(&recipient, expiry).await;
        recipient.stop_sync().unwrap();
        recipient.await_sync().await.unwrap();
        assert!(fully_scanned_height(&recipient).await >= expiry);
        assert!(
            matches!(
                status_of(&recipient, &txid).await,
                ConfirmationStatus::Failed(_)
            ),
            "a stopped session scanned past the expiry height without failing the transaction"
        );

        recipient.sync_and_await().await.unwrap();
        assert!(matches!(
            status_of(&recipient, &txid).await,
            ConfirmationStatus::Failed(_)
        ));
        check_client_balances!(recipient, i: FUNDING o: 0 s: 0 t: 0);
    }

    #[tokio::test]
    async fn failed_session_that_scanned_past_expiry_fails_the_transaction() {
        let mut net = MockNet::launch().await;
        let (mut recipient, recipient_ua, txid, expiry) =
            mempool_transaction_near_expiry(&mut net).await;
        mine_past_expiry_and_fund_above_verify_range(&net, &recipient_ua, expiry).await;
        {
            let mut chain = net.chain.write().await;
            for _ in 0..TRANSACTION_FETCH_FAILURES {
                chain.faults.inject(
                    Rpc::Transaction,
                    Fault::Fail(Code::Unavailable, "mock outage".to_string()),
                );
            }
        }

        assert!(recipient.sync_and_await().await.is_err());
        assert!(fully_scanned_height(&recipient).await >= expiry);
        assert!(
            matches!(
                status_of(&recipient, &txid).await,
                ConfirmationStatus::Failed(_)
            ),
            "a failed session scanned past the expiry height without failing the transaction"
        );

        net.chain.write().await.faults.clear(Rpc::Transaction);
        recipient.sync_and_await().await.unwrap();
        assert!(matches!(
            status_of(&recipient, &txid).await,
            ConfirmationStatus::Failed(_)
        ));
        check_client_balances!(recipient, i: FUNDING o: 0 s: 0 t: 0);
    }

    #[tokio::test]
    async fn stopped_session_does_not_fail_a_transaction_mined_in_an_unscanned_block() {
        let mut net = MockNet::launch().await;
        let (mut recipient, _, txid, expiry) = mempool_transaction_near_expiry(&mut net).await;
        {
            let mut chain = net.chain.write().await;
            let tip = chain.tip();
            chain.mine_empty_blocks(u32::from(expiry) - 1 - tip);
            chain.mine_mempool();
            assert_eq!(chain.tip(), u32::from(expiry));
        }
        net.chain
            .write()
            .await
            .faults
            .inject(Rpc::Transaction, Fault::Delay(HELD_FETCH));

        recipient.sync().await.unwrap();
        wait_until_fetch_is_held(&net).await;
        recipient.stop_sync().unwrap();
        recipient.await_sync().await.unwrap();
        assert!(fully_scanned_height(&recipient).await < expiry);
        assert!(
            !matches!(
                status_of(&recipient, &txid).await,
                ConfirmationStatus::Failed(_)
            ),
            "a transaction mined in an unscanned block was marked Failed by a stopped session"
        );

        recipient.sync_and_await().await.unwrap();
        assert!(matches!(
            status_of(&recipient, &txid).await,
            ConfirmationStatus::Confirmed(_)
        ));
        check_client_balances!(recipient, i: FUNDING o: 0 s: 0 t: 0);
    }
}

/// Every send reaches the Session Indexer and nothing else, end to end over
/// a mock indexer (zingo-adrs zingolib/0063).
mod session_indexer_offline {
    use super::*;
    use crate::lightclient::LightClient;
    use crate::lightclient::error::LightClientError;
    use crate::lightclient::send::{TransmitReport, TransmitRoute};
    use nonempty::NonEmpty;

    async fn stage() -> (MockNet, LightClient) {
        let mut net = MockNet::launch().await;
        let mut recipient = net.client(HOSPITAL_MUSEUM, None).await;
        fund_client(&net, &recipient, &[(PoolType::ORCHARD, 100_000)], 1).await;
        recipient.sync_and_await().await.unwrap();
        recipient.set_transmit_retry_interval(std::time::Duration::from_millis(10));
        (net, recipient)
    }

    async fn send(
        recipient: &mut LightClient,
    ) -> Result<NonEmpty<TransmitReport>, LightClientError> {
        from_inputs::quick_send_reported(
            recipient,
            vec![(
                &synthetic_wallet::external_address(PoolType::ORCHARD),
                20_000,
                None,
            )],
        )
        .await
    }

    #[tokio::test]
    async fn a_nakednet_send_goes_to_the_session_indexer() {
        let (net, mut recipient) = stage().await;
        #[cfg(feature = "nym")]
        recipient.set_transmit_policy(crate::mixnet::TransmitPolicy::Nakednet);

        let reports = send(&mut recipient).await.unwrap();

        assert!(
            reports
                .iter()
                .all(|report| matches!(report.route, TransmitRoute::Nakednet { .. }))
        );
        assert_eq!(net.chain.read().await.mempool_len(), reports.len());
    }

    #[tokio::test]
    async fn a_suppressing_session_indexer_fails_closed() {
        let (net, mut recipient) = stage().await;
        net.chain.write().await.reject_all_sends = true;

        let refused = send(&mut recipient)
            .await
            .expect_err("a suppressed transmission surfaces");
        assert!(
            matches!(
                refused,
                LightClientError::SendError(
                    crate::lightclient::error::SendError::TransmissionError(_)
                )
            ),
            "the refusal is the typed transmission failure: {refused}"
        );
        let chain = net.chain.read().await;
        assert_eq!(chain.mempool_len(), 0, "nothing was delivered");
        assert!(
            chain.rejected_sends > 0,
            "the Session Indexer was contacted"
        );
    }

    #[tokio::test]
    async fn a_rejecting_session_indexer_gives_its_error_code() {
        use crate::lightclient::error::{SendError, TransmissionError};
        use crate::testutils::mock_indexer;

        let (net, mut recipient) = stage().await;
        #[cfg(feature = "nym")]
        recipient.set_transmit_policy(crate::mixnet::TransmitPolicy::Nakednet);
        net.chain.write().await.answer_sends_with_error_code =
            Some(mock_indexer::VALIDATOR_REJECTED_CODE);

        let refused = send(&mut recipient)
            .await
            .expect_err("an indexer that answers every send with an error code accepts none");
        assert!(
            matches!(
                &refused,
                LightClientError::SendError(SendError::TransmissionError(
                    TransmissionError::TransmissionFailed {
                        reject: Some(rejection),
                        ..
                    }
                )) if rejection.code == mock_indexer::VALIDATOR_REJECTED_CODE
            ),
            "the failure carries the error code of the indexer: {refused:?}"
        );
        assert_eq!(net.chain.read().await.mempool_len(), 0);
    }
}

/// The real mixnet wire, end to end through a loopback SOCKS5 relay.
#[cfg(feature = "nym")]
mod mixnet_wire_offline {
    use super::*;
    use crate::lightclient::LightClient;
    use crate::lightclient::error::LightClientError;
    use crate::lightclient::indexer_history::FaultDomain;
    use crate::lightclient::migrate::transmission_route::{
        MigrationWire, RoutedTransmissionClient,
    };
    use crate::lightclient::send::{TransmitReport, TransmitRoute};
    use crate::testutils::mock_indexer::{self, Rules};
    use crate::testutils::socks5_relay::{Socks5Relay, destination_of};
    use crate::wallet::migration::transmission::{
        PartTransmissionError, TransmissionClient as _, TransmissionRoute,
    };
    use nonempty::NonEmpty;

    const ACCEPTOR_URI: &str = "https://localhost:443";
    const SUPPRESSOR_URI: &str = "https://127.0.0.1:443";
    const UNROUTED_URI: &str = "https://unrouted.example:443";
    const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

    fn uri(text: &str) -> http::Uri {
        text.parse().expect("a static uri")
    }

    struct Stage {
        // Held so the net the recipient synced from outlives the test; the
        // Session Indexer is rebound away from it before every act.
        _sync: MockNet,
        accepting: MockNet,
        suppressing: MockNet,
        relay: Socks5Relay,
    }

    /// - Replaces the session's indexer connection without dialing it.
    fn bind(recipient: &mut LightClient, target: &str) {
        recipient
            .set_indexer_uri_lazy(uri(target))
            .expect("a lazy indexer needs no connection");
    }

    async fn relayed() -> (Socks5Relay, MockNet, MockNet) {
        let accepting = MockNet::launch_tls().await;
        let suppressing = MockNet::launch_tls().await;
        suppressing.chain.write().await.reject_all_sends = true;
        let relay = Socks5Relay::launch().await;
        relay.route(&uri(ACCEPTOR_URI), accepting.addr());
        relay.route(&uri(SUPPRESSOR_URI), suppressing.addr());
        (relay, accepting, suppressing)
    }

    async fn stage() -> (Stage, LightClient) {
        let mut sync = MockNet::launch().await;
        let (relay, accepting, suppressing) = relayed().await;
        let mut recipient = sync.client(HOSPITAL_MUSEUM, None).await;
        let recipient_ua =
            get_base_address(&recipient, PoolType::Shielded(ShieldedPool::Orchard)).await;
        fund_mirrored(
            &[&sync, &accepting, &suppressing],
            vec![(&recipient_ua, 100_000, None)],
            1,
        )
        .await;
        recipient.sync_and_await().await.unwrap();
        recipient.set_transmit_retry_interval(std::time::Duration::from_millis(10));
        recipient
            .switch_on_mixnet_through_for_tests(relay.addr())
            .await;
        (
            Stage {
                _sync: sync,
                accepting,
                suppressing,
                relay,
            },
            recipient,
        )
    }

    async fn send(
        recipient: &mut LightClient,
    ) -> Result<NonEmpty<TransmitReport>, LightClientError> {
        from_inputs::quick_send_reported(
            recipient,
            vec![(
                &synthetic_wallet::external_address(PoolType::ORCHARD),
                20_000,
                None,
            )],
        )
        .await
    }

    #[tokio::test]
    async fn a_mixnet_send_crosses_the_tunnel_to_the_session_indexer() {
        let (stage, mut recipient) = stage().await;
        bind(&mut recipient, ACCEPTOR_URI);

        let reports = send(&mut recipient).await.unwrap();

        for report in &reports {
            assert_eq!(
                report.route,
                TransmitRoute::Mixnet {
                    destination: "localhost".to_string(),
                    via_socks5: stage.relay.addr().to_string(),
                }
            );
        }
        assert_eq!(
            stage.accepting.chain.read().await.mempool_len(),
            reports.len()
        );
        let acceptor = destination_of(&uri(ACCEPTOR_URI));
        let requested = stage.relay.requested();
        assert!(!requested.is_empty());
        assert!(
            requested.iter().all(|destination| *destination == acceptor),
            "the exit learned a destination other than the Session Indexer: {requested:?}"
        );
    }

    fn fault_of(recipient: &LightClient, host: &str) -> Option<FaultDomain> {
        let attempts = recipient.indexer_history_handle().load();
        attempts
            .iter()
            .find(|attempt| attempt.host.as_str() == host)
            .unwrap_or_else(|| panic!("no attempt against {host}: {attempts:?}"))
            .fault_domain
    }

    async fn refused_send(recipient: &mut LightClient) -> LightClientError {
        let refused = send(recipient)
            .await
            .expect_err("the Session Indexer does not accept");
        assert!(
            matches!(
                refused,
                LightClientError::SendError(
                    crate::lightclient::error::SendError::TransmissionError(_)
                )
            ),
            "{refused}"
        );
        refused
    }

    #[tokio::test]
    async fn a_suppressing_session_indexer_is_charged_as_the_destination_fault() {
        let (stage, mut recipient) = stage().await;
        bind(&mut recipient, SUPPRESSOR_URI);

        refused_send(&mut recipient).await;

        assert_eq!(
            fault_of(&recipient, "127.0.0.1"),
            Some(FaultDomain::Destination)
        );
        assert!(stage.suppressing.chain.read().await.rejected_sends > 0);
    }

    #[tokio::test]
    async fn an_unroutable_session_indexer_is_charged_as_the_tunnel_fault() {
        let (stage, mut recipient) = stage().await;
        bind(&mut recipient, UNROUTED_URI);

        refused_send(&mut recipient).await;

        assert_eq!(
            fault_of(&recipient, "unrouted.example"),
            Some(FaultDomain::Tunnel)
        );
        assert!(
            stage
                .relay
                .requested()
                .contains(&destination_of(&uri(UNROUTED_URI))),
            "the pull asked the exit for the Session Indexer"
        );
    }

    #[tokio::test]
    async fn the_network_probe_measures_the_session_indexer_through_the_tunnel() {
        let (stage, mut recipient) = stage().await;
        bind(&mut recipient, ACCEPTOR_URI);

        let probes = recipient
            .probe_destinations(None, PROBE_TIMEOUT)
            .await
            .expect("a ready mixnet probes");

        let hosts: Vec<&str> = probes.iter().map(|probe| probe.host.as_str()).collect();
        assert_eq!(hosts, vec!["localhost"]);
        for probe in &probes {
            assert!(probe.leg.outcome.is_ok(), "{probe:?}");
        }
        assert!(
            stage
                .relay
                .requested()
                .iter()
                .all(|destination| *destination == destination_of(&uri(ACCEPTOR_URI)))
        );
    }

    #[tokio::test]
    async fn a_migration_part_crosses_the_tunnel() {
        const REJECTOR_URI: &str = "https://localhost:8443";

        let (relay, accepting, suppressing) = relayed().await;
        let rejecting = MockNet::launch_tls().await;
        for net in [&accepting, &suppressing, &rejecting] {
            net.chain.write().await.rules = Rules::LAX;
        }
        rejecting.chain.write().await.answer_sends_with_error_code =
            Some(mock_indexer::VALIDATOR_REJECTED_CODE);
        relay.route(&uri(REJECTOR_URI), rejecting.addr());
        let part = accepting
            .funding_transaction(vec![(
                &synthetic_wallet::external_address(PoolType::ORCHARD),
                20_000,
                None,
            )])
            .await;
        let expiry = BlockHeight::from_u32(1);
        let client_for = |target: &str| RoutedTransmissionClient {
            wire: MigrationWire::Mixnet(crate::mixnet::MixnetConduit::over(relay.addr()).dial()),
            indexer: uri(target),
        };

        let receipt = client_for(ACCEPTOR_URI)
            .submit(part.clone(), expiry)
            .await
            .expect("the acceptor takes the part");
        assert_eq!(
            receipt.route,
            TransmissionRoute::Mixnet {
                destination: "localhost".to_string(),
                via_socks5: relay.addr().to_string(),
            }
        );
        assert_eq!(accepting.chain.read().await.mempool_len(), 1);

        assert!(matches!(
            client_for(REJECTOR_URI).submit(part.clone(), expiry).await,
            Err(PartTransmissionError::Rejected(_))
        ));
        assert!(matches!(
            client_for(SUPPRESSOR_URI)
                .submit(part.clone(), expiry)
                .await,
            Err(PartTransmissionError::Transport(_))
        ));
        assert!(matches!(
            client_for(UNROUTED_URI).submit(part, expiry).await,
            Err(PartTransmissionError::Transport(_))
        ));
    }
}

mod shielded_coinbase {
    use zcash_protocol::PoolType;
    use zcash_protocol::ShieldedPool;

    use crate::check_client_balances;
    use crate::testutils::lightclient::get_base_address;
    use crate::testutils::mock_activation_heights_deferring_nu6_3;
    use crate::testutils::mock_indexer::{MockChain, MockNet};

    use super::{DEFERRED_NU6_3, HOSPITAL_MUSEUM, REWARD, REWARD_ZATS};

    #[tokio::test]
    async fn a_shielded_coinbase_pays_the_miner_in_ironwood_after_the_activation() {
        let mut net = MockNet::launch().await;
        let mut miner = net.client(HOSPITAL_MUSEUM, None).await;
        let miner_ua = get_base_address(&miner, PoolType::Shielded(ShieldedPool::Orchard)).await;
        net.chain.write().await.mine_empty_blocks(1);
        let coinbase = net
            .mine_block_rewarding_shielded(&miner_ua, REWARD, vec![])
            .await;
        assert!(!coinbase.is_empty());
        net.chain.write().await.mine_empty_blocks(1);
        miner.sync_and_await().await.unwrap();
        check_client_balances!(miner, i: REWARD_ZATS o: 0 s: 0 t: 0);
    }

    #[tokio::test]
    async fn a_shielded_coinbase_pays_the_miner_in_orchard_before_the_activation() {
        let mut net = MockNet::launch_with(MockChain::with_activation_heights(
            mock_activation_heights_deferring_nu6_3(DEFERRED_NU6_3),
        ))
        .await;
        let mut miner = net.client(HOSPITAL_MUSEUM, None).await;
        let miner_ua = get_base_address(&miner, PoolType::Shielded(ShieldedPool::Orchard)).await;
        net.chain.write().await.mine_empty_blocks(1);
        net.mine_block_rewarding_shielded(&miner_ua, REWARD, vec![])
            .await;
        net.chain.write().await.mine_empty_blocks(1);
        miner.sync_and_await().await.unwrap();
        check_client_balances!(miner, i: 0 o: REWARD_ZATS s: 0 t: 0);
    }
}

mod boundary_pruning {
    use incrementalmerkletree::Position;
    use pepper_sync::sync::MAX_SHARDTREE_CHECKPOINTS;
    use pepper_sync::wallet::{NoteInterface, OrchardNote, OutputId, OutputInterface};
    use shardtree::store::ShardStore as _;
    use zaino_proto::tonic::Code;
    use zcash_client_backend::data_api::anchor_retention::{
        AnchorRetention, AnchorRetentionInterval,
    };
    use zcash_protocol::PoolType;
    use zcash_protocol::ShieldedPool;
    use zcash_protocol::consensus::BlockHeight;

    use crate::check_client_balances;
    use crate::lightclient::LightClient;
    use crate::testutils::lightclient::get_base_address;
    use crate::testutils::migration::inject_scheduled_migration;
    use crate::testutils::mock_activation_heights_deferring_nu6_3;
    use crate::testutils::mock_indexer::{Fault, MockChain, MockNet, Rpc};
    use crate::wallet::LightWallet;
    use crate::wallet::migration::parts::SkipReason;
    use crate::wallet::migration::{MigrationParams, PartState, PrepareResult};

    use super::{HOSPITAL_MUSEUM, fund};

    const HIDDEN_BLOCKS: u32 = 10;
    const PRUNED_BUCKET_MODULUS: u32 = (MAX_SHARDTREE_CHECKPOINTS + 1).next_power_of_two();
    const ANCHOR_BUCKET: u64 = 2;
    const WINDOW_BUCKET: u64 = ANCHOR_BUCKET + 1;
    const ANCHOR_BOUNDARY: u32 = ANCHOR_BUCKET as u32 * PRUNED_BUCKET_MODULUS;
    const BIRTHDAY_CHECKPOINT_RUNWAY: u32 = MAX_SHARDTREE_CHECKPOINTS;
    // NU6.3 activates above the last ZIP 318 boundary at or below the anchor boundary, so the
    // retention grid pins no checkpoint there and the anchor boundary's checkpoint is pruned with
    // the rest of the blocks below the rolling window
    const DEFERRED_NU6_3: u32 =
        ANCHOR_BOUNDARY - ANCHOR_BOUNDARY % super::ANCHOR_RETENTION_INTERVAL + 1;
    const _: () = assert!(
        BIRTHDAY_CHECKPOINT_RUNWAY + 2 < DEFERRED_NU6_3,
        "the funding must sit above every checkpoint the birthday verification leaves and still confirm before NU6.3 activates"
    );
    const TARGET_TIP: u32 =
        WINDOW_BUCKET as u32 * PRUNED_BUCKET_MODULUS + (PRUNED_BUCKET_MODULUS - HIDDEN_BLOCKS) / 2;
    const _: () = assert!(
        ANCHOR_BOUNDARY >= DEFERRED_NU6_3,
        "the transmit path skips an anchor below the NU6.3 activation before it looks at the tree"
    );
    const _: () = assert!(
        TARGET_TIP - ANCHOR_BOUNDARY > MAX_SHARDTREE_CHECKPOINTS,
        "the leap must leave the anchor boundary below pepper-sync's rolling checkpoint window"
    );
    const _: () = assert!(
        TARGET_TIP + HIDDEN_BLOCKS < (WINDOW_BUCKET as u32 + 1) * PRUNED_BUCKET_MODULUS,
        "the hidden blocks must keep the tip inside the transmission window"
    );

    async fn funding_note(
        client: &LightClient,
        funding: u64,
    ) -> ((u64, OutputId, [u8; 32]), Position) {
        let wallet = client.wallet().read().await;
        wallet
            .wallet_transactions
            .values()
            .flat_map(|transaction| OrchardNote::transaction_outputs(transaction).to_vec())
            .find(|note| note.value() == funding)
            .map(|note| {
                (
                    (
                        note.value(),
                        note.output_id(),
                        note.nullifier()
                            .expect("scanned wallet notes carry nullifiers")
                            .to_bytes(),
                    ),
                    note.position()
                        .expect("scanned wallet notes carry tree positions"),
                )
            })
            .expect("the recipient holds its funding note")
    }

    fn orchard_checkpoints_holding(
        wallet: &LightWallet,
        at_or_below: BlockHeight,
        position: Position,
    ) -> Vec<BlockHeight> {
        let store = wallet.shard_trees.orchard.store();
        let count = store.checkpoint_count().expect("infallible");
        (0..count)
            .filter_map(|depth| store.get_checkpoint_at_depth(depth).expect("infallible"))
            .filter(|(id, checkpoint)| {
                *id <= at_or_below && checkpoint.position().is_some_and(|held| held >= position)
            })
            .map(|(id, _)| id)
            .collect()
    }

    #[tokio::test]
    async fn unavailable_boundary_tree_state_skips_without_sync_on_the_mock_chain() {
        let anchor_boundary = BlockHeight::from_u32(ANCHOR_BOUNDARY);
        let mut net = MockNet::launch_with(MockChain::with_activation_heights(
            mock_activation_heights_deferring_nu6_3(DEFERRED_NU6_3),
        ))
        .await;
        let retention = AnchorRetention::new(
            BlockHeight::from_u32(DEFERRED_NU6_3),
            zcash_protocol::zip318::BlockSpacing::for_network(&net.chain_type()),
            AnchorRetentionInterval::default(),
        );
        assert!(
            retention
                .retained_in_range(BlockHeight::from_u32(0)..=anchor_boundary)
                .is_empty(),
            "the canonical retention grid must pin no checkpoint at or below the anchor boundary"
        );

        let mut params = MigrationParams::provisional(net.chain_type());
        params.bucket_modulus = PRUNED_BUCKET_MODULUS;
        let funding = params.max_residual_value + params.part_fee;
        let mut recipient = net.client(HOSPITAL_MUSEUM, None).await;
        let recipient_ua =
            get_base_address(&recipient, PoolType::Shielded(ShieldedPool::Orchard)).await;
        net.chain
            .write()
            .await
            .mine_empty_blocks(BIRTHDAY_CHECKPOINT_RUNWAY);
        fund(&net, vec![(&recipient_ua, funding, None)], 0).await;
        let funded_tip = net.chain.read().await.tip();
        let activation = u32::from(super::ironwood_activation(&net).height());
        assert!(
            funded_tip < activation,
            "the funding must confirm before NU6.3 activates at {activation}, but the chain is \
             at {funded_tip}"
        );
        let runway = super::blocks_to_reach(funded_tip, TARGET_TIP).expect(
            "TARGET_TIP sits at or past the activation, which the assertion above puts past \
             the funded tip",
        );
        net.chain.write().await.mine_empty_blocks(runway);
        recipient.sync_and_await().await.unwrap();
        check_client_balances!(recipient, i: 0 o: funding s: 0 t: 0);

        let known_height = recipient
            .wallet()
            .read()
            .await
            .sync_state
            .last_known_chain_height()
            .expect("the recipient has synced");
        assert_eq!(
            params.grid(net.chain_type()).index_of(known_height),
            WINDOW_BUCKET,
            "the chain must sit inside the transmission window"
        );
        let (bound, position) = funding_note(&recipient, funding).await;
        assert_eq!(
            orchard_checkpoints_holding(
                &*recipient.wallet().read().await,
                anchor_boundary,
                position
            ),
            Vec::<BlockHeight>::new(),
            "no checkpoint at or below the anchor boundary may hold the bound note"
        );
        let (funding_value, output_id, nullifier) = bound;
        let denomination = funding_value - params.part_fee;
        inject_scheduled_migration(
            &recipient,
            params,
            vec![(denomination, output_id, nullifier)],
            Some(WINDOW_BUCKET),
            Some(ANCHOR_BUCKET),
        )
        .await;

        {
            let mut chain = net.chain.write().await;
            chain.mine_empty_blocks(HIDDEN_BLOCKS);
            chain.faults.inject(
                Rpc::BlockRange,
                Fault::Fail(
                    Code::Unavailable,
                    "a hidden sync fetched blocks".to_string(),
                ),
            );
        }

        #[cfg(feature = "nym")]
        recipient.set_transmit_policy(crate::mixnet::TransmitPolicy::Nakednet);
        let sent = recipient.transmit_due_parts().await.unwrap();
        assert!(sent.is_empty(), "nothing must be transmitted: {sent:?}");
        assert_eq!(
            net.chain.read().await.faults.pending(Rpc::BlockRange),
            1,
            "the transmit path must never fetch blocks"
        );
        let mut wallet = recipient.wallet().write().await;
        let state = wallet.migration.as_ref().unwrap();
        let part = &state.parts[0];
        assert_eq!(part.state, PartState::Assigned, "a skip writes nothing");
        assert_eq!(part.attempts, 0, "a skip records no attempt");
        assert!(part.anchor_witness.is_none());
        assert_eq!(
            wallet.sync_state.last_known_chain_height(),
            Some(known_height),
            "the transmit path must never synchronize"
        );

        let (account, params, mut probe) = (state.account, state.params.clone(), part.clone());
        match wallet
            .prepare_part(account, &mut probe, &params)
            .expect("an unavailable boundary is a skip, not an error")
        {
            PrepareResult::Skip(SkipReason::MissedBoundary { boundary }) => {
                assert_eq!(boundary, anchor_boundary);
            }
            PrepareResult::Skip(other) => {
                panic!("the part skipped for the wrong reason: {other:?}")
            }
            PrepareResult::Ready { .. } => {
                panic!("the anchor boundary's tree state must be unavailable")
            }
        }
    }
}

mod refund_gap {
    use pepper_sync::{config, sync};
    use zcash_keys::encoding::AddressCodec;
    use zcash_protocol::{PoolType, ShieldedPool};

    use super::{
        HOSPITAL_MUSEUM, LightClient, MockNet, SYNCED_TIP_HEIGHT, confirmed_balance,
        confirmed_pool_balance,
    };
    use crate::testutils::fee_tables;
    use crate::{testutils, wallet};

    const PAID: u64 = 50_000;
    const FUNDED_REFUND_ADDRESSES: usize = 1;
    const CONFIRMING_BLOCKS: u32 = 1;
    const BLOCKS_PAST_THE_REORG_ALLOWANCE: u32 = 10;
    const GAP_LIMITS_OF_EMPTY_ADDRESSES_BEFORE_THE_REFUND: usize = 2;

    fn app_settings() -> wallet::WalletSettings {
        let mut settings = testutils::default_test_wallet_settings();
        settings.sync_config.transparent_address_discovery =
            config::TransparentAddressDiscovery::default();
        settings
    }

    fn gap_limit() -> usize {
        usize::from(config::TransparentAddressDiscovery::default().gap_limit)
    }

    fn last_index_inside_the_gap_limit() -> usize {
        gap_limit() - 1
    }

    fn first_index_past_the_gap_limit() -> usize {
        gap_limit()
    }

    fn refund_index() -> usize {
        GAP_LIMITS_OF_EMPTY_ADDRESSES_BEFORE_THE_REFUND * gap_limit()
    }

    fn reservations_whose_window_reaches_the_refund() -> usize {
        refund_index() - gap_limit() + 1
    }

    /// - Takes the wallet write lock.
    /// - Reserves the next `count` refund addresses of account zero.
    async fn reserve(client: &LightClient, count: usize) -> String {
        let (_, address) = *client
            .wallet()
            .write()
            .await
            .generate_refund_addresses(count, zip32::AccountId::ZERO)
            .expect("the refund index does not overflow in these tests")
            .last()
            .expect("every call reserves at least one address");
        address.encode(&client.chain_type())
    }

    /// - Mines `SYNCED_TIP_HEIGHT` empty blocks, one block paying `PAID` to the refund address at
    ///   `index`, and `blocks_above` empty blocks.
    /// - Reserves the refund addresses up to `index` on the new client.
    async fn first_device_paid_at(
        net: &mut MockNet,
        index: usize,
        blocks_above: u32,
    ) -> LightClient {
        net.chain.write().await.mine_empty_blocks(SYNCED_TIP_HEIGHT);
        let first_device = net.client(HOSPITAL_MUSEUM, Some(app_settings())).await;
        let address = reserve(&first_device, index + 1).await;
        let funding = net.funding_transaction(vec![(&address, PAID, None)]).await;
        let mut chain = net.chain.write().await;
        chain.mine_block(vec![funding]);
        chain.mine_empty_blocks(blocks_above);
        drop(chain);
        first_device
    }

    /// - Runs one sync session on the new client.
    async fn synced_restored_wallet(net: &mut MockNet) -> LightClient {
        let mut restored = net.client(HOSPITAL_MUSEUM, Some(app_settings())).await;
        restored
            .sync_and_await()
            .await
            .expect("the mock chain syncs");
        restored
    }

    /// - Sends four `account_balance` queries to the client's wallet.
    async fn balances(client: &LightClient) -> (u64, u64) {
        let mut shielded = 0;
        for pool in [
            ShieldedPool::Ironwood,
            ShieldedPool::Orchard,
            ShieldedPool::Sapling,
        ] {
            shielded += confirmed_balance(client, pool).await;
        }
        (
            confirmed_pool_balance(client, PoolType::Transparent).await,
            shielded,
        )
    }

    #[tokio::test]
    async fn a_restored_wallet_finds_funds_at_the_last_refund_index_inside_the_gap_limit() {
        let mut net = MockNet::launch().await;
        first_device_paid_at(
            &mut net,
            last_index_inside_the_gap_limit(),
            CONFIRMING_BLOCKS,
        )
        .await;

        let restored = synced_restored_wallet(&mut net).await;

        assert_eq!(balances(&restored).await, (PAID, 0));
    }

    #[tokio::test]
    async fn a_restored_wallet_finds_funds_at_the_first_refund_index_past_the_gap_limit() {
        let mut net = MockNet::launch().await;
        first_device_paid_at(
            &mut net,
            first_index_past_the_gap_limit(),
            CONFIRMING_BLOCKS,
        )
        .await;

        let restored = synced_restored_wallet(&mut net).await;

        assert_eq!(balances(&restored).await, (PAID, 0));
    }

    #[tokio::test]
    async fn a_restored_wallet_sees_a_refund_two_gap_limits_out_as_the_first_device_does() {
        let mut net = MockNet::launch().await;
        let mut first_device =
            first_device_paid_at(&mut net, refund_index(), CONFIRMING_BLOCKS).await;

        first_device
            .sync_and_await()
            .await
            .expect("the mock chain syncs");
        let restored = synced_restored_wallet(&mut net).await;

        assert_eq!(balances(&first_device).await, (PAID, 0));
        assert_eq!(balances(&restored).await, (PAID, 0));
    }

    #[tokio::test]
    async fn a_restored_wallet_finds_that_refund_after_reserving_up_to_its_window_and_a_rescan() {
        let mut net = MockNet::launch().await;
        first_device_paid_at(
            &mut net,
            refund_index(),
            sync::MAX_REORG_ALLOWANCE + BLOCKS_PAST_THE_REORG_ALLOWANCE,
        )
        .await;
        let mut restored = synced_restored_wallet(&mut net).await;

        reserve(&restored, reservations_whose_window_reaches_the_refund()).await;
        restored
            .rescan_and_await()
            .await
            .expect("the mock chain rescans");
        assert_eq!(balances(&restored).await, (PAID, 0));
    }

    #[tokio::test]
    async fn a_restored_wallet_finds_that_refund_once_the_first_device_has_shielded_it() {
        let mut net = MockNet::launch().await;
        let mut first_device =
            first_device_paid_at(&mut net, refund_index(), CONFIRMING_BLOCKS).await;
        first_device
            .sync_and_await()
            .await
            .expect("the mock chain syncs");

        first_device
            .quick_shield(zip32::AccountId::ZERO)
            .await
            .expect("the refund covers the shielding fee");
        net.chain.write().await.mine_mempool();

        let restored = synced_restored_wallet(&mut net).await;

        assert_eq!(
            balances(&restored).await,
            (0, PAID - fee_tables::shield(FUNDED_REFUND_ADDRESSES))
        );
    }
}

mod reconciliation_experiment {
    use super::*;
    use zcash_protocol::PoolType;

    use crate::testutils::invariants::wallet_reconciliation_violations;

    /// The same sequence as the prefix experiment, on the fixed tree.
    #[tokio::test]
    async fn failed_pending_send_violation_transients_then_heals() {
        let mut net = MockNet::launch().await;
        let mut sender = funded_client(&mut net, &[(PoolType::ORCHARD, 300_000)], 1).await;
        let sent = from_inputs::quick_send(
            &mut sender,
            vec![(
                &synthetic_wallet::external_address(PoolType::ORCHARD),
                10_000,
                None,
            )],
        )
        .await
        .unwrap();

        net.chain.write().await.mine_mempool();
        {
            let mut wallet = sender.wallet().write().await;
            pepper_sync::set_transactions_failed(&mut wallet.wallet_transactions, vec![sent[0]]);
        }
        let violations = wallet_reconciliation_violations(
            &*sender.wallet().read().await,
            &net.chain.read().await.revealed_nullifiers(),
        );
        assert!(
            !violations.is_empty(),
            "the reconciliation invariant must flag the released mined note: {violations:?}"
        );

        net.chain.write().await.mine_mempool();
        net.chain.write().await.mine_empty_blocks(1);
        sender.sync_and_await().await.unwrap();
        let violations = wallet_reconciliation_violations(
            &*sender.wallet().read().await,
            &net.chain.read().await.revealed_nullifiers(),
        );
        assert!(
            violations.is_empty(),
            "the scan that sees the mined block must heal the violation: {violations:?}"
        );
    }
}
