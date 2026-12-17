use orchard::bundle::BundleVersion;
use zcash_pool_migration::preparation::PREP_TX_ACTIONS;
use zcash_primitives::transaction::TxId;
use zcash_primitives::transaction::fees::FeeRule as _;
use zcash_primitives::transaction::fees::zip317::FeeRule;
use zcash_protocol::consensus::BlockHeight;
use zcash_protocol::value::Zatoshis;

use crate::config::ChainType;
use crate::wallet::error::WalletError;

pub(crate) const MARGINAL_FEE: u64 = 5_000;

pub(crate) const SWEEP_MIN: u64 = 2 * MARGINAL_FEE;

const MAX_INPUTS: usize = PREP_TX_ACTIONS - 1;

fn bundle_actions(version: orchard::bundle::BundleVersion, n_in: usize, n_out: usize) -> usize {
    orchard::builder::BundleType::DEFAULT
        .num_actions(version.default_flags(), n_in, n_out)
        .expect("the default bundle type permits both spends and outputs")
}

fn zip317_fee(
    chain_type: &ChainType,
    target_height: BlockHeight,
    orchard_actions: usize,
    ironwood_actions: usize,
) -> u64 {
    use zcash_primitives::transaction::fees::transparent;

    FeeRule::standard()
        .fee_required(
            chain_type,
            target_height,
            std::iter::empty::<transparent::InputSize>(),
            std::iter::empty::<usize>(),
            0,
            0,
            orchard_actions,
            ironwood_actions,
        )
        .expect("a shielded action count cannot overflow the fee")
        .into_u64()
}

fn v2_values(notes: Vec<&pepper_sync::wallet::OrchardNote>) -> Vec<u64> {
    use pepper_sync::wallet::{NoteInterface as _, OutputInterface as _};

    notes
        .into_iter()
        .filter(|note| note.note().version() == orchard::note::NoteVersion::V2)
        .map(|note| note.value())
        .collect()
}

