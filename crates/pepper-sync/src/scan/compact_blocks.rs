use std::{
    cmp,
    collections::{BTreeMap, BTreeSet, HashMap},
};

use incrementalmerkletree::{Marking, Position, Retention};
use orchard::tree::MerkleHashOrchard;
use sapling_crypto::Node;
use tokio::sync::mpsc;
use zcash_keys::keys::UnifiedFullViewingKey;
use zcash_note_encryption::Domain;
use zcash_primitives::block::BlockHash;
use zcash_protocol::{
    consensus::{self, BlockHeight},
    value::Zatoshis,
};
use zcash_transparent::address::Script;
use zip32::AccountId;

use crate::protocol;

use crate::engine::{ScanTargetOps, WalletBlockOps, WalletBlockParts};
use crate::{
    client::{self, FetchRequest},
    error::{ContinuityError, ScanError, ServerError},
    keys::{
        self, KeyId, ScanningKeyOps, ScanningKeys,
        transparent::{TransparentAddressId, TransparentScope},
    },
    scan::collect_outpoints_compact,
    utils::{block, get_compact_action, get_compact_output_description, transaction},
    wallet::{KeyIdInterface as _, NullifierMap, OutputId, ScanTarget, TreeBounds, WalletBlock},
    witness::WitnessData,
};

use zcash_protocol::{PoolType, ShieldedPool};

use self::runners::{DecryptedOutput, DecryptionBatchRunners};

use super::{DecryptedNoteData, InitialScanData, ScanData, collect_nullifiers_compact};

mod runners;

