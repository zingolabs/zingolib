// use tonic::server;
// use tracing::field;
use zcash_primitives::block::{BlockHash, BlockHeader};
use zcash_protocol::{ShieldedPool, consensus::BlockHeight};

use crate::{error::ServerError, protocol};

use super::transaction;

/// Converts bytes to a 32 byte array, or returns an error naming field.

pub(crate) fn hash_length_check(
    bytes: &[u8],
    field: &'static str,
) -> Result<[u8; 32], ServerError> {
    bytes
        .try_into()
        .map_err(|_| ServerError::InvalidHashLength {
            name: field,
            length: (bytes.len()),
        })
}

/// Returns the [`BlockHash`] for this block, or an error if it is not 32 bytes.
pub(crate) fn get_compact_hash(
    compact_block: &protocol::CompactBlock,
) -> Result<BlockHash, ServerError> {
    match get_compact_header(compact_block) {
        Some(header) => Ok(header.hash()),
        None => hash_length_check(&compact_block.hash, "block hash").map(BlockHash),
    }
}

/// Returns the [`BlockHash`] for this block's parent.
///
/// # Panics
///
/// This function will panic if `compact_block.header` is not set and
/// `compact_block.hash` is not exactly 32 bytes.
pub(crate) fn get_compact_prev_hash(
    compact_block: &protocol::CompactBlock,
) -> Result<BlockHash, ServerError> {
    match get_compact_header(compact_block) {
        Some(header) => Ok(header.prev_block),
        None => hash_length_check(&compact_block.prev_hash, "previous block hash").map(BlockHash),
    }
}

/// Returns the [`BlockHeight`] value for this block
///
/// # Panics
///
/// This function will panic if `compact_block.height` is not representable within a
/// `u32`.
pub(crate) fn get_compact_height(compact_block: &protocol::CompactBlock) -> BlockHeight {
    compact_block.height.try_into().expect(
        "no valid chain height exceeds u32::MAX, so this u64 wire value came from a \
         malicious or broken indexer; sync dies loudly rather than trust it",
    )
}

/// Returns the [`BlockHeader`] for this block if present.
///
/// A convenience method that parses `compact_block.height` if present.
pub(crate) fn get_compact_header(compact_block: &protocol::CompactBlock) -> Option<BlockHeader> {
    if compact_block.header.is_empty() {
        None
    } else {
        BlockHeader::read(&compact_block.header[..]).ok()
    }
}

pub(crate) fn shielded_output_count(
    compact_block: &protocol::CompactBlock,
    pool: ShieldedPool,
) -> u32 {
    compact_block
        .vtx
        .iter()
        .map(|compact_tx| u64::from(transaction::shielded_output_count(compact_tx, pool)))
        .sum::<u64>()
        .try_into()
        .expect("note commitment tree sizes are u32; a block cannot carry more outputs")
}

pub(crate) fn shielded_input_count(
    compact_block: &protocol::CompactBlock,
    pool: ShieldedPool,
) -> u32 {
    compact_block
        .vtx
        .iter()
        .map(|compact_tx| u64::from(transaction::shielded_input_count(compact_tx, pool)))
        .sum::<u64>()
        .try_into()
        .expect("note commitment tree sizes are u32; a block cannot carry more inputs")
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::utils::transaction::{ALL_POOLS, compact_tx};
    use zcash_protocol::TxId;

    #[test]
    fn counts_sum_across_transactions() {
        let block = protocol::CompactBlock {
            vtx: vec![compact_tx(1, 2, 3, 4), compact_tx(5, 6, 7, 8)],
            ..Default::default()
        };
        assert_eq!(shielded_output_count(&block, ShieldedPool::Sapling), 8);
        assert_eq!(shielded_output_count(&block, ShieldedPool::Orchard), 10);
        assert_eq!(shielded_output_count(&block, ShieldedPool::Ironwood), 12);
        assert_eq!(shielded_input_count(&block, ShieldedPool::Sapling), 6);
        assert_eq!(shielded_input_count(&block, ShieldedPool::Orchard), 10);
        assert_eq!(shielded_input_count(&block, ShieldedPool::Ironwood), 12);
    }

    #[test]
    fn empty_block_counts_zero_for_every_pool() {
        let block = protocol::CompactBlock::default();
        for pool in ALL_POOLS {
            assert_eq!(shielded_output_count(&block, pool), 0);
            assert_eq!(shielded_input_count(&block, pool), 0);
        }
    }

    /// A block and a transaction whose hash fields all hold `length` bytes.
    fn inputs(length: usize) -> (protocol::CompactBlock, protocol::CompactTx) {
        let block = protocol::CompactBlock {
            hash: vec![69; length],
            prev_hash: vec![69; length],
            ..Default::default()
        };
        let tx = protocol::CompactTx {
            txid: vec![69; length],
            ..Default::default()
        };
        (block, tx)
    }

    #[test]
    fn wrong_lengths_are_errors() {
        // cehcking for hash length for empty, one short, one over, far over
        for example_lenght in [0, 21, 33, 64] {
            let (block, tx) = inputs(example_lenght);
            for result in [
                get_compact_hash(&block).map(|_| ()),
                get_compact_prev_hash(&block).map(|_| ()),
                transaction::get_compact_txid(&tx).map(|_| ()),
            ] {
                assert!(
                    matches!(
                        result,
                        Err(ServerError::InvalidHashLength { length, .. }) if length == example_lenght
                    ),
                    "length of {example_lenght} gave this {result:?}"
                );
            }
        }
    }

    #[test]

    fn exactly_32_bytes_are_read() {
        let (block, tx) = inputs(32);

        assert_eq!(get_compact_hash(&block).unwrap(), BlockHash([69; 32]));
        assert_eq!(get_compact_prev_hash(&block).unwrap(), BlockHash([69; 32]));
        assert_eq!(
            transaction::get_compact_txid(&tx).unwrap(),
            TxId::from_bytes([69; 32])
        );
    }
}
