use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use futures::future;
use tokio::sync::mpsc;

use incrementalmerkletree::Position;
use orchard::{
    Action,
    keys::Scope,
    note_encryption::{IronwoodDomain, OrchardDomain},
    primitives::redpallas::{Signature, SpendAuth},
};
use sapling_crypto::{
    bundle::{GrothProofBytes, OutputDescription},
    note_encryption::SaplingDomain,
};
use zcash_keys::{
    address::UnifiedAddress,
    keys::{OutgoingViewingKey, UnifiedFullViewingKey},
};
use zcash_note_encryption::{BatchDomain, Domain, ShieldedOutput};
use zcash_primitives::transaction::{Transaction, TxId};
use zcash_protocol::{
    ShieldedPool,
    consensus::{self, BlockHeight, NetworkConstants},
    memo::Memo,
    value::Zatoshis,
};

use zcash_transparent::bundle::{
    Authorization as TransparentAuthorization, Bundle as TransparentBundle,
};
use zip32::AccountId;
use zl_common::memo::ParsedMemo;
use zl_common::status::ConfirmationStatus;
use zl_common::wallet::parse_encoded_memos;

use crate::engine::{
    KeyIdOps, OutgoingNoteOps, ScanTargetOps, TransactionRecordOps, TransactionRecordParts,
    TransparentOutputOps, WalletNoteOps,
};
use zl_common::address_book::ReceiverIds;

use crate::{
    client::{self, FetchRequest},
    error::{ScanError, ServerError, answer_is_passing},
    keys::{self, KeyId},
    protocol::IndexerError,
    wallet::{
        IronwoodNote, NullifierMap, OnChainTransparentOutput, OrchardNote, OutgoingIronwoodNote,
        OutgoingNote, OutgoingNoteInterface, OutgoingOrchardNote, OutgoingSaplingNote, OutputId,
        SaplingNote, ScanTarget, ScanTargetOrigin, TransactionRecord, TransparentOutput,
        WalletBlock, WalletNote,
    },
};

use super::DecryptedNoteData;

trait ShieldedOutputExt<D: Domain>: ShieldedOutput<D> {
    fn out_ciphertext(&self) -> [u8; 80];

    fn value_commitment(&self) -> D::ValueCommitment;
}

impl<A> ShieldedOutputExt<OrchardDomain> for Action<A> {
    fn out_ciphertext(&self) -> [u8; 80] {
        self.encrypted_note().out_ciphertext
    }

    fn value_commitment(&self) -> <OrchardDomain as Domain>::ValueCommitment {
        self.cv_net().clone()
    }
}

impl<A> ShieldedOutputExt<IronwoodDomain> for Action<A> {
    fn out_ciphertext(&self) -> [u8; 80] {
        self.encrypted_note().out_ciphertext
    }

    fn value_commitment(&self) -> <IronwoodDomain as Domain>::ValueCommitment {
        self.cv_net().clone()
    }
}

impl<Proof> ShieldedOutputExt<SaplingDomain> for OutputDescription<Proof> {
    fn out_ciphertext(&self) -> [u8; 80] {
        *self.out_ciphertext()
    }

    fn value_commitment(&self) -> <SaplingDomain as Domain>::ValueCommitment {
        self.cv().clone()
    }
}

#[allow(clippy::too_many_arguments)]
/// The transactions scanned for a set of scan targets, and the external targets whose transaction the server did
/// not serve.
pub(crate) struct ScannedTransactions {
    pub(crate) transactions: HashMap<TxId, TransactionRecord>,
    pub(crate) dropped_targets: BTreeSet<ScanTarget>,
}

// the transactions requested to cover the scan targets, in block order: every transaction of each block of
// `wallet_blocks` that holds a scan target.
fn cover_txids(
    scan_targets: &BTreeSet<ScanTarget>,
    wallet_blocks: &BTreeMap<BlockHeight, WalletBlock>,
) -> Vec<TxId> {
    scan_targets
        .iter()
        .filter(|scan_target| scan_target.txid().is_some())
        .map(|scan_target| scan_target.block_height())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter_map(|block_height| wallet_blocks.get(&block_height))
        .flat_map(|block| block.txids().iter().copied())
        .collect()
}

