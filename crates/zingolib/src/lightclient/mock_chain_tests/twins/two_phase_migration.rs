use zcash_primitives::transaction::TxId;
use zcash_protocol::PoolType;
use zcash_protocol::consensus::BlockHeight;
use zip32::AccountId;

use super::{DEFERRED_NU6_3, funded_client, migrated_value};
use crate::lightclient::LightClient;
use crate::lightclient::migrate::{AdvanceOutcome, MigrationPhase};
use crate::lightclient::mock_chain_tests::ANCHOR_RETENTION_INTERVAL;
use crate::mocks::transmission::MockTransmissionClient;
use crate::testutils::mock_activation_heights_deferring_nu6_3;
use crate::testutils::mock_indexer::{MockChain, MockNet};
use crate::wallet::migration::{Outlook, plan_hash};

const FUNDING: u64 = 1_250_000_000;
const MAX_ADVANCES: usize = 200;

/// - Launches a mock chain, funds an Orchard note below NU6.3, mines past the activation, syncs
///   the recipient and starts its migration.
async fn started_migration() -> (MockNet, LightClient) {
    let mut net = MockNet::launch_with(MockChain::with_activation_heights(
        mock_activation_heights_deferring_nu6_3(DEFERRED_NU6_3),
    ))
    .await;
    let mut recipient = funded_client(&mut net, &[(PoolType::ORCHARD, FUNDING)], 0).await;
    #[cfg(feature = "nym")]
    recipient.set_transmit_policy(crate::mixnet::TransmitPolicy::Nakednet);
    let activation = super::ironwood_activation(&net).height();
    mine_to(&net, activation + ANCHOR_RETENTION_INTERVAL).await;
    recipient
        .sync_and_await()
        .await
        .expect("the recipient syncs across the activation");
    let plan = recipient
        .plan_ironwood_migration(AccountId::ZERO)
        .await
        .expect("the synced note can be migrated");
    recipient
        .start_ironwood_migration(AccountId::ZERO, plan_hash(&plan))
        .await
        .expect("the plan was made over the same notes");
    (net, recipient)
}

async fn mine_to(net: &MockNet, height: BlockHeight) {
    let mut chain = net.chain.write().await;
    let blocks = super::blocks_to_reach(chain.tip(), u32::from(height)).unwrap_or(1);
    chain.mine_empty_blocks(blocks);
}

async fn mine_until_next_step(net: &MockNet, outlook: &Outlook) {
    match outlook {
        Outlook::Waiting { next: Some(height) } => mine_to(net, *height).await,
        _ => net.chain.write().await.mine_empty_blocks(1),
    }
}

#[tokio::test]
async fn two_phase_migration_end_to_end() {
    let (net, mut recipient) = started_migration().await;
    let planned = recipient.migration_status().await;
    assert_eq!(planned.phase, Some(MigrationPhase::Planned));

    let mut completed = None;
    for _ in 0..MAX_ADVANCES {
        let report = recipient
            .advance_ironwood_migration()
            .await
            .expect("the migration advances");
        let AdvanceOutcome::Paused(outlook) = report.outcome else {
            panic!("the mock chain refused a submission: {:?}", report.outcome);
        };
        if let Outlook::Complete { residual } = outlook {
            completed = Some(residual);
            break;
        }
        if report.sent.is_empty() {
            mine_until_next_step(&net, &outlook).await;
        } else {
            net.chain.write().await.mine_mempool();
        }
        recipient
            .sync_and_await()
            .await
            .expect("the recipient follows the chain");
    }

    let residual = completed.expect("the migration completes within the advance budget");
    let status = recipient.migration_status().await;
    assert_eq!(status.phase, Some(MigrationPhase::Complete { residual }));
    assert_eq!(status.transfers_confirmed, status.transfers_total);
    assert_eq!(status.value_total, planned.value_total);
    assert_eq!(status.value_migrated, planned.value_total);

    let confirmed_ironwood = recipient
        .wallet()
        .read()
        .await
        .account_balance(AccountId::ZERO)
        .expect("a synced wallet reports a balance")
        .confirmed_ironwood_balance
        .map(|balance| balance.into_u64());
    assert_eq!(confirmed_ironwood, Some(planned.value_total));

    let transfer_txids: Vec<TxId> = {
        let wallet = recipient.wallet().read().await;
        let state = &wallet
            .migration
            .as_ref()
            .expect("a completed migration stays in the wallet until it is replaced")
            .state;
        state
            .transactions()
            .iter()
            .filter(|transaction| state.transfer_crossing_value(transaction).is_some())
            .filter_map(|transaction| transaction.txid())
            .collect()
    };
    let value_transfers = recipient
        .value_transfers(true)
        .await
        .expect("a synced wallet lists its value transfers");
    assert_eq!(
        migrated_value(&value_transfers, &transfer_txids),
        planned.value_total
    );
}

#[tokio::test]
async fn a_refused_submission_is_offered_again_after_a_sync() {
    let (net, mut recipient) = started_migration().await;
    let refusing = MockTransmissionClient::default();
    refusing
        .fail
        .store(true, std::sync::atomic::Ordering::Relaxed);

    let mut refused = None;
    for _ in 0..MAX_ADVANCES {
        let report = recipient
            .advance_ironwood_migration_with(|_| Ok(&refusing))
            .await
            .expect("the migration advances");
        match report.outcome {
            AdvanceOutcome::Refused { txid, .. } => {
                refused = Some(txid);
                break;
            }
            AdvanceOutcome::Paused(outlook) => mine_until_next_step(&net, &outlook).await,
        }
        recipient
            .sync_and_await()
            .await
            .expect("the recipient follows the chain");
    }
    let refused = refused.expect("the first preparation reaches the wire");
    assert!(
        recipient
            .wallet()
            .read()
            .await
            .wallet_transactions
            .get(&refused)
            .is_some_and(|transaction| matches!(
                transaction.status(),
                zl_common::status::ConfirmationStatus::Failed(_)
            )),
        "a refused transaction must not stay calculated"
    );

    let mut accepted = Vec::new();
    for _ in 0..MAX_ADVANCES {
        net.chain.write().await.mine_empty_blocks(1);
        recipient
            .sync_and_await()
            .await
            .expect("the recipient follows the chain");
        accepted = recipient
            .advance_ironwood_migration()
            .await
            .expect("the migration advances")
            .sent;
        if !accepted.is_empty() {
            break;
        }
    }
    assert_eq!(accepted, vec![refused]);
}
