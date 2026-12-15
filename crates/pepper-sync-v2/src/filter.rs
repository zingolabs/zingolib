//! Transparent block filters (ZIP: BIP158 Golomb-coded sets, `P = 28`, `M = 401884653`)
//!
//! - `CompactBlock.transparent_filter`, keyed by the block hash
//! - own coder (rust-bitcoin's `GcsFilterReader` fits, but its crate graph adds `AsRef` impls that break
//!   type inference in zingolib); rust-bitcoin kept as the test oracle

use std::collections::{BTreeSet, HashSet};

use siphasher::sip::SipHasher24;

use crate::proto::Block;

pub(crate) const FILTER_P: u8 = 28;
pub(crate) const FILTER_M: u64 = 401_884_653;
const OUTPUT_ITEM_PREFIX: u8 = 0x10;
const INPUT_ITEM_PREFIX: u8 = 0x11;
const OP_RETURN: u8 = 0x6a;
/// Leading block hash bytes forming the SipHash key `(k0, k1)`
const KEY_BYTES: usize = 16;
const KEY_HALF: usize = 8;
/// CompactSize markers for a following u16, u32 and u64
const COMPACT_SIZE_U16: u8 = 0xfd;
const COMPACT_SIZE_U32: u8 = 0xfe;
const COMPACT_SIZE_U64: u8 = 0xff;

/// Transparent outpoint (txid in internal byte order)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TransparentOutPoint {
    pub txid: [u8; 32],
    pub index: u32,
}

/// Wallet scripts (receives) and outpoints (spends) looked for in every block
///
/// - `items`: `0x10 || scriptPubKey` per script, `0x11 || txid || I2LEOSP_32(index)` per outpoint
/// - outpoints grow during sync (coins received in retrieved blocks)
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TransparentQuery {
    scripts: HashSet<Vec<u8>>,
    outpoints: BTreeSet<TransparentOutPoint>,
    items: Vec<Vec<u8>>,
}

fn output_item(script: &[u8]) -> Vec<u8> {
    [&[OUTPUT_ITEM_PREFIX][..], script].concat()
}

fn input_item(outpoint: &TransparentOutPoint) -> Vec<u8> {
    [
        &[INPUT_ITEM_PREFIX][..],
        &outpoint.txid,
        &outpoint.index.to_le_bytes(),
    ]
    .concat()
}