/// - Requests from the server every transaction of each block of `wallet_blocks` that holds a scan target. Each
///   request is sent without waiting for the reply to the one before.
/// - Requests from the server a scan target that these blocks do not list.
/// - Requests from the server the block of a transaction the server reports at a height outside `wallet_blocks`.
/// - Inserts the inputs of each scanned transaction into `outpoint_map`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn scan_transactions(
    fetch_request_sender: mpsc::UnboundedSender<FetchRequest>,
    consensus_parameters: &impl consensus::Parameters,
    ufvks: &HashMap<AccountId, UnifiedFullViewingKey>,
    scan_targets: BTreeSet<ScanTarget>,
    decrypted_note_data: DecryptedNoteData,
    wallet_blocks: &BTreeMap<BlockHeight, WalletBlock>,
    outpoint_map: &mut BTreeMap<OutputId, ScanTarget>,
    transparent_receiver_ids: ReceiverIds,
) -> Result<ScannedTransactions, ScanError> {
    let mut transactions = HashMap::with_capacity(scan_targets.len());
    let mut dropped_targets = BTreeSet::new();

    let target_txids = scan_targets
        .iter()
        .filter_map(|scan_target| scan_target.txid())
        .collect::<HashSet<_>>();
    let mut target_replies = HashMap::with_capacity(target_txids.len());
    let cover_txids = cover_txids(&scan_targets, wallet_blocks);
    // every request is sent before the first reply is awaited, so the requests share their round trips.
    let cover_replies = future::join_all(
        cover_txids
            .iter()
            .map(|txid| client::get_raw_transaction(fetch_request_sender.clone(), *txid)),
    )
    .await;
    for (txid, reply) in cover_txids.into_iter().zip(cover_replies) {
        if target_txids.contains(&txid) {
            target_replies.insert(txid, reply);
            continue;
        }
        match reply {
            Ok(_) => {}
            // the wallet has no use for a cover transaction, so one the server does not serve is passed over.
            Err(ServerError::RequestFailed(IndexerError::Answered(status)))
                if !answer_is_passing(&status) => {}
            Err(e) => {
                return Err(e.into());
            }
        }
    }

    for scan_target in scan_targets {
        let Some(txid) = scan_target.txid() else {
            continue;
        };

        // a target the compact blocks do not list is requested on its own. this is a transparent-only transaction
        // at or below the transparent scan floor, where compact blocks are fetched without their transparent data.
        // the target was found by transparent address discovery, so the server already knows the transaction is
        // relevant to the wallet from the address it was asked about.
        let reply = match target_replies.remove(&txid) {
            Some(reply) => reply,
            None => client::get_raw_transaction(fetch_request_sender.clone(), txid).await,
        };
        let (transaction, block_height) = match reply.and_then(|raw_transaction| {
            client::parse_raw_transaction(consensus_parameters, &raw_transaction)
        }) {
            Ok(fetched) => fetched,
            // the server answered that it does not serve the transaction. a consumer's target may name a txid
            // that never existed, or one a re-org removed, and is dropped rather than failing every scan of its
            // range. a target the sync engine discovered came from the served data, so the same answer is an
            // inconsistency in that data and is reported with the recommendation to change server. a failed
            // connection or a passing answer is neither and is reported as the transient failure it is.
            Err(ServerError::RequestFailed(IndexerError::Answered(status)))
                if !answer_is_passing(&status) =>
            {
                match scan_target.origin() {
                    ScanTargetOrigin::External => {
                        tracing::warn!(
                            "scan target {txid} at block {} dropped: the server does not serve the transaction. {status}",
                            scan_target.block_height()
                        );
                        dropped_targets.insert(scan_target);
                        continue;
                    }
                    ScanTargetOrigin::Internal => {
                        return Err(ScanError::TransactionNotServed {
                            txid,
                            block_height: scan_target.block_height(),
                            status,
                        });
                    }
                }
            }
            Err(e) => {
                return Err(e.into());
            }
        };

        if transaction.txid() != txid {
            return Err(ScanError::IncorrectTxid {
                txid_requested: txid,
                txid_returned: transaction.txid(),
            });
        }

        let datetime = match wallet_blocks.get(&block_height).map(WalletBlock::time) {
            Some(datetime) => datetime,
            None => {
                client::get_compact_block(fetch_request_sender.clone(), block_height)
                    .await?
                    .time
            }
        };

        let confirmation_status = ConfirmationStatus::Confirmed(block_height);
        let wallet_transaction = scan_transaction(
            consensus_parameters,
            ufvks,
            txid,
            transaction,
            confirmation_status,
            Some(&decrypted_note_data),
            &mut NullifierMap::new(),
            outpoint_map,
            &transparent_receiver_ids,
            datetime,
        )?;
        transactions.insert(txid, wallet_transaction);
    }

    Ok(ScannedTransactions {
        transactions,
        dropped_targets,
    })
}

