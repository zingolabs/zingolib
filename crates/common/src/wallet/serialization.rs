//! Serialization and de-serialization of wallet structs in [`crate::wallet`] including utilities.

use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Read, Write},
    ops::Range,
};

use byteorder::{LittleEndian, ReadBytesExt, WriteBytesExt};

use incrementalmerkletree::{Hashable, Position};
use shardtree::{
    LocatedPrunableTree, ShardTree,
    store::{Checkpoint, ShardStore, TreeState, memory::MemoryShardStore},
};
use zcash_client_backend::serialization::shardtree::{read_shard, write_shard};
use zcash_encoding::{Optional, Vector};
use zcash_keys::address::UnifiedAddress;
use zcash_keys::keys::transparent::NonHardenedChildIndex;
use zcash_primitives::{
    block::BlockHash,
    merkle_tree::HashSer,
    transaction::{
        Transaction, TxId,
        components::transparent::{read_script, write_script},
    },
};
use zcash_protocol::{
    consensus::{self, BlockHeight, H0},
    memo::Memo,
    value::Zatoshis,
};
use zcash_transparent::bundle::{TxOut, pq};

use crate::{
    engine::{KeyIdOps, ScanTargetOps, ScanTargetOrigin},
    keys::{
        KeyId,
        transparent::{TransparentAddressId, TransparentScope},
    },
    serialization::read_version,
    status::ConfirmationStatus,
    sync::{InitialSyncState, ScanPriority, ScanRange, SyncState},
    wallet::{ScanTarget, ScanTargetPools},
};

use super::{
    IronwoodNote, KeyIdInterface, NullifierMap, OnChainTransparentOutput, OrchardNote,
    OutgoingIronwoodNote, OutgoingNote, OutgoingNoteInterface, OutgoingOrchardNote,
    OutgoingSaplingNote, OutputId, OutputInterface, SHARDTREE_CHECKPOINT_ROLLING_WINDOW_SIZE,
    SaplingNote, ShardTrees, TransactionRecord, TransparentOutput, TreeBounds, WalletBlock,
    WalletNote,
};

const SAPLING_RSEED: &str = "Sapling random seed";
const ORCHARD_ADDRESS: &str = "Orchard address";
const ORCHARD_RHO: &str = "Orchard rho";
const ORCHARD_RSEED: &str = "Orchard random seed";
const ORCHARD_NULLIFIER: &str = "Orchard nullifier";
const ORCHARD_NOTE: &str = "Orchard note";

fn decoded<T>(value: Option<T>, what: &str) -> std::io::Result<T> {
    value.ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("the serialized bytes hold no valid {what}"),
        )
    })
}

fn read_unified_address<R: Read>(
    reader: R,
    consensus_parameters: &impl consensus::Parameters,
) -> std::io::Result<UnifiedAddress> {
    let encoded_address = read_string(reader)?;
    UnifiedAddress::decode(consensus_parameters, &encoded_address)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}
fn read_string<R: Read>(mut reader: R) -> std::io::Result<String> {
    let str_len = reader.read_u64::<LittleEndian>()?;
    let mut str_bytes = vec![0; str_len as usize];
    reader.read_exact(&mut str_bytes)?;

    String::from_utf8(str_bytes)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))
}

pub fn write_string<W: Write>(mut writer: W, str: &str) -> std::io::Result<()> {
    writer.write_u64::<LittleEndian>(str.len() as u64)?;
    writer.write_all(str.as_bytes())
}

impl ScanTarget {
    fn serialized_version() -> u8 {
        // Version 1 makes the txid optional, and replaces the narrow scan area flag with the pools the target's
        // transaction holds notes of and the target's origin.
        1
    }

    const INTERNAL_ORIGIN: u8 = 0;
    const EXTERNAL_ORIGIN: u8 = 1;

    /// Deserialize into `reader`
    pub fn read<R: Read>(mut reader: R) -> std::io::Result<Self> {
        let version = read_version(&mut reader, "ScanTarget", Self::serialized_version())?;
        let block_height = BlockHeight::from_u32(reader.read_u32::<LittleEndian>()?);
        if version == 0 {
            // a version 0 target without a particular transaction carried a zero txid, and its narrow scan area
            // flag is dropped, as the narrow area is now the default. the origin is not recorded, and a version 0
            // target is taken as external, so a transaction the server does not serve drops it.
            let txid = TxId::read(&mut reader)?;
            let _narrow_scan_area = reader.read_u8()?;
            return Ok(Self::new(
                block_height,
                (txid != TxId::from_bytes([0; 32])).then_some(txid),
            ));
        }
        let txid = Optional::read(&mut reader, TxId::read)?;
        let pools = ScanTargetPools::from_bits(reader.read_u8()?).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "scan target names a shielded pool this version does not know",
            )
        })?;
        let origin = match reader.read_u8()? {
            Self::INTERNAL_ORIGIN => ScanTargetOrigin::Internal,
            Self::EXTERNAL_ORIGIN => ScanTargetOrigin::External,
            unknown => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("unknown scan target origin {unknown}"),
                ));
            }
        };

        Ok(Self {
            block_height,
            txid,
            pools,
            origin,
        })
    }

    /// Serialize into `writer`
    pub fn write<W: Write>(&self, writer: &mut W) -> std::io::Result<()> {
        writer.write_u8(Self::serialized_version())?;
        writer.write_u32::<LittleEndian>(self.block_height().into())?;
        Optional::write(&mut *writer, self.txid(), |w, txid| txid.write(w))?;
        writer.write_u8(self.pools().bits())?;
        writer.write_u8(match self.origin() {
            ScanTargetOrigin::Internal => Self::INTERNAL_ORIGIN,
            ScanTargetOrigin::External => Self::EXTERNAL_ORIGIN,
        })
    }
}

impl TreeBounds {
    fn serialized_version() -> u8 {
        // Version 1 appends the ironwood tree sizes.
        1
    }

    /// Deserialize into `reader`
    pub fn read<R: Read>(mut reader: R) -> std::io::Result<Self> {
        let version = read_version(&mut reader, "TreeBounds", Self::serialized_version())?;
        let sapling_initial_tree_size = reader.read_u32::<LittleEndian>()?;
        let sapling_final_tree_size = reader.read_u32::<LittleEndian>()?;
        let orchard_initial_tree_size = reader.read_u32::<LittleEndian>()?;
        let orchard_final_tree_size = reader.read_u32::<LittleEndian>()?;
        let (ironwood_initial_tree_size, ironwood_final_tree_size) = if version >= 1 {
            (
                reader.read_u32::<LittleEndian>()?,
                reader.read_u32::<LittleEndian>()?,
            )
        } else {
            (0, 0)
        };

        Ok(Self {
            sapling_initial_tree_size,
            sapling_final_tree_size,
            orchard_initial_tree_size,
            orchard_final_tree_size,
            ironwood_initial_tree_size,
            ironwood_final_tree_size,
        })
    }

    /// Serialize into `writer`
    pub fn write<W: Write>(&self, writer: &mut W) -> std::io::Result<()> {
        writer.write_u8(Self::serialized_version())?;
        writer.write_u32::<LittleEndian>(self.sapling_initial_tree_size)?;
        writer.write_u32::<LittleEndian>(self.sapling_final_tree_size)?;
        writer.write_u32::<LittleEndian>(self.orchard_initial_tree_size)?;
        writer.write_u32::<LittleEndian>(self.orchard_final_tree_size)?;
        writer.write_u32::<LittleEndian>(self.ironwood_initial_tree_size)?;
        writer.write_u32::<LittleEndian>(self.ironwood_final_tree_size)
    }
}

impl NullifierMap {
    fn serialized_version() -> u8 {
        // Version 2 appends the ironwood nullifier map.
        2
    }

    /// Deserialize into `reader`
    pub fn read<R: Read>(mut reader: R) -> std::io::Result<Self> {
        let version = read_version(&mut reader, "NullifierMap", Self::serialized_version())?;
        let sapling = Vector::read(&mut reader, |r| {
            let mut nullifier_bytes = [0u8; 32];
            r.read_exact(&mut nullifier_bytes)?;
            let nullifier =
                sapling_crypto::Nullifier::from_slice(&nullifier_bytes).map_err(|e| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("failed to read nullifier. {e}"),
                    )
                })?;
            let scan_target = if version >= 1 {
                ScanTarget::read(r)?
            } else {
                let block_height = BlockHeight::from_u32(r.read_u32::<LittleEndian>()?);
                let txid = TxId::read(r)?;

                ScanTarget::internal(block_height, txid)
            };

            Ok((nullifier, scan_target))
        })?
        .into_iter()
        .collect::<BTreeMap<_, _>>();

        let orchard = Vector::read(&mut reader, |r| {
            let mut nullifier_bytes = [0u8; 32];
            r.read_exact(&mut nullifier_bytes)?;
            let nullifier = orchard::note::Nullifier::from_bytes(&nullifier_bytes)
                .expect("nullifier bytes should be valid");
            let scan_target = if version >= 1 {
                ScanTarget::read(r)?
            } else {
                let block_height = BlockHeight::from_u32(r.read_u32::<LittleEndian>()?);
                let txid = TxId::read(r)?;

                ScanTarget::internal(block_height, txid)
            };

            Ok((nullifier, scan_target))
        })?
        .into_iter()
        .collect::<BTreeMap<_, _>>();

        let ironwood = if version >= 2 {
            Vector::read(&mut reader, |r| {
                let mut nullifier_bytes = [0u8; 32];
                r.read_exact(&mut nullifier_bytes)?;
                let nullifier = orchard::note::Nullifier::from_bytes(&nullifier_bytes)
                    .expect("nullifier bytes should be valid");
                let scan_target = ScanTarget::read(r)?;

                Ok((nullifier, scan_target))
            })?
            .into_iter()
            .collect::<BTreeMap<_, _>>()
        } else {
            BTreeMap::new()
        };

        Ok(NullifierMap {
            sapling,
            orchard,
            ironwood,
        })
    }

    /// Serialize into `writer`
    pub fn write<W: Write>(&self, mut writer: W) -> std::io::Result<()> {
        writer.write_u8(Self::serialized_version())?;
        Vector::write(
            &mut writer,
            &self.sapling.iter().collect::<Vec<_>>(),
            |w, &(&nullifier, &scan_target)| {
                w.write_all(nullifier.as_ref())?;
                scan_target.write(w)
            },
        )?;
        Vector::write(
            &mut writer,
            &self.orchard.iter().collect::<Vec<_>>(),
            |w, &(&nullifier, &scan_target)| {
                w.write_all(&nullifier.to_bytes())?;
                scan_target.write(w)
            },
        )?;
        Vector::write(
            &mut writer,
            &self.ironwood.iter().collect::<Vec<_>>(),
            |w, &(&nullifier, &scan_target)| {
                w.write_all(&nullifier.to_bytes())?;
                scan_target.write(w)
            },
        )
    }
}

