//! On-launch reconciliation (ZIP 318: the primary catch-up mechanism).
//!
//! [`reconcile`] is a pure function of the persisted [`MigrationState`] and a
//! read-only [`ChainView`], so a client can call it on every launch and as
//! often as it needs to. It classifies every part and returns the recommended
//! actions. Applying them (and obtaining user consent where required) is the
//! caller's job.

use pepper_sync::wallet::OutputId;
use zcash_primitives::transaction::TxId;
use zcash_protocol::consensus::BlockHeight;

use super::parts::{PartId, PartRecord, PartState};
use super::schedule::BucketGrid;
use super::{MigrationPhase, MigrationState};

/// About two hours, in reference blocks (75 seconds each; the chain's block
/// spacing converts it, so it stays two hours from NU7): the slip a
/// best-effort background scheduler is allowed before reconciliation
/// surfaces a part as overdue (ZIP 318 treats such slips as normal
/// operation).
const SLIP_TOLERANCE_REFERENCE_BLOCKS: u32 = 96;

/// Read-only chain facts, implemented by the wallet and by test mocks.
/// Everything reconciliation knows about the chain flows through here.
pub trait ChainView {
    /// The highest block height the wallet knows of.
    fn chain_tip(&self) -> Option<BlockHeight>;

    /// The chain's ZIP 318 anchor grid under `params`' bucket modulus: the
    /// windows this view's heights fall in.
    fn bucket_grid(&self, params: &super::params::MigrationParams) -> BucketGrid;

    /// The Spend-Evidence Ceiling: the height through which the wallet's
    /// evidence of spends and transaction inclusion is complete, with every
    /// block at or below it scanned with its nullifiers mapped. This is
    /// the only lawful input to judgments that condemn (a transaction
    /// expired-unmined, a part dead): the chain tip runs ahead of
    /// scanning, and condemning against it invites false invalidation
    /// (issue #2493, finding 8). Forward planning may use
    /// [`Self::chain_tip`].
    fn spend_evidence_ceiling(&self) -> Option<BlockHeight>;

    /// The confirmed or pending spend of the given note, if the wallet has
    /// observed one: the spending txid and its confirmation height.
    fn note_spend(&self, output_id: OutputId) -> Option<(TxId, Option<BlockHeight>)>;

    /// The height a transaction confirmed at, if it did.
    fn transaction_confirmed_height(&self, txid: &TxId) -> Option<BlockHeight>;

    /// The highest block that can mine a transaction the wallet holds, from
    /// its expiry and from the end of the consensus branch it commits to.
    fn transaction_last_mineable_height(&self, txid: &TxId) -> Option<BlockHeight>;

    /// Whether a transaction is recorded as failed (rejected or expired).
    fn transaction_failed(&self, txid: &TxId) -> bool;

    /// The account's confirmed unspent pre-Ironwood Orchard balance, the
    /// input to the ZIP 318 invalidation predicate and the residual check.
    fn orchard_confirmed_spendable(&self, account: zip32::AccountId) -> u64;
}

/// How reconciliation classified one part.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartClass {
    /// Nothing to do: waiting for its window, or its window is open.
    OnTrack,
    /// Its window passed recently (within the slip tolerance). Normal
    /// operation, never surfaced as an error.
    SlippedWithinTolerance,
    /// Its window passed beyond the slip tolerance without a transmission.
    Overdue,
    /// Signed, its window passed, and its transaction is still valid:
    /// transmitting it now would mine a permanent lateness fingerprint
    /// (the cleartext expiry and the stale anchor single the part out
    /// within its denomination cohort), so it waits out its expiry and
    /// rebuilds fresh, on-chain indistinguishable from an on-schedule
    /// part. Not part of the catch-up batch. Surfaced so status can say
    /// why nothing was sent and when the rebuild comes.
    AwaitingExpiry {
        /// The expiry height being waited out.
        expiry: BlockHeight,
    },
    /// Its transaction reached its expiry, or the end of its consensus
    /// branch, unmined.
    Expired,
    /// Its bound note was spent outside the migration.
    Invalidated,
    /// Mined and confirmed.
    Confirmed,
}