/// Scans `transaction` with the given `status` and returns [`crate::wallet::TransactionRecord`], decrypting all
/// incoming and outgoing notes with `ufvks` and adding any transparent outputs matching `transparent_addresses`.
///
/// `decrypted_note_data` will be `None` for pending transactions. For confirmed transactions, it must contain the
/// nullifiers and positions for each note to be decrypted. This will have been obtained during compact block scanning.
///
/// All inputs in `transaction` are inserted into the `nullifier_map` and `outpoint_map` to be used for spend detection.
/// For pending transactions, new maps are used instead of the wallet's maps as to keep confirmed spends isolated.
///
/// `txid` is used instead of `transaction.txid()` due to darkside testing bug.
#[allow(clippy::too_many_arguments)]
pub(crate) fn scan_transaction(
    consensus_parameters: &impl consensus::Parameters,
    ufvks: &HashMap<AccountId, UnifiedFullViewingKey>,
    txid: TxId,
    transaction: Transaction,
    status: ConfirmationStatus,
    decrypted_note_data: Option<&DecryptedNoteData>,
    nullifier_map: &mut NullifierMap,
    outpoint_map: &mut BTreeMap<OutputId, ScanTarget>,
    transparent_receiver_ids: &ReceiverIds,
    datetime: u32,
) -> Result<TransactionRecord, ScanError> {
    let block_height = status.get_height();
    let zip212_enforcement = zcash_primitives::transaction::components::sapling::zip212_enforcement(
        consensus_parameters,
        block_height,
    );
    let mut transparent_outputs: Vec<TransparentOutput> = Vec::new();
    let mut sapling_notes: Vec<SaplingNote> = Vec::new();
    let mut orchard_notes: Vec<OrchardNote> = Vec::new();
    let mut ironwood_notes: Vec<IronwoodNote> = Vec::new();
    let mut outgoing_sapling_notes: Vec<OutgoingSaplingNote> = Vec::new();
    let mut outgoing_orchard_notes: Vec<OutgoingOrchardNote> = Vec::new();
    let mut outgoing_ironwood_notes: Vec<OutgoingIronwoodNote> = Vec::new();
    let mut encoded_memos = Vec::new();

    let mut sapling_ivks = Vec::new();
    let mut sapling_ovks = Vec::new();
    let mut orchard_ivks = Vec::new();
    let mut orchard_ovks = Vec::new();
    let mut ironwood_ivks = Vec::new();
    for (account_id, ufvk) in ufvks {
        if let Some(dfvk) = ufvk.sapling() {
            for scope in [Scope::External, Scope::Internal] {
                let key_id = KeyId::from_parts(*account_id, scope);
                sapling_ivks.push((
                    key_id,
                    sapling_crypto::note_encryption::PreparedIncomingViewingKey::new(
                        &dfvk.to_ivk(scope),
                    ),
                ));
                add_unified_ovk(
                    &mut sapling_ovks,
                    &mut orchard_ovks,
                    key_id,
                    dfvk.to_ovk(scope).into(),
                );
            }
        }

        if let Some(fvk) = ufvk.orchard() {
            for scope in [Scope::External, Scope::Internal] {
                let key_id = KeyId::from_parts(*account_id, scope);
                orchard_ivks.push((
                    key_id,
                    orchard::keys::PreparedIncomingViewingKey::new(&fvk.to_ivk(scope)),
                ));
                // Ironwood outputs decrypt with the same orchard key material.
                ironwood_ivks.push((
                    key_id,
                    orchard::keys::PreparedIncomingViewingKey::new(&fvk.to_ivk(scope)),
                ));
                add_unified_ovk(
                    &mut sapling_ovks,
                    &mut orchard_ovks,
                    key_id,
                    fvk.to_ovk(scope).into(),
                );
            }
        }

        if let Some(tkeys) = ufvk.p2pkh() {
            add_unified_ovk(
                &mut sapling_ovks,
                &mut orchard_ovks,
                KeyId::from_parts(*account_id, Scope::External),
                OutgoingViewingKey::from(tkeys.external_ovk().as_bytes()),
            );
            add_unified_ovk(
                &mut sapling_ovks,
                &mut orchard_ovks,
                KeyId::from_parts(*account_id, Scope::Internal),
                OutgoingViewingKey::from(tkeys.internal_ovk().as_bytes()),
            );
        }
    }

    if let Some(bundle) = transaction.transparent_bundle() {
        scan_incoming_transparent_outputs(
            &mut transparent_outputs,
            txid,
            transparent_receiver_ids,
            bundle,
        );

        collect_outpoints(outpoint_map, txid, block_height, bundle);
    }

    if let Some(bundle) = transaction.sapling_bundle() {
        let sapling_outputs: Vec<(SaplingDomain, OutputDescription<GrothProofBytes>)> = bundle
            .shielded_outputs()
            .iter()
            .map(|output| (SaplingDomain::new(zip212_enforcement), output.clone()))
            .collect();

        scan_incoming_notes::<
            SaplingDomain,
            OutputDescription<GrothProofBytes>,
            sapling_crypto::Note,
            sapling_crypto::Nullifier,
            crate::wallet::Sapling,
        >(
            &mut sapling_notes,
            txid,
            sapling_ivks,
            &sapling_outputs,
            decrypted_note_data.map(|d| &d.sapling_nullifiers_and_positions),
        )?;

        scan_outgoing_notes(
            &mut outgoing_sapling_notes,
            txid,
            sapling_ovks,
            &sapling_outputs,
        )?;

        encoded_memos.append(&mut parse_encoded_memos(&sapling_notes));
    }

    // Ironwood outgoing notes recover with the same orchard outgoing keys.
    let ironwood_ovks = orchard_ovks.clone();

    if let Some(bundle) = transaction.orchard_bundle() {
        let orchard_actions: Vec<(OrchardDomain, Action<Signature<SpendAuth>>)> = bundle
            .actions()
            .iter()
            .map(|action| (OrchardDomain::for_action(action), action.clone()))
            .collect();

        scan_incoming_notes::<
            OrchardDomain,
            Action<Signature<SpendAuth>>,
            orchard::Note,
            orchard::note::Nullifier,
            crate::wallet::Orchard,
        >(
            &mut orchard_notes,
            txid,
            orchard_ivks,
            &orchard_actions,
            decrypted_note_data.map(|d| &d.orchard_nullifiers_and_positions),
        )?;

        scan_outgoing_notes(
            &mut outgoing_orchard_notes,
            txid,
            orchard_ovks,
            &orchard_actions,
        )?;

        encoded_memos.append(&mut parse_encoded_memos(&orchard_notes));
    }

    if let Some(bundle) = transaction.ironwood_bundle() {
        let ironwood_actions: Vec<(IronwoodDomain, Action<Signature<SpendAuth>>)> = bundle
            .actions()
            .iter()
            .map(|action| (IronwoodDomain::for_action(action), action.clone()))
            .collect();

        scan_incoming_notes::<
            IronwoodDomain,
            Action<Signature<SpendAuth>>,
            orchard::Note,
            orchard::note::Nullifier,
            crate::wallet::Ironwood,
        >(
            &mut ironwood_notes,
            txid,
            ironwood_ivks,
            &ironwood_actions,
            decrypted_note_data.map(|d| &d.ironwood_nullifiers_and_positions),
        )?;

        scan_outgoing_notes(
            &mut outgoing_ironwood_notes,
            txid,
            ironwood_ovks,
            &ironwood_actions,
        )?;

        encoded_memos.append(&mut parse_encoded_memos(&ironwood_notes));
    }

    // collect nullifiers for pending transactions
    // nullifiers for confirmed transactions are collected during compact block scanning
    if status.is_pending() {
        collect_nullifiers(nullifier_map, block_height, txid, &transaction);
    }

    for uas in encoded_memos
        .into_iter()
        .map(ParsedMemo::into_unified_addresses)
    {
        add_recipient_unified_address(
            consensus_parameters,
            uas.clone(),
            &mut outgoing_sapling_notes,
        )?;
        add_recipient_unified_address(
            consensus_parameters,
            uas.clone(),
            &mut outgoing_orchard_notes,
        )?;
        add_recipient_unified_address(consensus_parameters, uas, &mut outgoing_ironwood_notes)?;
    }

    Ok(TransactionRecord::from_parts(TransactionRecordParts {
        txid,
        status,
        transaction,
        datetime,
        transparent_outputs,
        sapling_notes,
        orchard_notes,
        ironwood_notes,
        outgoing_sapling_notes,
        outgoing_orchard_notes,
        outgoing_ironwood_notes,
    }))
}