impl WalletBlock {
    fn serialized_version() -> u8 {
        0
    }

    /// Deserialize into `reader`
    pub fn read<R: Read>(mut reader: R) -> std::io::Result<Self> {
        read_version(&mut reader, "WalletBlock", Self::serialized_version())?;
        let block_height = BlockHeight::from_u32(reader.read_u32::<LittleEndian>()?);
        let mut block_hash = BlockHash([0u8; 32]);
        reader.read_exact(&mut block_hash.0)?;
        let mut prev_hash = BlockHash([0u8; 32]);
        reader.read_exact(&mut prev_hash.0)?;
        let time = reader.read_u32::<LittleEndian>()?;
        let txids = Vector::read(&mut reader, |r| TxId::read(r))?;
        let tree_bounds = TreeBounds::read(&mut reader)?;

        Ok(Self {
            block_height,
            block_hash,
            prev_hash,
            time,
            txids,
            tree_bounds,
        })
    }

    /// Serialize into `writer`
    pub fn write<W: Write>(&self, mut writer: W) -> std::io::Result<()> {
        writer.write_u8(Self::serialized_version())?;
        writer.write_u32::<LittleEndian>(self.block_height.into())?;
        writer.write_all(&self.block_hash.0)?;
        writer.write_all(&self.prev_hash.0)?;
        writer.write_u32::<LittleEndian>(self.time)?;
        Vector::write(&mut writer, self.txids(), |w, txid| txid.write(w))?;
        self.tree_bounds.write(&mut writer)
    }
}

impl TransactionRecord {
    fn serialized_version() -> u8 {
        // Version 1 appends the ironwood note collections.
        1
    }

    /// Deserialize into `reader`
    pub fn read<R: Read>(
        mut reader: R,
        consensus_parameters: &impl consensus::Parameters,
    ) -> std::io::Result<Self> {
        let version = read_version(&mut reader, "TransactionRecord", Self::serialized_version())?;
        let txid = TxId::read(&mut reader)?;
        let status = ConfirmationStatus::read(&mut reader)?;
        let transaction = Transaction::read(
            &mut reader,
            consensus::BranchId::for_height(consensus_parameters, status.get_height()),
        )?;
        let datetime = reader.read_u32::<LittleEndian>()?;
        let transparent_outputs = Vector::read(&mut reader, |r| TransparentOutput::read(r))?;
        let sapling_notes = Vector::read(&mut reader, |r| SaplingNote::read(r))?;
        let orchard_notes = Vector::read(&mut reader, |r| OrchardNote::read(r))?;
        let outgoing_sapling_notes = Vector::read(&mut reader, |r| {
            OutgoingSaplingNote::read(r, consensus_parameters)
        })?;
        let outgoing_orchard_notes = Vector::read(&mut reader, |r| {
            OutgoingOrchardNote::read(r, consensus_parameters)
        })?;
        let (ironwood_notes, outgoing_ironwood_notes) = if version >= 1 {
            (
                Vector::read(&mut reader, |r| IronwoodNote::read(r))?,
                Vector::read(&mut reader, |r| {
                    OutgoingIronwoodNote::read(r, consensus_parameters)
                })?,
            )
        } else {
            (Vec::new(), Vec::new())
        };

        Ok(Self {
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
        })
    }

    /// Serialize into `writer`
    pub fn write<W: Write>(
        &self,
        mut writer: W,
        consensus_parameters: &impl consensus::Parameters,
    ) -> std::io::Result<()> {
        writer.write_u8(Self::serialized_version())?;
        self.txid.write(&mut writer)?;
        self.status.write(&mut writer)?;
        self.transaction.write(&mut writer)?;
        writer.write_u32::<LittleEndian>(self.datetime)?;
        Vector::write(&mut writer, self.transparent_outputs(), |w, output| {
            output.write(w)
        })?;
        Vector::write(&mut writer, self.sapling_notes(), |w, output| {
            output.write(w)
        })?;
        Vector::write(&mut writer, self.orchard_notes(), |w, output| {
            output.write(w)
        })?;
        Vector::write(&mut writer, self.outgoing_sapling_notes(), |w, output| {
            output.write(w, consensus_parameters)
        })?;
        Vector::write(&mut writer, self.outgoing_orchard_notes(), |w, output| {
            output.write(w, consensus_parameters)
        })?;
        Vector::write(&mut writer, self.ironwood_notes(), |w, output| {
            output.write(w)
        })?;
        Vector::write(&mut writer, self.outgoing_ironwood_notes(), |w, output| {
            output.write(w, consensus_parameters)
        })
    }
}

impl TransparentOutput {
    // < ADDRESS_FROM_SCRIPT_VERSION: encoded address stored beside script
    const ADDRESS_FROM_SCRIPT_VERSION: u8 = 2;
    // < OUTPUT_FORMAT_VERSION: legacy output, no format byte
    const OUTPUT_FORMAT_VERSION: u8 = 3;
    const LEGACY_FORMAT: u8 = 0;
    const POST_QUANTUM_FORMAT: u8 = 1;
    fn serialized_version() -> u8 {
        Self::OUTPUT_FORMAT_VERSION
    }

    /// Deserialize into `reader`
    pub fn read<R: Read>(mut reader: R) -> std::io::Result<Self> {
        let version = read_version(&mut reader, "TransparentOutput", Self::serialized_version())?;

        let txid = TxId::read(&mut reader)?;
        let output_index = if version >= 1 {
            reader.read_u32::<LittleEndian>()?
        } else {
            u32::from(reader.read_u16::<LittleEndian>()?)
        };

        let account_id = zip32::AccountId::try_from(reader.read_u32::<LittleEndian>()?)
            .expect("only valid account ids written");
        let scope = TransparentScope::try_from(reader.read_u8()?)?;
        let address_index = reader.read_u32::<LittleEndian>()?;

        if version < Self::ADDRESS_FROM_SCRIPT_VERSION {
            read_string(&mut reader)?;
        }
        let format = if version >= Self::OUTPUT_FORMAT_VERSION {
            reader.read_u8()?
        } else {
            Self::LEGACY_FORMAT
        };
        let on_chain = match format {
            Self::LEGACY_FORMAT => {
                let script = read_script(&mut reader)?;
                let value = Zatoshis::from_u64(reader.read_u64::<LittleEndian>()?)
                    .expect("only valid values written");
                OnChainTransparentOutput::Legacy(TxOut::new(value, script))
            }
            Self::POST_QUANTUM_FORMAT => {
                let scheme = pq::Scheme::from_byte(reader.read_u8()?);
                let mut commitment = [0u8; 32];
                reader.read_exact(&mut commitment)?;
                let value = Zatoshis::from_u64(reader.read_u64::<LittleEndian>()?)
                    .expect("only valid values written");
                OnChainTransparentOutput::PostQuantum(pq::Output::new(
                    value,
                    scheme,
                    pq::Commitment::from_bytes(commitment),
                ))
            }
            unknown => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("unknown transparent output format {unknown}"),
                ));
            }
        };
        let spending_transaction = Optional::read(&mut reader, TxId::read)?;

        Ok(Self {
            output_id: OutputId { txid, output_index },
            key_id: TransparentAddressId::new(
                account_id,
                scope,
                NonHardenedChildIndex::from_index(address_index)
                    .expect("only non-hardened child indexes should be written"),
            ),
            on_chain,
            spending_transaction,
        })
    }

    /// Serialize into `writer`
    pub fn write<W: Write>(&self, mut writer: W) -> std::io::Result<()> {
        writer.write_u8(Self::serialized_version())?;

        self.output_id.txid().write(&mut writer)?;
        writer.write_u32::<LittleEndian>(self.output_id.output_index())?;

        writer.write_u32::<LittleEndian>(self.key_id.account_id().into())?;
        writer.write_u8(self.key_id.scope() as u8)?;
        writer.write_u32::<LittleEndian>(self.key_id.address_index().index())?;

        match &self.on_chain {
            OnChainTransparentOutput::Legacy(txout) => {
                writer.write_u8(Self::LEGACY_FORMAT)?;
                write_script(&mut writer, txout.script_pubkey())?;
            }
            OnChainTransparentOutput::PostQuantum(output) => {
                writer.write_u8(Self::POST_QUANTUM_FORMAT)?;
                writer.write_u8(output.scheme().to_byte())?;
                writer.write_all(output.commitment().as_bytes())?;
            }
        }
        writer.write_u64::<LittleEndian>(self.value())?;
        Optional::write(&mut writer, self.spending_transaction, |w, txid| {
            txid.write(w)
        })?;

        Ok(())
    }
}

impl<N, Nf: Copy, P> WalletNote<N, Nf, P> {
    fn serialized_version() -> u8 {
        2
    }
}

fn read_refetch_nullifier_ranges(
    reader: &mut impl Read,
    version: u8,
) -> std::io::Result<Vec<Range<BlockHeight>>> {
    if version >= 1 {
        Vector::read(reader, |r| {
            let start = r.read_u32::<LittleEndian>()?;
            let end = r.read_u32::<LittleEndian>()?;
            Ok(BlockHeight::from_u32(start)..BlockHeight::from_u32(end))
        })
    } else {
        Ok(Vec::new())
    }
}