#[allow(clippy::complexity)]
pub(super) fn scan_compact_blocks<P>(
    compact_blocks: Vec<protocol::CompactBlock>,
    consensus_parameters: &P,
    ufvks: &HashMap<AccountId, UnifiedFullViewingKey>,
    initial_scan_data: InitialScanData,
    output_decryptions_in_batch: usize,
    transparent_inuse_addresses: HashMap<String, TransparentAddressId>,
    mut transparent_gap_addresses: HashMap<String, TransparentAddressId>,
    transparent_gap_limit: u32,
    transparent_scan_floor: BlockHeight,
    checkpoint_heights: &BTreeSet<BlockHeight>,
) -> Result<ScanData, ScanError>
where
    P: consensus::Parameters + Sync + Send + 'static,
{
    check_continuity(
        &compact_blocks,
        initial_scan_data.start_seam_block.as_ref(),
        initial_scan_data.end_seam_block.as_ref(),
    )?;

    let scanning_keys = ScanningKeys::from_account_ufvks(ufvks.clone());
    let mut runners = trial_decrypt(
        consensus_parameters,
        &scanning_keys,
        &compact_blocks,
        output_decryptions_in_batch,
    )?;

    let mut wallet_blocks: BTreeMap<BlockHeight, WalletBlock> = BTreeMap::new();
    let mut nullifiers = NullifierMap::new();
    let mut decrypted_scan_targets = BTreeSet::new();
    let mut decrypted_note_data = DecryptedNoteData::new();
    let mut witness_data = WitnessData::new(
        Position::from(u64::from(initial_scan_data.sapling_initial_tree_size)),
        Position::from(u64::from(initial_scan_data.orchard_initial_tree_size)),
        Position::from(u64::from(initial_scan_data.ironwood_initial_tree_size)),
    );
    let mut sapling_initial_tree_size;
    let mut orchard_initial_tree_size;
    let mut ironwood_initial_tree_size;
    let mut sapling_final_tree_size = initial_scan_data.sapling_initial_tree_size;
    let mut orchard_final_tree_size = initial_scan_data.orchard_initial_tree_size;
    let mut ironwood_final_tree_size = initial_scan_data.ironwood_initial_tree_size;
    for block in &compact_blocks {
        sapling_initial_tree_size = sapling_final_tree_size;
        orchard_initial_tree_size = orchard_final_tree_size;
        ironwood_initial_tree_size = ironwood_final_tree_size;

        let block_height = block::get_compact_height(block);
        let block_hash = block::get_compact_hash(block);

        for transaction in &block.vtx {
            let txid = transaction::get_compact_txid(transaction);

            // collect trial decryption results by transaction
            let incoming_sapling_outputs = runners.sapling.collect_results(block_hash, txid);
            let incoming_orchard_outputs = runners.orchard.collect_results(block_hash, txid);
            let incoming_ironwood_outputs = runners.ironwood.collect_results(block_hash, txid);

            // gather the txids of all transactions relevant to the wallet
            // the edge case of transactions that this capability created but did not receive change
            // or create outgoing data is handled when the nullifiers are added and linked
            for output_id in incoming_sapling_outputs.keys() {
                decrypted_scan_targets.insert(ScanTarget::internal(block_height, output_id.txid()));
            }
            for output_id in incoming_orchard_outputs.keys() {
                decrypted_scan_targets.insert(ScanTarget::internal(block_height, output_id.txid()));
            }
            for output_id in incoming_ironwood_outputs.keys() {
                decrypted_scan_targets.insert(ScanTarget::internal(block_height, output_id.txid()));
            }

            collect_nullifiers_compact(&mut nullifiers, block_height, transaction)?;

            witness_data.sapling_leaves_and_retentions.extend(
                calculate_sapling_leaves_and_retentions(
                    &transaction.outputs,
                    &incoming_sapling_outputs,
                )?,
            );
            witness_data.orchard_leaves_and_retentions.extend(
                calculate_orchard_leaves_and_retentions(
                    &transaction.actions,
                    &incoming_orchard_outputs,
                )?,
            );
            witness_data.ironwood_leaves_and_retentions.extend(
                calculate_orchard_leaves_and_retentions(
                    &transaction.ironwood_actions,
                    &incoming_ironwood_outputs,
                )?,
            );

            calculate_nullifiers_and_positions(
                sapling_final_tree_size,
                &scanning_keys.sapling,
                &incoming_sapling_outputs,
                &mut decrypted_note_data.sapling_nullifiers_and_positions,
            );
            calculate_nullifiers_and_positions(
                orchard_final_tree_size,
                &scanning_keys.orchard,
                &incoming_orchard_outputs,
                &mut decrypted_note_data.orchard_nullifiers_and_positions,
            );
            calculate_nullifiers_and_positions(
                ironwood_final_tree_size,
                &scanning_keys.ironwood,
                &incoming_ironwood_outputs,
                &mut decrypted_note_data.ironwood_nullifiers_and_positions,
            );

            sapling_final_tree_size +=
                transaction::shielded_output_count(transaction, ShieldedPool::Sapling);
            orchard_final_tree_size +=
                transaction::shielded_output_count(transaction, ShieldedPool::Orchard);
            ironwood_final_tree_size +=
                transaction::shielded_output_count(transaction, ShieldedPool::Ironwood);
        }

        // a checkpoint on every other block would be built, inserted and pruned from the shard tree for nothing.
        if checkpoint_heights.contains(&block_height) {
            set_checkpoint_retentions(
                block_height,
                &mut witness_data.sapling_leaves_and_retentions,
            );
            set_checkpoint_retentions(
                block_height,
                &mut witness_data.orchard_leaves_and_retentions,
            );
            set_checkpoint_retentions(
                block_height,
                &mut witness_data.ironwood_leaves_and_retentions,
            );
        }

        let wallet_block = WalletBlock::from_parts(WalletBlockParts {
            block_height,
            block_hash,
            prev_hash: block::get_compact_prev_hash(block),
            time: block.time,
            txids: block
                .vtx
                .iter()
                .map(transaction::get_compact_txid)
                .collect(),
            tree_bounds: TreeBounds {
                sapling_initial_tree_size,
                sapling_final_tree_size,
                orchard_initial_tree_size,
                orchard_final_tree_size,
                ironwood_initial_tree_size,
                ironwood_final_tree_size,
            },
        });

        check_tree_size(block, &wallet_block)?;

        wallet_blocks.insert(wallet_block.block_height(), wallet_block);
    }

    // transparent address discovery has already located all relevant transactions at or below the transparent scan
    // floor so only the transparent data of blocks above the floor is scanned.
    // compact blocks are in height order, verified by the continuity check.
    let transparent_scan_blocks = &compact_blocks[compact_blocks
        .partition_point(|block| block::get_compact_height(block) <= transparent_scan_floor)..];

    // collect the transparent inputs for spend detection
    let mut outpoints = BTreeMap::new();
    for block in transparent_scan_blocks {
        let block_height = block::get_compact_height(block);
        for transaction in &block.vtx {
            collect_outpoints_compact(&mut outpoints, block_height, transaction);
        }
    }

    // retry transparent compact block scanning until the gap limit has been satisfied
    let mut new_transparent_inuse_addresses = HashMap::new();
    let mut new_transparent_gap_addresses = HashMap::new();
    'gap: loop {
        let mut gap_addresses_in_use = BTreeSet::new();

        for block in transparent_scan_blocks {
            let block_height = block::get_compact_height(block);

            for transaction in &block.vtx {
                let txid = transaction::get_compact_txid(transaction);

                // check transparent outputs against inuse and gap addresses
                for output in transaction.vout.iter() {
                    let output = zcash_transparent::bundle::TxOut::new(
                        Zatoshis::from_u64(output.value)
                            .map_err(|_| ScanError::TransparentOutputInvalidValue(output.value))?,
                        script_from_bytes(output.script_pub_key.clone()),
                    );
                    if let Some(address) = output.recipient_address() {
                        let encoded_address =
                            keys::transparent::encode_address(consensus_parameters, address);
                        if let Some((_address, _key_id)) =
                            transparent_inuse_addresses.get_key_value(&encoded_address)
                        {
                            decrypted_scan_targets.insert(ScanTarget::internal(block_height, txid));
                        }
                        if let Some((_address, key_id)) =
                            transparent_gap_addresses.get_key_value(&encoded_address)
                        {
                            // NOTE: the new transparent in-use addresses do not need to be appended to the transparent
                            // in-use addresses in this loop as the scan target has already been added here
                            gap_addresses_in_use.insert(*key_id);
                            decrypted_scan_targets.insert(ScanTarget::internal(block_height, txid));
                        }
                    }
                }
            }
        }

        if gap_addresses_in_use.is_empty() {
            break 'gap;
        }

        for (account_id, ufvk) in ufvks.iter() {
            let Some(account_pubkey) = ufvk.p2pkh() else {
                continue;
            };

            for scope in [
                TransparentScope::External,
                TransparentScope::Internal,
                TransparentScope::Refund,
            ] {
                // TODO: collect as nonempty?
                let gap_addresses_in_use_scoped = gap_addresses_in_use
                    .iter()
                    .filter(|id| id.account_id() == *account_id && id.scope() == scope)
                    .collect::<Vec<_>>();

                if gap_addresses_in_use_scoped.is_empty() {
                    continue;
                }

                // NOTE: the `gap_addresses_in_use` cannot be used to determine the first gap address index as there is no
                // guarantee the first gap address is in use
                let lowest_gap_address_index = transparent_gap_addresses
                .values()
                .filter(|id| id.account_id() == *account_id && id.scope() == scope)
                .map(TransparentAddressId::address_index)
                .min()
                .expect(
                    "gap addresses must exist as some are guaranteed to be in use in this scope",
                );
                let highest_gap_address_index_in_use = gap_addresses_in_use_scoped
                    .last()
                    .expect("non-empty in this scope")
                    .address_index();
                let no_of_gap_addresses_in_use = highest_gap_address_index_in_use
                    .saturating_sub(lowest_gap_address_index.index())
                    .index()
                    + 1;
                // NOTE: if we saturating add `gap_limit` to directly find the first index to derive we will not error if
                // all addresses are already in use
                let mut address_index_for_derivation = lowest_gap_address_index
                    .saturating_add(transparent_gap_limit - 1)
                    .next()
                    .ok_or_else(|| ScanError::AllAddressesInUse)?;
                let highest_address_index_for_derivation = address_index_for_derivation
                    .index()
                    .saturating_add(no_of_gap_addresses_in_use - 1);
                loop {
                    // derive new gap address for each gap address in use
                    let new_gap_address_id =
                        TransparentAddressId::new(*account_id, scope, address_index_for_derivation);
                    let new_gap_address = keys::transparent::derive_address(
                        consensus_parameters,
                        account_pubkey,
                        new_gap_address_id,
                    )
                    .map_err(ScanError::TransparentAddressDerivationError)?;
                    transparent_gap_addresses.insert(new_gap_address.clone(), new_gap_address_id);
                    new_transparent_gap_addresses.insert(new_gap_address, new_gap_address_id);

                    // move the used gap address into inuse addresses
                    let new_inuse_address = transparent_gap_addresses
                        .iter()
                        .find(|(_address, id)| {
                            id.account_id() == *account_id
                                && id.scope() == scope
                                && id.address_index().index()
                                    == new_gap_address_id
                                        .address_index()
                                        .index()
                                        .checked_sub(transparent_gap_limit)
                                        .expect("new gap address index was derived directly from transparent gap addresses. should never underflow!")
                        })
                        .expect("new gap address index was derived directly from transparent gap addresses. should always exist!")
                        .0
                        .clone();
                    let new_inuse_address_entry = transparent_gap_addresses
                        .remove_entry(&new_inuse_address)
                        .expect("must exist in this scope!");
                    // a gap address derived during this scan is also moved if it is found in use
                    new_transparent_gap_addresses.remove(&new_inuse_address_entry.0);
                    new_transparent_inuse_addresses
                        .insert(new_inuse_address_entry.0, new_inuse_address_entry.1);

                    // increment the address index until we have derived all the new gap addresses
                    if address_index_for_derivation.index() < highest_address_index_for_derivation {
                        address_index_for_derivation = address_index_for_derivation
                            .next()
                            .ok_or_else(|| ScanError::AllAddressesInUse)?;
                    } else {
                        break;
                    }
                }
            }
        }
    }

    Ok(ScanData {
        nullifiers,
        outpoints,
        wallet_blocks,
        decrypted_scan_targets,
        decrypted_note_data,
        witness_data,
        new_transparent_inuse_addresses,
        new_transparent_gap_addresses,
    })
}