impl TransparentQuery {
    pub fn new(
        scripts: impl IntoIterator<Item = Vec<u8>>,
        outpoints: impl IntoIterator<Item = TransparentOutPoint>,
    ) -> Self {
        let mut query = Self::default();
        for script in scripts.into_iter().filter(|script| !script.is_empty()) {
            if !query.scripts.contains(&script) {
                query.items.push(output_item(&script));
                query.scripts.insert(script);
            }
        }
        query.add_outpoints(outpoints);
        query
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub(crate) fn items(&self) -> &[Vec<u8>] {
        &self.items
    }

    /// The watched scripts, sorted for a deterministic fold into a hash.
    ///
    /// Excludes `outpoints`: those grow during a normal sync as coins are
    /// discovered, so they are sync *progress*, not sync *identity* — folding
    /// them in here would make a store resumability check fail after every
    /// successful sync.
    pub(crate) fn scripts_sorted(&self) -> Vec<&[u8]> {
        let mut scripts: Vec<&[u8]> = self.scripts.iter().map(Vec::as_slice).collect();
        scripts.sort_unstable();
        scripts
    }

    pub(crate) fn has_script(&self, script: &[u8]) -> bool {
        self.scripts.contains(script)
    }

    pub(crate) fn outpoints(&self) -> impl Iterator<Item = &TransparentOutPoint> {
        self.outpoints.iter()
    }

    pub(crate) fn has_outpoint(&self, outpoint: &TransparentOutPoint) -> bool {
        self.outpoints.contains(outpoint)
    }

    /// Query of only the outpoints not yet held (re-match of filters already matched)
    pub(crate) fn add_outpoints(
        &mut self,
        outpoints: impl IntoIterator<Item = TransparentOutPoint>,
    ) -> Self {
        let mut added = Self::default();
        for outpoint in outpoints {
            if self.outpoints.insert(outpoint) {
                let item = input_item(&outpoint);
                self.items.push(item.clone());
                added.items.push(item);
                added.outpoints.insert(outpoint);
            }
        }
        added
    }
}

/// Distinct transparent filter items of `block` (coinbase = transaction index 0, no input items)
pub(crate) fn block_items(block: &Block) -> BTreeSet<Vec<u8>> {
    let mut items = BTreeSet::new();
    for tx in &block.vtx {
        for output in &tx.vout {
            if output
                .script_pub_key
                .first()
                .is_some_and(|op| *op != OP_RETURN)
            {
                items.insert(output_item(&output.script_pub_key));
            }
        }
        if tx.index != 0 {
            for input in &tx.vin {
                let Ok(txid) = input.prevout_txid.as_slice().try_into() else {
                    continue;
                };
                items.insert(input_item(&TransparentOutPoint {
                    txid,
                    index: input.prevout_index,
                }));
            }
        }
    }
    items
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FilterMatch {
    /// Empty filter field (index serves no filters)
    Absent,
    Miss,
    Hit,
}

/// SipHash key `(k0, k1)` from the first 16 bytes of `key_bytes` (`None` when shorter)
fn hasher(key_bytes: &[u8]) -> Option<SipHasher24> {
    let key = key_bytes.get(..KEY_BYTES)?;
    Some(SipHasher24::new_with_keys(
        u64::from_le_bytes(key[..KEY_HALF].try_into().ok()?),
        u64::from_le_bytes(key[KEY_HALF..].try_into().ok()?),
    ))
}

fn hash_to_range(hasher: &SipHasher24, item: &[u8], range: u64) -> u64 {
    ((u128::from(hasher.hash(item)) * u128::from(range)) >> 64) as u64
}

/// Matches block `filter` (keyed by `block_hash`, internal byte order) against `query`
///
/// - `None` for a block hash shorter than the key or an undecodable filter
pub(crate) fn match_block(
    block_hash: &[u8],
    filter: &[u8],
    query: &TransparentQuery,
) -> Option<FilterMatch> {
    match_filter(block_hash, filter, &query.items)
}

/// Matches `filter` keyed by the first 16 bytes of `key` against `items`
pub(crate) fn match_filter(key: &[u8], filter: &[u8], items: &[Vec<u8>]) -> Option<FilterMatch> {
    if filter.is_empty() {
        return Some(FilterMatch::Absent);
    }
    let hasher = hasher(key)?;
    let (count, bitstream) = compact_size(filter)?;
    if count == 0 || items.is_empty() {
        return Some(FilterMatch::Miss);
    }
    let range = count.checked_mul(FILTER_M)?;
    let mut targets = items
        .iter()
        .map(|item| hash_to_range(&hasher, item, range))
        .collect::<Vec<_>>();
    targets.sort_unstable();

    // one pass over the sorted set, stopping at the first equal value
    let mut reader = BitReader {
        bytes: bitstream,
        position: 0,
    };
    let mut targets = targets.into_iter().peekable();
    let mut value = 0u64;
    for _ in 0..count {
        value = value.checked_add(reader.golomb_rice()?)?;
        while targets.next_if(|target| *target < value).is_some() {}
        match targets.peek() {
            None => return Some(FilterMatch::Miss),
            Some(target) if *target == value => return Some(FilterMatch::Hit),
            Some(_) => {}
        }
    }
    Some(FilterMatch::Miss)
}

/// Item count of an encoded filter (`0` for an empty or undecodable one)
pub(crate) fn filter_item_count(filter: &[u8]) -> u64 {
    compact_size(filter).map_or(0, |(count, _)| count)
}

/// BIP158 encoding of distinct `items` keyed by the first 16 bytes of `key` (`None` when shorter)
pub(crate) fn encode_filter(key: &[u8], items: &BTreeSet<Vec<u8>>) -> Option<Vec<u8>> {
    let hasher = hasher(key)?;
    let count = items.len() as u64;
    let range = count.checked_mul(FILTER_M)?;
    let mut values = items
        .iter()
        .map(|item| hash_to_range(&hasher, item, range))
        .collect::<Vec<_>>();
    values.sort_unstable();
    let mut writer = BitWriter::default();
    let mut last = 0;
    for value in values {
        writer.golomb_rice(value - last);
        last = value;
    }
    let mut encoded = compact_size_bytes(count);
    encoded.extend(writer.bytes);
    Some(encoded)
}

fn compact_size_bytes(count: u64) -> Vec<u8> {
    match count {
        0..0xfd => vec![count as u8],
        0xfd..=0xffff => [&[COMPACT_SIZE_U16][..], &(count as u16).to_le_bytes()].concat(),
        0x1_0000..=0xffff_ffff => [&[COMPACT_SIZE_U32][..], &(count as u32).to_le_bytes()].concat(),
        _ => [&[COMPACT_SIZE_U64][..], &count.to_le_bytes()].concat(),
    }
}

/// Minimal CompactSize count and the bytes after it
fn compact_size(bytes: &[u8]) -> Option<(u64, &[u8])> {
    let (marker, rest) = bytes.split_first()?;
    let (width, minimum) = match *marker {
        COMPACT_SIZE_U16 => (2, u64::from(COMPACT_SIZE_U16)),
        COMPACT_SIZE_U32 => (4, 1 << 16),
        COMPACT_SIZE_U64 => (8, 1 << 32),
        count => return Some((u64::from(count), rest)),
    };
    let (value, rest) = rest.split_at_checked(width)?;
    let mut le_bytes = [0; 8];
    le_bytes[..width].copy_from_slice(value);
    let count = u64::from_le_bytes(le_bytes);
    (count >= minimum).then_some((count, rest))
}

/// MSB-first bit reader (BIP158 bitstream)
struct BitReader<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl BitReader<'_> {
    fn bit(&mut self) -> Option<u64> {
        let byte = self.bytes.get(self.position / 8)?;
        let bit = byte >> (7 - self.position % 8) & 1;
        self.position += 1;
        Some(u64::from(bit))
    }

    /// Unary quotient, then `FILTER_P` remainder bits
    fn golomb_rice(&mut self) -> Option<u64> {
        let mut quotient = 0u64;
        while self.bit()? == 1 {
            quotient += 1;
        }
        let remainder = (0..FILTER_P).try_fold(0u64, |acc, _| Some(acc << 1 | self.bit()?))?;
        quotient.checked_mul(1 << FILTER_P)?.checked_add(remainder)
    }
}

/// MSB-first bit writer, last byte zero-padded
#[derive(Default)]
struct BitWriter {
    bytes: Vec<u8>,
    bits: usize,
}

impl BitWriter {
    fn bit(&mut self, bit: bool) {
        if self.bits.is_multiple_of(8) {
            self.bytes.push(0);
        }
        if bit {
            *self.bytes.last_mut().expect("byte pushed above") |= 1 << (7 - self.bits % 8);
        }
        self.bits += 1;
    }

    fn golomb_rice(&mut self, value: u64) {
        for _ in 0..value >> FILTER_P {
            self.bit(true);
        }
        self.bit(false);
        for shift in (0..FILTER_P).rev() {
            self.bit(value >> shift & 1 == 1);
        }
    }
}

#[cfg(test)]
mod tests;
