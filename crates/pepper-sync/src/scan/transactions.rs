use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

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
};

use zcash_transparent::bundle::{
    Authorization as TransparentAuthorization, Bundle as TransparentBundle, TxIn,
};
use zip32::AccountId;
use zl_common::memo::ParsedMemo;
use zl_common::status::ConfirmationStatus;

use crate::engine::{
    KeyIdOps, OutgoingNoteOps, ScanTargetOps, TransactionRecordOps, TransactionRecordParts,
    TransparentCoinOps, WalletNoteOps,
};
use crate::{
    client::{self, FetchRequest},
    error::{ScanError, ServerError, status_is_network_weather},
    keys::{self, KeyId, transparent::TransparentAddressId},
    protocol,
    utils::{block, transaction::get_compact_txid},
    wallet::{
        IronwoodNote, NoteInterface, NullifierMap, OrchardNote, OutgoingIronwoodNote, OutgoingNote,
        OutgoingNoteInterface, OutgoingOrchardNote, OutgoingSaplingNote, OutputId, PoolActivation,
        SaplingNote, ScanTarget, ScanTargetOrigin, TransactionRecord, TransparentCoin, WalletBlock,
        WalletNote,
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

pub(crate) const FETCH_MISSING_COVER_BLOCKS: bool = true;
const COVER_WINDOW_BLOCKS: u32 = 10;
const COVER_WINDOW_FIRST_BLOCK: u32 = 1;

struct CoverBlock {
    time: u32,
    txids: Vec<TxId>,
}

// cover windows are aligned to the chain so that every wallet requests the same transactions for a window: the
// first block of a window is at a height ending in `COVER_WINDOW_FIRST_BLOCK`.
fn cover_window_start(block_height: BlockHeight) -> BlockHeight {
    block_height
        - u32::from(block_height).saturating_sub(COVER_WINDOW_FIRST_BLOCK) % COVER_WINDOW_BLOCKS
}

// the transactions requested to cover the wallet's own, in block order: every transaction of each block above the
// full scan floor, of each scanned block in a cover window and of each fetched block.
fn cover_txids(
    cover_windows: &BTreeSet<BlockHeight>,
    scanned_blocks: &BTreeMap<BlockHeight, WalletBlock>,
    fetched_blocks: &BTreeMap<BlockHeight, CoverBlock>,
    full_scan_floor: Option<BlockHeight>,
) -> Vec<TxId> {
    let mut cover_blocks = fetched_blocks
        .iter()
        .map(|(block_height, block)| (*block_height, block.txids.as_slice()))
        .collect::<BTreeMap<_, _>>();
    cover_blocks.extend(
        scanned_blocks
            .iter()
            .filter(|(block_height, _)| {
                full_scan_floor.is_some_and(|floor| **block_height > floor)
                    || cover_windows.contains(&cover_window_start(**block_height))
            })
            .map(|(block_height, block)| (*block_height, block.txids())),
    );

    cover_blocks.into_values().flatten().copied().collect()
}

/// - Requests the chain height from the server where a cover window holds a block missing from `scanned_blocks`.
/// - Requests from the server the compact blocks of each cover window, from its first to its last missing block.
async fn fetch_missing_cover_blocks(
    fetch_request_sender: mpsc::UnboundedSender<FetchRequest>,
    consensus_parameters: &impl consensus::Parameters,
    cover_windows: &BTreeSet<BlockHeight>,
    scanned_blocks: &BTreeMap<BlockHeight, WalletBlock>,
) -> Result<BTreeMap<BlockHeight, CoverBlock>, ServerError> {
    let missing_blocks = |first_block: BlockHeight, end_block: BlockHeight| {
        (u32::from(first_block)..u32::from(end_block))
            .map(BlockHeight::from_u32)
            .filter(|block_height| !scanned_blocks.contains_key(block_height))
    };
    let mut cover_blocks = BTreeMap::new();
    if cover_windows.iter().all(|window_start| {
        missing_blocks(*window_start, *window_start + COVER_WINDOW_BLOCKS)
            .next()
            .is_none()
    }) {
        return Ok(cover_blocks);
    }

    let chain_height = client::get_chain_height(fetch_request_sender.clone()).await?;
    let sapling_activation = PoolActivation::of(consensus_parameters, ShieldedPool::Sapling);
    for window_start in cover_windows {
        let mut missing_blocks = missing_blocks(
            sapling_activation.map_or(*window_start, |activation| {
                activation.max_with(*window_start)
            }),
            (*window_start + COVER_WINDOW_BLOCKS).min(chain_height + protocol::EXCLUSIVE_END),
        );
        let Some(block_span) = missing_blocks.next().and_then(|first_missing| {
            let last_missing = missing_blocks.next_back().unwrap_or(first_missing);
            protocol::BlockSpan::of(&(first_missing..last_missing + protocol::EXCLUSIVE_END))
        }) else {
            continue;
        };

        cover_blocks.extend(
            client::get_cover_blocks(fetch_request_sender.clone(), block_span)
                .await?
                .iter()
                .map(|compact_block| {
                    (
                        block::get_compact_height(compact_block),
                        CoverBlock {
                            time: compact_block.time,
                            txids: compact_block.vtx.iter().map(get_compact_txid).collect(),
                        },
                    )
                }),
        );
    }

    Ok(cover_blocks)
}

/// - Requests from the server every transaction of each block of `scanned_blocks` above `full_scan_floor`.
/// - Requests from the server every transaction of each block of `scanned_blocks` in the cover window of a scan
///   target.
/// - With `fetch_missing_cover_blocks`, requests from the server the compact blocks of a cover window that
///   `scanned_blocks` do not hold, and every transaction of these blocks.
/// - Requests from the server the block of a transaction the server reports at a height outside these blocks.
/// - Inserts the inputs of each scanned transaction into `outpoint_map`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn scan_transactions(
    fetch_request_sender: mpsc::UnboundedSender<FetchRequest>,
    consensus_parameters: &impl consensus::Parameters,
    ufvks: &HashMap<AccountId, UnifiedFullViewingKey>,
    scan_targets: BTreeSet<ScanTarget>,
    decrypted_note_data: DecryptedNoteData,
    scanned_blocks: &BTreeMap<BlockHeight, WalletBlock>,
    outpoint_map: &mut BTreeMap<OutputId, ScanTarget>,
    transparent_inuse_addresses: HashMap<String, TransparentAddressId>,
    full_scan_floor: Option<BlockHeight>,
    fetch_missing_cover_blocks: bool,
) -> Result<ScannedTransactions, ScanError> {
    let mut transactions = HashMap::with_capacity(scan_targets.len());
    let mut dropped_targets = BTreeSet::new();

    let targets = scan_targets.iter().filter_map(|scan_target| {
        scan_target
            .txid()
            .map(|txid| (scan_target.block_height(), txid))
    });
    let target_txids = targets
        .clone()
        .map(|(_, txid)| txid)
        .collect::<HashSet<_>>();
    let cover_windows = targets
        .map(|(block_height, _)| cover_window_start(block_height))
        .collect::<BTreeSet<_>>();
    // the server streamed the scanned blocks to this wallet and knows a target found by scanning them is among
    // them, so blocks fetched to complete its cover window would cover nothing. a spend is located outside the
    // blocks the server last streamed, and its cover window is completed.
    let fetched_blocks = if fetch_missing_cover_blocks {
        self::fetch_missing_cover_blocks(
            fetch_request_sender.clone(),
            consensus_parameters,
            &cover_windows,
            scanned_blocks,
        )
        .await?
    } else {
        BTreeMap::new()
    };

    let mut target_replies = HashMap::with_capacity(target_txids.len());
    for txid in cover_txids(
        &cover_windows,
        scanned_blocks,
        &fetched_blocks,
        full_scan_floor,
    ) {
        let reply = client::get_raw_transaction(fetch_request_sender.clone(), txid).await;
        if target_txids.contains(&txid) {
            target_replies.insert(txid, reply);
            continue;
        }
        match reply {
            Ok(_) => {}
            // the wallet has no use for a cover transaction, so one the server does not serve is passed over.
            Err(ServerError::RequestFailed(status)) if !status_is_network_weather(&status) => {}
            Err(e) => {
                return Err(e.into());
            }
        }
    }

    for scan_target in scan_targets {
        let Some(txid) = scan_target.txid() else {
            continue;
        };

        // a target the compact blocks do not list is requested on its own.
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
            // inconsistency in that data and is reported with the recommendation to change server. network
            // weather is neither and is reported as the transient failure it is.
            Err(ServerError::RequestFailed(status)) if !status_is_network_weather(&status) => {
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

        let datetime = match scanned_blocks
            .get(&block_height)
            .map(WalletBlock::time)
            .or_else(|| fetched_blocks.get(&block_height).map(|block| block.time))
        {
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
            &transparent_inuse_addresses,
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
/// incoming and outgoing notes with `ufvks` and adding any transparent coins matching `transparent_addresses`.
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
    transparent_inuse_addresses: &HashMap<String, TransparentAddressId>,
    datetime: u32,
) -> Result<TransactionRecord, ScanError> {
    let block_height = status.get_height();
    let zip212_enforcement = zcash_primitives::transaction::components::sapling::zip212_enforcement(
        consensus_parameters,
        block_height,
    );
    let mut transparent_coins: Vec<TransparentCoin> = Vec::new();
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
        let transparent_outputs = &bundle.vout;
        scan_incoming_coins(
            consensus_parameters,
            &mut transparent_coins,
            txid,
            transparent_inuse_addresses,
            transparent_outputs,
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
        transparent_coins,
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

fn scan_incoming_coins<P: consensus::Parameters>(
    consensus_parameters: &P,
    transparent_coins: &mut Vec<TransparentCoin>,
    txid: TxId,
    transparent_inuse_addresses: &HashMap<String, TransparentAddressId>,
    transparent_outputs: &[zcash_transparent::bundle::TxOut],
) {
    for (output_index, output) in transparent_outputs.iter().enumerate() {
        if let Some(address) = output.recipient_address() {
            let encoded_address = keys::transparent::encode_address(consensus_parameters, address);
            if let Some((address, key_id)) =
                transparent_inuse_addresses.get_key_value(&encoded_address)
            {
                let output_id = OutputId::new(
                    txid,
                    output_index
                        .try_into()
                        .expect("output indexes should be valid u32"),
                );

                transparent_coins.push(TransparentCoin::from_parts(
                    output_id,
                    *key_id,
                    address.clone(),
                    output.script_pubkey().clone(),
                    output.value(),
                ));
            }
        }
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

fn parse_encoded_memos<N, Nf: Copy, P>(wallet_notes: &[WalletNote<N, Nf, P>]) -> Vec<ParsedMemo>
where
    WalletNote<N, Nf, P>: NoteInterface,
{
    wallet_notes
        .iter()
        .filter_map(|note| {
            if let Memo::Arbitrary(encoded_memo_bytes) = note.memo() {
                match zl_common::memo::parse_zingo_memo(*encoded_memo_bytes.as_ref()) {
                    Ok(encoded_memo) => Some(encoded_memo),
                    Err(e) => {
                        tracing::error!("Failed to decode memo data. {e}");
                        None
                    }
                }
            } else {
                None
            }
        })
        .collect()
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
fn collect_outpoints<A: TransparentAuthorization>(
    outpoint_map: &mut BTreeMap<OutputId, ScanTarget>,
    txid: TxId,
    block_height: BlockHeight,
    transparent_bundle: &TransparentBundle<A>,
) {
    transparent_bundle
        .vin
        .iter()
        .map(TxIn::prevout)
        .for_each(|outpoint| {
            outpoint_map.insert(
                OutputId::from(outpoint),
                ScanTarget::internal(block_height, txid),
            );
        });
}

#[cfg(test)]
mod tests {
    use std::ops::RangeInclusive;

    use zcash_protocol::local_consensus::LocalNetwork;

    use super::*;
    use crate::mocks;

    // A fetcher that answers every transaction request with `status`.
    fn fetcher_answering(status: protocol::Status) -> mpsc::UnboundedSender<FetchRequest> {
        mocks::spawn_transaction_fetcher(move |_txid| Some(Err(status.clone())))
    }

    async fn scan(scan_target: ScanTarget) -> Result<ScannedTransactions, ScanError> {
        scan_against(
            scan_target,
            protocol::Status::not_found("no such transaction"),
        )
        .await
    }

    async fn scan_against(
        scan_target: ScanTarget,
        status: protocol::Status,
    ) -> Result<ScannedTransactions, ScanError> {
        scan_target_among(
            fetcher_answering(status),
            scan_target,
            &BTreeMap::from([(
                scan_target.block_height(),
                mocks::wallet_block(
                    scan_target.block_height(),
                    scan_target.txid().into_iter().collect(),
                ),
            )]),
            !FETCH_MISSING_COVER_BLOCKS,
        )
        .await
    }

    async fn scan_target_among(
        fetch_request_sender: mpsc::UnboundedSender<FetchRequest>,
        scan_target: ScanTarget,
        scanned_blocks: &BTreeMap<BlockHeight, WalletBlock>,
        fetch_missing_cover_blocks: bool,
    ) -> Result<ScannedTransactions, ScanError> {
        scan_transactions(
            fetch_request_sender,
            &NETWORK,
            &HashMap::new(),
            BTreeSet::from([scan_target]),
            DecryptedNoteData::new(),
            scanned_blocks,
            &mut BTreeMap::new(),
            HashMap::new(),
            None,
            fetch_missing_cover_blocks,
        )
        .await
    }

    const SAPLING_ACTIVATION: u32 = 1;
    const NETWORK: LocalNetwork = mocks::activated_at(SAPLING_ACTIVATION);
    const TXID_BYTES: usize = 32;
    const WINDOW_FIRST_HEIGHT: u8 = 21;
    const TARGET_HEIGHT: u8 = 23;
    const WINDOW_LAST_HEIGHT: u8 = 30;
    const LOWEST_SCANNED_HEIGHT: u8 = 11;
    const HIGHEST_SCANNED_HEIGHT: u8 = 40;

    fn height(block_height: u8) -> BlockHeight {
        BlockHeight::from_u32(block_height.into())
    }

    // Each block of these tests holds one transaction, whose txid is derived from the block height.
    fn txids(block_heights: RangeInclusive<u8>) -> Vec<TxId> {
        block_heights
            .map(|block_height| TxId::from_bytes([block_height; TXID_BYTES]))
            .collect()
    }

    fn scanned_blocks(block_heights: RangeInclusive<u8>) -> BTreeMap<BlockHeight, WalletBlock> {
        block_heights
            .map(|block_height| {
                (
                    height(block_height),
                    mocks::wallet_block(height(block_height), txids(block_height..=block_height)),
                )
            })
            .collect()
    }

    fn fetched_blocks(block_heights: RangeInclusive<u8>) -> BTreeMap<BlockHeight, CoverBlock> {
        block_heights
            .map(|block_height| {
                (
                    height(block_height),
                    CoverBlock {
                        time: 0,
                        txids: txids(block_height..=block_height),
                    },
                )
            })
            .collect()
    }

    fn target_window() -> BTreeSet<BlockHeight> {
        BTreeSet::from([cover_window_start(height(TARGET_HEIGHT))])
    }

    #[test]
    fn a_cover_window_starts_at_a_height_ending_in_one_and_ends_at_the_next_ending_in_zero() {
        for block_height in WINDOW_FIRST_HEIGHT..=WINDOW_LAST_HEIGHT {
            assert_eq!(
                cover_window_start(height(block_height)),
                height(WINDOW_FIRST_HEIGHT)
            );
        }
        assert_eq!(
            cover_window_start(height(WINDOW_LAST_HEIGHT + 1)),
            height(WINDOW_LAST_HEIGHT + 1)
        );
    }

    #[test]
    fn a_scanned_target_is_covered_by_every_transaction_of_its_window() {
        assert_eq!(
            cover_txids(
                &target_window(),
                &scanned_blocks(LOWEST_SCANNED_HEIGHT..=HIGHEST_SCANNED_HEIGHT),
                &BTreeMap::new(),
                None,
            ),
            txids(WINDOW_FIRST_HEIGHT..=WINDOW_LAST_HEIGHT)
        );
    }

    #[test]
    fn a_cover_window_ends_where_the_scanned_blocks_end() {
        let scanned_heights = WINDOW_FIRST_HEIGHT + 1..=WINDOW_LAST_HEIGHT - 1;

        assert_eq!(
            cover_txids(
                &target_window(),
                &scanned_blocks(scanned_heights.clone()),
                &BTreeMap::new(),
                None,
            ),
            txids(scanned_heights)
        );
    }

    #[test]
    fn every_transaction_above_the_full_scan_floor_is_covered_with_no_target() {
        assert_eq!(
            cover_txids(
                &BTreeSet::new(),
                &scanned_blocks(LOWEST_SCANNED_HEIGHT..=HIGHEST_SCANNED_HEIGHT),
                &BTreeMap::new(),
                Some(height(WINDOW_LAST_HEIGHT)),
            ),
            txids(WINDOW_LAST_HEIGHT + 1..=HIGHEST_SCANNED_HEIGHT)
        );
    }

    #[test]
    fn fetched_blocks_are_covered_in_block_order_with_the_scanned_blocks_of_the_window() {
        assert_eq!(
            cover_txids(
                &target_window(),
                &scanned_blocks(TARGET_HEIGHT + 1..=HIGHEST_SCANNED_HEIGHT),
                &fetched_blocks(WINDOW_FIRST_HEIGHT..=TARGET_HEIGHT),
                None,
            ),
            txids(WINDOW_FIRST_HEIGHT..=WINDOW_LAST_HEIGHT)
        );
    }

    fn target() -> ScanTarget {
        ScanTarget::internal(
            height(TARGET_HEIGHT),
            TxId::from_bytes([TARGET_HEIGHT; TXID_BYTES]),
        )
    }

    // Scans the target among `scanned_blocks` with no cover block fetched, against a server that serves no
    // transaction. Returns the txids requested from the server.
    async fn txids_requested_among(
        scanned_blocks: &BTreeMap<BlockHeight, WalletBlock>,
    ) -> Vec<TxId> {
        let (requested_txid_sender, requested_txids) = std::sync::mpsc::channel();
        let fetch_request_sender = mocks::spawn_transaction_fetcher(move |txid| {
            let _ignore_error = requested_txid_sender.send(txid);
            Some(Err(protocol::Status::not_found("no such transaction")))
        });

        assert!(matches!(
            scan_target_among(
                fetch_request_sender,
                target(),
                scanned_blocks,
                !FETCH_MISSING_COVER_BLOCKS,
            )
            .await,
            Err(ScanError::TransactionNotServed { txid, .. }) if Some(txid) == target().txid()
        ));

        requested_txids.try_iter().collect()
    }

    // Scans the target among `scanned_blocks` with the missing cover blocks fetched, against a server that serves
    // no transaction and a chain that ends at `chain_height`. Returns the block spans and the txids requested from
    // the server.
    async fn requests_fetching_missing_cover_blocks(
        scanned_blocks: &BTreeMap<BlockHeight, WalletBlock>,
        chain_height: u8,
    ) -> (Vec<protocol::BlockSpan>, Vec<TxId>) {
        let (requested_txid_sender, requested_txids) = std::sync::mpsc::channel();
        let (requested_span_sender, requested_spans) = std::sync::mpsc::channel();
        let fetch_request_sender = mocks::spawn_tree_state_transaction_and_cover_fetcher(
            mocks::empty_trees,
            move |txid| {
                let _ignore_error = requested_txid_sender.send(txid);
                Some(Err(protocol::Status::not_found("no such transaction")))
            },
            chain_height.into(),
            move |block_span| {
                let _ignore_error = requested_span_sender.send(block_span);
                (WINDOW_FIRST_HEIGHT..=chain_height.min(WINDOW_LAST_HEIGHT))
                    .map(|block_height| protocol::CompactBlock {
                        height: block_height.into(),
                        vtx: vec![protocol::CompactTx {
                            txid: vec![block_height; TXID_BYTES],
                            ..Default::default()
                        }],
                        ..Default::default()
                    })
                    .collect()
            },
        );

        assert!(matches!(
            scan_target_among(
                fetch_request_sender,
                target(),
                scanned_blocks,
                FETCH_MISSING_COVER_BLOCKS,
            )
            .await,
            Err(ScanError::TransactionNotServed { txid, .. }) if Some(txid) == target().txid()
        ));

        (
            requested_spans.try_iter().collect(),
            requested_txids.try_iter().collect(),
        )
    }

    fn block_span(block_heights: RangeInclusive<u8>) -> Vec<protocol::BlockSpan> {
        protocol::BlockSpan::of(&(height(*block_heights.start())..height(*block_heights.end() + 1)))
            .into_iter()
            .collect()
    }

    #[tokio::test]
    async fn the_transactions_of_a_cover_window_are_each_requested_once_in_block_order() {
        assert_eq!(
            txids_requested_among(&scanned_blocks(
                LOWEST_SCANNED_HEIGHT..=HIGHEST_SCANNED_HEIGHT
            ))
            .await,
            txids(WINDOW_FIRST_HEIGHT..=WINDOW_LAST_HEIGHT)
        );
    }

    #[tokio::test]
    async fn a_scanned_target_is_covered_by_the_scanned_blocks_alone() {
        let scanned_heights = TARGET_HEIGHT..=HIGHEST_SCANNED_HEIGHT;

        assert_eq!(
            txids_requested_among(&scanned_blocks(scanned_heights)).await,
            txids(TARGET_HEIGHT..=WINDOW_LAST_HEIGHT)
        );
    }

    // The chain ends inside the window, so the blocks of the window up to the chain height are fetched.
    #[tokio::test]
    async fn the_cover_window_of_a_spend_outside_the_scanned_blocks_is_fetched() {
        const CHAIN_HEIGHT: u8 = TARGET_HEIGHT + 2;

        assert_eq!(
            requests_fetching_missing_cover_blocks(&BTreeMap::new(), CHAIN_HEIGHT).await,
            (
                block_span(WINDOW_FIRST_HEIGHT..=CHAIN_HEIGHT),
                txids(WINDOW_FIRST_HEIGHT..=CHAIN_HEIGHT)
            )
        );
    }

    #[tokio::test]
    async fn the_missing_blocks_of_the_cover_window_of_a_spend_are_fetched() {
        assert_eq!(
            requests_fetching_missing_cover_blocks(
                &scanned_blocks(TARGET_HEIGHT..=HIGHEST_SCANNED_HEIGHT),
                HIGHEST_SCANNED_HEIGHT
            )
            .await,
            (
                block_span(WINDOW_FIRST_HEIGHT..=TARGET_HEIGHT - 1),
                txids(WINDOW_FIRST_HEIGHT..=WINDOW_LAST_HEIGHT)
            )
        );
    }

    #[tokio::test]
    async fn no_block_is_fetched_for_a_cover_window_scanned_to_the_chain_height() {
        const CHAIN_HEIGHT: u8 = TARGET_HEIGHT + 2;

        assert_eq!(
            requests_fetching_missing_cover_blocks(
                &scanned_blocks(WINDOW_FIRST_HEIGHT..=CHAIN_HEIGHT),
                CHAIN_HEIGHT
            )
            .await,
            (Vec::new(), txids(WINDOW_FIRST_HEIGHT..=CHAIN_HEIGHT))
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

    // Network weather is not an answer about the transaction: the request failure is reported as the transient
    // failure it is, and a consumer's target is not dropped for it.
    #[tokio::test]
    async fn network_weather_is_reported_and_drops_no_target() {
        for scan_target in [
            ScanTarget::new(BlockHeight::from_u32(100), Some(TxId::from_bytes([1; 32]))),
            ScanTarget::internal(BlockHeight::from_u32(100), TxId::from_bytes([1; 32])),
        ] {
            assert!(matches!(
                scan_against(scan_target, protocol::Status::unavailable("down")).await,
                Err(ScanError::ServerError(ServerError::RequestFailed(status)))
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
}