fn add_unified_ovk(
    sapling_ovks: &mut Vec<(KeyId, sapling_crypto::keys::OutgoingViewingKey)>,
    orchard_ovks: &mut Vec<(KeyId, orchard::keys::OutgoingViewingKey)>,
    key_id: KeyId,
    ovk: OutgoingViewingKey,
) {
    sapling_ovks.push((key_id, ovk.into()));
    orchard_ovks.push((key_id, ovk.into()));
}

/// Stores every output of `bundle` that pays a receiver in `transparent_receiver_ids`.
/// Output index = ZIP 248 shared outpoint space (legacy outputs, then post-quantum outputs).
fn scan_incoming_transparent_outputs<A: TransparentAuthorization>(
    transparent_outputs: &mut Vec<TransparentOutput>,
    txid: TxId,
    transparent_receiver_ids: &ReceiverIds,
    bundle: &TransparentBundle<A, Zatoshis>,
) {
    let mut on_chain_outputs = Vec::new();
    for (legacy_index, output) in bundle.vout().iter().enumerate() {
        let output_index =
            u32::try_from(legacy_index).expect("a transaction holds fewer than 2^32 outputs");
        on_chain_outputs.push((
            output_index,
            OnChainTransparentOutput::Legacy(output.clone()),
        ));
    }
    for (post_quantum_index, output) in bundle.pq_outputs().iter().enumerate() {
        let output_index = bundle
            .pq_output_index(post_quantum_index)
            .expect("a transaction holds fewer than 2^32 outputs");
        on_chain_outputs.push((
            output_index,
            OnChainTransparentOutput::PostQuantum(output.clone()),
        ));
    }

    for (output_index, on_chain) in on_chain_outputs {
        let Some(receiver) = on_chain.receiver() else {
            continue;
        };
        let Some(key_id) = transparent_receiver_ids.get(&receiver) else {
            continue;
        };
        transparent_outputs.push(TransparentOutput::from_parts(
            OutputId::new(txid, output_index),
            key_id,
            on_chain,
        ));
    }
}