fn script_from_bytes(bytes: Vec<u8>) -> Script {
    let mut script = Script::default();
    script.0.0 = bytes;
    script
}

fn trial_decrypt<P>(
    consensus_parameters: &P,
    scanning_keys: &ScanningKeys,
    compact_blocks: &[protocol::CompactBlock],
    output_decryptions_in_batch: usize,
) -> Result<DecryptionBatchRunners<(), (), ()>, ScanError>
where
    P: consensus::Parameters + Send + 'static,
{
    let mut runners =
        DecryptionBatchRunners::<(), (), ()>::for_keys(output_decryptions_in_batch, scanning_keys);
    for block in compact_blocks {
        runners.add_block(consensus_parameters, block.clone())?;
    }
    runners.flush();

    Ok(runners)
}

/// Checks height and hash continuity of a load of compact blocks.
///
/// If available, also checks continuity with the blocks adjacent to the `compact_blocks` forming the start and end
/// seams of the scan ranges.
fn check_continuity(
    compact_blocks: &[protocol::CompactBlock],
    start_seam_block: Option<&WalletBlock>,
    end_seam_block: Option<&WalletBlock>,
) -> Result<(), ContinuityError> {
    let mut prev_height: Option<BlockHeight> = None;
    let mut prev_hash: Option<BlockHash> = None;

    if let Some(start_seam_block) = start_seam_block {
        prev_height = Some(start_seam_block.block_height());
        prev_hash = Some(start_seam_block.block_hash());
    }

    for block in compact_blocks {
        if let Some(prev_height) = prev_height
            && block::get_compact_height(block) != prev_height + 1
        {
            return Err(ContinuityError::HeightDiscontinuity {
                height: block::get_compact_height(block),
                previous_block_height: prev_height,
            });
        }

        if let Some(prev_hash) = prev_hash
            && block::get_compact_prev_hash(block) != prev_hash
        {
            return Err(ContinuityError::HashDiscontinuity {
                height: block::get_compact_height(block),
                prev_hash: block::get_compact_prev_hash(block),
                previous_block_hash: prev_hash,
            });
        }

        prev_height = Some(block::get_compact_height(block));
        prev_hash = Some(block::get_compact_hash(block));
    }

    if let Some(end_seam_block) = end_seam_block {
        let prev_height = prev_height.expect("compact blocks should not be empty");
        if end_seam_block.block_height() != prev_height + 1 {
            return Err(ContinuityError::HeightDiscontinuity {
                height: end_seam_block.block_height(),
                previous_block_height: prev_height,
            });
        }

        let prev_hash = prev_hash.expect("compact blocks should not be empty");
        if end_seam_block.prev_hash() != prev_hash {
            return Err(ContinuityError::HashDiscontinuity {
                height: end_seam_block.block_height(),
                prev_hash: end_seam_block.prev_hash(),
                previous_block_hash: prev_hash,
            });
        }
    }

    Ok(())
}

/// Checks every pool's commitment tree size against the chain.
///
/// A zero metadata size is also the protobuf default of a server that does
/// not report the pool.
fn check_tree_size(
    compact_block: &protocol::CompactBlock,
    wallet_block: &WalletBlock,
) -> Result<(), ScanError> {
    let Some(chain_metadata) = &compact_block.chain_metadata else {
        return Ok(());
    };
    let tree_bounds = wallet_block.tree_bounds();

    for (pool, metadata_size, calculated_size) in [
        (
            ShieldedPool::Sapling,
            chain_metadata.sapling_commitment_tree_size,
            tree_bounds.sapling_final_tree_size,
        ),
        (
            ShieldedPool::Orchard,
            chain_metadata.orchard_commitment_tree_size,
            tree_bounds.orchard_final_tree_size,
        ),
        (
            ShieldedPool::Ironwood,
            chain_metadata.ironwood_commitment_tree_size,
            tree_bounds.ironwood_final_tree_size,
        ),
    ] {
        if metadata_size == calculated_size {
            continue;
        }

        // block metadata omits a tree size of zero, so a zero tree size where the wallet has calculated a non-zero
        // tree size means the server does not report the tree size of this pool. rescanning would not resolve this.
        if metadata_size == 0 {
            return Err(ScanError::TreeSizeNotReported {
                shielded_protocol: PoolType::Shielded(pool),
                height: wallet_block.block_height(),
                calculated_size,
            });
        }

        return Err(ScanError::IncorrectTreeSize {
            shielded_protocol: PoolType::Shielded(pool),
            height: wallet_block.block_height(),
            block_metadata_size: metadata_size,
            calculated_size,
        });
    }

    Ok(())
}