fn immediate_migration_fee(chain_type: &ChainType, target_height: BlockHeight, n_in: usize) -> u64 {
    zip317_fee(
        chain_type,
        target_height,
        bundle_actions(BundleVersion::orchard_v3(), n_in, 0),
        bundle_actions(BundleVersion::ironwood_v3(), 0, 1),
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImmediateMigrationTx {
    pub inputs: Vec<u64>,
    pub output: u64,
}

impl ImmediateMigrationTx {
    pub fn fee(&self) -> u64 {
        self.inputs.iter().sum::<u64>() - self.output
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ImmediateMigrationPlan {
    pub transactions: Vec<ImmediateMigrationTx>,
    pub migrated: u64,
    pub fee: u64,
    pub residual: u64,
}

impl ImmediateMigrationPlan {
    pub fn is_empty(&self) -> bool {
        self.transactions.is_empty()
    }
}

pub(crate) fn plan_immediate_migration(
    chain_type: &ChainType,
    target_height: BlockHeight,
    note_values: &[u64],
) -> ImmediateMigrationPlan {
    let mut plan = ImmediateMigrationPlan::default();

    let (spendable, dust): (Vec<u64>, Vec<u64>) =
        note_values.iter().partition(|&&value| value > SWEEP_MIN);
    plan.residual = dust.iter().sum();

    for chunk in spendable.chunks(MAX_INPUTS) {
        let total: u64 = chunk.iter().sum();
        let fee = immediate_migration_fee(chain_type, target_height, chunk.len());
        match total.checked_sub(fee) {
            Some(output) if output > SWEEP_MIN => {
                plan.migrated += output;
                plan.fee += fee;
                plan.transactions.push(ImmediateMigrationTx {
                    inputs: chunk.to_vec(),
                    output,
                });
            }
            // A chunk that cannot fund both its fee and an output worth
            // spending is left whole as residual: an Ironwood note at or below
            // the Sweep Minimum is one the residual policy itself refuses. Only
            // reachable when a chunk holds at most three near-`SWEEP_MIN`
            // notes, which the entry filter cannot rule out for small
            // chunks.
            _ => plan.residual += total,
        }
    }

    plan
}

impl crate::wallet::LightWallet {
    #[allow(clippy::result_large_err)]
    pub(crate) fn plan_immediate_migration(
        &self,
        account: zip32::AccountId,
    ) -> Result<ImmediateMigrationPlan, WalletError> {
        Ok(plan_immediate_migration(
            &self.chain_type,
            self.next_block_height(),
            &self.migration_note_values(account)?,
        ))
    }

    #[allow(clippy::result_large_err)]
    pub(crate) fn build_immediate_migration_transaction(
        &mut self,
        account: zip32::AccountId,
        planned: &ImmediateMigrationTx,
    ) -> Result<TxId, WalletError> {
        self.build_migration_transaction(account, &planned.inputs, planned.output)
    }

    #[allow(clippy::result_large_err)]
    pub(crate) fn migration_note_values(
        &self,
        account: zip32::AccountId,
    ) -> Result<Vec<u64>, crate::wallet::error::WalletError> {
        let (_, anchor_height) = self
            .get_migration_heights()?
            .ok_or(crate::wallet::error::WalletError::NoSyncData)?;
        let spendable = v2_values(self.spendable_notes(anchor_height, account)?);
        let potentially_spendable =
            v2_values(self.potentially_spendable_notes(anchor_height, account)?);
        // The two sets differ only in the spend-confirmation filter, so
        // an empty first with a non-empty second means spend detection
        // is incomplete below the recorded tip for every note.
        if spendable.is_empty() && !potentially_spendable.is_empty() {
            return Err(crate::wallet::error::WalletError::SyncIncomplete);
        }
        Ok(spendable)
    }

    pub(crate) fn get_migration_heights(
        &self,
    ) -> Result<
        Option<(
            zcash_protocol::consensus::BlockHeight,
            zcash_protocol::consensus::BlockHeight,
        )>,
        crate::wallet::error::WalletError,
    > {
        use zcash_client_backend::data_api::WalletRead as _;
        Ok(self
            .get_target_and_anchor_heights(self.wallet_settings.min_confirmations)
            .expect("infallible")
            .map(|(target, anchor)| (target.into(), anchor)))
    }

    #[allow(clippy::result_large_err)]
    fn build_migration_transaction(
        &mut self,
        account: zip32::AccountId,
        input_values: &[u64],
        output_value: u64,
    ) -> Result<zcash_primitives::transaction::TxId, crate::wallet::error::WalletError> {
        use pepper_sync::wallet::{NoteInterface as _, OutputInterface as _};
        use zcash_primitives::transaction::builder::{BuildConfig, Builder, BundlePadding};
        use zcash_protocol::memo::MemoBytes;

        use crate::wallet::error::WalletError;

        let (target_height, anchor_height) = self
            .get_migration_heights()?
            .ok_or(WalletError::NoSyncData)?;

        // Pick one spendable V2 note per planned input value (distinct notes
        // for repeated values), copying out what the builder needs so the
        // wallet borrow ends before witnessing.
        let (notes, positions): (Vec<orchard::Note>, Vec<incrementalmerkletree::Position>) = {
            let mut candidates: Vec<&pepper_sync::wallet::OrchardNote> = self
                .spendable_notes::<pepper_sync::wallet::OrchardNote>(anchor_height, account)?
                .into_iter()
                .filter(|note| note.note().version() == orchard::note::NoteVersion::V2)
                .collect();

            let mut notes = Vec::with_capacity(input_values.len());
            let mut positions = Vec::with_capacity(input_values.len());
            for &value in input_values {
                let index = candidates
                    .iter()
                    .position(|note| note.value() == value)
                    .ok_or(WalletError::MigrationNoteNotFound(value))?;
                let selected = candidates.swap_remove(index);
                notes.push(*selected.note());
                positions.push(selected.position().expect("spendable notes have positions"));
            }
            (notes, positions)
        };

        // Anchor and witnesses from the wallet's Orchard shard tree.
        let orchard_anchor: orchard::Anchor = self
            .shard_trees
            .orchard
            .root_at_checkpoint_id(&anchor_height)?
            .ok_or(WalletError::CheckpointNotFound {
                shielded_protocol: zcash_protocol::ShieldedPool::Orchard,
                height: anchor_height,
            })?
            .into();
        let merkle_paths = positions
            .into_iter()
            .map(|position| {
                self.shard_trees
                    .orchard
                    .witness_at_checkpoint_id_caching(position, &anchor_height)?
                    .ok_or(WalletError::CheckpointNotFound {
                        shielded_protocol: zcash_protocol::ShieldedPool::Orchard,
                        height: anchor_height,
                    })
                    .map(orchard::tree::MerklePath::from)
            })
            .collect::<Result<Vec<_>, _>>()?;

        // Keys: everything is wallet-internal.
        let usk: zcash_keys::keys::UnifiedSpendingKey = self
            .unified_key_store
            .get(&account)
            .ok_or(crate::wallet::error::KeyError::NoAccountKeys)?
            .try_into()?;
        let no_spend_capability = || crate::wallet::error::KeyError::NoSpendCapability;
        let orchard_sk = usk.orchard().ok_or_else(no_spend_capability)?;
        let sapling_extsk = usk.sapling().ok_or_else(no_spend_capability)?;
        let orchard_fvk = orchard::keys::FullViewingKey::from(orchard_sk);
        let recipient = orchard_fvk.address_at(0u32, zip32::Scope::Internal);
        let internal_ovk = orchard_fvk.to_ovk(zip32::Scope::Internal);

        // The plan fixes the exact fee (inputs − outputs), which is always at
        // least the ZIP-317 conventional fee and may exceed it where residue
        // was folded in. A non-standard fixed fee rule pins the builder to it.
        let input_sum: u64 = input_values.iter().sum();
        let fee_rule = zcash_primitives::transaction::fees::fixed::FeeRule::non_standard(
            Zatoshis::from_u64(input_sum.checked_sub(output_value).ok_or(
                WalletError::MigrationDeviation(format!(
                    "planned output {output_value} exceeds planned inputs {input_sum}"
                )),
            )?)?,
        );

        let build_config = BuildConfig::Standard {
            sapling_anchor: None,
            orchard_anchor: Some(orchard_anchor),
            // The Ironwood bundle holds outputs only, never spends, so its
            // anchor is the empty tree. `None` would leave no bundle to put
            // the output in.
            ironwood_anchor: Some(orchard::Anchor::empty_tree()),
            orchard_padding: BundlePadding::DEFAULT,
            ironwood_padding: BundlePadding::DEFAULT,
        };
        let mut builder =
            Builder::new(self.chain_type, target_height, build_config).with_expiry_height(
                crate::wallet::expiry::tx_expiry_height(&self.chain_type, target_height),
            );
        for (note, merkle_path) in notes.into_iter().zip(merkle_paths) {
            builder
                .add_orchard_spend::<std::convert::Infallible>(
                    orchard_fvk.clone(),
                    note,
                    merkle_path,
                )
                .map_err(|e| WalletError::MigrationBuild(format!("{e}")))?;
        }
        // Below NU6.3 the builder has no Ironwood bundle to put this
        // in, and says so with `Error::IronwoodBuilderNotAvailable`.
        // The output is never silently dropped.
        builder
            .add_ironwood_output::<std::convert::Infallible>(
                Some(internal_ovk.clone()),
                recipient,
                Zatoshis::from_u64(output_value)?,
                MemoBytes::empty(),
            )
            .map_err(|e| WalletError::MigrationBuild(format!("{e}")))?;

        let sapling_prover = crate::wallet::utils::LazySaplingProver::default();
        let build_result = builder
            .build(
                &zcash_transparent::builder::TransparentSigningSet::new(),
                &zcash_transparent::builder::NoPqKeys,
                std::slice::from_ref(sapling_extsk),
                &[orchard_sk.into()],
                crate::utils::system_rng(),
                &sapling_prover,
                &sapling_prover,
                &fee_rule,
            )
            .map_err(|e| WalletError::MigrationBuild(format!("{e:?}")))?;

        let mut raw_tx = Vec::new();
        build_result
            .transaction()
            .write(&mut raw_tx)
            .map_err(WalletError::TransactionWrite)?;
        self.record_migration_transaction(&raw_tx, target_height)
    }

    #[allow(clippy::result_large_err)]
    pub(in crate::wallet::migration) fn record_migration_transaction(
        &mut self,
        raw_tx: &[u8],
        target_height: zcash_protocol::consensus::BlockHeight,
    ) -> Result<zcash_primitives::transaction::TxId, crate::wallet::error::WalletError> {
        use crate::wallet::error::WalletError;

        let transaction = zcash_primitives::transaction::Transaction::read(
            raw_tx,
            zcash_protocol::consensus::BranchId::for_height(&self.chain_type, target_height),
        )
        .map_err(WalletError::TransactionRead)?;
        let txid = transaction.txid();

        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock after unix epoch")
            .as_secs() as u32;
        let chain_type = self.chain_type;
        let ufvks = pepper_sync::wallet::traits::SyncWallet::get_unified_full_viewing_keys(self)?;
        match pepper_sync::scan_pending_transaction(
            &chain_type,
            &ufvks,
            self,
            transaction,
            zl_common::status::ConfirmationStatus::Calculated(target_height),
            timestamp,
        ) {
            Ok(()) => (),
            Err(pepper_sync::error::SyncError::ScanError(e)) => return Err(e.into()),
            Err(pepper_sync::error::SyncError::WalletError(e)) => return Err(e),
            Err(_) => {
                panic!("`scan_pending_transaction` should only return scan or wallet errors")
            }
        }
        self.save_required = true;

        Ok(txid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SINGLE_INPUT_FEE: u64 = 4 * MARGINAL_FEE;

    const REVISION_1_HEIGHT: BlockHeight = BlockHeight::from_u32(1);

    #[test]
    fn immediate_migration_fee_is_era_independent() {
        for n_in in [1usize, 2, 3, 5, MAX_INPUTS] {
            assert_eq!(
                bundle_actions(BundleVersion::orchard_v2(), n_in, 0),
                bundle_actions(BundleVersion::orchard_v3(), n_in, 0),
                "a spend-only Orchard bundle changed action count across the NU6.3 boundary"
            );
        }
    }

    #[test]
    fn single_input_immediate_tx_pays_for_two_padded_bundles() {
        assert_eq!(
            immediate_migration_fee(&ChainType::Mainnet, REVISION_1_HEIGHT, 1),
            SINGLE_INPUT_FEE
        );
        assert_eq!(
            immediate_migration_fee(&ChainType::Mainnet, REVISION_1_HEIGHT, 2),
            SINGLE_INPUT_FEE
        );
        // Beyond the bundle minimum each extra spend costs one marginal fee.
        assert_eq!(
            immediate_migration_fee(&ChainType::Mainnet, REVISION_1_HEIGHT, 3),
            SINGLE_INPUT_FEE + MARGINAL_FEE
        );
    }

    #[test]
    fn plan_conserves_value() {
        let cases: [&[u64]; 5] = [
            &[],
            &[100_000],
            &[100_000, 200_000, 300_000],
            // A mix of dust and spendable.
            &[1, 5_000, 10_000, 100_000, 1_000_000],
            // All dust.
            &[1, 2, 3],
        ];
        for note_values in cases {
            let plan =
                plan_immediate_migration(&ChainType::Mainnet, REVISION_1_HEIGHT, note_values);
            let total: u64 = note_values.iter().sum();
            assert_eq!(
                plan.migrated + plan.fee + plan.residual,
                total,
                "plan lost value for {note_values:?}: {plan:?}"
            );
            for transaction in &plan.transactions {
                assert_eq!(
                    transaction.fee(),
                    immediate_migration_fee(
                        &ChainType::Mainnet,
                        REVISION_1_HEIGHT,
                        transaction.inputs.len()
                    )
                );
            }
        }
    }

    #[test]
    fn chunks_at_the_action_bound() {
        let max = MAX_INPUTS;
        for (note_count, expected_txs) in [
            (0, 0),
            (1, 1),
            (max, 1),
            (max + 1, 2),
            (max * 2, 2),
            (max * 2 + 1, 3),
        ] {
            let note_values = vec![1_000_000u64; note_count];
            let plan =
                plan_immediate_migration(&ChainType::Mainnet, REVISION_1_HEIGHT, &note_values);
            assert_eq!(
                plan.transactions.len(),
                expected_txs,
                "{note_count} notes should chunk into {expected_txs} transaction(s)"
            );
            assert!(
                plan.transactions.iter().all(|transaction| {
                    let actions = transaction.inputs.len() + 1;
                    actions <= PREP_TX_ACTIONS
                }),
                "a chunk's spends and single output together exceeded the total action budget"
            );
        }
    }

    #[test]
    fn all_dust_leaves_everything_residual() {
        let note_values = vec![SWEEP_MIN, SWEEP_MIN - 1, 1];
        let plan = plan_immediate_migration(&ChainType::Mainnet, REVISION_1_HEIGHT, &note_values);

        assert!(plan.is_empty());
        assert_eq!(plan.migrated, 0);
        assert_eq!(plan.fee, 0);
        assert_eq!(plan.residual, note_values.iter().sum::<u64>());
    }

    #[test]
    fn notes_at_or_below_sweep_min_are_never_migrated() {
        let dust = [1, SWEEP_MIN - 1, SWEEP_MIN];
        let mut note_values = dust.to_vec();
        note_values.extend([SWEEP_MIN + 1, 1_000_000]);

        let plan = plan_immediate_migration(&ChainType::Mainnet, REVISION_1_HEIGHT, &note_values);
        assert_eq!(plan.residual, dust.iter().sum::<u64>());
        for transaction in &plan.transactions {
            for &input in &transaction.inputs {
                assert!(
                    input > SWEEP_MIN,
                    "migration spends a {input}-zatoshi note, at or below sweep_min ({})",
                    SWEEP_MIN
                );
            }
        }
        // The note one zatoshi above the boundary is selected.
        assert!(
            plan.transactions
                .iter()
                .any(|tx| tx.inputs.contains(&(SWEEP_MIN + 1)))
        );
    }

    #[test]
    fn output_at_or_below_sweep_min_leaves_the_chunk_residual() {
        // One 25_000-zatoshi note: the fee is 20_000, so the output would be
        // 5_000, at most the sweep minimum.
        let plan = plan_immediate_migration(&ChainType::Mainnet, REVISION_1_HEIGHT, &[25_000]);
        assert!(plan.is_empty());
        assert_eq!(plan.residual, 25_000);
        assert_eq!(plan.fee, 0);

        // An output of exactly `sweep_min` still leaves its chunk as residual.
        let boundary =
            immediate_migration_fee(&ChainType::Mainnet, REVISION_1_HEIGHT, 1) + SWEEP_MIN;
        let plan = plan_immediate_migration(&ChainType::Mainnet, REVISION_1_HEIGHT, &[boundary]);
        assert!(plan.is_empty());
        assert_eq!(plan.residual, boundary);

        // One zatoshi above the boundary migrates.
        let plan =
            plan_immediate_migration(&ChainType::Mainnet, REVISION_1_HEIGHT, &[boundary + 1]);
        assert_eq!(plan.transactions.len(), 1);
        assert_eq!(plan.transactions[0].output, SWEEP_MIN + 1);
        assert_eq!(plan.residual, 0);
    }

    proptest::proptest! {
        #[test]
        fn immediate_migration_inputs_always_exceed_sweep_min(
            note_values in proptest::collection::vec(1u64..=10_000_000_000, 0..300)
        ) {            let plan = plan_immediate_migration(&ChainType::Mainnet, REVISION_1_HEIGHT, &note_values);
            for transaction in &plan.transactions {
                for &input in &transaction.inputs {
                    proptest::prop_assert!(input > SWEEP_MIN);
                }
            }
        }

        #[test]
        fn immediate_migration_outputs_always_exceed_sweep_min(
            note_values in proptest::collection::vec(1u64..=10_000_000_000, 0..300)
        ) {            let plan = plan_immediate_migration(&ChainType::Mainnet, REVISION_1_HEIGHT, &note_values);
            for transaction in &plan.transactions {
                proptest::prop_assert!(transaction.output > SWEEP_MIN);
            }
        }
    }

    #[test]
    fn replanning_covers_only_the_remaining_notes() {
        let all = vec![1_000_000u64, 2_000_000, 3_000_000, 4_000_000];
        let full = plan_immediate_migration(&ChainType::Mainnet, REVISION_1_HEIGHT, &all);

        // The first two notes were spent by an immediate migration that did transmit.
        let remaining = &all[2..];
        let replan = plan_immediate_migration(&ChainType::Mainnet, REVISION_1_HEIGHT, remaining);

        assert_eq!(replan.transactions.len(), 1);
        assert_eq!(replan.transactions[0].inputs, remaining.to_vec());
        assert!(replan.migrated < full.migrated);
        assert_eq!(
            replan.migrated + replan.fee + replan.residual,
            remaining.iter().sum::<u64>()
        );
    }
}