fn scan_incoming_notes<D, Op, N, Nf, P>(
    wallet_notes: &mut Vec<WalletNote<N, Nf, P>>,
    txid: TxId,
    ivks: Vec<(KeyId, D::IncomingViewingKey)>,
    outputs: &[(D, Op)],
    nullifiers_and_positions: Option<&HashMap<OutputId, (Nf, Position)>>,
) -> Result<(), ScanError>
where
    D: BatchDomain<Note = N>,
    D::Memo: AsRef<[u8]>,
    Op: ShieldedOutput<D>,
    Nf: Copy,
{
    let (key_ids, ivks): (Vec<_>, Vec<_>) = ivks.into_iter().unzip();

    for (output_index, output) in zcash_note_encryption::batch::try_note_decryption(&ivks, outputs)
        .into_iter()
        .enumerate()
    {
        if let Some(((note, _, memo_bytes), key_index)) = output {
            let output_id = OutputId::new(
                txid,
                output_index
                    .try_into()
                    .expect("output indexes should be valid u32"),
            );
            let (nullifier, position) = nullifiers_and_positions.map_or(Ok((None, None)), |m| {
                m.get(&output_id)
                    .map(|(nf, pos)| (Some(*nf), Some(*pos)))
                    .ok_or(ScanError::DecryptedNoteDataNotFound(output_id))
            })?;
            wallet_notes.push(WalletNote::from_parts(
                output_id,
                key_ids[key_index],
                note,
                nullifier,
                position,
                Memo::from_bytes(memo_bytes.as_ref())?,
            ));
        }
    }

    Ok(())
}

fn scan_outgoing_notes<D, Op, N, P>(
    outgoing_notes: &mut Vec<OutgoingNote<N, P>>,
    txid: TxId,
    ovks: Vec<(KeyId, D::OutgoingViewingKey)>,
    outputs: &[(D, Op)],
) -> Result<(), ScanError>
where
    D: Domain<Note = N>,
    D::Memo: AsRef<[u8]>,
    Op: ShieldedOutputExt<D>,
{
    let (key_ids, ovks): (Vec<_>, Vec<_>) = ovks.into_iter().unzip();

    for (output_index, (domain, output)) in outputs.iter().enumerate() {
        if let Some(((note, _, memo_bytes), key_index)) = try_output_recovery_with_ovks(
            domain,
            &ovks,
            output,
            &output.value_commitment(),
            &output.out_ciphertext(),
        ) {
            outgoing_notes.push(OutgoingNote::from_parts(
                OutputId::new(
                    txid,
                    output_index
                        .try_into()
                        .expect("output indexes should be valid u32"),
                ),
                key_ids[key_index],
                note,
                Memo::from_bytes(memo_bytes.as_ref())?,
            ));
        }
    }

    Ok(())
}

#[allow(clippy::type_complexity)]
fn try_output_recovery_with_ovks<D: Domain, Output: ShieldedOutput<D>>(
    domain: &D,
    ovks: &[D::OutgoingViewingKey],
    output: &Output,
    cv: &D::ValueCommitment,
    out_ciphertext: &[u8; zcash_note_encryption::OUT_CIPHERTEXT_SIZE],
) -> Option<((D::Note, D::Recipient, D::Memo), usize)> {
    for (key_index, ovk) in ovks.iter().enumerate() {
        if let Some(decrypted_output) = zcash_note_encryption::try_output_recovery_with_ovk(
            domain,
            ovk,
            output,
            cv,
            out_ciphertext,
        ) {
            return Some((decrypted_output, key_index));
        }
    }
    None
}

fn add_recipient_unified_address<P, Nz, Pool>(
    consensus_parameters: &P,
    unified_addresses: Vec<UnifiedAddress>,
    outgoing_notes: &mut [OutgoingNote<Nz, Pool>],
) -> Result<(), ScanError>
where
    P: consensus::Parameters + NetworkConstants,
    OutgoingNote<Nz, Pool>: OutgoingNoteInterface,
{
    for unified_address in unified_addresses {
        let encoded_address = match <OutgoingNote<Nz, Pool>>::SHIELDED_PROTOCOL {
            ShieldedPool::Sapling => unified_address.sapling().map(|address| {
                Ok(zcash_keys::encoding::encode_payment_address(
                    zcash_address::constants::hrp_sapling_payment_address(
                        consensus_parameters.network_type(),
                    ),
                    address,
                ))
            }),
            // A unified address has no distinct ironwood receiver:
            // receivers (and their incoming viewing keys) are scoped
            // to the Orchard PROTOCOL, not to a pool, so the orchard
            // receiver serves both the orchard and ironwood pools.
            // See ZIP 326, <https://zips.z.cash/zip-0326>.
            ShieldedPool::Orchard | ShieldedPool::Ironwood => unified_address
                .orchard()
                .map(|address| keys::encode_orchard_receiver(consensus_parameters, address)),
        }
        .transpose()?;
        outgoing_notes
            .iter_mut()
            .filter(|note| {
                if let Ok(note_encoded_recipient) = note.encoded_recipient(consensus_parameters) {
                    encoded_address == Some(note_encoded_recipient)
                } else {
                    false
                }
            })
            .for_each(|note| {
                note.set_recipient_full_unified_address(Some(unified_address.clone()));
            });
    }

    Ok(())
}