fn write_refetch_nullifier_ranges(
    writer: &mut impl Write,
    ranges: &[Range<BlockHeight>],
) -> std::io::Result<()> {
    Vector::write(writer, ranges, |w, range| {
        w.write_u32::<LittleEndian>(range.start.into())?;
        w.write_u32::<LittleEndian>(range.end.into())
    })
}

impl SaplingNote {
    /// Deserialize into `reader`
    pub fn read<R: Read>(mut reader: R) -> std::io::Result<Self> {
        let version = read_version(&mut reader, "WalletNote", Self::serialized_version())?;

        let txid = TxId::read(&mut reader)?;
        let output_index = if version >= 2 {
            reader.read_u32::<LittleEndian>()?
        } else {
            u32::from(reader.read_u16::<LittleEndian>()?)
        };

        let account_id =
            zip32::AccountId::try_from(reader.read_u32::<LittleEndian>()?).map_err(|e| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("failed to read account id. {e}"),
                )
            })?;
        let scope = match reader.read_u8()? {
            0 => Ok(zip32::Scope::External),
            1 => Ok(zip32::Scope::Internal),
            _ => Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid scope value",
            )),
        }?;

        let mut address_bytes = [0u8; 43];
        reader.read_exact(&mut address_bytes)?;
        let recipient =
            sapling_crypto::PaymentAddress::from_bytes(&address_bytes).ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "failed to read payment address",
                )
            })?;
        let value = sapling_crypto::value::NoteValue::from_raw(reader.read_u64::<LittleEndian>()?);
        let rseed_zip212 = reader.read_u8()?;
        let mut rseed_bytes = [0u8; 32];
        reader.read_exact(&mut rseed_bytes)?;
        let rseed = match rseed_zip212 {
            0 => sapling_crypto::Rseed::BeforeZip212(decoded(
                jubjub::Fr::from_bytes(&rseed_bytes).into_option(),
                SAPLING_RSEED,
            )?),
            1 => sapling_crypto::Rseed::AfterZip212(rseed_bytes),
            _ => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "invalid rseed zip212 byte",
                ));
            }
        };

        let nullifier = Optional::read(&mut reader, |r| {
            let mut nullifier_bytes = [0u8; 32];
            r.read_exact(&mut nullifier_bytes)?;

            sapling_crypto::Nullifier::from_slice(&nullifier_bytes).map_err(|e| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("failed to read nullifier. {e}"),
                )
            })
        })?;
        let position = Optional::read(&mut reader, |r| {
            Ok(Position::from(r.read_u64::<LittleEndian>()?))
        })?;
        let mut memo_bytes = [0u8; 512];
        reader.read_exact(&mut memo_bytes)?;
        let memo = Memo::from_bytes(&memo_bytes).map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("failed to read memo. {e}"),
            )
        })?;

        let spending_transaction = Optional::read(&mut reader, TxId::read)?;
        let refetch_nullifier_ranges = read_refetch_nullifier_ranges(&mut reader, version)?;

        Ok(Self {
            output_id: OutputId::new(txid, output_index),
            key_id: KeyId::from_parts(account_id, scope),
            note: sapling_crypto::Note::from_parts(recipient, value, rseed),
            nullifier,
            position,
            memo,
            spending_transaction,
            refetch_nullifier_ranges,
            marker: std::marker::PhantomData,
        })
    }

    /// Serialize into `writer`
    pub fn write<W: Write>(&self, mut writer: W) -> std::io::Result<()> {
        writer.write_u8(Self::serialized_version())?;

        self.output_id.txid().write(&mut writer)?;
        writer.write_u32::<LittleEndian>(self.output_id.output_index())?;

        writer.write_u32::<LittleEndian>(self.key_id.account_id.into())?;
        writer.write_u8(self.key_id.scope as u8)?;

        writer.write_all(&self.note.recipient().to_bytes())?;
        writer.write_u64::<LittleEndian>(self.value())?;
        match self.note.rseed() {
            sapling_crypto::Rseed::BeforeZip212(fr) => {
                writer.write_u8(0)?;
                writer.write_all(&fr.to_bytes())?;
            }
            sapling_crypto::Rseed::AfterZip212(bytes) => {
                writer.write_u8(1)?;
                writer.write_all(bytes)?;
            }
        }

        Optional::write(&mut writer, self.nullifier, |w, nullifier| {
            w.write_all(nullifier.as_ref())
        })?;
        Optional::write(&mut writer, self.position, |w, position| {
            w.write_u64::<LittleEndian>(position.into())
        })?;
        writer.write_all(self.memo.encode().as_array())?;

        Optional::write(&mut writer, self.spending_transaction, |w, txid| {
            txid.write(w)
        })?;

        write_refetch_nullifier_ranges(&mut writer, &self.refetch_nullifier_ranges)
    }
}

/// Shared reader for the Orchard-protocol note layout. Orchard and Ironwood
/// notes serialize identically, differing only in the note version fixed at
/// construction.
fn read_orchard_protocol_note<R: Read, P>(
    mut reader: R,
    note_version: orchard::note::NoteVersion,
) -> std::io::Result<WalletNote<orchard::Note, orchard::note::Nullifier, P>> {
    let version = read_version(
        &mut reader,
        "WalletNote",
        WalletNote::<orchard::Note, orchard::note::Nullifier, P>::serialized_version(),
    )?;

    let txid = TxId::read(&mut reader)?;
    let output_index = if version >= 2 {
        reader.read_u32::<LittleEndian>()?
    } else {
        u32::from(reader.read_u16::<LittleEndian>()?)
    };

    let account_id =
        zip32::AccountId::try_from(reader.read_u32::<LittleEndian>()?).map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("failed to read account id. {e}"),
            )
        })?;
    let scope = match reader.read_u8()? {
        0 => Ok(zip32::Scope::External),
        1 => Ok(zip32::Scope::Internal),
        _ => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid scope value",
        )),
    }?;

    let mut address_bytes = [0u8; 43];
    reader.read_exact(&mut address_bytes)?;
    let recipient = decoded(
        orchard::Address::from_raw_address_bytes(&address_bytes).into_option(),
        ORCHARD_ADDRESS,
    )?;
    let value = orchard::value::NoteValue::from_raw(reader.read_u64::<LittleEndian>()?);
    let mut rho_bytes = [0u8; 32];
    reader.read_exact(&mut rho_bytes)?;
    let rho = decoded(
        orchard::note::Rho::from_bytes(&rho_bytes).into_option(),
        ORCHARD_RHO,
    )?;
    let mut rseed_bytes = [0u8; 32];
    reader.read_exact(&mut rseed_bytes)?;
    let rseed = decoded(
        orchard::note::RandomSeed::from_bytes(rseed_bytes, &rho).into_option(),
        ORCHARD_RSEED,
    )?;

    let nullifier = Optional::read(&mut reader, |r| {
        let mut nullifier_bytes = [0u8; 32];
        r.read_exact(&mut nullifier_bytes)?;

        decoded(
            orchard::note::Nullifier::from_bytes(&nullifier_bytes).into_option(),
            ORCHARD_NULLIFIER,
        )
    })?;
    let position = Optional::read(&mut reader, |r| {
        Ok(Position::from(r.read_u64::<LittleEndian>()?))
    })?;
    let mut memo_bytes = [0u8; 512];
    reader.read_exact(&mut memo_bytes)?;
    let memo = Memo::from_bytes(&memo_bytes).map_err(|e| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("failed to read memo. {e}"),
        )
    })?;

    let spending_transaction = Optional::read(&mut reader, TxId::read)?;
    let refetch_nullifier_ranges = read_refetch_nullifier_ranges(&mut reader, version)?;

    Ok(WalletNote {
        output_id: OutputId::new(txid, output_index),
        key_id: KeyId::from_parts(account_id, scope),
        note: decoded(
            orchard::note::Note::from_parts(recipient, value, rho, rseed, note_version)
                .into_option(),
            ORCHARD_NOTE,
        )?,
        nullifier,
        position,
        memo,
        spending_transaction,
        refetch_nullifier_ranges,
        marker: std::marker::PhantomData,
    })
}

/// Shared writer for the Orchard-protocol note layout.
fn write_orchard_protocol_note<W: Write, P>(
    note: &WalletNote<orchard::Note, orchard::note::Nullifier, P>,
    mut writer: W,
) -> std::io::Result<()> {
    writer
        .write_u8(WalletNote::<orchard::Note, orchard::note::Nullifier, P>::serialized_version())?;

    note.output_id.txid().write(&mut writer)?;
    writer.write_u32::<LittleEndian>(note.output_id.output_index())?;

    writer.write_u32::<LittleEndian>(note.key_id.account_id.into())?;
    writer.write_u8(note.key_id.scope as u8)?;

    writer.write_all(&note.note.recipient().to_raw_address_bytes())?;
    writer.write_u64::<LittleEndian>(note.note.value().inner())?;
    writer.write_all(&note.note.rho().to_bytes())?;
    writer.write_all(note.note.rseed().as_bytes())?;

    Optional::write(&mut writer, note.nullifier, |w, nullifier| {
        w.write_all(&nullifier.to_bytes())
    })?;
    Optional::write(&mut writer, note.position, |w, position| {
        w.write_u64::<LittleEndian>(position.into())
    })?;
    writer.write_all(note.memo.encode().as_array())?;
    Optional::write(&mut writer, note.spending_transaction, |w, txid| {
        txid.write(w)
    })?;

    write_refetch_nullifier_ranges(&mut writer, &note.refetch_nullifier_ranges)
}

impl OrchardNote {
    /// Deserialize into `reader`
    pub fn read<R: Read>(reader: R) -> std::io::Result<Self> {
        read_orchard_protocol_note(reader, orchard::note::NoteVersion::V2)
    }

    /// Serialize into `writer`
    pub fn write<W: Write>(&self, writer: W) -> std::io::Result<()> {
        write_orchard_protocol_note(self, writer)
    }
}