/// What the caller should do next. Actions marked "safe unattended" are
/// applied by `LightClient::reconcile_migration` without user interaction.
/// The others need consent or a user-facing disclosure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecommendedAction {
    /// A note-splitting round is still confirming. Keep waiting.
    AwaitSplitConfirmation,
    /// A note-splitting transaction failed or expired. The failure released
    /// its notes, so the retry is a replan: drive
    /// [`crate::lightclient::LightClient::continue_note_splitting`] once the
    /// round's remaining transactions resolve.
    RetrySplit {
        /// The failed transaction.
        txid: TxId,
    },
    /// Note splitting needs driving: it has not started, or the pending
    /// round fully confirmed.
    /// [`crate::lightclient::LightClient::continue_note_splitting`] replans
    /// from the wallet's notes and either executes the next round or, once
    /// every note is part-ready, binds the parts and schedules them.
    /// Whether the confirmed round was the last one is only decidable by
    /// that replan, which pure reconciliation cannot perform.
    ContinueNoteSplitting,
    /// The part's own transaction mined but the record lagged (for example a
    /// crash between submit and record). Safe unattended.
    PromoteConfirmed {
        /// The part to promote.
        part: PartId,
        /// The confirmation height.
        height: BlockHeight,
    },
    /// The part expired unmined: rebuild with the same denomination against
    /// a fresh boundary. Safe unattended, no fresh consent (denomination and
    /// total are unchanged).
    Rebuild {
        /// The part to rebuild.
        part: PartId,
    },
    /// The part's bound note was spent outside the migration. Safe
    /// unattended (marking only, the replan below needs consent).
    MarkInvalidated {
        /// The part to mark.
        part: PartId,
    },
    /// Invalidated value remains in the Orchard pool: re-quantize the
    /// remainder into a new plan. Requires fresh consent.
    ReplanRemainder,
    /// Overdue parts should be offered for immediate, sequenced sending.
    /// Requires the user-facing disclosure that sending at application-open
    /// time correlates the transmissions with the user's activity.
    PromptCatchUp {
        /// The overdue parts.
        parts: Vec<PartId>,
        /// Always true: the disclosure is a ZIP 318 MUST.
        disclosure_required: bool,
    },
    /// Every part confirmed and the leftover Orchard balance is below the
    /// economic threshold. Safe unattended. The client surfaces the residual
    /// disclosure.
    MarkComplete {
        /// The unmigrated leftover, in zatoshis.
        residual: u64,
    },
}

/// One part's classification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartAssessment {
    /// The part.
    pub id: PartId,
    /// Its classification.
    pub class: PartClass,
}

/// The outcome of a reconciliation pass.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ReconcileReport {
    /// Per-part classifications (empty before parts are bound).
    pub assessments: Vec<PartAssessment>,
    /// What to do about them, deduplicated.
    pub actions: Vec<RecommendedAction>,
}

/// Classifies every part of `state` against the chain view and recommends
/// actions. Pure: reads nothing but its arguments and writes nothing.
pub fn reconcile(state: &MigrationState, chain: &impl ChainView) -> ReconcileReport {
    let mut report = ReconcileReport::default();

    match &state.phase {
        MigrationPhase::Planned => {
            report
                .actions
                .push(RecommendedAction::ContinueNoteSplitting);
            return report;
        }
        MigrationPhase::NoteSplitting { pending_txids, .. } => {
            let mut all_confirmed = true;
            for txid in pending_txids {
                if chain.transaction_failed(txid) {
                    report
                        .actions
                        .push(RecommendedAction::RetrySplit { txid: *txid });
                    all_confirmed = false;
                } else if chain.transaction_confirmed_height(txid).is_none() {
                    all_confirmed = false;
                }
            }
            if all_confirmed {
                report
                    .actions
                    .push(RecommendedAction::ContinueNoteSplitting);
            } else if report.actions.is_empty() {
                report
                    .actions
                    .push(RecommendedAction::AwaitSplitConfirmation);
            }
            return report;
        }
        MigrationPhase::Complete { .. } => return report,
        MigrationPhase::PartsScheduled => (),
    }

    let chain_tip = chain.chain_tip();
    let mut overdue = Vec::new();
    let mut any_invalidated = false;
    // Completion is judged on the persisted states only: promotions
    // recommended by this very pass complete on the next one, after they
    // have been applied and saved.
    let all_terminal = state.parts.iter().all(|part| {
        matches!(
            part.state,
            PartState::Confirmed { .. } | PartState::Invalidated
        )
    });

    for part in &state.parts {
        let class = classify(part, state, chain, chain_tip, &mut report);
        match class {
            PartClass::Overdue => overdue.push(part.id),
            PartClass::Invalidated => any_invalidated = true,
            _ => (),
        }
        report
            .assessments
            .push(PartAssessment { id: part.id, class });
    }

    if !overdue.is_empty() {
        report.actions.push(RecommendedAction::PromptCatchUp {
            parts: overdue,
            disclosure_required: true,
        });
    }
    let spendable = chain.orchard_confirmed_spendable(state.account);
    if any_invalidated && spendable > state.params.sweep_min {
        // The ZIP 318 invalidation predicate: a worthwhile
        // confirmed-spendable Orchard balance remains while a scheduled
        // part is invalid. At or below the Sweep Minimum a replan would
        // leave everything it planned as residual, so no replan is offered.
        report.actions.push(RecommendedAction::ReplanRemainder);
    }
    // The completion rule: when every part is terminal, the migration
    // concludes unless a worthwhile remainder exists. Complete means
    // "nothing left for this migration to do", not "everything migrated".
    // An insistently spent-away migration completes with zero confirmed
    // parts, reported faithfully by the status surface.
    if all_terminal && !state.parts.is_empty() {
        if spendable <= state.params.sweep_min {
            report.actions.push(RecommendedAction::MarkComplete {
                residual: spendable,
            });
        } else if !any_invalidated {
            // Fee rounding left an economic amount behind: quantize it into
            // a final transfer (fresh consent, it is a new plan). The
            // invalidated case pushed ReplanRemainder above.
            report.actions.push(RecommendedAction::ReplanRemainder);
        }
    }

    report
}