/// Converts and adds the nullifiers from a transaction to the nullifier map.
///
/// `txid` is used instead of `transaction.txid()` due to darkside testing bug.
fn collect_nullifiers(
    nullifier_map: &mut NullifierMap,
    block_height: BlockHeight,
    txid: TxId,
    transaction: &Transaction,
) {
    let scan_target = ScanTarget::internal(block_height, txid);
    if let Some(bundle) = transaction.sapling_bundle() {
        nullifier_map.sapling.extend(
            bundle
                .shielded_spends()
                .iter()
                .map(sapling_crypto::bundle::SpendDescription::nullifier)
                .copied()
                .zip(std::iter::repeat(scan_target)),
        );
    }
    if let Some(bundle) = transaction.orchard_bundle() {
        nullifier_map.orchard.extend(
            bundle
                .actions()
                .iter()
                .map(orchard::Action::nullifier)
                .copied()
                .zip(std::iter::repeat(scan_target)),
        );
    }
    if let Some(bundle) = transaction.ironwood_bundle() {
        nullifier_map.ironwood.extend(
            bundle
                .actions()
                .iter()
                .map(orchard::Action::nullifier)
                .copied()
                .zip(std::iter::repeat(scan_target)),
        );
    }
}

/// Adds the outpoints from a transparent bundle to the outpoint map.
fn collect_outpoints<A: TransparentAuthorization, V>(
    outpoint_map: &mut BTreeMap<OutputId, ScanTarget>,
    txid: TxId,
    block_height: BlockHeight,
    transparent_bundle: &TransparentBundle<A, V>,
) {
    transparent_bundle.prevouts().for_each(|outpoint| {
        outpoint_map.insert(
            OutputId::from(outpoint),
            ScanTarget::internal(block_height, txid),
        );
    });
}

#[cfg(test)]
mod tests {
    use zcash_primitives::block::BlockHash;
    use zcash_protocol::consensus::MAIN_NETWORK;

    use super::*;
    use crate::{
        engine::{WalletBlockOps as _, WalletBlockParts},
        mocks, protocol,
        wallet::TreeBounds,
    };

    // A fetcher that answers every transaction request with `failure`.
    fn fetcher_answering(failure: IndexerError) -> mpsc::UnboundedSender<FetchRequest> {
        mocks::spawn_transaction_fetcher(move |_txid| Some(Err(failure.clone())))
    }

    async fn scan(scan_target: ScanTarget) -> Result<ScannedTransactions, ScanError> {
        scan_against(
            scan_target,
            IndexerError::Answered(protocol::Status::not_found("no such transaction")),
        )
        .await
    }

    async fn scan_against(
        scan_target: ScanTarget,
        failure: IndexerError,
    ) -> Result<ScannedTransactions, ScanError> {
        scan_among(
            fetcher_answering(failure),
            BTreeSet::from([scan_target]),
            &BTreeMap::new(),
        )
        .await
    }

    async fn scan_among(
        fetch_request_sender: mpsc::UnboundedSender<FetchRequest>,
        scan_targets: BTreeSet<ScanTarget>,
        wallet_blocks: &BTreeMap<BlockHeight, WalletBlock>,
    ) -> Result<ScannedTransactions, ScanError> {
        scan_transactions(
            fetch_request_sender,
            &MAIN_NETWORK,
            &HashMap::new(),
            scan_targets,
            DecryptedNoteData::new(),
            wallet_blocks,
            &mut BTreeMap::new(),
            ReceiverIds::default(),
        )
        .await
    }

    const TXID_BYTES: usize = 32;
    const HASH_BYTES: usize = 32;
    const TRANSACTIONS_PER_BLOCK: u8 = 3;
    const LOWER_TARGET_HEIGHT: u8 = 20;
    const UNTARGETED_HEIGHT: u8 = 30;
    const HIGHER_TARGET_HEIGHT: u8 = 40;
    const UNHELD_HEIGHT: u8 = 50;

    fn height(block_height: u8) -> BlockHeight {
        BlockHeight::from_u32(block_height.into())
    }

    // Each block of these tests holds `TRANSACTIONS_PER_BLOCK` transactions, whose txids count up from the block
    // height.
    fn txids_of_block(block_height: u8) -> Vec<TxId> {
        (block_height..block_height + TRANSACTIONS_PER_BLOCK)
            .map(|txid_byte| TxId::from_bytes([txid_byte; TXID_BYTES]))
            .collect()
    }