impl IronwoodNote {
    /// Deserialize into `reader`
    pub fn read<R: Read>(reader: R) -> std::io::Result<Self> {
        read_orchard_protocol_note(reader, orchard::note::NoteVersion::V3)
    }

    /// Serialize into `writer`
    pub fn write<W: Write>(&self, writer: W) -> std::io::Result<()> {
        write_orchard_protocol_note(self, writer)
    }
}

impl<N, P> OutgoingNote<N, P> {
    fn serialized_version() -> u8 {
        1
    }
}

impl OutgoingSaplingNote {
    /// Deserialize into `reader`
    pub fn read<R: Read>(
        mut reader: R,
        consensus_parameters: &impl consensus::Parameters,
    ) -> std::io::Result<Self> {
        let version = read_version(&mut reader, "OutgoingNote", Self::serialized_version())?;

        let txid = TxId::read(&mut reader)?;
        let output_index = if version >= 1 {
            reader.read_u32::<LittleEndian>()?
        } else {
            u32::from(reader.read_u16::<LittleEndian>()?)
        };

        let account_id =
            zip32::AccountId::try_from(reader.read_u32::<LittleEndian>()?).map_err(|e| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("failed to read account id. {e}"),
                )
            })?;
        let scope = match reader.read_u8()? {
            0 => Ok(zip32::Scope::External),
            1 => Ok(zip32::Scope::Internal),
            _ => Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid scope value",
            )),
        }?;

        let mut address_bytes = [0u8; 43];
        reader.read_exact(&mut address_bytes)?;
        let recipient =
            sapling_crypto::PaymentAddress::from_bytes(&address_bytes).ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "failed to read payment address",
                )
            })?;
        let value = sapling_crypto::value::NoteValue::from_raw(reader.read_u64::<LittleEndian>()?);
        let rseed_zip212 = reader.read_u8()?;
        let mut rseed_bytes = [0u8; 32];
        reader.read_exact(&mut rseed_bytes)?;
        let rseed = match rseed_zip212 {
            0 => sapling_crypto::Rseed::BeforeZip212(decoded(
                jubjub::Fr::from_bytes(&rseed_bytes).into_option(),
                SAPLING_RSEED,
            )?),
            1 => sapling_crypto::Rseed::AfterZip212(rseed_bytes),
            _ => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "invalid rseed zip212 byte",
                ));
            }
        };

        let mut memo_bytes = [0u8; 512];
        reader.read_exact(&mut memo_bytes)?;
        let memo = Memo::from_bytes(&memo_bytes).map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("failed to read memo. {e}"),
            )
        })?;

        let recipient_unified_address = Optional::read(&mut reader, |r| {
            read_unified_address(r, consensus_parameters)
        })?;

        Ok(Self {
            output_id: OutputId::new(txid, output_index),
            key_id: KeyId::from_parts(account_id, scope),
            note: sapling_crypto::Note::from_parts(recipient, value, rseed),
            memo,
            recipient_full_unified_address: recipient_unified_address,
            marker: std::marker::PhantomData,
        })
    }

    /// Serialize into `writer`
    pub fn write<W: Write>(
        &self,
        mut writer: W,
        consensus_parameters: &impl consensus::Parameters,
    ) -> std::io::Result<()> {
        writer.write_u8(Self::serialized_version())?;

        self.output_id.txid().write(&mut writer)?;
        writer.write_u32::<LittleEndian>(self.output_id.output_index())?;

        writer.write_u32::<LittleEndian>(self.key_id.account_id.into())?;
        writer.write_u8(self.key_id.scope as u8)?;

        writer.write_all(&self.note.recipient().to_bytes())?;
        writer.write_u64::<LittleEndian>(self.value())?;
        match self.note.rseed() {
            sapling_crypto::Rseed::BeforeZip212(fr) => {
                writer.write_u8(0)?;
                writer.write_all(&fr.to_bytes())?;
            }
            sapling_crypto::Rseed::AfterZip212(bytes) => {
                writer.write_u8(1)?;
                writer.write_all(bytes)?;
            }
        }

        writer.write_all(self.memo.encode().as_array())?;
        Optional::write(
            &mut writer,
            self.recipient_full_unified_address.as_ref(),
            |w, unified_address| write_string(w, &unified_address.encode(consensus_parameters)),
        )?;

        Ok(())
    }
}

/// Shared reader for the Orchard-protocol outgoing note layout. Orchard and
/// Ironwood outgoing notes serialize identically, differing only in the note
/// version fixed at construction.
fn read_orchard_protocol_outgoing_note<R: Read, P>(
    mut reader: R,
    consensus_parameters: &impl consensus::Parameters,
    note_version: orchard::note::NoteVersion,
) -> std::io::Result<OutgoingNote<orchard::Note, P>> {
    let version = read_version(
        &mut reader,
        "OutgoingNote",
        OutgoingNote::<orchard::Note, P>::serialized_version(),
    )?;

    let txid = TxId::read(&mut reader)?;
    let output_index = if version >= 1 {
        reader.read_u32::<LittleEndian>()?
    } else {
        u32::from(reader.read_u16::<LittleEndian>()?)
    };

    let account_id =
        zip32::AccountId::try_from(reader.read_u32::<LittleEndian>()?).map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("failed to read account id. {e}"),
            )
        })?;
    let scope = match reader.read_u8()? {
        0 => Ok(zip32::Scope::External),
        1 => Ok(zip32::Scope::Internal),
        _ => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid scope value",
        )),
    }?;

    let mut address_bytes = [0u8; 43];
    reader.read_exact(&mut address_bytes)?;
    let recipient = decoded(
        orchard::Address::from_raw_address_bytes(&address_bytes).into_option(),
        ORCHARD_ADDRESS,
    )?;
    let value = orchard::value::NoteValue::from_raw(reader.read_u64::<LittleEndian>()?);
    let mut rho_bytes = [0u8; 32];
    reader.read_exact(&mut rho_bytes)?;
    let rho = decoded(
        orchard::note::Rho::from_bytes(&rho_bytes).into_option(),
        ORCHARD_RHO,
    )?;
    let mut rseed_bytes = [0u8; 32];
    reader.read_exact(&mut rseed_bytes)?;
    let rseed = decoded(
        orchard::note::RandomSeed::from_bytes(rseed_bytes, &rho).into_option(),
        ORCHARD_RSEED,
    )?;

    let mut memo_bytes = [0u8; 512];
    reader.read_exact(&mut memo_bytes)?;
    let memo = Memo::from_bytes(&memo_bytes).map_err(|e| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("failed to read memo. {e}"),
        )
    })?;

    let recipient_unified_address = Optional::read(&mut reader, |r| {
        read_unified_address(r, consensus_parameters)
    })?;

    Ok(OutgoingNote {
        output_id: OutputId::new(txid, output_index),
        key_id: KeyId::from_parts(account_id, scope),
        note: decoded(
            orchard::note::Note::from_parts(recipient, value, rho, rseed, note_version)
                .into_option(),
            ORCHARD_NOTE,
        )?,
        memo,
        recipient_full_unified_address: recipient_unified_address,
        marker: std::marker::PhantomData,
    })
}

/// Shared writer for the Orchard-protocol outgoing note layout.
fn write_orchard_protocol_outgoing_note<W: Write, P>(
    note: &OutgoingNote<orchard::Note, P>,
    mut writer: W,
    consensus_parameters: &impl consensus::Parameters,
) -> std::io::Result<()> {
    writer.write_u8(OutgoingNote::<orchard::Note, P>::serialized_version())?;

    note.output_id.txid().write(&mut writer)?;
    writer.write_u32::<LittleEndian>(note.output_id.output_index())?;

    writer.write_u32::<LittleEndian>(note.key_id.account_id.into())?;
    writer.write_u8(note.key_id.scope as u8)?;

    writer.write_all(&note.note.recipient().to_raw_address_bytes())?;
    writer.write_u64::<LittleEndian>(note.note.value().inner())?;
    writer.write_all(&note.note.rho().to_bytes())?;
    writer.write_all(note.note.rseed().as_bytes())?;

    writer.write_all(note.memo.encode().as_array())?;
    Optional::write(
        &mut writer,
        note.recipient_full_unified_address.as_ref(),
        |w, unified_address| write_string(w, &unified_address.encode(consensus_parameters)),
    )?;

    Ok(())
}

impl OutgoingOrchardNote {
    /// Deserialize into `reader`
    pub fn read<R: Read>(
        reader: R,
        consensus_parameters: &impl consensus::Parameters,
    ) -> std::io::Result<Self> {
        read_orchard_protocol_outgoing_note(
            reader,
            consensus_parameters,
            orchard::note::NoteVersion::V2,
        )
    }

    /// Serialize into `writer`
    pub fn write<W: Write>(
        &self,
        writer: W,
        consensus_parameters: &impl consensus::Parameters,
    ) -> std::io::Result<()> {
        write_orchard_protocol_outgoing_note(self, writer, consensus_parameters)
    }
}

impl OutgoingIronwoodNote {
    /// Deserialize into `reader`
    pub fn read<R: Read>(
        reader: R,
        consensus_parameters: &impl consensus::Parameters,
    ) -> std::io::Result<Self> {
        read_orchard_protocol_outgoing_note(
            reader,
            consensus_parameters,
            orchard::note::NoteVersion::V3,
        )
    }

    /// Serialize into `writer`
    pub fn write<W: Write>(
        &self,
        writer: W,
        consensus_parameters: &impl consensus::Parameters,
    ) -> std::io::Result<()> {
        write_orchard_protocol_outgoing_note(self, writer, consensus_parameters)
    }
}

impl ShardTrees {
    fn serialized_version() -> u8 {
        // Version 1 appends the Ironwood shard tree after the Orchard one.
        1
    }