/// Calculates nullifiers and positions of incoming decrypted outputs for a given compact transaction and insert into hash map
/// `tree_size` is the tree size of the corresponding shielded pool up to - and not including - the compact transaction
/// being processed
fn calculate_nullifiers_and_positions<D, K, Nf>(
    tree_size: u32,
    keys: &HashMap<KeyId, K>,
    incoming_decrypted_outputs: &HashMap<OutputId, DecryptedOutput<D, ()>>,
    nullifiers_and_positions: &mut HashMap<OutputId, (Nf, Position)>,
) where
    D: Domain,
    K: ScanningKeyOps<D, Nf>,
{
    for (output_id, incoming_output) in incoming_decrypted_outputs {
        let position = Position::from(u64::from(tree_size + output_id.output_index()));
        let key = keys
            .get(&incoming_output.ivk_tag)
            .expect("key should be available as it was used to decrypt output");
        let nullifier = key
            .nf(&incoming_output.note, position)
            .expect("only fvks currently supported");
        nullifiers_and_positions.insert(*output_id, (nullifier, position));
    }
}

// TODO: unify sapling and orchard leaf and retention fns
/// Calculates the sapling note commitment tree leaves and shardtree retentions for a given compact transaction
fn calculate_sapling_leaves_and_retentions<D: Domain>(
    outputs: &[protocol::CompactSaplingOutput],
    incoming_decrypted_outputs: &HashMap<OutputId, DecryptedOutput<D, ()>>,
) -> Result<Vec<(Node, Retention<BlockHeight>)>, ScanError> {
    let incoming_output_indexes = incoming_decrypted_outputs
        .keys()
        .copied()
        .map(|output_id| output_id.output_index())
        .collect::<Vec<_>>();

    if outputs.is_empty() {
        Ok(Vec::new())
    } else {
        let leaves_and_retentions = outputs
            .iter()
            .enumerate()
            .map(|(output_index, output)| {
                let note_commitment = get_compact_output_description(output)
                    .map_err(|_| ScanError::InvalidSaplingOutput)?
                    .cmu;
                let leaf = sapling_crypto::Node::from_cmu(&note_commitment);
                let decrypted: bool = incoming_output_indexes.contains(
                    &output_index
                        .try_into()
                        .expect("output indexes should be valid u32"),
                );
                let retention = if decrypted {
                    Retention::Marked
                } else {
                    Retention::Ephemeral
                };

                Ok((leaf, retention))
            })
            .collect::<Result<_, ScanError>>()?;

        Ok(leaves_and_retentions)
    }
}

// calculates the orchard note commitment tree leaves and shardtree retentions for a given compact transaction
fn calculate_orchard_leaves_and_retentions<D: Domain>(
    actions: &[protocol::CompactOrchardAction],
    incoming_decrypted_outputs: &HashMap<OutputId, DecryptedOutput<D, ()>>,
) -> Result<Vec<(MerkleHashOrchard, Retention<BlockHeight>)>, ScanError> {
    let incoming_output_indexes = incoming_decrypted_outputs
        .keys()
        .copied()
        .map(|output_id| output_id.output_index())
        .collect::<Vec<_>>();

    if actions.is_empty() {
        Ok(Vec::new())
    } else {
        let leaves_and_retentions = actions
            .iter()
            .enumerate()
            .map(|(output_index, output)| {
                let note_commitment = get_compact_action(output)
                    .map_err(|_| ScanError::InvalidOrchardAction)?
                    .cmx();
                let leaf = MerkleHashOrchard::from_cmx(&note_commitment);
                let decrypted: bool = incoming_output_indexes.contains(
                    &output_index
                        .try_into()
                        .expect("output indexes should be valid u32"),
                );
                let retention = if decrypted {
                    Retention::Marked
                } else {
                    Retention::Ephemeral
                };

                Ok((leaf, retention))
            })
            .collect::<Result<_, ScanError>>()?;

        Ok(leaves_and_retentions)
    }
}

pub(crate) async fn calculate_block_tree_bounds(
    consensus_parameters: &impl consensus::Parameters,
    fetch_request_sender: mpsc::UnboundedSender<FetchRequest>,
    compact_block: &protocol::CompactBlock,
) -> Result<TreeBounds, ServerError> {
    let (sapling_final_tree_size, orchard_final_tree_size, ironwood_final_tree_size) =
        if let Some(chain_metadata) = compact_block.chain_metadata {
            (
                chain_metadata.sapling_commitment_tree_size,
                chain_metadata.orchard_commitment_tree_size,
                chain_metadata.ironwood_commitment_tree_size,
            )
        } else {
            let sapling_activation_height = consensus_parameters
                .activation_height(consensus::NetworkUpgrade::Sapling)
                .expect("should have some sapling activation height");

            match block::get_compact_height(compact_block).cmp(&sapling_activation_height) {
                cmp::Ordering::Greater => {
                    let frontiers = client::get_frontiers(
                        fetch_request_sender.clone(),
                        consensus_parameters,
                        block::get_compact_height(compact_block),
                    )
                    .await?;
                    (
                        frontiers
                            .final_sapling_tree()
                            .tree_size()
                            .try_into()
                            .expect("should not be more than 2^32 note commitments in the tree!"),
                        frontiers
                            .final_orchard_tree()
                            .tree_size()
                            .try_into()
                            .expect("should not be more than 2^32 note commitments in the tree!"),
                        frontiers
                            .final_ironwood_tree()
                            .tree_size()
                            .try_into()
                            .expect("should not be more than 2^32 note commitments in the tree!"),
                    )
                }
                cmp::Ordering::Equal => (0, 0, 0),
                cmp::Ordering::Less => panic!("pre-sapling not supported!"),
            }
        };

    let sapling_output_count = block::shielded_output_count(compact_block, ShieldedPool::Sapling);
    let orchard_output_count = block::shielded_output_count(compact_block, ShieldedPool::Orchard);
    let ironwood_output_count = block::shielded_output_count(compact_block, ShieldedPool::Ironwood);

    Ok(TreeBounds {
        sapling_initial_tree_size: sapling_final_tree_size.saturating_sub(sapling_output_count),
        sapling_final_tree_size,
        orchard_initial_tree_size: orchard_final_tree_size.saturating_sub(orchard_output_count),
        orchard_final_tree_size,
        ironwood_initial_tree_size: ironwood_final_tree_size.saturating_sub(ironwood_output_count),
        ironwood_final_tree_size,
    })
}