/// The parts a user-triggered
/// [`crate::lightclient::LightClient::execute_due_parts`] would transmit this
/// instant, computed read-only from a reconcile `report` and the schedule.
///
/// This is the current window's parts whose random target the chain has
/// reached, plus the overdue parts catch-up folds into the current window,
/// only the [`PartState::Assigned`] ones, since a [`PartState::Signed`]
/// overdue part keeps its stale anchor and is rebuilt rather than folded.
/// Parts reconciliation would instead confirm, invalidate or rebuild are
/// excluded: a natively-current part is admitted only while it is still
/// classified [`PartClass::OnTrack`].
///
/// Mirrors `execute_due_parts` (which folds via the same reconcile pass) so a
/// "batch due now" shown to the user can never name a part a send would not
/// build. `report` must come from [`reconcile`] over the same `parts`.
pub fn due_now_parts(
    parts: &[PartRecord],
    report: &ReconcileReport,
    now_height: BlockHeight,
    grid: &BucketGrid,
) -> Vec<PartId> {
    let current_bucket = grid.index_of(now_height);
    let overdue: std::collections::HashSet<PartId> = report
        .actions
        .iter()
        .find_map(|action| match action {
            RecommendedAction::PromptCatchUp { parts, .. } => Some(parts.iter().copied().collect()),
            _ => None,
        })
        .unwrap_or_default();
    let on_track: std::collections::HashSet<PartId> = report
        .assessments
        .iter()
        .filter(|assessment| assessment.class == PartClass::OnTrack)
        .map(|assessment| assessment.id)
        .collect();

    parts
        .iter()
        .filter(|part| {
            if overdue.contains(&part.id) {
                // Catch-up folds only Assigned overdue parts into the current
                // window (target reset, due at once); a Signed one is left for
                // a rebuild against a fresh boundary and is not sent this batch.
                part.state == PartState::Assigned
            } else {
                // A natively-current part goes out as soon as its window is
                // open. Gating on OnTrack drops the parts reconciliation will
                // confirm, invalidate or expire instead of sending. They
                // would otherwise leak through the state/bucket check while
                // still Assigned or Signed.
                on_track.contains(&part.id)
                    && super::schedule::part_in_current_bucket(part, current_bucket)
            }
        })
        .map(|part| part.id)
        .collect()
}

