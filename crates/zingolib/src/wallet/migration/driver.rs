use std::convert::Infallible;

use pczt::roles::{spend_finalizer, tx_extractor};
use pepper_sync::wallet::{NoteInterface as _, OrchardNote, OutputInterface as _};
use zcash_client_backend::data_api::WalletRead as _;
use zcash_client_backend::data_api::locking::LockOwner;
use zcash_keys::keys::{UnifiedFullViewingKey, UnifiedSpendingKey};
use zcash_pool_migration::engine::{
    self, CommitError, MigrationPlan, MigrationState, MigrationStatus, MigrationTransferId,
    MigrationTxKind, MigrationTxState, PoolMigrationWrite as _, ProveError, ProveOutcome,
    RebuildError,
};
use zcash_pool_migration::satisfiability::{
    self, AdvanceConfig, DuenessTargets, ReorgSettleDepth, ReplanThreshold,
};
use zcash_pool_migration::scheduling::WakeupParams;
use zcash_pool_migration::state::{AdvanceStep, ProveTarget};
use zcash_pool_migration::wallet::{self as adapter, WalletMigration, WalletMigrationProver};
use zcash_primitives::transaction::TxId;
use zcash_protocol::consensus::BlockHeight;
use zcash_protocol::zip318::BlockSpacing;
use zl_common::status::ConfirmationStatus;

use super::snapshot::Snapshot;
use super::{Migration, store};
use crate::utils::system_rng;
use crate::wallet::error::{KeyError, WalletError};
use crate::wallet::{LightWallet, spend_evidence};

type BackendError = adapter::Error<WalletError, WalletError, WalletError>;
type ProverError = adapter::WalletProveError<Infallible, WalletError, WalletError, WalletError>;