    /// Deserialize into `reader`
    pub fn read<R: Read>(mut reader: R) -> std::io::Result<Self> {
        let version = read_version(&mut reader, "ShardTrees", Self::serialized_version())?;
        let sapling = Self::read_shardtree(&mut reader)?;
        let orchard = Self::read_shardtree(&mut reader)?;
        let ironwood = if version >= 1 {
            Self::read_shardtree(&mut reader)?
        } else {
            // Pre-Ironwood wallet files: start with an empty Ironwood tree.
            Self::new().ironwood
        };

        Ok(Self {
            sapling,
            orchard,
            ironwood,
        })
    }

    /// Serialize into `writer`
    pub fn write<W: Write>(&mut self, mut writer: W) -> std::io::Result<()> {
        writer.write_u8(Self::serialized_version())?;
        Self::write_shardtree(&mut writer, &mut self.sapling)?;
        Self::write_shardtree(&mut writer, &mut self.orchard)?;
        Self::write_shardtree(&mut writer, &mut self.ironwood)?;

        Ok(())
    }

    fn read_shardtree<
        H: Hashable + Clone + HashSer + Eq,
        C: Ord + std::fmt::Debug + Copy + From<u32>,
        R: Read,
        const DEPTH: u8,
        const SHARD_HEIGHT: u8,
    >(
        mut reader: R,
    ) -> std::io::Result<ShardTree<MemoryShardStore<H, C>, DEPTH, SHARD_HEIGHT>> {
        let shards = Vector::read(&mut reader, |r| {
            let level = incrementalmerkletree::Level::from(r.read_u8()?);
            let index = r.read_u64::<LittleEndian>()?;
            let root_addr = incrementalmerkletree::Address::from_parts(level, index);
            let shard = read_shard(r)?;

            LocatedPrunableTree::from_parts(root_addr, shard).map_err(|addr| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("parent node in root has level 0 relative to root address: {addr:?}"),
                )
            })
        })?;
        let mut store = MemoryShardStore::empty();
        for shard in shards {
            store.put_shard(shard).expect("infallible");
        }
        let checkpoints = Vector::read(&mut reader, |r| {
            let checkpoint_id = C::from(r.read_u32::<LittleEndian>()?);
            let tree_state = match r.read_u8()? {
                0 => TreeState::Empty,
                1 => TreeState::AtPosition(Position::from(r.read_u64::<LittleEndian>()?)),
                otherwise => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!(
                            "failed to read TreeState. expected boolean value, found {otherwise}"
                        ),
                    ));
                }
            };
            let marks_removed =
                Vector::read(r, |r| r.read_u64::<LittleEndian>().map(Position::from))?;
            Ok((
                checkpoint_id,
                Checkpoint::from_parts(tree_state, marks_removed.into_iter().collect()),
            ))
        })?;
        if checkpoints.is_empty() {
            store
                .add_checkpoint(C::from(0), Checkpoint::tree_empty())
                .expect("Infallible");
        }
        for (checkpoint_id, checkpoint) in checkpoints {
            store
                .add_checkpoint(checkpoint_id, checkpoint)
                .expect("Infallible");
        }
        store.put_cap(read_shard(reader)?).expect("Infallible");

        Ok(shardtree::ShardTree::new(
            store,
            SHARDTREE_CHECKPOINT_ROLLING_WINDOW_SIZE as usize,
        ))
    }

    /// Write memory-backed shardstore, represented tree.
    fn write_shardtree<
        H: Hashable + Clone + Eq + HashSer,
        C: Ord + std::fmt::Debug + Copy,
        W: Write,
        const DEPTH: u8,
        const SHARD_HEIGHT: u8,
    >(
        mut writer: W,
        shardtree: &mut ShardTree<MemoryShardStore<H, C>, DEPTH, SHARD_HEIGHT>,
    ) -> std::io::Result<()>
    where
        u32: From<C>,
    {
        fn write_shards<W, H, C>(
            mut writer: W,
            store: &MemoryShardStore<H, C>,
        ) -> std::io::Result<()>
        where
            H: Hashable + Clone + Eq + HashSer,
            C: Ord + std::fmt::Debug + Copy,
            W: Write,
        {
            let roots = store.get_shard_roots().expect("Infallible");
            Vector::write(&mut writer, &roots, |w, root| {
                w.write_u8(root.level().into())?;
                w.write_u64::<LittleEndian>(root.index())?;
                let shard = store
                    .get_shard(*root)
                    .expect("Infallible")
                    .expect("cannot find root that shard store claims to have");
                write_shard(w, shard.root())
            })
        }

        fn write_checkpoints<W, Cid>(
            mut writer: W,
            checkpoints: &[(Cid, Checkpoint)],
        ) -> std::io::Result<()>
        where
            W: Write,
            Cid: Ord + std::fmt::Debug + Copy,
            u32: From<Cid>,
        {
            Vector::write(
                &mut writer,
                checkpoints,
                |mut w, (checkpoint_id, checkpoint)| {
                    w.write_u32::<LittleEndian>(u32::from(*checkpoint_id))?;
                    match checkpoint.tree_state() {
                        shardtree::store::TreeState::Empty => w.write_u8(0),
                        shardtree::store::TreeState::AtPosition(pos) => {
                            w.write_u8(1)?;
                            w.write_u64::<LittleEndian>(<u64 as From<Position>>::from(pos))
                        }
                    }?;
                    Vector::write(
                        &mut w,
                        &checkpoint.marks_removed().iter().collect::<Vec<_>>(),
                        |w, mark| {
                            w.write_u64::<LittleEndian>(<u64 as From<Position>>::from(**mark))
                        },
                    )
                },
            )
        }

        // Replace original tree with empty tree, and mutate new version into store.
        let mut store = std::mem::replace(
            shardtree,
            shardtree::ShardTree::new(MemoryShardStore::empty(), 0),
        )
        .into_store();

        macro_rules! write_with_error_handling {
            ($writer: ident, $from: ident) => {
                if let Err(e) = $writer(&mut writer, &$from) {
                    *shardtree = shardtree::ShardTree::new(
                        store,
                        SHARDTREE_CHECKPOINT_ROLLING_WINDOW_SIZE as usize,
                    );
                    return Err(e);
                }
            };
        }

        // Write located prunable trees
        write_with_error_handling!(write_shards, store);

        // Write checkpoints
        let mut checkpoints = Vec::new();
        let checkpoint_count = store.checkpoint_count().expect("Infallible");
        store
            .with_checkpoints(checkpoint_count, |checkpoint_id, checkpoint| {
                checkpoints.push((*checkpoint_id, checkpoint.clone()));
                Ok(())
            })
            .expect("Infallible");
        write_with_error_handling!(write_checkpoints, checkpoints);

        // Write cap
        let cap = store.get_cap().expect("Infallible");
        write_with_error_handling!(write_shard, cap);

        *shardtree =
            shardtree::ShardTree::new(store, SHARDTREE_CHECKPOINT_ROLLING_WINDOW_SIZE as usize);

        Ok(())
    }
}

impl SyncState {
    fn serialized_version() -> u8 {
        // Version 4 inserts the ironwood shard ranges after the orchard ones.
        // Version 5 appends the transparent scan floor.
        // Version 6 appends the first height whose post-quantum data is unread.
        6
    }