    fn wallet_blocks() -> BTreeMap<BlockHeight, WalletBlock> {
        const EMPTY_TREE_SIZE: u32 = 0;
        const UNIX_EPOCH: u32 = 0;

        [LOWER_TARGET_HEIGHT, UNTARGETED_HEIGHT, HIGHER_TARGET_HEIGHT]
            .into_iter()
            .map(|block_height| {
                (
                    height(block_height),
                    WalletBlock::from_parts(WalletBlockParts {
                        block_height: height(block_height),
                        block_hash: BlockHash([0; HASH_BYTES]),
                        prev_hash: BlockHash([0; HASH_BYTES]),
                        time: UNIX_EPOCH,
                        txids: txids_of_block(block_height),
                        tree_bounds: TreeBounds {
                            sapling_initial_tree_size: EMPTY_TREE_SIZE,
                            sapling_final_tree_size: EMPTY_TREE_SIZE,
                            orchard_initial_tree_size: EMPTY_TREE_SIZE,
                            orchard_final_tree_size: EMPTY_TREE_SIZE,
                            ironwood_initial_tree_size: EMPTY_TREE_SIZE,
                            ironwood_final_tree_size: EMPTY_TREE_SIZE,
                        },
                    }),
                )
            })
            .collect()
    }

    // The target is the last transaction of the block at `block_height`.
    fn target_in_block(block_height: u8) -> ScanTarget {
        ScanTarget::internal(
            height(block_height),
            TxId::from_bytes([block_height + TRANSACTIONS_PER_BLOCK - 1; TXID_BYTES]),
        )
    }

    fn covered(scan_targets: impl IntoIterator<Item = ScanTarget>) -> Vec<TxId> {
        cover_txids(&scan_targets.into_iter().collect(), &wallet_blocks())
    }

    #[test]
    fn a_target_is_covered_by_every_transaction_of_its_block() {
        assert_eq!(
            covered([target_in_block(LOWER_TARGET_HEIGHT)]),
            txids_of_block(LOWER_TARGET_HEIGHT)
        );
    }

    #[test]
    fn targets_are_covered_in_block_order() {
        assert_eq!(
            covered([
                target_in_block(HIGHER_TARGET_HEIGHT),
                target_in_block(LOWER_TARGET_HEIGHT)
            ]),
            [
                txids_of_block(LOWER_TARGET_HEIGHT),
                txids_of_block(HIGHER_TARGET_HEIGHT)
            ]
            .concat()
        );
    }

    #[test]
    fn two_targets_of_a_block_cover_it_once() {
        let first_of_block = ScanTarget::internal(
            height(LOWER_TARGET_HEIGHT),
            TxId::from_bytes([LOWER_TARGET_HEIGHT; TXID_BYTES]),
        );

        assert_eq!(
            covered([first_of_block, target_in_block(LOWER_TARGET_HEIGHT)]),
            txids_of_block(LOWER_TARGET_HEIGHT)
        );
    }

    #[test]
    fn a_target_whose_block_is_not_held_is_not_covered() {
        assert!(covered([target_in_block(UNHELD_HEIGHT)]).is_empty());
    }

    #[tokio::test]
    async fn every_transaction_of_a_target_block_is_requested_once() {
        let (requested_txid_sender, requested_txids) = std::sync::mpsc::channel();
        let fetch_request_sender = mocks::spawn_transaction_fetcher(move |txid| {
            let _ignore_error = requested_txid_sender.send(txid);
            Some(Err(IndexerError::Answered(protocol::Status::not_found(
                "no such transaction",
            ))))
        });
        let target = target_in_block(LOWER_TARGET_HEIGHT);

        assert!(matches!(
            scan_among(fetch_request_sender, BTreeSet::from([target]), &wallet_blocks()).await,
            Err(ScanError::TransactionNotServed { txid, .. }) if Some(txid) == target.txid()
        ));
        assert_eq!(
            requested_txids.try_iter().collect::<Vec<_>>(),
            txids_of_block(LOWER_TARGET_HEIGHT)
        );
    }

    #[tokio::test]
    async fn an_external_target_the_server_does_not_serve_is_dropped() {
        let scan_target =
            ScanTarget::new(BlockHeight::from_u32(100), Some(TxId::from_bytes([1; 32])));

        let scanned = scan(scan_target).await.unwrap();

        assert!(scanned.transactions.is_empty());
        assert_eq!(scanned.dropped_targets, BTreeSet::from([scan_target]));
    }

    // The transaction came from the served data, so the server not serving it is an inconsistency in that
    // data, reported with the recommendation to change server.
    #[tokio::test]
    async fn an_internal_target_the_server_does_not_serve_is_an_inconsistency() {
        let txid = TxId::from_bytes([1; 32]);
        let scan_target = ScanTarget::internal(BlockHeight::from_u32(100), txid);

        assert!(matches!(
            scan(scan_target).await,
            Err(ScanError::TransactionNotServed { txid: unserved, block_height, status })
                if unserved == txid
                    && block_height == BlockHeight::from_u32(100)
                    && status.code() == protocol::Code::NotFound
        ));
    }

