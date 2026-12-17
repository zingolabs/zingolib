use std::io::{self, Error, ErrorKind, Read, Write};

use byteorder::{LittleEndian, ReadBytesExt, WriteBytesExt};
use zcash_encoding::{CompactSize, Optional, Vector};
use zcash_pool_migration::denomination::DenominationPlan;
use zcash_pool_migration::engine;
use zcash_pool_migration::preparation::{PrepInput, PrepOutput, PrepTransaction, PreparationPlan};
use zcash_pool_migration::satisfiability::{ReplanThreshold, UnsatisfiableKind};
use zcash_pool_migration::scheduling::AnchorBucketInterval;
use zcash_primitives::transaction::TxId;
use zcash_protocol::consensus::BlockHeight;
use zcash_protocol::value::Zatoshis;

use super::Migration;

mod retired;

const INNER_VERSION: u8 = 6;

const WALLET_INPUT: u8 = 0;
const PRIOR_INPUT: u8 = 1;

pub(crate) fn write<W: Write>(mut writer: W, migration: &Migration) -> io::Result<()> {
    writer.write_u8(INNER_VERSION)?;
    writer.write_u32::<LittleEndian>(migration.account.into())?;
    let state = &migration.state;
    write_name(&mut writer, state.status().wire_name())?;
    write_denominations(&mut writer, state.denominations())?;
    write_preparation(&mut writer, state.preparation())?;
    Vector::write(&mut writer, state.transactions(), |w, transaction| {
        write_transaction(w, transaction)
    })?;
    writer.write_u32::<LittleEndian>(state.anchor_bucket_interval().block_count().get())?;
    writer.write_u8(state.replan_threshold().percent())
}

pub(crate) fn read<R: Read>(mut reader: R) -> io::Result<Option<Migration>> {
    match reader.read_u8()? {
        INNER_VERSION => read_engine_state(reader).map(Some),
        version if version < INNER_VERSION => {
            retired::skip(reader, version)?;
            Ok(None)
        }
        version => Err(Error::new(
            ErrorKind::InvalidData,
            format!("unknown migration section version {version}"),
        )),
    }
}

fn read_engine_state<R: Read>(mut reader: R) -> io::Result<Migration> {
    let account =
        zip32::AccountId::try_from(reader.read_u32::<LittleEndian>()?).map_err(invalid_data)?;
    let status = engine::MigrationStatus::try_from(read_name(&mut reader)?.as_str())
        .map_err(invalid_data)?;
    let denominations = read_denominations(&mut reader)?;
    let preparation = read_preparation(&mut reader)?;
    let transactions = Vector::read(&mut reader, |r| read_transaction(r))?;
    let interval = std::num::NonZeroU32::new(reader.read_u32::<LittleEndian>()?)
        .map(AnchorBucketInterval::custom)
        .ok_or_else(|| invalid_data("the anchor bucket interval must be nonzero"))?;
    let replan_threshold = ReplanThreshold::new(reader.read_u8()?)
        .ok_or_else(|| invalid_data("the replan threshold is a percentage"))?;
    Ok(Migration {
        account,
        state: engine::MigrationState::from_parts(
            status,
            denominations,
            preparation,
            transactions,
            interval,
            replan_threshold,
        ),
    })
}

fn invalid_data(error: impl std::fmt::Display) -> io::Error {
    Error::new(ErrorKind::InvalidData, error.to_string())
}

pub(super) fn write_denominations<W: Write>(
    mut writer: W,
    plan: &DenominationPlan,
) -> io::Result<()> {
    Vector::write(&mut writer, plan.crossing_values(), |w, value| {
        write_value(w, *value)
    })?;
    write_value(&mut writer, plan.note_fee_buffer())?;
    Optional::write(&mut writer, plan.change(), write_value)?;
    write_value(&mut writer, plan.prep_fees())?;
    write_value(&mut writer, plan.total_input())?;
    write_value(&mut writer, plan.total_migratable())
}

fn read_denominations<R: Read>(mut reader: R) -> io::Result<DenominationPlan> {
    let crossing_values = Vector::read(&mut reader, |r| read_value(r))?;
    let note_fee_buffer = read_value(&mut reader)?;
    let change = Optional::read(&mut reader, read_value)?;
    let prep_fees = read_value(&mut reader)?;
    let total_input = read_value(&mut reader)?;
    let total_migratable = read_value(&mut reader)?;
    DenominationPlan::from_stored_parts(
        crossing_values,
        note_fee_buffer,
        change,
        prep_fees,
        total_input,
        total_migratable,
    )
    .map_err(invalid_data)
}

pub(super) fn write_preparation<W: Write>(mut writer: W, plan: &PreparationPlan) -> io::Result<()> {
    Vector::write(&mut writer, plan.layers(), |w, layer| {
        Vector::write(w, layer, |w, transaction| {
            write_prep_transaction(w, transaction)
        })
    })?;
    Vector::write(
        &mut writer,
        plan.direct_funding_notes(),
        |w, (index, value)| {
            write_index(&mut *w, *index)?;
            write_value(w, *value)
        },
    )
}

