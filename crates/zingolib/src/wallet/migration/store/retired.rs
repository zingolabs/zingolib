use std::io::{self, Read};

use byteorder::{LittleEndian, ReadBytesExt};
use zcash_encoding::{Optional, Vector};
use zcash_primitives::transaction::TxId;

use super::{invalid_data, read_array};

const LAST_WITH_EXPIRY_DELTA: u8 = 2;
const FIRST_WITH_TARGET_HEIGHT: u8 = 1;
const FIRST_WITH_MODE: u8 = 2;
const FIRST_WITH_ANCHOR_BUCKET: u8 = 4;

const STRATEGIES: u8 = 2;
const MODES: u8 = 2;
const PART_STATES: u8 = 7;
const CONFIRMED_PART: u8 = 4;

pub(super) fn skip<R: Read>(mut reader: R, version: u8) -> io::Result<()> {
    skip_params(&mut reader, version)?;
    skip_consent(&mut reader)?;
    read_tag(&mut reader, STRATEGIES)?;
    zip32::AccountId::try_from(reader.read_u32::<LittleEndian>()?).map_err(invalid_data)?;
    skip_phase(&mut reader)?;
    Vector::read(&mut reader, |r| skip_part(r, version))?;
    if version >= FIRST_WITH_MODE {
        read_tag(&mut reader, MODES)?;
    }
    Ok(())
}

fn skip_params<R: Read>(mut reader: R, version: u8) -> io::Result<()> {
    let _params_version = reader.read_u32::<LittleEndian>()?;
    let _denominations = Vector::read(&mut reader, |r| r.read_u64::<LittleEndian>())?;
    let _denom_cap = reader.read_u64::<LittleEndian>()?;
    let _max_residual_value = reader.read_u64::<LittleEndian>()?;
    let _sweep_min = reader.read_u64::<LittleEndian>()?;
    if reader.read_u32::<LittleEndian>()? == 0 {
        return Err(invalid_data("bucket_modulus must be nonzero"));
    }
    let _k_max = reader.read_u32::<LittleEndian>()?;
    let _target_sessions = reader.read_u32::<LittleEndian>()?;
    let _max_actions_per_split_tx = reader.read_u64::<LittleEndian>()?;
    if version <= LAST_WITH_EXPIRY_DELTA {
        let _expiry_delta = reader.read_u32::<LittleEndian>()?;
    }
    let _part_fee = reader.read_u64::<LittleEndian>()?;
    Ok(())
}

fn skip_consent<R: Read>(mut reader: R) -> io::Result<()> {
    let _params_hash: [u8; 32] = read_array(&mut reader)?;
    let _plan_hash: [u8; 32] = read_array(&mut reader)?;
    let _consented_at = reader.read_u64::<LittleEndian>()?;
    Ok(())
}

fn skip_phase<R: Read>(mut reader: R) -> io::Result<()> {
    match reader.read_u8()? {
        0 | 2 => Ok(()),
        1 => {
            let _round = reader.read_u32::<LittleEndian>()?;
            let _pending_txids = Vector::read(&mut reader, |r| TxId::read(r))?;
            Ok(())
        }
        3 => reader.read_u64::<LittleEndian>().map(drop),
        other => Err(invalid_data(format!("invalid migration phase {other}"))),
    }
}

fn skip_part<R: Read>(mut reader: R, version: u8) -> io::Result<()> {
    let _id = reader.read_u32::<LittleEndian>()?;
    let _denomination = reader.read_u64::<LittleEndian>()?;
    Optional::read(&mut reader, |mut r| {
        let _txid = TxId::read(&mut r)?;
        let _output_index = r.read_u32::<LittleEndian>()?;
        let _nullifier: [u8; 32] = read_array(&mut r)?;
        read_array::<_, 32>(r).map(drop)
    })?;
    Optional::read(&mut reader, |r| r.read_u64::<LittleEndian>())?;
    if version >= FIRST_WITH_ANCHOR_BUCKET {
        Optional::read(&mut reader, |r| r.read_u64::<LittleEndian>())?;
    }
    if version >= FIRST_WITH_TARGET_HEIGHT {
        Optional::read(&mut reader, |r| r.read_u32::<LittleEndian>())?;
    }
    if read_tag(&mut reader, PART_STATES)? == CONFIRMED_PART {
        let _height = reader.read_u32::<LittleEndian>()?;
    }
    Optional::read(&mut reader, TxId::read)?;
    Optional::read(&mut reader, |r| r.read_u32::<LittleEndian>())?;
    Optional::read(&mut reader, Vector::read_bytes)?;
    Optional::read(&mut reader, |mut r| {
        let _anchor: [u8; 32] = read_array(&mut r)?;
        let _position = r.read_u64::<LittleEndian>()?;
        Vector::read(r, |r| read_array::<_, 32>(r)).map(drop)
    })?;
    let _attempts = reader.read_u8()?;
    Ok(())
}

