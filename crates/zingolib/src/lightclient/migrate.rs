use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use nonempty::NonEmpty;
use zcash_pool_migration::engine;
use zcash_pool_migration::scheduling::AnchorBucketInterval;
use zcash_primitives::transaction::TxId;
use zcash_protocol::consensus::{self, BlockHeight};

use crate::lightclient::LightClient;
use crate::lightclient::error::{LightClientError, MigrationError};
use crate::lightclient::sync::SyncPauseGuard;
use crate::wallet::LightWallet;
use crate::wallet::error::WalletError;
use crate::wallet::migration::{
    ImmediateMigrationPlan, Migration, MigrationPlan, Outlook, PartTransmissionError,
    TransmissionClient, driver,
};

pub mod transmission_grpc;
pub mod transmission_route;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MigrationPhase {
    Planned,
    NoteSplitting {
        round: u32,
        pending_txids: Vec<TxId>,
    },
    TransfersScheduled,
    Complete {
        residual: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingTransfer {
    pub id: u32,
    pub value: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferBatch {
    pub opens_at: BlockHeight,
    pub opens_unix_time: u64,
    pub transfers: Vec<PendingTransfer>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationStatus {
    pub orchard_confirmed_spendable: u64,
    pub phase: Option<MigrationPhase>,
    pub replan_required: bool,
    pub transfers_total: u32,
    pub transfers_confirmed: u32,
    pub transfers_broadcast: u32,
    pub value_total: u64,
    pub value_migrated: u64,
    pub anchor_bucket_interval: u32,
    pub upcoming: Vec<TransferBatch>,
    pub due_now: Option<TransferBatch>,
}

#[derive(Debug)]
pub struct AdvanceReport {
    pub sent: Vec<TxId>,
    pub outcome: AdvanceOutcome,
}

#[derive(Debug)]
pub enum AdvanceOutcome {
    Paused(Outlook),
    Refused {
        txid: TxId,
        error: PartTransmissionError,
    },
}

#[derive(Debug, Clone)]
pub struct ImmediateMigrationSummary {
    pub txids: Vec<TxId>,
    pub migrated: u64,
    pub fee: u64,
    pub residual: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImmediateMigrationPhase {
    Building,
    Transmitting,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImmediateMigrationStatus {
    pub total: u32,
    pub built: u32,
    pub sent: u32,
    pub phase: ImmediateMigrationPhase,
}

#[derive(Debug, Clone, Default)]
pub struct ImmediateMigrationProgressHandle(Arc<Mutex<Option<ImmediateMigrationStatus>>>);

impl ImmediateMigrationProgressHandle {
    pub fn status(&self) -> Option<ImmediateMigrationStatus> {
        self.0
            .lock()
            .expect("immediate-migration progress mutex poisoned")
            .clone()
    }

    pub(crate) fn begin(&self, total: u32) {
        *self
            .0
            .lock()
            .expect("immediate-migration progress mutex poisoned") =
            Some(ImmediateMigrationStatus {
                total,
                built: 0,
                sent: 0,
                phase: ImmediateMigrationPhase::Building,
            });
    }

    pub(crate) fn set_built(&self, built: u32) {
        if let Some(status) = self
            .0
            .lock()
            .expect("immediate-migration progress mutex poisoned")
            .as_mut()
        {
            status.built = built;
        }
    }

    pub(crate) fn enter_transmit(&self) {
        if let Some(status) = self
            .0
            .lock()
            .expect("immediate-migration progress mutex poisoned")
            .as_mut()
        {
            status.phase = ImmediateMigrationPhase::Transmitting;
        }
    }

    pub(crate) fn set_sent(&self, sent: u32) {
        if let Some(status) = self
            .0
            .lock()
            .expect("immediate-migration progress mutex poisoned")
            .as_mut()
        {
            status.sent = sent;
        }
    }

    pub(crate) fn clear(&self) {
        *self
            .0
            .lock()
            .expect("immediate-migration progress mutex poisoned") = None;
    }
}

struct ImmediateMigrationProgressScope(ImmediateMigrationProgressHandle);

impl Drop for ImmediateMigrationProgressScope {
    fn drop(&mut self) {
        self.0.clear();
    }
}

impl LightClient {
    pub async fn plan_ironwood_migration(
        &self,
        account: zip32::AccountId,
    ) -> Result<MigrationPlan, LightClientError> {
        let wallet = self.wallet().read().await;
        Ok(wallet
            .plan_ironwood_migration(account)
            .map_err(MigrationError::from)?)
    }

    /// - Replaces the wallet's finished migration, if it holds one.
    /// - Marks the wallet for saving.
    pub async fn start_ironwood_migration(
        &mut self,
        account: zip32::AccountId,
        consented_plan_hash: [u8; 32],
    ) -> Result<(), LightClientError> {
        let mut wallet = self.wallet().write().await;
        Ok(wallet
            .start_ironwood_migration(account, consented_plan_hash)
            .map_err(MigrationError::from)?)
    }

    /// - Holds the wallet write lock while a transaction is proved.
    /// - Records and submits every migration transaction that is due.
    /// - Marks the wallet for saving.
    pub async fn advance_ironwood_migration(&mut self) -> Result<AdvanceReport, LightClientError> {
        self.advance_ironwood_migration_with(Self::migration_transmission_client)
            .await
    }

    pub(crate) async fn advance_ironwood_migration_with<C: TransmissionClient>(
        &mut self,
        connect: impl Fn(&Self) -> Result<C, LightClientError>,
    ) -> Result<AdvanceReport, LightClientError> {
        let mut sent = Vec::new();
        loop {
            let step = self
                .wallet()
                .write()
                .await
                .advance_ironwood_migration()
                .map_err(MigrationError::from)?;
            let submission = match step {
                driver::Step::Submit(submission) => submission,
                driver::Step::Progressed => continue,
                driver::Step::Paused(outlook) => {
                    return Ok(AdvanceReport {
                        sent,
                        outcome: AdvanceOutcome::Paused(outlook),
                    });
                }
            };
            let client = connect(self)?;
            let started = std::time::Instant::now();
            let submitted = client
                .submit(submission.raw_tx.clone(), submission.expiry_height)
                .await;
            let mut wallet = self.wallet().write().await;
            match submitted {
                Ok(receipt) => {
                    record_part_route(&self.indexer_history, &receipt.route, started, Ok(()));
                    wallet.migration_transaction_accepted(&submission);
                    sent.push(submission.txid);
                }
                Err(error) => {
                    wallet.migration_transaction_refused(&submission);
                    return Ok(AdvanceReport {
                        sent,
                        outcome: AdvanceOutcome::Refused {
                            txid: submission.txid,
                            error,
                        },
                    });
                }
            }
        }
    }

    /// - Removes the wallet's migration and releases the notes it locked.
    /// - Marks the wallet for saving.
    pub async fn cancel_ironwood_migration(&mut self) -> Result<(), LightClientError> {
        let mut wallet = self.wallet().write().await;
        Ok(wallet
            .cancel_ironwood_migration()
            .map_err(MigrationError::from)?)
    }

    pub async fn migration_status(&self) -> MigrationStatus {
        self.wallet().read().await.migration_status()
    }

    fn migration_transmission_client(
        &self,
    ) -> Result<transmission_route::RoutedTransmissionClient, LightClientError> {
        use transmission_route::MigrationWire;

        // The same resolution the send path runs, so an Indexerless session
        // and a not-ready mixnet refuse a part exactly as they refuse a send.
        #[cfg(feature = "nym")]
        let wire = {
            use crate::lightclient::send;
            match send::resolve_transmit_route(self.is_online(), self.send_route())? {
                // The guard travels into the client, which dials on every
                // submission long after this function returns.
                Some(dial) => MigrationWire::Mixnet(dial),
                None => MigrationWire::Nakednet,
            }
        };
        #[cfg(not(feature = "nym"))]
        let wire = MigrationWire::Nakednet;
        let indexer = self
            .connected_indexer_uri()
            .ok_or(LightClientError::Offline)?;
        Ok(transmission_route::RoutedTransmissionClient { wire, indexer })
    }

    pub async fn plan_immediate_migration(
        &self,
        account: zip32::AccountId,
    ) -> Result<ImmediateMigrationPlan, LightClientError> {
        let wallet = self.wallet().read().await;
        Ok(wallet.plan_immediate_migration(account)?)
    }

    pub async fn migrate_immediately(
        &mut self,
        account: zip32::AccountId,
    ) -> Result<ImmediateMigrationSummary, LightClientError> {
        // A scheduled migration rejects the immediate migration regardless of chain state,
        // so check before paying for a sync. The presynced body re-checks
        // after the sync lands.
        if self.wallet().read().await.migration_in_progress() {
            return Err(MigrationError::AlreadyInProgress.into());
        }

        self.sync_to_tip_and_await().await?;
        let sync = self.pause_sync_scoped()?;
        self.migrate_immediately_presynced(account, &sync).await
    }

    /// ```compile_fail
    /// # async fn caller(client: &mut zingolib::lightclient::LightClient) {
    /// let _ = client
    ///     .migrate_immediately_presynced(zip32::AccountId::ZERO)
    ///     .await;
    /// # }
    /// ```
    pub(crate) async fn migrate_immediately_presynced(
        &mut self,
        account: zip32::AccountId,
        sync: &SyncPauseGuard,
    ) -> Result<ImmediateMigrationSummary, LightClientError> {
        if self.wallet().read().await.migration_in_progress() {
            return Err(MigrationError::AlreadyInProgress.into());
        }

        let plan = self.plan_immediate_migration(account).await?;
        if plan.is_empty() {
            return Err(crate::wallet::error::WalletError::NothingToMigrate.into());
        }

        // Arm per-transaction progress for the poll side channel. The scope
        // guard owns an `Arc` clone (not a borrow of `self`), so it survives the
        // `&mut self` `build_and_transmit` call and clears the snapshot on every
        // exit: success, `?`-propagated error, or panic.
        self.immediate_migration_progress
            .begin(plan.transactions.len() as u32);
        let _scope = ImmediateMigrationProgressScope(self.immediate_migration_progress.clone());
        let progress = self.immediate_migration_progress.clone();

        let txids = self
            .build_and_transmit(&plan.transactions, sync, &progress, |wallet, planned| {
                wallet.build_immediate_migration_transaction(account, planned)
            })
            .await?;

        Ok(ImmediateMigrationSummary {
            txids,
            migrated: plan.migrated,
            fee: plan.fee,
            residual: plan.residual,
        })
    }

    pub async fn quick_immediate_migration(
        &mut self,
        account: zip32::AccountId,
        resume_sync: bool,
    ) -> Result<ImmediateMigrationSummary, LightClientError> {
        // Establish the stable-state pause ourselves (quick_send's idiom)
        // rather than demanding it as a `SyncPauseGuard` parameter the FFI
        // boundary cannot express. The guard owns an `Arc` clone of the
        // sync-mode handle, not a borrow of `self`, so it lives across the
        // `&mut self` migration call, and `?` refuses rather than migrating under a
        // state the pause could not stabilize.
        let guard = self.pause_sync_scoped()?;
        let result = self.migrate_immediately_presynced(account, &guard).await;
        if !resume_sync {
            guard.disarm();
        }
        result
    }

    async fn build_and_transmit<T>(
        &mut self,
        planned: &[T],
        _sync: &SyncPauseGuard,
        progress: &ImmediateMigrationProgressHandle,
        build: impl Fn(&mut LightWallet, &T) -> Result<TxId, WalletError>,
    ) -> Result<Vec<TxId>, LightClientError> {
        let txids = self.build_transactions(planned, progress, build).await?;

        // Build is done; the transmit loop below publishes "sent i/N". No-op
        // unless the caller (an immediate migration or a note-splitting round)
        // armed its side channel.
        progress.enter_transmit();

        let transmitted = self
            .transmit_transactions(
                NonEmpty::from_vec(txids.clone()).expect("planned batches are never empty"),
            )
            .await;

        if let Err(e) = transmitted {
            // `transmit_transactions` marks the transaction that failed, but
            // the ones queued behind it stay `Calculated`: their notes would
            // remain spent by transactions that will never reach the network.
            // Fail them so the next pass re-plans them.
            self.fail_unsent_transactions(&txids).await;
            return Err(e);
        }

        Ok(txids)
    }

    async fn build_transactions<T>(
        &mut self,
        planned: &[T],
        progress: &ImmediateMigrationProgressHandle,
        build: impl Fn(&mut LightWallet, &T) -> Result<TxId, WalletError>,
    ) -> Result<Vec<TxId>, LightClientError> {
        let mut wallet = self.wallet().write().await;
        let mut txids = Vec::with_capacity(planned.len());

        for item in planned {
            match build(&mut wallet, item) {
                Ok(txid) => {
                    txids.push(txid);
                    // Publish "built i/N". No-op unless the caller armed a side
                    // channel, so ordinary sends stay untouched.
                    progress.set_built(txids.len() as u32);
                }
                Err(e) => {
                    if !txids.is_empty() {
                        pepper_sync::set_transactions_failed(
                            &mut wallet.wallet_transactions,
                            txids,
                        );
                        wallet.save_required = true;
                    }
                    return Err(e.into());
                }
            }
        }

        Ok(txids)
    }

    async fn fail_unsent_transactions(&mut self, txids: &[TxId]) {
        let mut wallet = self.wallet().write().await;
        let unsent: Vec<TxId> = txids
            .iter()
            .copied()
            .filter(|txid| {
                wallet.wallet_transactions.get(txid).is_some_and(|tx| {
                    matches!(
                        tx.status(),
                        zl_common::status::ConfirmationStatus::Calculated(_)
                    )
                })
            })
            .collect();
        if !unsent.is_empty() {
            pepper_sync::set_transactions_failed(&mut wallet.wallet_transactions, unsent);
            wallet.save_required = true;
        }
    }
}

impl LightWallet {
    fn migration_status(&self) -> MigrationStatus {
        let account = self
            .migration
            .as_ref()
            .map_or(zip32::AccountId::ZERO, |migration| migration.account);
        let transfers = self.migration_transfers();
        let value_of = |counted: &[&Transfer]| counted.iter().map(|transfer| transfer.value).sum();
        let mined: Vec<&Transfer> = transfers
            .iter()
            .filter(|transfer| matches!(transfer.state, engine::MigrationTxState::Mined { .. }))
            .collect();
        let broadcast = transfers
            .iter()
            .filter(|transfer| matches!(transfer.state, engine::MigrationTxState::Broadcast { .. }))
            .count();
        let tip = self.sync_state.last_known_chain_height();
        let (due, ahead): (Vec<&Transfer>, Vec<&Transfer>) = transfers
            .iter()
            .filter(|transfer| transfer.awaits_broadcast)
            .partition(|transfer| tip.is_some_and(|tip| transfer.scheduled_height <= tip));
        let mut upcoming = BTreeMap::<BlockHeight, Vec<PendingTransfer>>::new();
        for transfer in ahead {
            upcoming
                .entry(transfer.scheduled_height)
                .or_default()
                .push(transfer.pending());
        }
        MigrationStatus {
            orchard_confirmed_spendable: self.orchard_confirmed_spendable(account),
            phase: self
                .migration
                .as_ref()
                .map(|migration| self.migration_phase(migration)),
            replan_required: self.migration.as_ref().is_some_and(|migration| {
                migration.state.status() == engine::MigrationStatus::Superseded
            }),
            transfers_total: count(transfers.len()),
            transfers_confirmed: count(mined.len()),
            transfers_broadcast: count(broadcast),
            value_total: transfers.iter().map(|transfer| transfer.value).sum(),
            value_migrated: value_of(&mined),
            anchor_bucket_interval: self
                .migration
                .as_ref()
                .map_or_else(AnchorBucketInterval::default, |migration| {
                    migration.state.anchor_bucket_interval()
                })
                .block_count()
                .get(),
            upcoming: upcoming
                .into_iter()
                .map(|(opens_at, transfers)| self.transfer_batch(opens_at, transfers))
                .collect(),
            due_now: due
                .iter()
                .map(|transfer| transfer.scheduled_height)
                .min()
                .map(|opens_at| {
                    let transfers = due.iter().map(|transfer| transfer.pending()).collect();
                    self.transfer_batch(opens_at, transfers)
                }),
        }
    }

    fn migration_transfers(&self) -> Vec<Transfer> {
        let Some(Migration { state, .. }) = &self.migration else {
            return Vec::new();
        };
        state
            .transactions()
            .iter()
            .filter_map(|transaction| {
                let value = state.transfer_crossing_value(transaction)?;
                Some(Transfer {
                    id: transaction.id().into(),
                    value: value.into_u64(),
                    scheduled_height: transaction.scheduled_height(),
                    state: transaction.state(),
                    awaits_broadcast: !state.is_terminal()
                        && transaction.unsatisfiable().is_none()
                        && matches!(
                            transaction.state(),
                            engine::MigrationTxState::Signed | engine::MigrationTxState::Proved
                        ),
                })
            })
            .collect()
    }

    fn migration_phase(&self, migration: &Migration) -> MigrationPhase {
        if migration.state.status() == engine::MigrationStatus::Complete {
            return MigrationPhase::Complete {
                residual: self.orchard_confirmed_spendable(migration.account),
            };
        }
        let preparations: Vec<(usize, engine::MigrationTxState)> = migration
            .state
            .transactions()
            .iter()
            .filter_map(|transaction| {
                let (layer, _) = transaction.kind().preparation_indices()?;
                Some((layer, transaction.state()))
            })
            .collect();
        let current_layer = preparations
            .iter()
            .filter(|(_, state)| !matches!(state, engine::MigrationTxState::Mined { .. }))
            .map(|(layer, _)| *layer)
            .min();
        let Some(current_layer) = current_layer else {
            return MigrationPhase::TransfersScheduled;
        };
        let nothing_sent = preparations
            .iter()
            .all(|(_, state)| state.broadcast_txid().is_none());
        if nothing_sent {
            return MigrationPhase::Planned;
        }
        MigrationPhase::NoteSplitting {
            round: count(current_layer),
            pending_txids: preparations
                .iter()
                .filter_map(|(_, state)| match state {
                    engine::MigrationTxState::Broadcast { txid } => Some(*txid),
                    _ => None,
                })
                .collect(),
        }
    }

    fn transfer_batch(
        &self,
        opens_at: BlockHeight,
        transfers: Vec<PendingTransfer>,
    ) -> TransferBatch {
        let now = u64::from(crate::utils::now());
        let until_open = self.sync_state.last_known_chain_height().map_or(0, |tip| {
            consensus::target_time_between(&self.chain_type(), tip, opens_at).as_secs()
        });
        TransferBatch {
            opens_at,
            opens_unix_time: now + until_open,
            transfers,
        }
    }
}

struct Transfer {
    id: u32,
    value: u64,
    scheduled_height: BlockHeight,
    state: engine::MigrationTxState,
    awaits_broadcast: bool,
}

impl Transfer {
    fn pending(&self) -> PendingTransfer {
        PendingTransfer {
            id: self.id,
            value: self.value,
        }
    }
}

fn count(items: usize) -> u32 {
    u32::try_from(items).unwrap_or(u32::MAX)
}

pub(crate) const CAUSE_CHAIN_SEPARATOR: &str = ": ";

fn record_part_route(
    history: &crate::lightclient::indexer_history::IndexerHistoryHandle,
    route: &crate::wallet::migration::TransmissionRoute,
    started: std::time::Instant,
    outcome: Result<(), crate::lightclient::indexer_history::FailureKind>,
) {
    use crate::lightclient::indexer_history::{
        AttemptKind, AttemptRoute, IndexerAttempt, now_unix_secs,
    };
    use crate::wallet::migration::TransmissionRoute;

    let (host, attempt_route) = match route {
        TransmissionRoute::Mixnet { destination, .. } => (
            crate::destination::Host::of_host_str(destination),
            AttemptRoute::Mixnet,
        ),
        TransmissionRoute::Nakednet { endpoint } => (
            crate::destination::Host::of_host_str(endpoint),
            AttemptRoute::Nakednet,
        ),
    };
    history.record(&IndexerAttempt {
        unix_secs: now_unix_secs(),
        host,
        route: attempt_route,
        kind: AttemptKind::Send,
        millis: started.elapsed().as_millis().try_into().unwrap_or(u64::MAX),
        fault_domain: None,
        outcome,
    });
}
#[cfg(test)]
mod tests {
    use zcash_protocol::consensus::BlockHeight;
    use zip32::AccountId;

    use super::*;
    use crate::testutils::synthetic_wallet::SyntheticWalletBuilder;

    const SEED: &str = crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED;
    const NOTE_VALUE: u64 = 1_234_567_890;
    const TIP: u32 = 360;

    fn wallet_with_migration_note() -> LightWallet {
        SyntheticWalletBuilder::new(SEED)
            .orchard_note(NOTE_VALUE)
            .tip(TIP)
            .build()
    }

    async fn client_with_started_migration() -> LightClient {
        let mut client = LightClient::new_for_test(wallet_with_migration_note()).await;
        let plan = client
            .plan_ironwood_migration(AccountId::ZERO)
            .await
            .expect("the synthetic wallet holds a migratable note");
        client
            .start_ironwood_migration(AccountId::ZERO, crate::wallet::migration::plan_hash(&plan))
            .await
            .expect("the plan was made over the same notes");
        client
    }

    #[test]
    fn part_route_evidence_records_the_typed_category() {
        use crate::lightclient::indexer_history::{FailureKind, IndexerHistoryHandle};
        use crate::wallet::migration::TransmissionRoute;

        let history = IndexerHistoryHandle::default();
        super::record_part_route(
            &history,
            &TransmissionRoute::Nakednet {
                endpoint: "indexer.example".to_string(),
            },
            std::time::Instant::now(),
            Err(FailureKind::Rejected),
        );
        let recorded = history.load();
        assert_eq!(recorded.len(), 1, "one attempt is recorded");
        assert_eq!(
            recorded[0].outcome,
            Err(FailureKind::Rejected),
            "the category passes through whole"
        );
    }

    #[test]
    fn immediate_migration_progress_handle_tracks_a_migration() {
        let handle = ImmediateMigrationProgressHandle::default();
        assert_eq!(
            handle.status(),
            None,
            "idle until an immediate migration arms it"
        );

        // A consumer grabs its own clone before the immediate migration starts and must see
        // the same updates (mobile polls this clone on another thread).
        let observer = handle.clone();

        handle.begin(4);
        let armed = observer.status().expect("armed by begin");
        assert_eq!(armed.total, 4);
        assert_eq!(armed.built, 0);
        assert_eq!(armed.sent, 0);
        assert_eq!(armed.phase, ImmediateMigrationPhase::Building);

        handle.set_built(2);
        assert_eq!(observer.status().expect("armed").built, 2);

        handle.enter_transmit();
        assert_eq!(
            observer.status().expect("armed").phase,
            ImmediateMigrationPhase::Transmitting
        );

        handle.set_sent(3);
        assert_eq!(observer.status().expect("armed").sent, 3);

        handle.clear();
        assert_eq!(observer.status(), None, "completion returns to idle");

        // No-op once idle: ordinary sends and note-splitting flow through the
        // same mutators but never armed the slot, so they must bump nothing.
        handle.set_built(9);
        handle.set_sent(9);
        handle.enter_transmit();
        assert_eq!(observer.status(), None, "mutators are inert while idle");
    }

    #[tokio::test]
    async fn two_plans_over_the_same_notes_share_one_hash() {
        let client = LightClient::new_for_test(wallet_with_migration_note()).await;
        let mut hashes = Vec::new();
        for _ in 0..2 {
            let plan = client
                .plan_ironwood_migration(AccountId::ZERO)
                .await
                .expect("the synthetic wallet holds a migratable note");
            hashes.push(crate::wallet::migration::plan_hash(&plan));
        }
        assert_eq!(hashes[0], hashes[1]);
    }

    #[tokio::test]
    async fn a_stale_consent_starts_nothing() {
        let mut client = LightClient::new_for_test(wallet_with_migration_note()).await;
        let refused = client
            .start_ironwood_migration(AccountId::ZERO, [0; 32])
            .await;
        assert!(matches!(
            refused,
            Err(LightClientError::MigrationError(
                MigrationError::ConsentStale
            ))
        ));
        assert!(client.wallet().read().await.migration.is_none());
    }

    #[tokio::test]
    async fn a_started_migration_refuses_another_start_and_the_immediate_path() {
        let mut client = client_with_started_migration().await;
        assert!(matches!(
            client
                .start_ironwood_migration(AccountId::ZERO, [0; 32])
                .await,
            Err(LightClientError::MigrationError(
                MigrationError::AlreadyInProgress
            ))
        ));
        assert!(matches!(
            client.migrate_immediately(AccountId::ZERO).await,
            Err(LightClientError::MigrationError(
                MigrationError::AlreadyInProgress
            ))
        ));
    }

    #[tokio::test]
    async fn a_cancelled_migration_releases_its_notes() {
        let mut client = client_with_started_migration().await;
        assert_eq!(
            client.migration_status().await.phase,
            Some(MigrationPhase::Planned)
        );
        client
            .cancel_ironwood_migration()
            .await
            .expect("a migration is in progress");
        assert_eq!(client.migration_status().await.phase, None);
        assert!(matches!(
            client.cancel_ironwood_migration().await,
            Err(LightClientError::MigrationError(
                MigrationError::NoMigration
            ))
        ));
        client
            .plan_ironwood_migration(AccountId::ZERO)
            .await
            .expect("the released note can be planned again");
    }

    mod stalled_sync_planning {
        use pepper_sync::sync::{ScanPriority, ScanRange};
        use pepper_sync::wallet::SyncState;

        use super::*;

        fn stalled(mut wallet: LightWallet) -> LightWallet {
            wallet.sync_state = SyncState::new_for_test(vec![
                ScanRange::from_parts(
                    BlockHeight::from_u32(1)..BlockHeight::from_u32(TIP + 1),
                    ScanPriority::Scanned,
                ),
                ScanRange::from_parts(
                    BlockHeight::from_u32(TIP + 1)..BlockHeight::from_u32(601),
                    ScanPriority::Historic,
                ),
            ]);
            wallet
        }

        #[test]
        fn immediate_planner_errors_when_the_horizon_withholds_every_note() {
            let wallet = stalled(wallet_with_migration_note());
            let planned = wallet.plan_immediate_migration(AccountId::ZERO);
            assert!(
                matches!(planned, Err(WalletError::SyncIncomplete)),
                "a stalled sync must not read as an empty wallet, got {planned:?}"
            );
        }
    }

    #[cfg(feature = "nym")]
    mod mixnet_only_validation {
        use super::*;

        #[tokio::test]
        async fn a_ready_session_resolves_the_mixnet_wire() {
            let mut client = LightClient::new_for_test(wallet_with_migration_note()).await;
            client
                .set_indexer_uri_lazy("https://indexer.example:443".parse().expect("a static uri"))
                .expect("a lazy indexer needs no connection");
            client
                .switch_on_mixnet_for_tests(crate::mocks::transmission::MOCK_SOCKS5_ADDR)
                .await;
            let resolved = client
                .migration_transmission_client()
                .expect("a ready session resolves a wire");
            assert!(resolved.is_mixnet());
        }

        #[tokio::test]
        async fn an_unattached_session_refuses_rather_than_resolving_nakednet() {
            let client = LightClient::new_for_test(wallet_with_migration_note()).await;
            assert!(client.migration_transmission_client().is_err());
        }
    }
}