fn read_preparation<R: Read>(mut reader: R) -> io::Result<PreparationPlan> {
    let layers = Vector::read(&mut reader, |r| {
        Vector::read(r, |r| read_prep_transaction(r))
    })?;
    let direct_funding = Vector::read(&mut reader, |r| Ok((read_index(&mut *r)?, read_value(r)?)))?;
    Ok(PreparationPlan::from_parts(layers, direct_funding))
}

fn write_prep_transaction<W: Write>(
    mut writer: W,
    transaction: &PrepTransaction,
) -> io::Result<()> {
    Vector::write(&mut writer, transaction.inputs(), |w, input| {
        match input {
            PrepInput::Wallet { index, .. } => {
                w.write_u8(WALLET_INPUT)?;
                write_index(&mut *w, *index)?;
            }
            PrepInput::Prior {
                layer,
                transaction,
                output,
                ..
            } => {
                w.write_u8(PRIOR_INPUT)?;
                write_index(&mut *w, *layer)?;
                write_index(&mut *w, *transaction)?;
                write_index(&mut *w, *output)?;
            }
        }
        write_value(w, input.value())
    })?;
    Vector::write(&mut writer, transaction.outputs(), |w, output| {
        write_name(&mut *w, output.as_ref())?;
        write_value(w, output.value())
    })
}

fn read_prep_transaction<R: Read>(mut reader: R) -> io::Result<PrepTransaction> {
    let inputs = Vector::read(&mut reader, |r| match r.read_u8()? {
        WALLET_INPUT => Ok(PrepInput::Wallet {
            index: read_index(&mut *r)?,
            value: read_value(r)?,
        }),
        PRIOR_INPUT => Ok(PrepInput::Prior {
            layer: read_index(&mut *r)?,
            transaction: read_index(&mut *r)?,
            output: read_index(&mut *r)?,
            value: read_value(r)?,
        }),
        other => Err(invalid_data(format!("invalid preparation input {other}"))),
    })?;
    let outputs = Vector::read(&mut reader, |r| {
        let role = read_name(&mut *r)?;
        PrepOutput::from_role(&role, read_value(r)?).map_err(invalid_data)
    })?;
    Ok(PrepTransaction::from_parts(inputs, outputs))
}

fn write_transaction<W: Write>(
    mut writer: W,
    transaction: &engine::MigrationTransaction,
) -> io::Result<()> {
    transaction.id().write(&mut writer)?;
    let kind = transaction.kind();
    write_name(&mut writer, kind.as_ref())?;
    let (layer, index) = kind.preparation_indices().unzip();
    for stored_index in [layer, index, kind.transfer_crossing()] {
        Optional::write(&mut writer, stored_index, write_index)?;
    }
    Optional::write(
        &mut writer,
        transaction.pczt().zip(transaction.txid()),
        |mut w, (pczt, txid)| {
            write_bytes(&mut w, pczt)?;
            txid.write(w)
        },
    )?;
    Vector::write(&mut writer, transaction.depends_on(), |w, id| id.write(w))?;
    write_height(&mut writer, transaction.scheduled_height())?;
    write_height(&mut writer, transaction.expiry_height())?;
    Optional::write(&mut writer, transaction.anchor_boundary(), write_height)?;
    let state = transaction.state();
    write_name(&mut writer, state.as_ref())?;
    Optional::write(&mut writer, state.broadcast_txid(), |w, txid| {
        w.write_all(&txid)
    })?;
    Optional::write(&mut writer, state.mined_height(), write_height)?;
    Optional::write(&mut writer, transaction.lock_owner(), |w, owner| {
        w.write_all(owner.as_bytes())
    })?;
    Optional::write(
        &mut writer,
        transaction.unsatisfiable(),
        |mut w, (height, kind)| {
            write_height(&mut w, height)?;
            write_name(w, kind.as_ref())
        },
    )?;
    Vector::write(
        &mut writer,
        transaction.spend_nullifiers(),
        |w, nullifier| w.write_all(nullifier),
    )?;
    Optional::write(
        &mut writer,
        transaction.broadcast_failure_at(),
        write_height,
    )?;
    Optional::write(&mut writer, transaction.orchard_change(), write_value)
}