fn set_checkpoint_retentions<L>(
    block_height: BlockHeight,
    leaves_and_retentions: &mut [(L, Retention<BlockHeight>)],
) {
    if let Some((_leaf, retention)) = leaves_and_retentions.last_mut() {
        match retention {
            Retention::Marked => {
                *retention = Retention::Checkpoint {
                    id: block_height,
                    marking: Marking::Marked,
                };
            }
            Retention::Ephemeral => {
                *retention = Retention::Checkpoint {
                    id: block_height,
                    marking: Marking::None,
                };
            }
            // NOTE: if there are no outputs in the block, this last retention will be a checkpoint and nothing will need to be mutated.
            _ => (),
        }
    }
}

#[cfg(test)]
mod tests {
    use orchard::note_encryption as orchard_encryption;
    use sapling_crypto::note_encryption as sapling_encryption;
    use zcash_primitives::transaction::TxId;

    use super::*;

    fn wallet_block_with_ironwood_size(size: u32) -> WalletBlock {
        WalletBlock::from_parts(WalletBlockParts {
            block_height: BlockHeight::from_u32(100),
            block_hash: BlockHash([1; 32]),
            prev_hash: BlockHash([0; 32]),
            time: 0,
            txids: vec![],
            tree_bounds: TreeBounds {
                sapling_initial_tree_size: 10,
                sapling_final_tree_size: 10,
                orchard_initial_tree_size: 10,
                orchard_final_tree_size: 10,
                ironwood_initial_tree_size: size,
                ironwood_final_tree_size: size,
            },
        })
    }

    fn compact_block_with_ironwood_size(size: u32) -> protocol::CompactBlock {
        protocol::CompactBlock {
            height: 100,
            hash: vec![1; 32],
            prev_hash: vec![0; 32],
            time: 0,
            header: vec![],
            vtx: vec![],
            chain_metadata: Some(protocol::ChainMetadata {
                sapling_commitment_tree_size: 10,
                orchard_commitment_tree_size: 10,
                ironwood_commitment_tree_size: size,
            }),
        }
    }

    /// A server actively serving ironwood metadata (nonzero) that disagrees
    /// with the wallet's own nonzero calculation is corruption, not the
    /// known "server does not report the ironwood tree size" case (metadata
    /// zero).
    /// Validation must reject it exactly as it does for sapling and orchard.
    #[test]
    fn nonzero_ironwood_tree_size_mismatch_is_rejected() {
        let compact_block = compact_block_with_ironwood_size(999);
        let wallet_block = wallet_block_with_ironwood_size(7);
        assert!(matches!(
            check_tree_size(&compact_block, &wallet_block),
            Err(ScanError::IncorrectTreeSize {
                height: _,
                shielded_protocol: PoolType::Shielded(ShieldedPool::Ironwood),
                ..
            })
        ));
    }

    /// A placeholder action that parses but decrypts to nothing: enough to
    /// be counted by the scanner without building a real note.
    fn compact_ironwood_action() -> protocol::CompactOrchardAction {
        protocol::CompactOrchardAction {
            nullifier: vec![0; NULLIFIER_BYTES],
            cmx: vec![0; COMMITMENT_BYTES],
            ephemeral_key: vec![0; EPHEMERAL_KEY_BYTES],
            ciphertext: vec![0; COMPACT_CIPHERTEXT_BYTES],
        }
    }

    const NULLIFIER_BYTES: usize = 32;
    const COMMITMENT_BYTES: usize = 32;
    const EPHEMERAL_KEY_BYTES: usize = 32;
    const COMPACT_CIPHERTEXT_BYTES: usize = 52;
    const NOT_A_FIELD_ELEMENT: [u8; COMMITMENT_BYTES] = [u8::MAX; COMMITMENT_BYTES];

    fn compact_sapling_output() -> protocol::CompactSaplingOutput {
        protocol::CompactSaplingOutput {
            cmu: vec![0; COMMITMENT_BYTES],
            ephemeral_key: vec![0; EPHEMERAL_KEY_BYTES],
            ciphertext: vec![0; COMPACT_CIPHERTEXT_BYTES],
        }
    }

    fn sapling_leaves_of(output: protocol::CompactSaplingOutput) -> Result<usize, ScanError> {
        calculate_sapling_leaves_and_retentions::<sapling_encryption::SaplingDomain>(
            &[output],
            &HashMap::new(),
        )
        .map(|leaves| leaves.len())
    }

    fn orchard_leaves_of(action: protocol::CompactOrchardAction) -> Result<usize, ScanError> {
        calculate_orchard_leaves_and_retentions::<orchard_encryption::OrchardDomain>(
            &[action],
            &HashMap::new(),
        )
        .map(|leaves| leaves.len())
    }

    #[test]
    fn a_sapling_output_is_invalid_when_its_commitment_is_outside_the_field() {
        assert!(sapling_leaves_of(compact_sapling_output()).is_ok());
        assert!(matches!(
            sapling_leaves_of(protocol::CompactSaplingOutput {
                cmu: NOT_A_FIELD_ELEMENT.to_vec(),
                ..compact_sapling_output()
            }),
            Err(ScanError::InvalidSaplingOutput)
        ));
    }

    #[test]
    fn an_orchard_action_is_invalid_when_its_nullifier_is_not_32_bytes() {
        let mut short_nullifier = compact_ironwood_action();
        short_nullifier.nullifier.pop();

        assert!(orchard_leaves_of(compact_ironwood_action()).is_ok());
        assert!(matches!(
            orchard_leaves_of(short_nullifier),
            Err(ScanError::InvalidOrchardAction)
        ));
    }

    fn block_with_served_ironwood_actions(
        action_count: usize,
        metadata_ironwood_size: u32,
    ) -> protocol::CompactBlock {
        protocol::CompactBlock {
            height: 100,
            hash: vec![1; 32],
            prev_hash: vec![0; 32],
            time: 0,
            header: vec![],
            vtx: vec![protocol::CompactTx {
                index: 0,
                txid: vec![3; 32],
                fee: 0,
                spends: vec![],
                outputs: vec![],
                actions: vec![],
                ironwood_actions: (0..action_count)
                    .map(|_| compact_ironwood_action())
                    .collect(),
                vin: vec![],
                vout: vec![],
            }],
            chain_metadata: Some(protocol::ChainMetadata {
                sapling_commitment_tree_size: 10,
                orchard_commitment_tree_size: 10,
                ironwood_commitment_tree_size: metadata_ironwood_size,
            }),
        }
    }