    // A lost connection or a passing answer says nothing about the transaction: reported (after the request's
    // retries) as the transient failure it is, and no target dropped for it.
    #[tokio::test(start_paused = true)]
    async fn a_transient_failure_is_reported_and_drops_no_target() {
        for scan_target in [
            ScanTarget::new(BlockHeight::from_u32(100), Some(TxId::from_bytes([1; 32]))),
            ScanTarget::internal(BlockHeight::from_u32(100), TxId::from_bytes([1; 32])),
        ] {
            assert!(matches!(
                scan_against(
                    scan_target,
                    IndexerError::Lost(protocol::Status::unknown("reset"))
                )
                .await,
                Err(ScanError::ServerError(ServerError::RequestFailed(
                    IndexerError::Lost(_)
                )))
            ));
            assert!(matches!(
                scan_against(
                    scan_target,
                    IndexerError::Answered(protocol::Status::unavailable("overloaded"))
                )
                .await,
                Err(ScanError::ServerError(ServerError::RequestFailed(IndexerError::Answered(status))))
                    if status.code() == protocol::Code::Unavailable
            ));
        }
    }

    #[tokio::test]
    async fn a_target_without_a_txid_fetches_no_transaction() {
        let scanned = scan(ScanTarget::new(BlockHeight::from_u32(100), None))
            .await
            .unwrap();

        assert!(scanned.transactions.is_empty());
        assert!(scanned.dropped_targets.is_empty());
    }

    /// Legacy and post-quantum outputs that pay the wallet are both stored.
    /// Post-quantum output index counts on from the legacy outputs (ZIP 248).
    #[test]
    fn outputs_paying_a_legacy_or_post_quantum_wallet_receiver_are_stored() {
        use zcash_address::unified::{PqP2shReceiver, PqScheme};
        use zcash_keys::address::TransparentReceiver;
        use zcash_keys::keys::transparent::NonHardenedChildIndex;
        use zcash_transparent::address::TransparentAddress;
        use zcash_transparent::bundle::{Authorized, TxOut, pq};

        use crate::keys::transparent::{TransparentAddressId, TransparentScope};
        use crate::wallet::OutputInterface;

        let value = Zatoshis::const_from_u64(10_000);
        let txid = TxId::from_bytes([9; 32]);

        // wallet watches one legacy address and one post-quantum receiver
        let wallet_address = TransparentAddress::PublicKeyHash([2; 20]);
        let wallet_address_id = TransparentAddressId::new(
            AccountId::ZERO,
            TransparentScope::External,
            NonHardenedChildIndex::ZERO,
        );
        let wallet_post_quantum_id = TransparentAddressId::new(
            AccountId::ZERO,
            TransparentScope::PQExternal,
            NonHardenedChildIndex::ZERO,
        );
        let wallet_receivers: ReceiverIds = [
            (
                wallet_address_id,
                TransparentReceiver::Legacy(wallet_address),
            ),
            (
                wallet_post_quantum_id,
                TransparentReceiver::PqP2sh(PqP2shReceiver::from_parts(PqScheme::BONSAI, [4; 32])),
            ),
        ]
        .into_iter()
        .collect();

        // outpoint indexes: 0 + 1 = legacy, 2 + 3 = post-quantum
        let strangers_legacy_output = TxOut::new(
            value,
            TransparentAddress::PublicKeyHash([1; 20]).script().into(),
        );
        let wallet_legacy_output = TxOut::new(value, wallet_address.script().into());
        let strangers_post_quantum_output = pq::Output::new(
            value,
            pq::Scheme::BONSAI,
            pq::Commitment::from_bytes([3; 32]),
        );
        let wallet_post_quantum_output = pq::Output::new(
            value,
            pq::Scheme::BONSAI,
            pq::Commitment::from_bytes([4; 32]),
        );
        let bundle = TransparentBundle::from_parts(
            vec![],
            vec![strangers_legacy_output, wallet_legacy_output.clone()],
            vec![],
            vec![
                strangers_post_quantum_output,
                wallet_post_quantum_output.clone(),
            ],
            Authorized,
        );

        let mut stored = Vec::new();
        scan_incoming_transparent_outputs(&mut stored, txid, &wallet_receivers, &bundle);

        assert_eq!(stored.len(), 2);
        assert_eq!(stored[0].output_id(), OutputId::new(txid, 1));
        assert_eq!(stored[0].key_id(), wallet_address_id);
        assert_eq!(
            stored[0].on_chain(),
            &OnChainTransparentOutput::Legacy(wallet_legacy_output)
        );
        assert_eq!(stored[1].output_id(), OutputId::new(txid, 3));
        assert_eq!(stored[1].key_id(), wallet_post_quantum_id);
        assert_eq!(
            stored[1].on_chain(),
            &OnChainTransparentOutput::PostQuantum(wallet_post_quantum_output)
        );
    }
}
