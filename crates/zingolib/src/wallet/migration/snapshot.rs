use std::collections::BTreeMap;

use pepper_sync::wallet::{
    KeyIdInterface as _, NoteInterface as _, OrchardNote, OutputInterface as _,
};
use shardtree::store::ShardStore as _;
use zcash_client_backend::data_api::WalletRead as _;
use zcash_pool_migration::engine::{
    MigrationState, MigrationTransaction, MigrationTransferId, MigrationTxState, PoolMigrationRead,
    PoolMigrationWrite, ProvedTransaction,
};
use zcash_pool_migration::pools::crossing::OrchardToIronwood;
use zcash_pool_migration::satisfiability::{
    InputObservation, ReorgSettleDepth, StepSatisfiability, UnsatisfiableCause,
    classify_input_observations,
};
use zcash_primitives::transaction::TxId;
use zcash_protocol::consensus::BlockHeight;

use crate::wallet::LightWallet;
use crate::wallet::error::WalletError;
use crate::wallet::spend_evidence;

const ANCHOR_PROBE_LIMIT: usize = 1024;

pub(super) struct Snapshot<'a> {
    wallet: &'a LightWallet,
    account: zip32::AccountId,
    written: Option<MigrationState>,
}

impl LightWallet {
    pub(super) fn migration_snapshot(&self, account: zip32::AccountId) -> Snapshot<'_> {
        Snapshot {
            wallet: self,
            account,
            written: None,
        }
    }
}

impl Snapshot<'_> {
    pub(super) fn into_written(self) -> Option<MigrationState> {
        self.written
    }

    fn state(&self) -> Option<&MigrationState> {
        self.written.as_ref().or_else(|| {
            self.wallet
                .migration
                .as_ref()
                .filter(|migration| migration.account == self.account)
                .map(|migration| &migration.state)
        })
    }

    fn observe_input(&self, nullifier: &[u8; 32], as_of: BlockHeight) -> InputObservation {
        let note = self
            .wallet
            .wallet_transactions
            .values()
            .flat_map(OrchardNote::transaction_outputs)
            .find(|note| {
                note.key_id().account_id() == self.account
                    && note
                        .nullifier()
                        .is_some_and(|held| held.to_bytes() == *nullifier)
            });
        let Some(note) = note else {
            return InputObservation::Unknown;
        };
        let spent = note
            .spending_transaction()
            .and_then(|txid| self.wallet.wallet_transactions.get(&txid))
            .is_some_and(|transaction| transaction.status().is_confirmed_before_or_at(&as_of));
        if spent {
            InputObservation::SeenSpent
        } else {
            InputObservation::Unspent
        }
    }

    fn orchard_root_at(&self, height: BlockHeight) -> Result<Option<[u8; 32]>, WalletError> {
        Ok(self
            .wallet
            .shard_trees
            .orchard
            .root_at_checkpoint_id(&height)?
            .map(|root| root.to_bytes()))
    }

    fn anchor_displaced(
        &self,
        transaction: &MigrationTransaction,
        as_of: BlockHeight,
        settle: ReorgSettleDepth,
    ) -> Result<bool, WalletError> {
        let MigrationTxState::Broadcast { .. } = transaction.state() else {
            return Ok(false);
        };
        let (Some(boundary), Some(pczt)) = (transaction.anchor_boundary(), transaction.pczt())
        else {
            return Ok(false);
        };
        if boundary > as_of || as_of - boundary < settle.blocks() {
            return Ok(false);
        }
        let pczt = pczt::Pczt::parse(pczt)
            .map_err(|error| WalletError::MigrationStateCorrupt(error.to_string()))?;
        let Some(installed) = *pczt.orchard().anchor() else {
            return Ok(false);
        };
        match self.orchard_root_at(boundary)? {
            None => return Ok(false),
            Some(root) if root == installed => return Ok(false),
            Some(_) => {}
        }
        let probes = self.distinct_checkpoints(as_of);
        if probes.len() > ANCHOR_PROBE_LIMIT {
            return Ok(false);
        }
        for height in probes {
            match self.orchard_root_at(height)? {
                None => return Ok(false),
                Some(root) if root == installed => return Ok(false),
                Some(_) => {}
            }
        }
        Ok(true)
    }

    fn distinct_checkpoints(&self, as_of: BlockHeight) -> Vec<BlockHeight> {
        let mut by_position = BTreeMap::new();
        let store = self.wallet.shard_trees.orchard.store();
        let Ok(()) = store.for_each_checkpoint(usize::MAX, |height, checkpoint| {
            if *height <= as_of {
                by_position.entry(checkpoint.position()).or_insert(*height);
            }
            Ok(())
        });
        by_position.into_values().collect()
    }
}