    fn initial_scan_data(ironwood_initial_tree_size: u32) -> InitialScanData {
        InitialScanData {
            start_seam_block: None,
            end_seam_block: None,
            sapling_initial_tree_size: 10,
            orchard_initial_tree_size: 10,
            ironwood_initial_tree_size,
        }
    }

    /// A block's calculated tree size is the scan baseline plus every output
    /// served on the wire, for ironwood exactly as for orchard.
    #[test]
    fn ironwood_calculated_size_counts_served_actions() {
        let scan_data = scan_compact_blocks(
            vec![block_with_served_ironwood_actions(5, 105)],
            &zcash_protocol::consensus::MAIN_NETWORK,
            &HashMap::new(),
            initial_scan_data(100),
            100,
            HashMap::new(),
            HashMap::new(),
            10,
            BlockHeight::from_u32(0),
            &BTreeSet::new(),
        )
        .unwrap();

        let tree_bounds = scan_data
            .wallet_blocks
            .values()
            .next()
            .unwrap()
            .tree_bounds();
        assert_eq!(tree_bounds.ironwood_initial_tree_size, 100);
        assert_eq!(tree_bounds.ironwood_final_tree_size, 105);
    }

    /// A leaf checkpoint is placed on the last note commitment of a checkpoint height and on no other block.
    #[test]
    fn checkpoints_are_placed_on_the_checkpoint_heights_only() {
        let first = block_with_served_ironwood_actions(5, 105);
        let mut second = block_with_served_ironwood_actions(5, 110);
        second.height = 101;
        second.hash = vec![2; 32];
        second.prev_hash = first.hash.clone();
        second.vtx[0].txid = vec![4; 32];

        let scan_data = scan_compact_blocks(
            vec![first, second],
            &zcash_protocol::consensus::MAIN_NETWORK,
            &HashMap::new(),
            initial_scan_data(100),
            100,
            HashMap::new(),
            HashMap::new(),
            10,
            BlockHeight::from_u32(0),
            &BTreeSet::from([BlockHeight::from_u32(101)]),
        )
        .unwrap();

        let retentions = scan_data
            .witness_data
            .ironwood_leaves_and_retentions
            .iter()
            .map(|(_, retention)| *retention)
            .collect::<Vec<_>>();
        assert_eq!(retentions.len(), 10);
        assert_eq!(retentions[4], Retention::Ephemeral);
        assert_eq!(
            retentions[9],
            Retention::Checkpoint {
                id: BlockHeight::from_u32(101),
                marking: Marking::None,
            }
        );
    }

    /// A baseline understating the true tree size below the range must fail
    /// the scan at the first served action, escaping the metadata-zero
    /// tolerance. Note positions and witnesses derive from the same
    /// baseline, so scanning past the mismatch would corrupt them silently.
    #[test]
    fn understated_ironwood_baseline_is_rejected() {
        let result = scan_compact_blocks(
            vec![block_with_served_ironwood_actions(5, 105)],
            &zcash_protocol::consensus::MAIN_NETWORK,
            &HashMap::new(),
            initial_scan_data(0),
            100,
            HashMap::new(),
            HashMap::new(),
            10,
            BlockHeight::from_u32(0),
            &BTreeSet::new(),
        );

        assert!(matches!(
            result,
            Err(ScanError::IncorrectTreeSize {
                height: _,
                shielded_protocol: PoolType::Shielded(ShieldedPool::Ironwood),
                block_metadata_size: 105,
                calculated_size: 5,
            })
        ));
    }

    fn block_with_served_orchard_actions(
        action_count: usize,
        metadata_orchard_size: u32,
    ) -> protocol::CompactBlock {
        let mut compact_block = block_with_served_ironwood_actions(0, 10);
        compact_block.vtx[0].actions = (0..action_count)
            .map(|_| compact_ironwood_action())
            .collect();
        compact_block
            .chain_metadata
            .as_mut()
            .expect("the helper always builds metadata")
            .orchard_commitment_tree_size = metadata_orchard_size;
        compact_block
    }

    /// A wallet whose history never tracked a pool records no tree for it,
    /// so its blocks report zero where the chain reports a populated tree.
    /// That is the wallet's record failing to account for the chain, and it
    /// must be named rather than tolerated: tolerating it leaves the notes
    /// in that history undetected and the balance understating the wallet.
    #[test]
    fn untracked_pool_history_is_rejected() {
        let compact_block = compact_block_with_ironwood_size(1354);
        let wallet_block = wallet_block_with_ironwood_size(0);

        assert!(matches!(
            check_tree_size(&compact_block, &wallet_block),
            Err(ScanError::IncorrectTreeSize {
                height: _,
                shielded_protocol: PoolType::Shielded(ShieldedPool::Ironwood),
                block_metadata_size: 1354,
                calculated_size: 0,
            })
        ));
    }

    /// The same reasoning, for a pool that activated long before this build:
    /// nothing about it depends on which pool is newest, on an activation
    /// height, or on a network.
    #[test]
    fn untracked_pool_history_is_rejected_for_every_pool() {
        let compact_block = block_with_served_orchard_actions(0, 1354);
        let wallet_block = wallet_block_with_ironwood_size(10);

        assert!(matches!(
            check_tree_size(&compact_block, &wallet_block),
            Err(ScanError::IncorrectTreeSize {
                height: _,
                shielded_protocol: PoolType::Shielded(ShieldedPool::Orchard),
                block_metadata_size: 1354,
                calculated_size: 10,
            })
        ));
    }

    /// A server that does not report a pool's tree size leaves it at zero
    /// while the block still carries that pool's outputs. The wallet's own
    /// record is not at fault, so rather than reopening the pool's history
    /// for a rescan that would never resolve it, the scan fails with an error
    /// naming the unreported pool.
    #[test]
    fn an_unreported_tree_size_fails_the_scan() {
        let compact_block = block_with_served_ironwood_actions(5, 0);
        let wallet_block = wallet_block_with_ironwood_size(5);

        assert!(matches!(
            check_tree_size(&compact_block, &wallet_block),
            Err(ScanError::TreeSizeNotReported {
                shielded_protocol: PoolType::Shielded(ShieldedPool::Ironwood),
                calculated_size: 5,
                ..
            })
        ));
    }