    /// Deserialize into `reader`
    pub fn read<R: Read>(mut reader: R) -> std::io::Result<Self> {
        let version = read_version(&mut reader, "SyncState", Self::serialized_version())?;
        let scan_ranges: Vec<ScanRange> = Vector::read(&mut reader, |r| {
            let start = BlockHeight::from_u32(r.read_u32::<LittleEndian>()?);
            let end = BlockHeight::from_u32(r.read_u32::<LittleEndian>()?);
            let priority = match version {
                3.. => match r.read_u8()? {
                    0 => Ok(ScanPriority::RefetchingNullifiers),
                    1 => Ok(ScanPriority::Scanning),
                    2 => Ok(ScanPriority::Scanned),
                    3 => Ok(ScanPriority::ScannedWithoutMapping),
                    4 => Ok(ScanPriority::Historic),
                    5 => Ok(ScanPriority::OpenAdjacent),
                    6 => Ok(ScanPriority::FoundNote),
                    7 => Ok(ScanPriority::ChainTip),
                    8 => Ok(ScanPriority::Verify),
                    _ => Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "invalid scan priority",
                    )),
                }?,
                2 => match r.read_u8()? {
                    0 => Ok(ScanPriority::Scanning),
                    1 => Ok(ScanPriority::Scanned),
                    2 => Ok(ScanPriority::ScannedWithoutMapping),
                    3 => Ok(ScanPriority::Historic),
                    4 => Ok(ScanPriority::OpenAdjacent),
                    5 => Ok(ScanPriority::FoundNote),
                    6 => Ok(ScanPriority::ChainTip),
                    7 => Ok(ScanPriority::Verify),
                    _ => Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "invalid scan priority",
                    )),
                }?,
                0 | 1 => match r.read_u8()? {
                    0 => Ok(ScanPriority::Scanning),
                    1 => Ok(ScanPriority::Scanned),
                    2 => Ok(ScanPriority::Historic),
                    3 => Ok(ScanPriority::OpenAdjacent),
                    4 => Ok(ScanPriority::FoundNote),
                    5 => Ok(ScanPriority::ChainTip),
                    6 => Ok(ScanPriority::Verify),
                    _ => Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "invalid scan priority",
                    )),
                }?,
            };

            Ok(ScanRange::from_parts(start..end, priority))
        })?
        .into_iter()
        .filter(|scan_range| !scan_range.is_empty())
        .collect();
        let sapling_shard_ranges = Vector::read(&mut reader, |r| {
            let start = BlockHeight::from_u32(r.read_u32::<LittleEndian>()?);
            let end = BlockHeight::from_u32(r.read_u32::<LittleEndian>()?);

            Ok(start..end)
        })?;
        let orchard_shard_ranges = Vector::read(&mut reader, |r| {
            let start = BlockHeight::from_u32(r.read_u32::<LittleEndian>()?);
            let end = BlockHeight::from_u32(r.read_u32::<LittleEndian>()?);

            Ok(start..end)
        })?;
        let ironwood_shard_ranges = if version >= 4 {
            Vector::read(&mut reader, |r| {
                let start = BlockHeight::from_u32(r.read_u32::<LittleEndian>()?);
                let end = BlockHeight::from_u32(r.read_u32::<LittleEndian>()?);

                Ok(start..end)
            })?
        } else {
            Vec::new()
        };
        let scan_targets = Vector::read(&mut reader, |r| {
            Ok(if version >= 1 {
                ScanTarget::read(r)?
            } else {
                let block_height = BlockHeight::from_u32(r.read_u32::<LittleEndian>()?);
                let txid = TxId::read(r)?;

                ScanTarget::new(block_height, Some(txid))
            })
        })?
        .into_iter()
        .collect::<BTreeSet<_>>();
        let transparent_scan_floor = if version >= 5 {
            Optional::read(&mut reader, |r| {
                Ok(BlockHeight::from_u32(r.read_u32::<LittleEndian>()?))
            })?
        } else {
            None
        };

        let pq_unread_from = if version >= 6 {
            Optional::read(&mut reader, |r| {
                Ok(BlockHeight::from_u32(r.read_u32::<LittleEndian>()?))
            })?
        } else {
            (!scan_ranges.is_empty()).then_some(H0)
        };

        Ok(Self {
            scan_ranges,
            sapling_shard_ranges,
            orchard_shard_ranges,
            ironwood_shard_ranges,
            scan_targets,
            initial_sync_state: InitialSyncState::new(),
            transparent_scan_floor,
            pq_unread_from,
            caught_up_height: None,
        })
    }

    /// Serialize into `writer`
    pub fn write<W: Write>(&mut self, mut writer: W) -> std::io::Result<()> {
        writer.write_u8(Self::serialized_version())?;
        Vector::write(&mut writer, self.scan_ranges(), |w, scan_range| {
            w.write_u32::<LittleEndian>(scan_range.block_range().start.into())?;
            w.write_u32::<LittleEndian>(scan_range.block_range().end.into())?;
            w.write_u8(scan_range.priority() as u8)
        })?;
        Vector::write(&mut writer, &self.sapling_shard_ranges, |w, shard_range| {
            w.write_u32::<LittleEndian>(shard_range.start.into())?;
            w.write_u32::<LittleEndian>(shard_range.end.into())
        })?;
        Vector::write(&mut writer, &self.orchard_shard_ranges, |w, shard_range| {
            w.write_u32::<LittleEndian>(shard_range.start.into())?;
            w.write_u32::<LittleEndian>(shard_range.end.into())
        })?;
        Vector::write(
            &mut writer,
            &self.ironwood_shard_ranges,
            |w, shard_range| {
                w.write_u32::<LittleEndian>(shard_range.start.into())?;
                w.write_u32::<LittleEndian>(shard_range.end.into())
            },
        )?;
        Vector::write(
            &mut writer,
            &self.scan_targets.iter().collect::<Vec<_>>(),
            |w, &scan_target| scan_target.write(w),
        )?;
        Optional::write(&mut writer, self.transparent_scan_floor, |w, floor| {
            w.write_u32::<LittleEndian>(floor.into())
        })?;
        Optional::write(&mut writer, self.pq_unread_from, |w, height| {
            w.write_u32::<LittleEndian>(height.into())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // checkpoints appended past the rolling window, so pruning has run before a round trip
    const APPENDED: u32 = SHARDTREE_CHECKPOINT_ROLLING_WINDOW_SIZE + 49;

    const NON_CANONICAL_FIELD_ELEMENT: [u8; 32] = [u8::MAX; 32];

    #[test]
    fn a_non_canonical_orchard_rho_is_invalid_data() {
        let rho = orchard::note::Rho::from_bytes(&NON_CANONICAL_FIELD_ELEMENT).into_option();
        assert_eq!(
            decoded(rho, ORCHARD_RHO).err().map(|error| error.kind()),
            Some(std::io::ErrorKind::InvalidData)
        );
    }

    #[test]
    fn a_non_canonical_sapling_random_seed_is_invalid_data() {
        let rseed = jubjub::Fr::from_bytes(&NON_CANONICAL_FIELD_ELEMENT).into_option();
        assert_eq!(
            decoded(rseed, SAPLING_RSEED)
                .err()
                .map(|error| error.kind()),
            Some(std::io::ErrorKind::InvalidData)
        );
    }

    fn written(scan_target: &ScanTarget) -> Vec<u8> {
        let mut bytes = Vec::new();
        scan_target
            .write(&mut bytes)
            .expect("writing to a vec cannot fail");
        bytes
    }

    #[test]
    fn scan_target_round_trips_with_its_pools_and_origin() {
        let txid = TxId::from_bytes([3; 32]);
        for scan_target in [
            ScanTarget::new(BlockHeight::from_u32(10), None),
            ScanTarget::new(BlockHeight::from_u32(10), Some(txid)),
            ScanTarget::internal(BlockHeight::from_u32(20), txid)
                .with_pool(zcash_protocol::ShieldedPool::Sapling)
                .with_pool(zcash_protocol::ShieldedPool::Ironwood),
        ] {
            let read = ScanTarget::read(written(&scan_target).as_slice())
                .expect("a written scan target reads back");
            assert_eq!(read, scan_target);
            assert_eq!(read.txid(), scan_target.txid());
            assert_eq!(read.pools(), scan_target.pools());
            assert_eq!(read.origin(), scan_target.origin());
        }
    }

    // A version 0 target carried a zero txid where no particular transaction was wanted, and a narrow scan area
    // flag. It is read as an external target with no pool.
    #[test]
    fn scan_target_version_zero_is_read_as_external() {
        let v0 = |txid: [u8; 32]| {
            let mut bytes = vec![0u8];
            bytes
                .write_u32::<LittleEndian>(30)
                .expect("writing to a vec cannot fail");
            bytes.extend_from_slice(&txid);
            bytes.push(1);
            bytes
        };

        let without_transaction =
            ScanTarget::read(v0([0; 32]).as_slice()).expect("a version 0 scan target reads");
        assert_eq!(
            without_transaction,
            ScanTarget::new(BlockHeight::from_u32(30), None)
        );
        assert_eq!(without_transaction.txid(), None);
        assert_eq!(without_transaction.origin(), ScanTargetOrigin::External);
        assert!(without_transaction.pools().is_empty());

        let with_transaction =
            ScanTarget::read(v0([5; 32]).as_slice()).expect("a version 0 scan target reads");
        assert_eq!(with_transaction.txid(), Some(TxId::from_bytes([5; 32])));
    }

    #[test]
    fn scan_target_with_an_unknown_pool_or_origin_is_refused() {
        let mut unknown_pool = written(&ScanTarget::new(BlockHeight::from_u32(10), None));
        *unknown_pool
            .last_mut()
            .expect("a written scan target is non-empty") = 0;
        let pools_index = unknown_pool.len() - 2;
        unknown_pool[pools_index] = 1 << 3;
        assert_eq!(
            ScanTarget::read(unknown_pool.as_slice())
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidData
        );

        let mut unknown_origin = written(&ScanTarget::new(BlockHeight::from_u32(10), None));
        *unknown_origin
            .last_mut()
            .expect("a written scan target is non-empty") = 2;
        assert_eq!(
            ScanTarget::read(unknown_origin.as_slice())
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidData
        );
    }

    /// Each reader is given only a serialized version above the one its type writes. A reader that refuses the
    /// version returns invalid data. A reader that read on would report the end of the input.
    #[test]
    fn readers_refuse_serialized_versions_above_their_own() {
        let consensus_parameters = zcash_protocol::consensus::MAIN_NETWORK;
        let newer_scan_target = [ScanTarget::serialized_version() + 1];
        let newer_sync_state = [SyncState::serialized_version() + 1];
        let newer_tree_bounds = [TreeBounds::serialized_version() + 1];
        let newer_nullifier_map = [NullifierMap::serialized_version() + 1];
        let newer_wallet_block = [WalletBlock::serialized_version() + 1];
        let newer_wallet_transaction = [TransactionRecord::serialized_version() + 1];
        let newer_transparent_output = [TransparentOutput::serialized_version() + 1];
        let newer_wallet_note = [SaplingNote::serialized_version() + 1];
        let newer_outgoing_note = [OutgoingSaplingNote::serialized_version() + 1];
        let newer_shard_trees = [ShardTrees::serialized_version() + 1];

        for (type_name, read) in [
            (
                "ScanTarget",
                ScanTarget::read(newer_scan_target.as_slice()).map(drop),
            ),
            (
                "SyncState",
                SyncState::read(newer_sync_state.as_slice()).map(drop),
            ),
            (
                "TreeBounds",
                TreeBounds::read(newer_tree_bounds.as_slice()).map(drop),
            ),
            (
                "NullifierMap",
                NullifierMap::read(newer_nullifier_map.as_slice()).map(drop),
            ),
            (
                "WalletBlock",
                WalletBlock::read(newer_wallet_block.as_slice()).map(drop),
            ),
            (
                "TransactionRecord",
                TransactionRecord::read(newer_wallet_transaction.as_slice(), &consensus_parameters)
                    .map(drop),
            ),
            (
                "TransparentOutput",
                TransparentOutput::read(newer_transparent_output.as_slice()).map(drop),
            ),
            (
                "SaplingNote",
                SaplingNote::read(newer_wallet_note.as_slice()).map(drop),
            ),
            (
                "OrchardNote",
                OrchardNote::read(newer_wallet_note.as_slice()).map(drop),
            ),
            (
                "IronwoodNote",
                IronwoodNote::read(newer_wallet_note.as_slice()).map(drop),
            ),
            (
                "OutgoingSaplingNote",
                OutgoingSaplingNote::read(newer_outgoing_note.as_slice(), &consensus_parameters)
                    .map(drop),
            ),
            (
                "OutgoingOrchardNote",
                OutgoingOrchardNote::read(newer_outgoing_note.as_slice(), &consensus_parameters)
                    .map(drop),
            ),
            (
                "OutgoingIronwoodNote",
                OutgoingIronwoodNote::read(newer_outgoing_note.as_slice(), &consensus_parameters)
                    .map(drop),
            ),
            (
                "ShardTrees",
                ShardTrees::read(newer_shard_trees.as_slice()).map(drop),
            ),
        ] {
            assert_eq!(
                read.expect_err(type_name).kind(),
                std::io::ErrorKind::InvalidData,
                "{type_name}"
            );
        }
    }

    // Helper: build a minimal v1 NullifierMap byte blob (no ironwood BTreeMap).
    fn v1_nullifier_map_bytes() -> Vec<u8> {
        let mut out = Vec::new();
        out.write_u8(1).expect("writing to a vec cannot fail");
        Vector::write(&mut out, &[] as &[()], |_, _| Ok(())).expect("writing to a vec cannot fail");
        Vector::write(&mut out, &[] as &[()], |_, _| Ok(())).expect("writing to a vec cannot fail");
        out
    }

    #[test]
    fn nullifier_map_v1_reads_with_empty_ironwood_map() {
        let bytes = v1_nullifier_map_bytes();
        let map = NullifierMap::read(bytes.as_slice()).expect("v1 should read cleanly");
        assert!(map.ironwood.is_empty());
    }

    #[test]
    fn nullifier_map_v2_roundtrip_preserves_ironwood() {
        let map = NullifierMap::new();
        let mut bytes = Vec::new();
        map.write(&mut bytes).expect("write should succeed");
        let recovered = NullifierMap::read(bytes.as_slice()).expect("read should succeed");
        assert!(recovered.ironwood.is_empty());
    }

    // Helper: build a v0 TreeBounds byte blob (no ironwood tree sizes).
    fn v0_tree_bounds_bytes(
        sapling_initial: u32,
        sapling_final: u32,
        orchard_initial: u32,
        orchard_final: u32,
    ) -> Vec<u8> {
        let mut out = Vec::new();
        out.write_u8(0).expect("writing to a vec cannot fail");
        out.write_u32::<LittleEndian>(sapling_initial)
            .expect("writing to a vec cannot fail");
        out.write_u32::<LittleEndian>(sapling_final)
            .expect("writing to a vec cannot fail");
        out.write_u32::<LittleEndian>(orchard_initial)
            .expect("writing to a vec cannot fail");
        out.write_u32::<LittleEndian>(orchard_final)
            .expect("writing to a vec cannot fail");
        out
    }

    #[test]
    fn tree_bounds_v0_reads_with_zero_ironwood_sizes() {
        let bytes = v0_tree_bounds_bytes(10, 20, 30, 40);
        let bounds = TreeBounds::read(bytes.as_slice()).expect("v0 should read cleanly");
        assert_eq!(bounds.sapling_initial_tree_size, 10);
        assert_eq!(bounds.orchard_final_tree_size, 40);
        assert_eq!(bounds.ironwood_initial_tree_size, 0);
        assert_eq!(bounds.ironwood_final_tree_size, 0);
    }

    #[test]
    fn tree_bounds_v1_roundtrip() {
        let bounds = TreeBounds {
            sapling_initial_tree_size: 1,
            sapling_final_tree_size: 2,
            orchard_initial_tree_size: 3,
            orchard_final_tree_size: 4,
            ironwood_initial_tree_size: 5,
            ironwood_final_tree_size: 6,
        };
        let mut bytes = Vec::new();
        bounds.write(&mut bytes).expect("write should succeed");
        let recovered = TreeBounds::read(bytes.as_slice()).expect("read should succeed");
        assert_eq!(recovered.ironwood_initial_tree_size, 5);
        assert_eq!(recovered.ironwood_final_tree_size, 6);
    }

    /// Serialization preserves the checkpoints pruning left instead of imposing a cap.
    #[test]
    fn shardtree_roundtrip_keeps_newest_checkpoints() {
        use crate::shardtree_ext::ShardTreeExt as _;

        let mut shard_trees = ShardTrees::new();

        for height in 1..=APPENDED {
            let height = BlockHeight::from_u32(height);
            shard_trees
                .sapling
                .append_checkpoint(height)
                .expect("infallible");
            shard_trees
                .orchard
                .append_checkpoint(height)
                .expect("infallible");
        }

        let mut bytes = Vec::new();
        shard_trees.write(&mut bytes).expect("write should succeed");
        let roundtripped = ShardTrees::read(bytes.as_slice()).expect("read should succeed");

        let sapling_store = roundtripped.sapling.store();
        let orchard_store = roundtripped.orchard.store();

        let oldest_kept =
            BlockHeight::from_u32(APPENDED - SHARDTREE_CHECKPOINT_ROLLING_WINDOW_SIZE + 1);
        fn assert_window<S>(store: &S, oldest_kept: BlockHeight)
        where
            S: ShardStore<CheckpointId = BlockHeight, Error = std::convert::Infallible>,
        {
            assert_eq!(
                store.checkpoint_count().expect("infallible"),
                SHARDTREE_CHECKPOINT_ROLLING_WINDOW_SIZE as usize
            );
            assert_eq!(
                store.min_checkpoint_id().expect("infallible"),
                Some(oldest_kept)
            );
            assert_eq!(
                store.max_checkpoint_id().expect("infallible"),
                Some(BlockHeight::from_u32(APPENDED))
            );
            assert!(
                store
                    .get_checkpoint(&(oldest_kept - 1))
                    .expect("infallible")
                    .is_none()
            );
        }
        assert_window(sapling_store, oldest_kept);
        assert_window(orchard_store, oldest_kept);
    }

    /// A blob with no checkpoint reads back with the height-zero checkpoint.
    #[test]
    fn shardtree_read_adds_initialization_checkpoint_when_blob_has_none() {
        fn checkpoint_less<H, const DEPTH: u8, const SHARD_HEIGHT: u8>()
        -> ShardTree<MemoryShardStore<H, BlockHeight>, DEPTH, SHARD_HEIGHT>
        where
            H: Hashable + Clone + PartialEq,
        {
            ShardTree::new(
                MemoryShardStore::empty(),
                SHARDTREE_CHECKPOINT_ROLLING_WINDOW_SIZE as usize,
            )
        }

        let mut shard_trees = ShardTrees {
            sapling: checkpoint_less(),
            orchard: checkpoint_less(),
            ironwood: checkpoint_less(),
        };
        assert_eq!(
            shard_trees
                .sapling
                .store()
                .max_checkpoint_id()
                .expect("infallible"),
            None
        );

        let mut bytes = Vec::new();
        shard_trees.write(&mut bytes).expect("write should succeed");
        let roundtripped = ShardTrees::read(bytes.as_slice()).expect("read should succeed");

        fn assert_initialization_checkpoint<S>(store: &S)
        where
            S: ShardStore<CheckpointId = BlockHeight, Error = std::convert::Infallible>,
        {
            assert_eq!(store.checkpoint_count().expect("infallible"), 1);
            assert_eq!(
                store.max_checkpoint_id().expect("infallible"),
                Some(BlockHeight::from_u32(0))
            );
        }
        assert_initialization_checkpoint(roundtripped.sapling.store());
        assert_initialization_checkpoint(roundtripped.orchard.store());
        assert_initialization_checkpoint(roundtripped.ironwood.store());
    }

    /// A pinned anchor checkpoint survives serialization even once it has aged out of the
    /// rolling window. The pinned set itself is not persisted, being re-derived at the start of
    /// every sync.
    #[test]
    fn shardtree_roundtrip_keeps_pinned_anchor_checkpoints() {
        use crate::shardtree_ext::ShardTreeExt as _;

        let pinned = BlockHeight::from_u32(24);
        let mut shard_trees = ShardTrees::new();

        shard_trees
            .sapling
            .store_mut()
            .add_retained_checkpoint(pinned)
            .expect("infallible");
        for height in 1..=APPENDED {
            shard_trees
                .sapling
                .append_checkpoint(BlockHeight::from_u32(height))
                .expect("infallible");
        }

        assert!(
            shard_trees
                .sapling
                .store()
                .get_checkpoint(&pinned)
                .expect("infallible")
                .is_some(),
            "pruning must not evict a pinned checkpoint"
        );

        let mut bytes = Vec::new();
        shard_trees.write(&mut bytes).expect("write should succeed");
        let roundtripped = ShardTrees::read(bytes.as_slice()).expect("read should succeed");

        let sapling_store = roundtripped.sapling.store();
        assert!(
            sapling_store
                .get_checkpoint(&pinned)
                .expect("infallible")
                .is_some(),
            "serialization must not evict a pinned checkpoint"
        );
        assert_eq!(
            sapling_store.checkpoint_count().expect("infallible"),
            SHARDTREE_CHECKPOINT_ROLLING_WINDOW_SIZE as usize + 1
        );
        assert!(
            sapling_store
                .retained_checkpoints()
                .expect("infallible")
                .is_empty()
        );
    }

    // Helper: build a minimal v3 SyncState byte blob (no ironwood_shard_ranges).
    // Format: version(1) | scan_ranges[0] | sapling_shard_ranges[0] |
    //         orchard_shard_ranges[0] | scan_targets[0]
    fn v3_sync_state_bytes() -> Vec<u8> {
        let mut out = Vec::new();
        out.write_u8(3).expect("writing to a vec cannot fail");
        Vector::write(&mut out, &[] as &[()], |_, _| Ok(())).expect("writing to a vec cannot fail");
        Vector::write(&mut out, &[] as &[()], |_, _| Ok(())).expect("writing to a vec cannot fail");
        Vector::write(&mut out, &[] as &[()], |_, _| Ok(())).expect("writing to a vec cannot fail");
        Vector::write(&mut out, &[] as &[()], |_, _| Ok(())).expect("writing to a vec cannot fail");
        out
    }

    #[test]
    fn sync_state_v3_reads_with_empty_ironwood_ranges() {
        let bytes = v3_sync_state_bytes();
        let sync_state = SyncState::read(bytes.as_slice()).expect("v3 should read cleanly");
        assert!(sync_state.ironwood_shard_ranges().is_empty());
    }

    #[test]
    fn sync_state_v4_roundtrip_preserves_ironwood_ranges() {
        let mut state = SyncState::new();
        state.ironwood_shard_ranges = vec![
            BlockHeight::from_u32(100)..BlockHeight::from_u32(200),
            BlockHeight::from_u32(300)..BlockHeight::from_u32(400),
        ];
        state.scan_ranges.push(ScanRange::from_parts(
            BlockHeight::from_u32(100)..BlockHeight::from_u32(400),
            ScanPriority::Historic,
        ));
        let mut bytes = Vec::new();
        state.write(&mut bytes).expect("write should succeed");
        let recovered = SyncState::read(bytes.as_slice()).expect("read should succeed");
        assert_eq!(recovered.ironwood_shard_ranges, state.ironwood_shard_ranges);
        assert_eq!(recovered.scan_ranges, state.scan_ranges);
    }

    // Helper: build a minimal v4 SyncState byte blob (no transparent scan floor).
    // Format: version(1) | scan_ranges[0] | sapling_shard_ranges[0] |
    //         orchard_shard_ranges[0] | ironwood_shard_ranges[0] | scan_targets[0]
    fn v4_sync_state_bytes() -> Vec<u8> {
        let mut out = Vec::new();
        out.write_u8(4).expect("writing to a vec cannot fail");
        Vector::write(&mut out, &[] as &[()], |_, _| Ok(())).expect("writing to a vec cannot fail");
        Vector::write(&mut out, &[] as &[()], |_, _| Ok(())).expect("writing to a vec cannot fail");
        Vector::write(&mut out, &[] as &[()], |_, _| Ok(())).expect("writing to a vec cannot fail");
        Vector::write(&mut out, &[] as &[()], |_, _| Ok(())).expect("writing to a vec cannot fail");
        Vector::write(&mut out, &[] as &[()], |_, _| Ok(())).expect("writing to a vec cannot fail");
        out
    }

    #[test]
    fn sync_state_v4_reads_with_unset_transparent_scan_floor() {
        let bytes = v4_sync_state_bytes();
        let sync_state = SyncState::read(bytes.as_slice()).expect("v4 should read cleanly");
        assert_eq!(sync_state.transparent_scan_floor, None);
    }

    #[test]
    fn sync_state_v5_roundtrip_preserves_transparent_scan_floor() {
        for transparent_scan_floor in [None, Some(BlockHeight::from_u32(100))] {
            let mut state = SyncState::new();
            state.transparent_scan_floor = transparent_scan_floor;
            let mut bytes = Vec::new();
            state.write(&mut bytes).expect("write should succeed");
            let recovered = SyncState::read(bytes.as_slice()).expect("read should succeed");
            assert_eq!(recovered.transparent_scan_floor, transparent_scan_floor);
        }
    }

    const UNREAD_FROM: BlockHeight = BlockHeight::from_u32(100);

    #[test]
    fn sync_state_v5_reads_with_every_scanned_post_quantum_block_unread() {
        const UNSET_OPTIONAL_LEN: usize = 1;
        let scanned = ScanRange::from_parts(UNREAD_FROM..UNREAD_FROM + 1, ScanPriority::Scanned);

        for (scan_ranges, unread_from) in [(vec![], None), (vec![scanned], Some(H0))] {
            let mut version_5 = Vec::new();
            SyncState::new_for_test(scan_ranges)
                .write(&mut version_5)
                .expect("writing to a vec cannot fail");
            version_5[0] = 5;
            version_5.truncate(version_5.len() - UNSET_OPTIONAL_LEN);

            let sync_state = SyncState::read(version_5.as_slice())
                .expect("the bytes hold every field of a version 5 sync state");

            assert_eq!(sync_state.pq_unread_from, unread_from);
        }
    }

    #[test]
    fn sync_state_v6_keeps_the_first_unread_post_quantum_height() {
        for pq_unread_from in [None, Some(UNREAD_FROM)] {
            let mut state = SyncState::new();
            state.pq_unread_from = pq_unread_from;
            let mut bytes = Vec::new();
            state
                .write(&mut bytes)
                .expect("writing to a vec cannot fail");

            let read =
                SyncState::read(bytes.as_slice()).expect("the bytes were written by this version");

            assert_eq!(read.pq_unread_from, pq_unread_from);
        }
    }

    const HELD_RANGE_START: u32 = 100;
    const HELD_RANGE_END: u32 = 200;

    #[test]
    fn a_scan_range_that_holds_no_block_is_not_read() {
        let held_range = ScanRange::from_parts(
            BlockHeight::from_u32(HELD_RANGE_START)..BlockHeight::from_u32(HELD_RANGE_END),
            ScanPriority::Historic,
        );
        let empty_range = ScanRange::from_parts(
            BlockHeight::from_u32(HELD_RANGE_END)..BlockHeight::from_u32(HELD_RANGE_END),
            ScanPriority::FoundNote,
        );
        let mut state = SyncState::new();
        state.scan_ranges = vec![held_range.clone(), empty_range];
        let mut bytes = Vec::new();
        state
            .write(&mut bytes)
            .expect("a write to a vec cannot fail");

        let recovered = SyncState::read(bytes.as_slice()).map(|state| state.scan_ranges);

        assert!(
            matches!(recovered.as_deref(), Ok([scan_range]) if *scan_range == held_range),
            "the scan ranges read back are {recovered:?}"
        );
    }

    const PREVIOUS_TRANSPARENT_OUTPUT_VERSION: u8 = 2;

    fn written_transparent_output() -> Vec<u8> {
        use zcash_transparent::address::TransparentAddress;

        use crate::engine::TransparentOutputOps;

        const VALUE: Zatoshis = Zatoshis::const_from_u64(10_000);
        let output = TransparentOutput::from_parts(
            OutputId::new(TxId::from_bytes([7; 32]), 3),
            TransparentAddressId::new(
                zip32::AccountId::ZERO,
                TransparentScope::External,
                NonHardenedChildIndex::ZERO,
            ),
            OnChainTransparentOutput::Legacy(TxOut::new(
                VALUE,
                TransparentAddress::PublicKeyHash([9; 20]).script().into(),
            )),
        );
        let mut bytes = Vec::new();
        output
            .write(&mut bytes)
            .expect("writing to a vec cannot fail");
        bytes
    }

    #[test]
    fn a_version_1_transparent_output_is_rewritten_without_its_address() {
        const VERSION_LEN: usize = 1;
        const TXID_LEN: usize = 32;
        const OUTPUT_INDEX_LEN: usize = size_of::<u32>();
        const ACCOUNT_ID_LEN: usize = size_of::<u32>();
        const SCOPE_LEN: usize = 1;
        const ADDRESS_INDEX_LEN: usize = size_of::<u32>();
        const ADDRESS_OFFSET: usize = VERSION_LEN
            + TXID_LEN
            + OUTPUT_INDEX_LEN
            + ACCOUNT_ID_LEN
            + SCOPE_LEN
            + ADDRESS_INDEX_LEN;
        const STRING_LEN_PREFIX_LEN: usize = size_of::<u64>();
        const OUTPUT_FORMAT_LEN: usize = 1;
        const ENCODED_ADDRESS: &str = "the version 1 reader discards this string";
        let current = written_transparent_output();
        // version 1 = encoded address where the current layout has its output format byte
        let mut version_1 = vec![1];
        version_1.extend_from_slice(&current[VERSION_LEN..ADDRESS_OFFSET]);
        write_string(&mut version_1, ENCODED_ADDRESS).expect("writing to a vec cannot fail");
        version_1.extend_from_slice(&current[ADDRESS_OFFSET + OUTPUT_FORMAT_LEN..]);

        let mut rewritten = Vec::new();
        TransparentOutput::read(version_1.as_slice())
            .expect("this build reads the version 1 layout")
            .write(&mut rewritten)
            .expect("writing to a vec cannot fail");

        assert_eq!(rewritten, current);
        assert_eq!(
            rewritten.first(),
            Some(&TransparentOutput::OUTPUT_FORMAT_VERSION)
        );
        assert_eq!(
            version_1.len() - rewritten.len(),
            STRING_LEN_PREFIX_LEN + ENCODED_ADDRESS.len() - OUTPUT_FORMAT_LEN
        );
    }

    /// Post-quantum output read back = output written: id, key, scheme, commitment, value, spender.
    #[test]
    fn a_post_quantum_transparent_output_survives_a_write_and_a_read() {
        use crate::engine::TransparentOutputOps;

        let on_chain = OnChainTransparentOutput::PostQuantum(pq::Output::new(
            Zatoshis::const_from_u64(10_000),
            pq::Scheme::BONSAI,
            pq::Commitment::from_bytes([5; 32]),
        ));
        let key_id = TransparentAddressId::new(
            zip32::AccountId::ZERO,
            TransparentScope::PQExternal,
            NonHardenedChildIndex::ZERO,
        );
        let mut written = TransparentOutput::from_parts(
            OutputId::new(TxId::from_bytes([7; 32]), 3),
            key_id,
            on_chain.clone(),
        );
        written.spending_transaction = Some(TxId::from_bytes([8; 32]));
        let mut bytes = Vec::new();
        written.write(&mut bytes).unwrap();

        let read = TransparentOutput::read(bytes.as_slice()).unwrap();

        assert_eq!(read.output_id, OutputId::new(TxId::from_bytes([7; 32]), 3));
        assert_eq!(read.key_id, key_id);
        assert_eq!(read.on_chain, on_chain);
        assert_eq!(read.spending_transaction, Some(TxId::from_bytes([8; 32])));
        assert_eq!(read.address(), None);
    }

    #[test]
    fn the_previous_reader_refuses_a_transparent_output_this_build_writes() {
        let refusal = read_version(
            written_transparent_output().as_slice(),
            "TransparentOutput",
            PREVIOUS_TRANSPARENT_OUTPUT_VERSION,
        );

        assert_eq!(
            refusal.map_err(|error| error.kind()),
            Err(std::io::ErrorKind::InvalidData)
        );
    }
}