impl PoolMigrationRead for Snapshot<'_> {
    type Error = WalletError;
    type Crossing = OrchardToIronwood;

    fn get_migration(&self) -> Result<Option<MigrationState>, Self::Error> {
        Ok(self.state().filter(|state| !state.is_terminal()).cloned())
    }

    fn check_step_satisfiability(
        &self,
        transaction: &MigrationTransaction,
        settle: ReorgSettleDepth,
    ) -> Result<StepSatisfiability, Self::Error> {
        let as_of =
            spend_evidence::ceiling(&self.wallet.sync_state).ok_or(WalletError::NoSyncData)?;
        let mined = matches!(transaction.state(), MigrationTxState::Mined { .. });
        if transaction.spend_nullifiers().is_empty() && !mined {
            return Err(WalletError::MigrationStateCorrupt(format!(
                "migration transaction {} records no spend",
                u32::from(transaction.id())
            )));
        }
        let expiry = transaction.expiry_height();
        let expired = !mined && expiry != BlockHeight::from_u32(0) && expiry <= as_of;
        let observations: Vec<_> = transaction
            .spend_nullifiers()
            .iter()
            .map(|nullifier| (*nullifier, self.observe_input(nullifier, as_of)))
            .collect();
        let judged = classify_input_observations(as_of, expired, &observations);
        match judged {
            StepSatisfiability::Unsatisfiable { .. } => Ok(judged),
            StepSatisfiability::Satisfiable { .. }
            | StepSatisfiability::NotYetSatisfiable { .. } => {
                if self.anchor_displaced(transaction, as_of, settle)? {
                    Ok(StepSatisfiability::Unsatisfiable {
                        cause: UnsatisfiableCause::AnchorInvalidated,
                        as_of_height: as_of,
                    })
                } else {
                    Ok(judged)
                }
            }
        }
    }

    fn mined_height(&self, txid: TxId) -> Result<Option<BlockHeight>, Self::Error> {
        let Some(as_of) = spend_evidence::ceiling(&self.wallet.sync_state) else {
            return Ok(None);
        };
        Ok(self
            .wallet
            .get_tx_height(txid)?
            .filter(|mined| *mined <= as_of))
    }
}

impl PoolMigrationWrite for Snapshot<'_> {
    fn replace_migration(&mut self, state: &MigrationState) -> Result<(), Self::Error> {
        self.written = Some(state.clone());
        Ok(())
    }

    fn update_transaction(
        &mut self,
        id: MigrationTransferId,
        new_state: MigrationTxState,
    ) -> Result<(), Self::Error> {
        let state = self.state().ok_or_else(|| {
            WalletError::MigrationStateCorrupt("no migration holds the transaction".to_string())
        })?;
        let transactions = state
            .transactions()
            .iter()
            .map(|transaction| {
                if transaction.id() == id {
                    with_state(transaction, new_state)
                } else {
                    Ok(transaction.clone())
                }
            })
            .collect::<Result<_, _>>()?;
        self.written = Some(MigrationState::from_parts(
            state.status(),
            state.denominations().clone(),
            state.preparation().clone(),
            transactions,
            state.anchor_bucket_interval(),
            state.replan_threshold(),
        ));
        Ok(())
    }

    fn store_proved_transaction(
        &mut self,
        state: &mut MigrationState,
        proven: ProvedTransaction,
    ) -> Result<(), Self::Error> {
        proven.apply(state);
        self.replace_migration(state)
    }
}

fn with_state(
    transaction: &MigrationTransaction,
    state: MigrationTxState,
) -> Result<MigrationTransaction, WalletError> {
    MigrationTransaction::from_parts(
        transaction.id(),
        transaction.kind(),
        transaction.built().cloned(),
        transaction.depends_on().clone(),
        transaction.scheduled_height(),
        transaction.expiry_height(),
        transaction.anchor_boundary(),
        state,
        transaction.lock_owner(),
        transaction.unsatisfiable(),
        transaction.spend_nullifiers().clone(),
        transaction.broadcast_failure_at(),
        transaction.orchard_change(),
    )
    .map_err(|error| WalletError::MigrationStateCorrupt(error.to_string()))
}