    /// The wallet's count is cumulative, so against a non-reporting server
    /// the mismatch persists onto blocks that serve no outputs of their own.
    #[test]
    fn an_unreported_tree_size_fails_the_scan_on_blocks_without_outputs() {
        let compact_block = block_with_served_ironwood_actions(0, 0);
        let wallet_block = wallet_block_with_ironwood_size(7);

        assert!(matches!(
            check_tree_size(&compact_block, &wallet_block),
            Err(ScanError::TreeSizeNotReported {
                shielded_protocol: PoolType::Shielded(ShieldedPool::Ironwood),
                calculated_size: 7,
                ..
            })
        ));
    }

    /// Block metadata omits a tree size of zero, as at the ironwood activation
    /// block where the tree is still empty. A zero where the wallet also
    /// calculates zero is an empty tree, not an unreported one.
    #[test]
    fn an_empty_tree_is_not_an_unreported_tree_size() {
        let compact_block = block_with_served_ironwood_actions(0, 0);
        let wallet_block = wallet_block_with_ironwood_size(0);

        assert!(check_tree_size(&compact_block, &wallet_block).is_ok());
    }

    const GAP_LIMIT: u32 = 3;

    fn transparent_test_ufvk() -> UnifiedFullViewingKey {
        zcash_keys::keys::UnifiedSpendingKey::from_seed(
            &zcash_protocol::consensus::MAIN_NETWORK,
            &[7; 32],
            AccountId::ZERO,
        )
        .expect("a 32 byte seed derives a spending key")
        .to_unified_full_viewing_key()
    }

    fn external_address(
        ufvk: &UnifiedFullViewingKey,
        index: u32,
    ) -> zcash_transparent::address::TransparentAddress {
        use zcash_keys::keys::transparent::IncomingViewingKey as _;

        ufvk.p2pkh()
            .expect("the test key has a transparent component")
            .derive_external_ivk()
            .unwrap()
            .derive_address(
                zcash_keys::keys::transparent::NonHardenedChildIndex::from_index(index).expect(
                    "these tests pass single-digit indexes, which lie below 2^31 and so are non-hardened",
                ),
            )
            .unwrap()
    }

    /// The address map the scanner expects, keyed by encoded address, for the given external indexes.
    fn external_addresses(
        ufvk: &UnifiedFullViewingKey,
        indexes: impl IntoIterator<Item = u32>,
    ) -> HashMap<String, TransparentAddressId> {
        indexes
            .into_iter()
            .map(|index| {
                (
                    keys::transparent::encode_address(
                        &zcash_protocol::consensus::MAIN_NETWORK,
                        external_address(ufvk, index),
                    ),
                    TransparentAddressId::new(
                        AccountId::ZERO,
                        TransparentScope::External,
                        zcash_keys::keys::transparent::NonHardenedChildIndex::from_index(index).expect(
                            "these tests pass single-digit indexes, which lie below 2^31 and so are non-hardened",
                        ),
                    ),
                )
            })
            .collect()
    }

    /// A block with one transaction paying the external address at `index`.
    fn block_funding_external_address(
        ufvk: &UnifiedFullViewingKey,
        height: u64,
        index: u32,
    ) -> protocol::CompactBlock {
        let script = Script::from(external_address(ufvk, index).script());
        let mut compact_block = block_with_served_ironwood_actions(0, 10);
        compact_block.height = height;
        compact_block.vtx[0].vout = vec![protocol::TxOut {
            value: 100_000,
            script_pub_key: script.0.0,
        }];
        compact_block
    }

    fn scan_block(
        ufvk: &UnifiedFullViewingKey,
        compact_block: protocol::CompactBlock,
        inuse_addresses: &HashMap<String, TransparentAddressId>,
        gap_addresses: &HashMap<String, TransparentAddressId>,
    ) -> ScanData {
        scan_block_above_floor(
            ufvk,
            compact_block,
            inuse_addresses,
            gap_addresses,
            BlockHeight::from_u32(0),
        )
    }

    fn scan_block_above_floor(
        ufvk: &UnifiedFullViewingKey,
        compact_block: protocol::CompactBlock,
        inuse_addresses: &HashMap<String, TransparentAddressId>,
        gap_addresses: &HashMap<String, TransparentAddressId>,
        transparent_scan_floor: BlockHeight,
    ) -> ScanData {
        scan_compact_blocks(
            vec![compact_block],
            &zcash_protocol::consensus::MAIN_NETWORK,
            &HashMap::from([(AccountId::ZERO, ufvk.clone())]),
            initial_scan_data(10),
            100,
            inuse_addresses.clone(),
            gap_addresses.clone(),
            GAP_LIMIT,
            transparent_scan_floor,
            &BTreeSet::new(),
        )
        .unwrap()
    }

