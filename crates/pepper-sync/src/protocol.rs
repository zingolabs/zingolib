#![forbid(unsafe_code)]

use std::ops::Range;

use zcash_primitives::transaction::TxId;
use zcash_protocol::consensus::BlockHeight;
use zl_netutils::request;

pub(crate) use zl_netutils::lightwallet_protocol::{
    BlockId, BlockRange, CompactBlock, CompactOrchardAction, CompactPqTxOut, CompactSaplingOutput,
    CompactTx, GetAddressUtxosArg, GetAddressUtxosReply, GetSubtreeRootsArg, LightdInfo, PoolType,
    RawTransaction, SubtreeRoot, TransparentAddressBlockFilter, TreeState, TxFilter,
};

#[cfg(test)]
pub(crate) use zl_netutils::lightwallet_protocol::{
    ChainMetadata, CompactSaplingSpend, CompactTxIn, TxOut,
};

pub(crate) use tonic::{Code, Status, Streaming, TimeoutExpired, transport};

pub(crate) type CompactBlocks = Streaming<CompactBlock>;
pub(crate) type RawTransactions = Streaming<RawTransaction>;
pub(crate) type SubtreeRoots = Streaming<SubtreeRoot>;

pub(crate) const UNLIMITED_ENTRIES: u32 = 0;

const SHIELDED_POOL_TYPES: [PoolType; 3] =
    [PoolType::Sapling, PoolType::Orchard, PoolType::Ironwood];
pub(crate) const PQ_TRANSPARENT_POOL_TYPES: [PoolType; 1] = [PoolType::PqTransparent];
const EVERY_POOL_BY_DEFAULT: [PoolType; 0] = [];

const EXCLUSIVE_END: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockSpan {
    first: BlockHeight,
    last: BlockHeight,
}

impl BlockSpan {
    pub(crate) fn of(range: &Range<BlockHeight>) -> Option<Self> {
        (range.start < range.end).then(|| Self {
            first: range.start,
            last: range.end - EXCLUSIVE_END,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanTaskPools {
    pub(crate) legacy_transparent: bool,
    pub(crate) post_quantum: bool,
}

pub(crate) fn scan_task_pool_types(pools: ScanTaskPools) -> Vec<PoolType> {
    let legacy_transparent = pools.legacy_transparent.then_some(PoolType::Transparent);
    let post_quantum = pools.post_quantum.then_some(PoolType::PqTransparent);

    legacy_transparent
        .into_iter()
        .chain(post_quantum)
        .chain(SHIELDED_POOL_TYPES)
        .collect()
}

pub(crate) fn block_id_at(height: BlockHeight) -> BlockId {
    request::block_id(u64::from(height))
}

pub(crate) fn block_range(span: BlockSpan, pool_types: &[PoolType]) -> BlockRange {
    request::block_range(u64::from(span.first), u64::from(span.last), pool_types)
}

pub(crate) fn nullifier_range(span: BlockSpan) -> BlockRange {
    block_range(span, &EVERY_POOL_BY_DEFAULT)
}

pub(crate) fn tx_filter(txid: TxId) -> TxFilter {
    request::tx_filter(txid.as_ref().to_vec())
}

pub(crate) fn subtree_roots_arg(
    start_index: u32,
    shielded_protocol: i32,
    max_entries: u32,
) -> GetSubtreeRootsArg {
    GetSubtreeRootsArg {
        start_index,
        shielded_protocol,
        max_entries,
    }
}

pub(crate) fn address_utxos_arg(
    addresses: Vec<String>,
    start_height: BlockHeight,
    max_entries: u32,
) -> GetAddressUtxosArg {
    GetAddressUtxosArg {
        addresses,
        start_height: u64::from(start_height),
        max_entries,
    }
}

pub(crate) fn address_block_filter(
    address: String,
    span: BlockSpan,
) -> TransparentAddressBlockFilter {
    TransparentAddressBlockFilter {
        address,
        range: Some(nullifier_range(span)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GENESIS: u32 = 0;
    const FIRST: u32 = 3;
    const END: u32 = 6;
    const LAST: u32 = END - EXCLUSIVE_END;

    fn span(start: u32, end: u32) -> Option<BlockSpan> {
        BlockSpan::of(&(start.into()..end.into()))
    }

    #[test]
    fn a_scan_task_asks_for_each_transparent_pool_it_reads_and_every_shielded_pool() {
        for (legacy_transparent, post_quantum) in
            [(false, false), (true, false), (false, true), (true, true)]
        {
            let pool_types = scan_task_pool_types(ScanTaskPools {
                legacy_transparent,
                post_quantum,
            });

            assert_eq!(
                pool_types.contains(&PoolType::Transparent),
                legacy_transparent
            );
            assert_eq!(pool_types.contains(&PoolType::PqTransparent), post_quantum);
            assert!(pool_types.ends_with(&SHIELDED_POOL_TYPES));
        }
    }

    #[test]
    fn a_block_range_ends_at_the_block_below_its_exclusive_end() {
        let range = span(FIRST, END).map(|span| block_range(span, &SHIELDED_POOL_TYPES));

        assert_eq!(
            range,
            Some(request::block_range(
                u64::from(FIRST),
                u64::from(LAST),
                &SHIELDED_POOL_TYPES
            ))
        );
    }

    #[test]
    fn an_empty_block_range_builds_no_request() {
        assert_eq!(span(FIRST, FIRST), None);
    }

    #[test]
    fn an_inverted_block_range_builds_no_request() {
        assert_eq!(span(END, FIRST), None);
    }

    #[test]
    fn a_block_range_that_ends_at_genesis_builds_no_request() {
        assert_eq!(span(GENESIS, GENESIS), None);
    }
}