fn classify(
    part: &super::parts::PartRecord,
    state: &MigrationState,
    chain: &impl ChainView,
    chain_tip: Option<BlockHeight>,
    report: &mut ReconcileReport,
) -> PartClass {
    match part.state {
        PartState::Confirmed { .. } => return PartClass::Confirmed,
        PartState::Invalidated => return PartClass::Invalidated,
        PartState::Expired => {
            report
                .actions
                .push(RecommendedAction::Rebuild { part: part.id });
            return PartClass::Expired;
        }
        PartState::Bound | PartState::Assigned | PartState::Signed | PartState::Broadcast => (),
    }

    // The bound note's spend is the ground truth: our own txid means the
    // part mined (even if a crash lost the Broadcast record), any other
    // txid means an external spend invalidated it.
    if let Some(bound) = part.note
        && let Some((spending_txid, height)) = chain.note_spend(bound.output_id)
    {
        if part.txid == Some(spending_txid) {
            if let Some(height) = height {
                report.actions.push(RecommendedAction::PromoteConfirmed {
                    part: part.id,
                    height,
                });
                return PartClass::Confirmed;
            }
            // Our transaction is in flight, nothing to do.
            return PartClass::OnTrack;
        }
        report
            .actions
            .push(RecommendedAction::MarkInvalidated { part: part.id });
        return PartClass::Invalidated;
    }

    let Some(tip) = chain_tip else {
        return PartClass::OnTrack;
    };

    // Expiry: a signed-or-broadcast transaction is condemned as dead only
    // on complete evidence. The Spend-Evidence Ceiling must reach the last
    // height that can mine it, so every block the transaction could have
    // mined in has been scanned with its nullifiers mapped. Judging against the chain tip
    // here condemned parts whose exonerating spend sat in the unscanned
    // gap (issue #2493, finding 8).
    if matches!(part.state, PartState::Signed | PartState::Broadcast)
        && part
            .txid
            .and_then(|txid| chain.transaction_last_mineable_height(&txid))
            .or(part.expiry_height)
            .is_some_and(|last_mineable_height| {
                chain
                    .spend_evidence_ceiling()
                    .is_some_and(|evidence| evidence >= last_mineable_height)
            })
    {
        report
            .actions
            .push(RecommendedAction::Rebuild { part: part.id });
        return PartClass::Expired;
    }

    // Window position for parts that still await transmission.
    if matches!(part.state, PartState::Assigned | PartState::Signed)
        && let Some(bucket) = part.bucket_index
    {
        let grid = chain.bucket_grid(&state.params);
        let window_end = grid.boundary_of(bucket + 1);
        if tip >= window_end {
            let slipped_within_tolerance =
                !grid
                    .spacing()
                    .exceeds(window_end, tip, SLIP_TOLERANCE_REFERENCE_BLOCKS);
            return if slipped_within_tolerance {
                PartClass::SlippedWithinTolerance
            } else if part.state == PartState::Signed {
                // An overdue signed part is not catch-up material: its
                // still-valid transaction waits out its expiry rather than
                // minting a lateness fingerprint (see
                // [`PartClass::AwaitingExpiry`]).
                match part.expiry_height {
                    Some(expiry) => PartClass::AwaitingExpiry { expiry },
                    None => PartClass::Overdue,
                }
            } else {
                PartClass::Overdue
            };
        }
    }

    PartClass::OnTrack
}

impl ChainView for crate::wallet::LightWallet {
    fn chain_tip(&self) -> Option<BlockHeight> {
        self.sync_state.last_known_chain_height()
    }

    fn bucket_grid(&self, params: &super::params::MigrationParams) -> BucketGrid {
        params.grid(self.chain_type)
    }

    fn spend_evidence_ceiling(&self) -> Option<BlockHeight> {
        crate::wallet::spend_evidence::ceiling(&self.sync_state)
    }

    fn note_spend(&self, output_id: OutputId) -> Option<(TxId, Option<BlockHeight>)> {
        use pepper_sync::wallet::OutputInterface as _;

        let note = self
            .wallet_transactions
            .get(&output_id.txid())
            .and_then(|transaction| {
                pepper_sync::wallet::OrchardNote::transaction_outputs(transaction)
                    .iter()
                    .find(|note| note.output_id() == output_id)
            })?;
        let spending_txid = match note.spending_transaction() {
            Some(spending_txid) => spending_txid,
            None => *pepper_sync::pending_spends(&self.wallet_transactions).get(&output_id)?,
        };
        Some((
            spending_txid,
            self.transaction_confirmed_height(&spending_txid),
        ))
    }

    fn transaction_confirmed_height(&self, txid: &TxId) -> Option<BlockHeight> {
        self.wallet_transactions
            .get(txid)
            .and_then(|transaction| transaction.status().get_confirmed_height())
    }

    fn transaction_last_mineable_height(&self, txid: &TxId) -> Option<BlockHeight> {
        self.wallet_transactions.get(txid).and_then(|transaction| {
            pepper_sync::last_mineable_height(&self.chain_type, transaction.transaction())
        })
    }

    fn transaction_failed(&self, txid: &TxId) -> bool {
        // An absent record is *unknown*, not failed: after a restore from
        // backup an in-flight split transaction has no wallet record yet may
        // still confirm. Reporting it failed would retry the split and race
        // the original.
        self.wallet_transactions
            .get(txid)
            .is_some_and(|transaction| transaction.status().is_failed())
    }