    /// Funding a gap address moves it, and every gap address below it, to in-use, and derives new gap addresses
    /// so the gap limit is kept past the highest address in use. The new gap addresses are then used to scan
    /// the next block, so an address just past the gap is not found and the last address in the gap is.
    #[test]
    fn gap_addresses_move_to_inuse_and_are_replaced() {
        let ufvk = transparent_test_ufvk();
        let mut inuse_addresses = external_addresses(&ufvk, [0]);
        let mut gap_addresses = external_addresses(&ufvk, 1..=3);

        // fund index 3 only: the unfunded 1 and 2 move to in-use with it
        let block_a = block_funding_external_address(&ufvk, 100, 3);
        let scan_data = scan_block(&ufvk, block_a, &inuse_addresses, &gap_addresses);
        assert_eq!(
            scan_data.new_transparent_inuse_addresses,
            external_addresses(&ufvk, 1..=3)
        );
        assert_eq!(
            scan_data.new_transparent_gap_addresses,
            external_addresses(&ufvk, 4..=6)
        );
        assert_eq!(scan_data.decrypted_scan_targets.len(), 1);
        inuse_addresses.extend(scan_data.new_transparent_inuse_addresses);
        gap_addresses = scan_data.new_transparent_gap_addresses;

        // fund index 7, one past the gap: nothing is found and the gap is unchanged
        let block_b = block_funding_external_address(&ufvk, 101, 7);
        let scan_data = scan_block(&ufvk, block_b, &inuse_addresses, &gap_addresses);
        assert!(scan_data.new_transparent_inuse_addresses.is_empty());
        assert!(scan_data.new_transparent_gap_addresses.is_empty());
        assert!(scan_data.decrypted_scan_targets.is_empty());

        // fund index 6, the last address in the gap: 4 to 6 move to in-use
        let block_c = block_funding_external_address(&ufvk, 102, 6);
        let scan_data = scan_block(&ufvk, block_c, &inuse_addresses, &gap_addresses);
        assert_eq!(
            scan_data.new_transparent_inuse_addresses,
            external_addresses(&ufvk, 4..=6)
        );
        assert_eq!(
            scan_data.new_transparent_gap_addresses,
            external_addresses(&ufvk, 7..=9)
        );
        assert_eq!(scan_data.decrypted_scan_targets.len(), 1);
        inuse_addresses.extend(scan_data.new_transparent_inuse_addresses);
        assert_eq!(inuse_addresses, external_addresses(&ufvk, 0..=6));
    }

    /// Only the gap addresses derived by the scan are returned. The gap addresses above the highest address found
    /// in use are already held by the scanner.
    #[test]
    fn new_gap_addresses_are_the_derived_addresses() {
        let ufvk = transparent_test_ufvk();
        let inuse_addresses = external_addresses(&ufvk, [0]);
        let gap_addresses = external_addresses(&ufvk, 1..=3);

        let block = block_funding_external_address(&ufvk, 100, 1);
        let scan_data = scan_block(&ufvk, block, &inuse_addresses, &gap_addresses);
        assert_eq!(
            scan_data.new_transparent_inuse_addresses,
            external_addresses(&ufvk, [1])
        );
        assert_eq!(
            scan_data.new_transparent_gap_addresses,
            external_addresses(&ufvk, [4])
        );
    }

    /// A gap address derived by the scan and then found in use by the same scan is returned as in-use only.
    #[test]
    fn derived_gap_addresses_found_in_use_are_new_inuse_addresses() {
        let ufvk = transparent_test_ufvk();
        let inuse_addresses = external_addresses(&ufvk, [0]);
        let gap_addresses = external_addresses(&ufvk, 1..=3);

        // index 5 is only a gap address once funding index 3 has derived 4 to 6
        let mut block = block_funding_external_address(&ufvk, 100, 3);
        let funding_past_gap = block_funding_external_address(&ufvk, 100, 5).vtx.remove(0);
        block.vtx[0].vout.extend(funding_past_gap.vout);
        let scan_data = scan_block(&ufvk, block, &inuse_addresses, &gap_addresses);
        assert_eq!(
            scan_data.new_transparent_inuse_addresses,
            external_addresses(&ufvk, 1..=5)
        );
        assert_eq!(
            scan_data.new_transparent_gap_addresses,
            external_addresses(&ufvk, 6..=8)
        );
    }

    /// Only the transparent inputs of blocks above the transparent scan floor are collected, as transparent address
    /// discovery has already located all relevant transactions at or below the floor.
    #[test]
    fn outpoints_only_collected_above_transparent_scan_floor() {
        fn block_spending_outpoint(
            height: u64,
            hash: u8,
            prevout_txid: [u8; 32],
        ) -> protocol::CompactBlock {
            let mut compact_block = block_with_served_ironwood_actions(0, 10);
            compact_block.height = height;
            compact_block.hash = vec![hash; 32];
            compact_block.prev_hash = vec![hash - 1; 32];
            compact_block.vtx[0].txid = vec![hash + 10; 32];
            compact_block.vtx[0].vin = vec![protocol::CompactTxIn {
                prevout_txid: prevout_txid.to_vec(),
                prevout_index: 0,
            }];
            compact_block
        }

        let scan_data = scan_compact_blocks(
            vec![
                block_spending_outpoint(100, 1, [20; 32]),
                block_spending_outpoint(101, 2, [21; 32]),
            ],
            &zcash_protocol::consensus::MAIN_NETWORK,
            &HashMap::new(),
            initial_scan_data(10),
            100,
            HashMap::new(),
            HashMap::new(),
            GAP_LIMIT,
            BlockHeight::from_u32(100),
            &BTreeSet::new(),
        )
        .unwrap();

        assert_eq!(
            scan_data.outpoints.into_iter().collect::<Vec<_>>(),
            vec![(
                OutputId::new(TxId::from_bytes([21; 32]), 0),
                ScanTarget::internal(BlockHeight::from_u32(101), TxId::from_bytes([12; 32])),
            )]
        );
    }

    /// Transparent outputs of blocks at or below the transparent scan floor are not checked against the in-use and
    /// gap addresses, as transparent address discovery has already located all relevant transactions at or below the
    /// floor. The same blocks are scanned above the floor to show the outputs would otherwise be found.
    #[test]
    fn transparent_outputs_only_scanned_above_transparent_scan_floor() {
        let ufvk = transparent_test_ufvk();
        let inuse_addresses = external_addresses(&ufvk, [0]);
        let gap_addresses = external_addresses(&ufvk, 1..=3);

        for (index, expected_new_inuse_addresses) in
            [(0, HashMap::new()), (2, external_addresses(&ufvk, 1..=2))]
        {
            let scan_data = scan_block_above_floor(
                &ufvk,
                block_funding_external_address(&ufvk, 100, index),
                &inuse_addresses,
                &gap_addresses,
                BlockHeight::from_u32(100),
            );
            assert!(scan_data.decrypted_scan_targets.is_empty());
            assert!(scan_data.new_transparent_inuse_addresses.is_empty());
            assert!(scan_data.new_transparent_gap_addresses.is_empty());

            let scan_data = scan_block_above_floor(
                &ufvk,
                block_funding_external_address(&ufvk, 100, index),
                &inuse_addresses,
                &gap_addresses,
                BlockHeight::from_u32(99),
            );
            assert_eq!(scan_data.decrypted_scan_targets.len(), 1);
            assert_eq!(
                scan_data.new_transparent_inuse_addresses,
                expected_new_inuse_addresses
            );
        }
    }
}