#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error(transparent)]
    Wallet(#[from] WalletError),
    #[error("planning the migration failed: {0}")]
    Plan(#[from] engine::MigrationError<BackendError>),
    #[error("committing the migration failed: {0}")]
    Commit(#[from] CommitError<BackendError>),
    #[error("proving a migration transaction failed: {0}")]
    Prove(#[from] ProveError<ProverError>),
    #[error("rebuilding an expired transfer failed: {0}")]
    Rebuild(#[from] RebuildError<BackendError>),
    #[error("migration transaction {0} is not ready to broadcast")]
    NotProved(u32),
    #[error("the stored migration transaction does not parse: {0}")]
    Parse(pczt::ParseError),
    #[error("finalizing the spends of a migration transaction failed: {0:?}")]
    Finalize(spend_finalizer::Error),
    #[error("extracting a migration transaction failed: {0:?}")]
    Extract(tx_extractor::Error),
    #[error("no migration is in progress")]
    NoMigration,
    #[error("a migration is already in progress")]
    AlreadyInProgress,
    #[error("the wallet's notes changed since the plan was displayed")]
    ConsentStale,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outlook {
    Waiting { next: Option<BlockHeight> },
    SyncRequired,
    ReplanRequired,
    Complete { residual: u64 },
}

pub(crate) struct Submission {
    pub(crate) id: MigrationTransferId,
    pub(crate) txid: TxId,
    pub(crate) raw_tx: Vec<u8>,
    pub(crate) expiry_height: BlockHeight,
}

pub(crate) enum Step {
    Submit(Submission),
    Progressed,
    Paused(Outlook),
}

pub fn plan_hash(plan: &MigrationPlan) -> [u8; 32] {
    let mut hasher = blake2b_simd::Params::new()
        .hash_length(32)
        .personal(b"ZingoMigPlanV1__")
        .to_state();
    store::write_denominations(&mut hasher, plan.denominations())
        .and_then(|()| store::write_preparation(&mut hasher, plan.preparation()))
        .expect("a hasher accepts every write and a plan holds fewer than 2^32 notes");
    let mut hash = [0; 32];
    hash.copy_from_slice(hasher.finalize().as_bytes());
    hash
}

impl LightWallet {
    pub(crate) fn migration_in_progress(&self) -> bool {
        self.migration
            .as_ref()
            .is_some_and(|migration| !migration.state.is_terminal())
    }

    pub(crate) fn plan_ironwood_migration(
        &self,
        account: zip32::AccountId,
    ) -> Result<MigrationPlan, EngineError> {
        Ok(engine::plan_migration(
            &self.chain_type,
            &self.migration_backend(account)?,
            &mut system_rng(),
        )?)
    }

    pub(crate) fn start_ironwood_migration(
        &mut self,
        account: zip32::AccountId,
        consented_plan_hash: [u8; 32],
    ) -> Result<(), EngineError> {
        if self.migration_in_progress() {
            return Err(EngineError::AlreadyInProgress);
        }
        let plan = self.plan_ironwood_migration(account)?;
        if plan_hash(&plan) != consented_plan_hash {
            return Err(EngineError::ConsentStale);
        }
        let spending_key = self.orchard_spending_key(account)?;
        let mut backend = self.migration_backend(account)?;
        let state = engine::commit_preparation(
            &self.chain_type,
            self.next_block_height(),
            &mut backend,
            &spending_key,
            &plan,
            &mut system_rng(),
            ReplanThreshold::DEFAULT,
        )?;
        self.migration = Some(Migration { account, state });
        self.save_required = true;
        Ok(())
    }

    pub(crate) fn cancel_ironwood_migration(&mut self) -> Result<(), EngineError> {
        let mut migration = self.migration.take().ok_or(EngineError::NoMigration)?;
        migration.state.mark_cancelled();
        self.abandon(&migration);
        self.save_required = true;
        Ok(())
    }

    pub(crate) fn advance_ironwood_migration(&mut self) -> Result<Step, EngineError> {
        let Migration { account, mut state } =
            self.migration.clone().ok_or(EngineError::NoMigration)?;
        if state.status() == MigrationStatus::Superseded {
            return Ok(Step::Paused(Outlook::ReplanRequired));
        }
        let Some(scanned_height) = spend_evidence::ceiling(&self.sync_state) else {
            return Ok(Step::Paused(Outlook::SyncRequired));
        };
        let config = AdvanceConfig::new(
            ReorgSettleDepth::new(WakeupParams::DEFAULT.settle_margin()),
            BlockSpacing::for_network(&self.chain_type),
        );
        let mut snapshot = self.migration_snapshot(account);
        let advance = satisfiability::advance_migration(
            &mut snapshot,
            &mut state,
            DuenessTargets::new(scanned_height + 1, self.next_block_height()),
            &config,
            &mut system_rng(),
        )?;
        if let Some(state) = snapshot.into_written() {
            self.store_migration(account, state);
        }
        let waiting = Outlook::Waiting {
            next: advance.next().map(|(height, _)| height),
        };
        match advance.step() {
            AdvanceStep::Broadcast { id } => self
                .extract_migration_transaction(&state, *id)
                .map(Step::Submit),
            AdvanceStep::Prove { transactions } => {
                let progressed = self.prove_migration_transactions(
                    account,
                    state,
                    transactions,
                    scanned_height,
                )?;
                Ok(if progressed {
                    Step::Progressed
                } else {
                    Step::Paused(waiting)
                })
            }
            AdvanceStep::Rebuild { id } => {
                let spending_key = self.orchard_spending_key(account)?;
                engine::rebuild_expired_transfer(
                    &self.chain_type,
                    &self.migration_backend(account)?,
                    &spending_key,
                    &mut state,
                    *id,
                    &mut system_rng(),
                )?;
                self.store_migration(account, state);
                Ok(Step::Progressed)
            }
            AdvanceStep::Replan => {
                state.mark_superseded();
                self.abandon(&Migration {
                    account,
                    state: state.clone(),
                });
                self.store_migration(account, state);
                Ok(Step::Paused(Outlook::ReplanRequired))
            }
            AdvanceStep::Reevaluate => Ok(Step::Paused(Outlook::SyncRequired)),
            AdvanceStep::Waiting => Ok(Step::Paused(waiting)),
            AdvanceStep::Complete => {
                self.store_migration(account, state);
                Ok(Step::Paused(Outlook::Complete {
                    residual: self.orchard_confirmed_spendable(account),
                }))
            }
        }
    }

    pub(crate) fn migration_transaction_accepted(&mut self, submission: &Submission) {
        if let Some(transaction) = self.wallet_transactions.get_mut(&submission.txid) {
            let height = transaction.status().get_height();
            transaction.update_status(
                ConfirmationStatus::Transmitted(height),
                crate::utils::now(),
                false,
            );
        }
        if let Some(migration) = self.migration.as_mut() {
            migration.state.mark_broadcast(submission.id);
        }
        self.save_required = true;
    }

    pub(crate) fn migration_transaction_refused(&mut self, submission: &Submission) {
        pepper_sync::set_transactions_failed(&mut self.wallet_transactions, vec![submission.txid]);
        let observed_tip = self.sync_state.last_known_chain_height();
        if let (Some(migration), Some(observed_tip)) = (self.migration.as_mut(), observed_tip) {
            migration
                .state
                .report_broadcast_failure(submission.id, observed_tip);
        }
        self.save_required = true;
    }

    pub(crate) fn orchard_confirmed_spendable(&self, account: zip32::AccountId) -> u64 {
        use pepper_sync::wallet::KeyIdInterface as _;

        let pending_spends = pepper_sync::pending_spends(&self.wallet_transactions);
        self.wallet_transactions
            .values()
            .filter(|transaction| transaction.status().is_confirmed())
            .flat_map(OrchardNote::transaction_outputs)
            .filter(|note| {
                note.spending_transaction().is_none()
                    && !pending_spends.contains_key(&note.output_id())
                    && note.key_id().account_id() == account
                    && note.note().version() == orchard::note::NoteVersion::V2
            })
            .map(|note| note.value())
            .sum()
    }

    fn migration_backend(
        &self,
        account: zip32::AccountId,
    ) -> Result<WalletMigration<'_, LightWallet, Snapshot<'_>>, WalletError> {
        let unified_key_store = self
            .unified_key_store
            .get(&account)
            .ok_or(KeyError::NoAccountKeys)?;
        Ok(WalletMigration::new(
            self,
            account,
            UnifiedFullViewingKey::try_from(unified_key_store)?,
            self.migration_snapshot(account),
        ))
    }

    fn orchard_spending_key(
        &self,
        account: zip32::AccountId,
    ) -> Result<orchard::keys::SpendingKey, WalletError> {
        let unified_key_store = self
            .unified_key_store
            .get(&account)
            .ok_or(KeyError::NoAccountKeys)?;
        let spending_key = UnifiedSpendingKey::try_from(unified_key_store)?;
        Ok(spending_key
            .orchard()
            .ok_or(KeyError::NoSpendCapability)?
            .clone())
    }

    fn store_migration(&mut self, account: zip32::AccountId, state: MigrationState) {
        self.migration = Some(Migration { account, state });
        self.save_required = true;
    }

    fn prove_migration_transactions(
        &mut self,
        account: zip32::AccountId,
        mut state: MigrationState,
        targets: &[ProveTarget],
        scanned_height: BlockHeight,
    ) -> Result<bool, EngineError> {
        let mut progressed = false;
        for target in targets {
            let outcome = match target.kind() {
                MigrationTxKind::Transfer { .. } => {
                    let chain_type = self.chain_type;
                    engine::prove_transfer(
                        &chain_type,
                        &mut self.migration_prover(account)?,
                        &mut state,
                        target.id(),
                        scanned_height,
                        &mut system_rng(),
                    )?
                }
                MigrationTxKind::Preparation { .. } => {
                    let Some(anchor_height) = self.preparation_anchor(&state, target.id())? else {
                        continue;
                    };
                    engine::prove_preparation(
                        &mut self.migration_prover(account)?,
                        &mut state,
                        target.id(),
                        anchor_height,
                    )?
                }
            };
            match outcome {
                ProveOutcome::Proved(proven) => {
                    let mut snapshot = self.migration_snapshot(account);
                    snapshot.store_proved_transaction(&mut state, proven)?;
                    progressed = true;
                }
                ProveOutcome::MarkedUnsatisfiable { .. } => progressed = true,
                ProveOutcome::NotYetProvable => {}
            }
            self.store_migration(account, state.clone());
        }
        Ok(progressed)
    }

    fn migration_prover(
        &mut self,
        account: zip32::AccountId,
    ) -> Result<WalletMigrationProver<'_, LightWallet, impl rand::CryptoRng + use<>>, WalletError>
    {
        let unified_key_store = self
            .unified_key_store
            .get(&account)
            .ok_or(KeyError::NoAccountKeys)?;
        let viewing_key = UnifiedFullViewingKey::try_from(unified_key_store)?
            .orchard()
            .cloned()
            .ok_or(KeyError::NoViewCapability)?;
        Ok(WalletMigrationProver::new(
            self,
            system_rng(),
            account,
            viewing_key,
        ))
    }

    fn preparation_anchor(
        &self,
        state: &MigrationState,
        id: MigrationTransferId,
    ) -> Result<Option<BlockHeight>, WalletError> {
        let Some((_, anchor_height)) =
            self.get_target_and_anchor_heights(self.wallet_settings.min_confirmations)?
        else {
            return Ok(None);
        };
        let spends = state
            .transactions()
            .iter()
            .filter(|transaction| transaction.id() == id)
            .flat_map(|transaction| transaction.spend_nullifiers());
        let anchored = spends.into_iter().all(|nullifier| {
            self.wallet_transactions.values().any(|transaction| {
                transaction
                    .status()
                    .is_confirmed_before_or_at(&anchor_height)
                    && OrchardNote::transaction_outputs(transaction)
                        .iter()
                        .any(|note| {
                            note.nullifier()
                                .is_some_and(|held| held.to_bytes() == *nullifier)
                        })
            })
        });
        Ok(anchored.then_some(anchor_height))
    }

    fn extract_migration_transaction(
        &mut self,
        state: &MigrationState,
        id: MigrationTransferId,
    ) -> Result<Submission, EngineError> {
        let not_proved = || EngineError::NotProved(id.into());
        let transaction = state
            .transactions()
            .iter()
            .find(|transaction| {
                transaction.id() == id && transaction.state() == MigrationTxState::Proved
            })
            .ok_or_else(not_proved)?;
        let pczt = pczt::Pczt::parse(transaction.pczt().ok_or_else(not_proved)?)
            .map_err(EngineError::Parse)?;
        let finalized = spend_finalizer::SpendFinalizer::new(pczt)
            .finalize_spends()
            .map_err(EngineError::Finalize)?;
        let extracted = tx_extractor::TransactionExtractor::new(finalized)
            .extract(system_rng())
            .map_err(EngineError::Extract)?;
        let mut raw_tx = Vec::new();
        extracted
            .write(&mut raw_tx)
            .map_err(WalletError::TransactionWrite)?;
        let txid =
            self.record_migration_transaction(&raw_tx, transaction.scheduled_height() + 1)?;
        Ok(Submission {
            id,
            txid,
            raw_tx,
            expiry_height: transaction.expiry_height(),
        })
    }

    fn abandon(&mut self, migration: &Migration) {
        let unsent: Vec<TxId> = migration
            .state
            .transactions()
            .iter()
            .filter_map(|transaction| transaction.txid())
            .filter(|txid| {
                self.wallet_transactions.get(txid).is_some_and(|recorded| {
                    matches!(recorded.status(), ConfirmationStatus::Calculated(_))
                })
            })
            .collect();
        pepper_sync::set_transactions_failed(&mut self.wallet_transactions, unsent);
        let locked: Vec<_> = self.output_locks.iter().map(|(output, _)| output).collect();
        for transaction in migration.state.transactions() {
            if let Some(owner) = transaction.lock_owner() {
                for output in &locked {
                    self.output_locks
                        .release(output, LockOwner::new(*owner.as_bytes()));
                }
            }
        }
    }
}