fn read_transaction<R: Read>(mut reader: R) -> io::Result<engine::MigrationTransaction> {
    let id = engine::MigrationTransferId::read(&mut reader)?;
    let kind_name = read_name(&mut reader)?;
    let layer = Optional::read(&mut reader, read_index)?;
    let index = Optional::read(&mut reader, read_index)?;
    let crossing = Optional::read(&mut reader, read_index)?;
    let kind = engine::MigrationTxKind::from_stored(&kind_name, layer, index, crossing)
        .map_err(invalid_data)?;
    let built = Optional::read(&mut reader, |mut r| {
        let pczt = Vector::read_bytes(&mut r)?;
        Ok(engine::BuiltTransaction::from_parts(pczt, TxId::read(r)?))
    })?;
    let depends_on = Vector::read(&mut reader, |r| engine::MigrationTransferId::read(r))?;
    let scheduled_height = read_height(&mut reader)?;
    let expiry_height = read_height(&mut reader)?;
    let anchor_boundary = Optional::read(&mut reader, read_height)?;
    let state_name = read_name(&mut reader)?;
    let broadcast_txid = Optional::read(&mut reader, read_array)?;
    let mined_height = Optional::read(&mut reader, read_height)?;
    let state = engine::MigrationTxState::from_stored(&state_name, broadcast_txid, mined_height)
        .map_err(invalid_data)?;
    let lock_owner = Optional::read(&mut reader, |r| {
        read_array(r).map(engine::MigrationLockOwner::from_bytes)
    })?;
    let unsatisfiable = Optional::read(&mut reader, |mut r| {
        let height = read_height(&mut r)?;
        let kind = UnsatisfiableKind::try_from(read_name(r)?.as_str()).map_err(invalid_data)?;
        Ok((height, kind))
    })?;
    let spend_nullifiers = Vector::read(&mut reader, |r| read_array(r))?;
    let broadcast_failure_at = Optional::read(&mut reader, read_height)?;
    let orchard_change = Optional::read(&mut reader, read_value)?;
    engine::MigrationTransaction::from_parts(
        id,
        kind,
        built,
        depends_on,
        scheduled_height,
        expiry_height,
        anchor_boundary,
        state,
        lock_owner,
        unsatisfiable,
        spend_nullifiers,
        broadcast_failure_at,
        orchard_change,
    )
    .map_err(invalid_data)
}

fn write_name<W: Write>(writer: W, name: &str) -> io::Result<()> {
    write_bytes(writer, name.as_bytes())
}

fn read_name<R: Read>(reader: R) -> io::Result<String> {
    String::from_utf8(Vector::read_bytes(reader)?).map_err(invalid_data)
}

fn write_bytes<W: Write>(mut writer: W, bytes: &[u8]) -> io::Result<()> {
    CompactSize::write(&mut writer, bytes.len())?;
    writer.write_all(bytes)
}

fn read_array<R: Read, const N: usize>(mut reader: R) -> io::Result<[u8; N]> {
    let mut array = [0; N];
    reader.read_exact(&mut array)?;
    Ok(array)
}

fn write_index<W: Write>(mut writer: W, index: usize) -> io::Result<()> {
    writer.write_u32::<LittleEndian>(u32::try_from(index).map_err(invalid_data)?)
}

fn read_index<R: Read>(mut reader: R) -> io::Result<usize> {
    usize::try_from(reader.read_u32::<LittleEndian>()?).map_err(invalid_data)
}

fn write_value<W: Write>(mut writer: W, value: Zatoshis) -> io::Result<()> {
    writer.write_u64::<LittleEndian>(value.into_u64())
}

fn read_value<R: Read>(mut reader: R) -> io::Result<Zatoshis> {
    Zatoshis::from_u64(reader.read_u64::<LittleEndian>()?).map_err(invalid_data)
}

fn write_height<W: Write>(mut writer: W, height: BlockHeight) -> io::Result<()> {
    writer.write_u32::<LittleEndian>(height.into())
}

fn read_height<R: Read>(mut reader: R) -> io::Result<BlockHeight> {
    reader.read_u32::<LittleEndian>().map(BlockHeight::from_u32)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use zcash_pool_migration::testing as generators;

    use super::*;

    proptest! {
        #[test]
        fn an_engine_state_round_trips(
            state in generators::arb_migration_state(),
            account in 0u32..(1 << 31),
        ) {
            let migration = Migration {
                account: zip32::AccountId::try_from(account)
                    .expect("the strategy draws below the hardened bound"),
                state,
            };
            let mut bytes = Vec::new();
            write(&mut bytes, &migration)?;
            let mut unread = bytes.as_slice();
            prop_assert_eq!(read(&mut unread)?, Some(migration));
            prop_assert!(unread.is_empty());
        }

        #[test]
        fn a_truncated_section_is_an_error(
            state in generators::arb_migration_state(),
            kept in any::<prop::sample::Index>(),
        ) {
            let migration = Migration { account: zip32::AccountId::ZERO, state };
            let mut bytes = Vec::new();
            write(&mut bytes, &migration)?;
            prop_assert!(read(&bytes[..kept.index(bytes.len())]).is_err());
        }
    }

    #[test]
    fn an_unknown_version_is_rejected() {
        assert!(matches!(
            read([INNER_VERSION + 1].as_slice()),
            Err(error) if error.kind() == ErrorKind::InvalidData
        ));
    }
}