    fn orchard_confirmed_spendable(&self, account: zip32::AccountId) -> u64 {
        use pepper_sync::wallet::{KeyIdInterface as _, NoteInterface as _, OutputInterface as _};

        let pending_spends = pepper_sync::pending_spends(&self.wallet_transactions);
        self.wallet_transactions
            .values()
            .filter(|transaction| transaction.status().is_confirmed())
            .flat_map(|transaction| {
                pepper_sync::wallet::OrchardNote::transaction_outputs(transaction)
            })
            .filter(|note| {
                note.spending_transaction().is_none()
                    && !pending_spends.contains_key(&note.output_id())
                    && note.key_id().account_id() == account
                    && note.note().version() == orchard::note::NoteVersion::V2
            })
            .map(pepper_sync::wallet::OutputInterface::value)
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::super::parts::{BoundNote, PartRecord};
    use super::super::{ConsentBinding, MigrationParams, SigningStrategy};
    use super::*;
    use crate::config::ChainType;
    use std::collections::HashMap;

    struct MockChainView {
        tip: Option<BlockHeight>,
        spend_evidence: Option<BlockHeight>,
        note_spends: HashMap<OutputId, (TxId, Option<BlockHeight>)>,
        confirmed: HashMap<TxId, BlockHeight>,
        last_mineable: HashMap<TxId, BlockHeight>,
        failed: Vec<TxId>,
        orchard_spendable: u64,
    }

    impl Default for MockChainView {
        fn default() -> Self {
            MockChainView {
                tip: Some(BlockHeight::from_u32(10_000)),
                // Evidence keeps pace with the tip unless a test says
                // otherwise.
                spend_evidence: Some(BlockHeight::from_u32(10_000)),
                note_spends: HashMap::new(),
                confirmed: HashMap::new(),
                last_mineable: HashMap::new(),
                failed: Vec::new(),
                orchard_spendable: 0,
            }
        }
    }

    impl ChainView for MockChainView {
        fn chain_tip(&self) -> Option<BlockHeight> {
            self.tip
        }
        /// Mainnet's grid, uniform at every height these tests reach.
        fn bucket_grid(&self, params: &MigrationParams) -> BucketGrid {
            params.grid(ChainType::Mainnet)
        }
        fn spend_evidence_ceiling(&self) -> Option<BlockHeight> {
            self.spend_evidence
        }
        fn note_spend(&self, output_id: OutputId) -> Option<(TxId, Option<BlockHeight>)> {
            self.note_spends.get(&output_id).copied()
        }
        fn transaction_confirmed_height(&self, txid: &TxId) -> Option<BlockHeight> {
            self.confirmed.get(txid).copied()
        }
        fn transaction_last_mineable_height(&self, txid: &TxId) -> Option<BlockHeight> {
            self.last_mineable.get(txid).copied()
        }
        fn transaction_failed(&self, txid: &TxId) -> bool {
            self.failed.contains(txid)
        }
        fn orchard_confirmed_spendable(&self, _account: zip32::AccountId) -> u64 {
            self.orchard_spendable
        }
    }

    fn params() -> MigrationParams {
        MigrationParams::provisional(ChainType::Mainnet)
    }

    fn output_id(seed: u8) -> OutputId {
        OutputId::new(TxId::from_bytes([seed; 32]), u32::from(seed))
    }

    fn scheduled_state(parts: Vec<PartRecord>) -> MigrationState {
        let params = params();
        MigrationState {
            consent: ConsentBinding {
                params_hash: params.params_hash(),
                plan_hash: [0; 32],
                consented_at: 0,
            },
            params,
            strategy: SigningStrategy::LazyAtBoundary,
            mode: crate::wallet::migration::MigrationMode::Scheduled,
            account: zip32::AccountId::ZERO,
            phase: MigrationPhase::PartsScheduled,
            parts,
        }
    }

    fn assigned_part(id: u32, bucket: u64) -> PartRecord {
        let mut part = PartRecord::new(
            PartId(id),
            100_000_000,
            BoundNote {
                output_id: output_id(id as u8),
                nullifier: [id as u8; 32],
                commitment: [id as u8; 32],
            },
        );
        part.assign(bucket).unwrap();
        part
    }

    /// Bucket arithmetic for the provisional M = 144 and tip 10_000: the tip
    /// sits in bucket 69.
    const M: u32 = 144;
    const TIP_BUCKET: u64 = 10_000 / M as u64;

    /// Issue #2493, finding 8: a migration whose every part is terminal
    /// and whose replannable balance is zero must reach a terminal
    /// recommendation. An `Invalidated` part with nothing left to replan
    /// currently satisfies neither `MarkComplete` (not every part is
    /// `Confirmed`) nor `ReplanRemainder` (no spendable balance), so
    /// reconcile recommends nothing forever and the stuck state blocks
    /// both the immediate migration and the immediate migration until the user finds
    /// `cancel`.
    #[test]
    fn terminal_parts_with_nothing_replannable_reach_complete() {
        let mut confirmed = assigned_part(0, TIP_BUCKET - 2);
        confirmed
            .mark_confirmed(BlockHeight::from_u32(9_000))
            .unwrap();
        let mut invalidated = assigned_part(1, TIP_BUCKET - 2);
        invalidated.mark_invalidated().unwrap();
        let state = scheduled_state(vec![confirmed, invalidated]);

        // The default view's confirmed-spendable Orchard balance is zero:
        // nothing remains to replan.
        let report = reconcile(&state, &MockChainView::default());

        assert!(
            report
                .actions
                .iter()
                .any(|action| matches!(action, RecommendedAction::MarkComplete { .. })),
            "every part is terminal and nothing is replannable, yet the \
             migration cannot conclude: {:?}",
            report.actions,
        );
    }

    #[test]
    fn future_and_open_windows_are_on_track() {
        let state = scheduled_state(vec![
            assigned_part(0, TIP_BUCKET),     // window open
            assigned_part(1, TIP_BUCKET + 3), // future
        ]);
        let report = reconcile(&state, &MockChainView::default());
        assert!(
            report
                .assessments
                .iter()
                .all(|a| a.class == PartClass::OnTrack)
        );
        assert!(report.actions.is_empty());
    }

    #[test]
    fn recent_slips_are_silent_and_older_ones_prompt_catch_up() {
        // Bucket TIP_BUCKET - 1's window closed at the tip's own boundary,
        // so a tip just past that boundary is within the slip tolerance.
        let state = scheduled_state(vec![assigned_part(0, TIP_BUCKET - 1)]);
        let mut chain = MockChainView {
            tip: Some(BlockHeight::from_u32(
                (TIP_BUCKET as u32) * M + SLIP_TOLERANCE_REFERENCE_BLOCKS,
            )),
            ..Default::default()
        };
        let report = reconcile(&state, &chain);
        assert_eq!(
            report.assessments[0].class,
            PartClass::SlippedWithinTolerance
        );
        assert!(report.actions.is_empty(), "slips are not surfaced");

        chain.tip = Some(BlockHeight::from_u32(
            (TIP_BUCKET as u32) * M + SLIP_TOLERANCE_REFERENCE_BLOCKS + 1,
        ));
        let report = reconcile(&state, &chain);
        assert_eq!(report.assessments[0].class, PartClass::Overdue);
        assert_eq!(
            report.actions,
            vec![RecommendedAction::PromptCatchUp {
                parts: vec![PartId(0)],
                disclosure_required: true,
            }]
        );
    }

    #[test]
    fn due_now_reports_the_current_window_regardless_of_the_target() {
        // Tip 10_000 sits in bucket TIP_BUCKET; its window is
        // [TIP_BUCKET*144, (TIP_BUCKET+1)*144) = [9936, 10080).
        let mut part = assigned_part(0, TIP_BUCKET);
        part.target_height = Some(BlockHeight::from_u32(10_040)); // advisory only
        let state = scheduled_state(vec![part]);

        // The tip is below the random target, yet the window is open: the part
        // is due, because the target no longer gates sendability.
        let chain = MockChainView::default();
        let report = reconcile(&state, &chain);
        assert_eq!(
            due_now_parts(
                &state.parts,
                &report,
                chain.chain_tip().unwrap(),
                &chain.bucket_grid(&state.params),
            ),
            vec![PartId(0)],
            "a current-window part is due even with its target ahead",
        );

        // And it stays due later in the window, past the target.
        let chain = MockChainView {
            tip: Some(BlockHeight::from_u32(10_060)),
            ..Default::default()
        };
        let report = reconcile(&state, &chain);
        assert_eq!(
            due_now_parts(
                &state.parts,
                &report,
                BlockHeight::from_u32(10_060),
                &chain.bucket_grid(&state.params),
            ),
            vec![PartId(0)],
        );
    }

    #[test]
    fn due_now_folds_assigned_overdue_parts_but_not_signed_ones() {
        // Bucket TIP_BUCKET - 2 closed well beyond the slip tolerance. The
        // Assigned part is Overdue and folds into the batch; the Signed one is
        // classified AwaitingExpiry (it waits out its expiry and rebuilds
        // rather than transmitting late), so it is outside the catch-up batch
        // and never folds.
        let assigned = assigned_part(0, TIP_BUCKET - 2);
        let mut signed = assigned_part(1, TIP_BUCKET - 2);
        signed
            .mark_signed(
                TxId::from_bytes([9; 32]),
                BlockHeight::from_u32(20_000),
                None,
            )
            .unwrap();
        let state = scheduled_state(vec![assigned, signed]);

        let chain = MockChainView::default();
        let report = reconcile(&state, &chain);
        assert!(
            report.actions.contains(&RecommendedAction::PromptCatchUp {
                parts: vec![PartId(0)],
                disclosure_required: true,
            }),
            "only the Assigned overdue part is surfaced for catch-up",
        );
        assert!(
            matches!(
                report
                    .assessments
                    .iter()
                    .find(|assessment| assessment.id == PartId(1))
                    .map(|assessment| assessment.class),
                Some(PartClass::AwaitingExpiry { .. })
            ),
            "the signed overdue part awaits its expiry instead of catching up",
        );
        assert_eq!(
            due_now_parts(
                &state.parts,
                &report,
                chain.chain_tip().unwrap(),
                &chain.bucket_grid(&state.params),
            ),
            vec![PartId(0)],
            "only the Assigned overdue part is sendable this instant",
        );
    }

    #[test]
    fn due_now_excludes_future_windows() {
        let part = assigned_part(0, TIP_BUCKET + 3);
        let state = scheduled_state(vec![part]);
        let chain = MockChainView::default();
        let report = reconcile(&state, &chain);
        assert!(
            due_now_parts(
                &state.parts,
                &report,
                chain.chain_tip().unwrap(),
                &chain.bucket_grid(&state.params),
            )
            .is_empty(),
            "a part whose window has not opened is a future window, not a due batch",
        );
    }

    #[test]
    fn due_now_omits_a_current_part_reconciliation_will_invalidate() {
        // A current-window Assigned part whose bound note was spent outside the
        // migration: reconcile classifies it Invalidated, so a tap would not
        // send it and `due_now` must not advertise it. With no random target
        // it clears the bucket predicate, so only the OnTrack class gate drops
        // it, the property that gate exists for.
        let mut part = assigned_part(0, TIP_BUCKET);
        part.target_height = None;
        let state = scheduled_state(vec![part]);
        let mut chain = MockChainView::default();
        chain.note_spends.insert(
            output_id(0),
            (
                TxId::from_bytes([250; 32]),
                Some(BlockHeight::from_u32(9_990)),
            ),
        );
        let report = reconcile(&state, &chain);
        assert_eq!(report.assessments[0].class, PartClass::Invalidated);
        assert!(
            due_now_parts(
                &state.parts,
                &report,
                chain.chain_tip().unwrap(),
                &chain.bucket_grid(&state.params),
            )
            .is_empty(),
            "an externally-spent part is not sendable and must not be advertised",
        );
    }

    #[test]
    fn expired_transactions_are_rebuilt() {
        let mut part = assigned_part(0, TIP_BUCKET - 2);
        part.mark_signed(
            TxId::from_bytes([9; 32]),
            BlockHeight::from_u32(9_000),
            None,
        )
        .unwrap();
        part.mark_broadcast().unwrap();
        let state = scheduled_state(vec![part]);
        let report = reconcile(&state, &MockChainView::default());
        assert_eq!(report.assessments[0].class, PartClass::Expired);
        assert!(
            report
                .actions
                .contains(&RecommendedAction::Rebuild { part: PartId(0) })
        );
    }

    #[test]
    fn a_part_is_rebuilt_once_no_block_can_mine_its_transaction() {
        const LAST_MINEABLE: u32 = 9_500;
        let txid = TxId::from_bytes([9; 32]);
        let mut part = assigned_part(0, TIP_BUCKET);
        part.mark_signed(txid, BlockHeight::from_u32(20_000), None)
            .unwrap();
        let state = scheduled_state(vec![part]);

        for (evidence, class) in [
            (LAST_MINEABLE - 1, PartClass::OnTrack),
            (LAST_MINEABLE, PartClass::Expired),
        ] {
            let chain = MockChainView {
                spend_evidence: Some(BlockHeight::from_u32(evidence)),
                last_mineable: HashMap::from([(txid, BlockHeight::from_u32(LAST_MINEABLE))]),
                ..Default::default()
            };
            assert_eq!(reconcile(&state, &chain).assessments[0].class, class);
        }
    }

    #[test]
    fn external_spend_invalidates_and_replans() {
        let state = scheduled_state(vec![assigned_part(0, TIP_BUCKET + 1)]);
        let mut chain = MockChainView::default();
        chain.note_spends.insert(
            output_id(0),
            (
                TxId::from_bytes([250; 32]),
                Some(BlockHeight::from_u32(9_990)),
            ),
        );
        chain.orchard_spendable = 50_000_000; // change from the external spend
        let report = reconcile(&state, &chain);
        assert_eq!(report.assessments[0].class, PartClass::Invalidated);
        assert!(
            report
                .actions
                .contains(&RecommendedAction::MarkInvalidated { part: PartId(0) })
        );
        assert!(report.actions.contains(&RecommendedAction::ReplanRemainder));
    }

    #[test]
    fn crash_between_broadcast_and_record_promotes_via_nullifier() {
        // The part is persisted as Signed (the crash lost the Broadcast
        // record), but its own transaction spent the bound note on-chain.
        let own_txid = TxId::from_bytes([9; 32]);
        let mut part = assigned_part(0, TIP_BUCKET - 1);
        part.mark_signed(own_txid, BlockHeight::from_u32(20_000), None)
            .unwrap();
        let state = scheduled_state(vec![part]);
        let mut chain = MockChainView::default();
        chain
            .note_spends
            .insert(output_id(0), (own_txid, Some(BlockHeight::from_u32(9_995))));
        let report = reconcile(&state, &chain);
        assert_eq!(report.assessments[0].class, PartClass::Confirmed);
        assert_eq!(
            report.actions,
            vec![RecommendedAction::PromoteConfirmed {
                part: PartId(0),
                height: BlockHeight::from_u32(9_995),
            }]
        );
    }

    #[test]
    fn all_confirmed_with_dust_residual_completes() {
        let mut part = assigned_part(0, TIP_BUCKET - 2);
        part.mark_signed(
            TxId::from_bytes([9; 32]),
            BlockHeight::from_u32(20_000),
            None,
        )
        .unwrap();
        part.mark_broadcast().unwrap();
        part.mark_confirmed(BlockHeight::from_u32(9_999)).unwrap();
        let state = scheduled_state(vec![part]);
        let mut chain = MockChainView {
            orchard_spendable: 5_000, // below the sweep minimum
            ..Default::default()
        };
        let report = reconcile(&state, &chain);
        assert_eq!(
            report.actions,
            vec![RecommendedAction::MarkComplete { residual: 5_000 }]
        );

        // An economic leftover instead asks for a final transfer.
        chain.orchard_spendable = 5_000_000;
        let report = reconcile(&state, &chain);
        assert_eq!(report.actions, vec![RecommendedAction::ReplanRemainder]);
    }

    #[test]
    fn split_rounds_gate_on_confirmation() {
        let split_txid = TxId::from_bytes([1; 32]);
        let mut state = scheduled_state(Vec::new());
        state.phase = MigrationPhase::NoteSplitting {
            round: 0,
            pending_txids: vec![split_txid],
        };
        let mut chain = MockChainView::default();

        let report = reconcile(&state, &chain);
        assert_eq!(
            report.actions,
            vec![RecommendedAction::AwaitSplitConfirmation]
        );

        chain.failed.push(split_txid);
        let report = reconcile(&state, &chain);
        assert_eq!(
            report.actions,
            vec![RecommendedAction::RetrySplit { txid: split_txid }]
        );

        chain.failed.clear();
        chain
            .confirmed
            .insert(split_txid, BlockHeight::from_u32(9_000));
        let report = reconcile(&state, &chain);
        assert_eq!(
            report.actions,
            vec![RecommendedAction::ContinueNoteSplitting],
            "a fully confirmed round hands back to the splitting driver, \
             which alone can tell a finished split from one needing more rounds"
        );
    }

    #[test]
    fn reinstall_offers_a_fresh_migration() {
        // No persisted migration state at all: reconcile is never reached.
        // The wallet's remaining Orchard balance produces a fresh plan. This
        // test pins the adjacent behavior: a Planned state only recommends
        // continuing note splitting.
        let mut state = scheduled_state(Vec::new());
        state.phase = MigrationPhase::Planned;
        let report = reconcile(&state, &MockChainView::default());
        assert_eq!(
            report.actions,
            vec![RecommendedAction::ContinueNoteSplitting]
        );
    }

    /// After a restore from backup the wallet's transaction map no longer
    /// contains an in-flight split transaction, but the persisted migration
    /// state still names it in `pending_txids`. An unknown txid is not
    /// *recorded as failed* (the `ChainView::transaction_failed` contract),
    /// so reconciliation must keep waiting rather than retry the split and
    /// race its own in-flight transaction. This exercises the real
    /// `LightWallet` implementation, not `MockChainView`.
    #[test]
    fn unknown_txid_after_restore_is_not_classified_failed() {
        use crate::testutils::synthetic_wallet::SyntheticWalletBuilder;

        let wallet = SyntheticWalletBuilder::new(
            crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
        )
        .build();

        let in_flight_txid = TxId::from_bytes([42; 32]);
        assert!(!wallet.wallet_transactions.contains_key(&in_flight_txid));

        // Contract-level assertion: an unknown transaction is not failed.
        assert!(
            !wallet.transaction_failed(&in_flight_txid),
            "an unknown txid must not be reported as failed",
        );

        // Behavior-level assertion: reconciliation awaits confirmation
        // instead of recommending a retry that races the in-flight split.
        let mut state = scheduled_state(Vec::new());
        state.phase = MigrationPhase::NoteSplitting {
            round: 0,
            pending_txids: vec![in_flight_txid],
        };
        let report = reconcile(&state, &wallet);
        assert_eq!(
            report.actions,
            vec![RecommendedAction::AwaitSplitConfirmation],
        );
    }
}