fn read_tag<R: Read>(mut reader: R, variants: u8) -> io::Result<u8> {
    let tag = reader.read_u8()?;
    if tag < variants {
        Ok(tag)
    } else {
        Err(invalid_data(format!(
            "tag {tag} is outside the {variants} known values"
        )))
    }
}

#[cfg(test)]
mod tests {
    use std::io::{ErrorKind, Write as _};

    use byteorder::WriteBytesExt as _;

    use super::super::{INNER_VERSION, read};
    use super::*;

    const BUCKET_MODULUS: u32 = 144;

    fn section(version: u8, bucket_modulus: u32) -> io::Result<Vec<u8>> {
        let mut bytes = vec![version];
        bytes.write_u32::<LittleEndian>(3)?;
        Vector::write(&mut bytes, &[1_000_000u64, 2_000_000], |w, value| {
            w.write_u64::<LittleEndian>(*value)
        })?;
        for value in [1_000_000_000_000u64, 1_000_000, 10_000] {
            bytes.write_u64::<LittleEndian>(value)?;
        }
        for value in [bucket_modulus, 8, 6] {
            bytes.write_u32::<LittleEndian>(value)?;
        }
        bytes.write_u64::<LittleEndian>(16)?;
        if version <= LAST_WITH_EXPIRY_DELTA {
            bytes.write_u32::<LittleEndian>(296)?;
        }
        bytes.write_u64::<LittleEndian>(20_000)?;
        bytes.write_all(&[1; 64])?;
        bytes.write_u64::<LittleEndian>(1_782_000_000)?;
        bytes.write_u8(0)?;
        bytes.write_u32::<LittleEndian>(0)?;
        bytes.write_u8(1)?;
        bytes.write_u32::<LittleEndian>(4)?;
        Vector::write(&mut bytes, &[TxId::from_bytes([9; 32])], |w, txid| {
            txid.write(w)
        })?;
        Vector::write(&mut bytes, &[0u8, 1, 2, 3, 4, 5, 6], |w, state| {
            write_part(w, version, *state)
        })?;
        if version >= FIRST_WITH_MODE {
            bytes.write_u8(1)?;
        }
        Ok(bytes)
    }

    fn write_part<W: io::Write>(mut w: W, version: u8, state: u8) -> io::Result<()> {
        w.write_u32::<LittleEndian>(u32::from(state))?;
        w.write_u64::<LittleEndian>(1_000_000)?;
        Optional::write(&mut w, Some(()), |mut w, ()| {
            TxId::from_bytes([3; 32]).write(&mut w)?;
            w.write_u32::<LittleEndian>(1)?;
            w.write_all(&[4; 64])
        })?;
        Optional::write(&mut w, Some(12u64), |w, bucket| {
            w.write_u64::<LittleEndian>(bucket)
        })?;
        if version >= FIRST_WITH_ANCHOR_BUCKET {
            Optional::write(&mut w, Some(11u64), |w, bucket| {
                w.write_u64::<LittleEndian>(bucket)
            })?;
        }
        if version >= FIRST_WITH_TARGET_HEIGHT {
            Optional::write(&mut w, Some(1_729u32), |w, height| {
                w.write_u32::<LittleEndian>(height)
            })?;
        }
        w.write_u8(state)?;
        if state == CONFIRMED_PART {
            w.write_u32::<LittleEndian>(1_800)?;
        }
        Optional::write(&mut w, Some(TxId::from_bytes([5; 32])), |w, txid| {
            txid.write(w)
        })?;
        Optional::write(&mut w, Some(69_120u32), |w, height| {
            w.write_u32::<LittleEndian>(height)
        })?;
        Optional::write(&mut w, Some([7u8; 300]), |w, blob| {
            Vector::write(w, &blob, |w, byte| w.write_u8(*byte))
        })?;
        Optional::write(&mut w, Some(()), |mut w, ()| {
            w.write_all(&[6; 32])?;
            w.write_u64::<LittleEndian>(42)?;
            Vector::write(&mut w, &[[8u8; 32]; 32], |w, node| w.write_all(node))
        })?;
        w.write_u8(2)
    }

    #[test]
    fn every_retired_version_is_consumed_whole_and_yields_no_migration() -> io::Result<()> {
        for version in 0..INNER_VERSION {
            let bytes = section(version, BUCKET_MODULUS)?;
            let mut unread = bytes.as_slice();
            assert_eq!(read(&mut unread)?, None, "version {version}");
            assert!(unread.is_empty(), "version {version}");
            for kept in 1..bytes.len() {
                assert!(
                    read(&bytes[..kept]).is_err(),
                    "version {version} accepts {kept} of {} bytes",
                    bytes.len()
                );
            }
        }
        Ok(())
    }

    #[test]
    fn a_zero_bucket_modulus_is_rejected() -> io::Result<()> {
        let bytes = section(INNER_VERSION - 1, 0)?;
        assert!(matches!(
            read(bytes.as_slice()),
            Err(error) if error.kind() == ErrorKind::InvalidData
        ));
        Ok(())
    }
}
