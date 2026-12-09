use bitcoin::bip158::{GcsFilterReader, GcsFilterWriter};

use super::{FILTER_M, FILTER_P, FilterMatch, TransparentOutPoint, TransparentQuery, match_block};

/// zingod's vector (packages/zingod-index-compact-block-v2/tests/data/transparent_filter_golden.json)
const ZINGOD_GOLDEN: &str = include_str!("../../test-data/zingod_transparent_filter_golden.json");

fn hex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).expect("hex golden value"))
        .collect()
}

/// - items rebuilt from scripts and outpoints through `TransparentQuery`, byte-equal to zingod's
/// - every member matches, the absent outpoint misses, `00` = filter of 0 items
#[test]
fn zingod_golden_vector_decodes_and_matches() {
    let vector: serde_json::Value = serde_json::from_str(ZINGOD_GOLDEN).expect("golden JSON");
    let text = |key: &str| vector[key].as_str().expect("string field").to_string();
    assert_eq!(
        (vector["p"].as_u64(), vector["m"].as_u64()),
        (Some(u64::from(FILTER_P)), Some(FILTER_M))
    );
    let block_hash = hex(&text("block_hash_internal"));
    let (k0, k1) = sip_keys(&block_hash);
    assert_eq!(
        (format!("{k0:#018x}"), format!("{k1:#018x}")),
        (text("siphash_k0"), text("siphash_k1"))
    );
    let items = vector["items"]
        .as_array()
        .expect("items array")
        .iter()
        .map(|item| hex(item.as_str().expect("hex item")))
        .collect::<Vec<_>>();
    let query_of = |item: &[u8]| match item.split_first() {
        Some((0x10, script)) => TransparentQuery::new([script.to_vec()], []),
        Some((0x11, outpoint)) => TransparentQuery::new(
            [],
            [TransparentOutPoint {
                txid: outpoint[..32].try_into().expect("32-byte txid"),
                index: u32::from_le_bytes(outpoint[32..].try_into().expect("4-byte index")),
            }],
        ),
        _ => panic!("golden item with an unknown prefix: {item:?}"),
    };
    let filter = hex(&text("filter"));
    assert_eq!(rust_bitcoin_filter(&block_hash, &items), filter);

    let matches = items
        .iter()
        .map(|item| {
            let query = query_of(item);
            assert_eq!(query.items, vec![item.clone()], "item layout");
            match_block(&block_hash, &filter, &query) == Some(FilterMatch::Hit)
        })
        .collect::<Vec<_>>();
    let expected = vector["members_match"]
        .as_array()
        .expect("members_match array")
        .iter()
        .map(|member| member.as_bool().expect("bool"))
        .collect::<Vec<_>>();
    assert_eq!(matches, expected);
    let absent = query_of(&hex(&text("absent_item")));
    assert_eq!(
        match_block(&block_hash, &filter, &absent) == Some(FilterMatch::Hit),
        vector["absent_matches"].as_bool().expect("bool")
    );
    let empty_set = hex(&text("empty_filter"));
    assert_eq!(rust_bitcoin_filter(&block_hash, &[]), empty_set);
    assert_eq!(
        items
            .iter()
            .map(|item| match_block(&block_hash, &empty_set, &query_of(item)))
            .collect::<Vec<_>>(),
        vec![Some(FilterMatch::Miss); items.len()],
        "0-item filter (present, not absent)"
    );
}

fn sip_keys(block_hash: &[u8]) -> (u64, u64) {
    (
        u64::from_le_bytes(block_hash[..8].try_into().expect("8 bytes")),
        u64::from_le_bytes(block_hash[8..16].try_into().expect("8 bytes")),
    )
}

fn rust_bitcoin_filter(block_hash: &[u8], items: &[Vec<u8>]) -> Vec<u8> {
    let (k0, k1) = sip_keys(block_hash);
    let mut filter = Vec::new();
    let mut writer = GcsFilterWriter::new(&mut filter, k0, k1, FILTER_M, FILTER_P);
    items.iter().for_each(|item| writer.add_element(item));
    writer.finish().expect("in-memory write");
    filter
}

#[test]
fn empty_filters_are_absent_and_malformed_inputs_are_rejected() {
    let block_hash = [7; 32];
    let query = TransparentQuery::new([vec![0x51]], []);
    let one_item = rust_bitcoin_filter(&block_hash, &query.items);
    type Case<'a> = (
        &'a str,
        &'a [u8],
        &'a [u8],
        &'a TransparentQuery,
        Option<FilterMatch>,
    );
    let cases: [Case; 6] = [
        (
            "empty field = absent",
            &block_hash,
            &[],
            &query,
            Some(FilterMatch::Absent),
        ),
        (
            "empty set (N = 0)",
            &block_hash,
            &[0x00],
            &query,
            Some(FilterMatch::Miss),
        ),
        (
            "empty query",
            &block_hash,
            &one_item,
            &TransparentQuery::default(),
            Some(FilterMatch::Miss),
        ),
        (
            "member",
            &block_hash,
            &one_item,
            &query,
            Some(FilterMatch::Hit),
        ),
        (
            "truncated CompactSize",
            &block_hash,
            &[0xfd, 0x01],
            &query,
            None,
        ),
        (
            "block hash shorter than the key",
            &block_hash[..15],
            &one_item,
            &query,
            None,
        ),
    ];
    for (case, hash, filter, query, expected) in cases {
        assert_eq!(match_block(hash, filter, query), expected, "{case}");
    }
}

/// - oracle: rust-bitcoin's `GcsFilterReader` with the ZIP's `P`, `M` and block key
/// - 300 filters of 1..=600 items (1- and 3-byte CompactSize), each queried with members and strangers
#[test]
fn decoder_agrees_with_rust_bitcoin_reader() {
    const FILTERS: u64 = 300;
    let mut hits = 0;
    for case in 0..FILTERS {
        let block_hash = [&case.to_le_bytes()[..], &[0x3c; 24]].concat();
        let (k0, k1) = sip_keys(&block_hash);
        let size = 1 + (case * 7919) % 600;
        let items = (0..size)
            .map(|seed| [&[0x10][..], &(case << 20 | seed).to_le_bytes()].concat())
            .collect::<Vec<_>>();
        let filter = rust_bitcoin_filter(&block_hash, &items);
        let queries = [
            vec![items[(case % size) as usize].clone()],
            vec![[&[0x11][..], &case.to_le_bytes()].concat()],
            (0..case % 50)
                .map(|seed| [&[0x10][..], &(u64::MAX - seed).to_le_bytes()].concat())
                .chain([items[0].clone()])
                .collect(),
        ];
        for items in queries {
            let oracle = GcsFilterReader::new(k0, k1, FILTER_M, FILTER_P)
                .match_any(&mut &filter[..], items.iter().map(Vec::as_slice))
                .expect("well-formed filter");
            let query = TransparentQuery {
                items,
                ..TransparentQuery::default()
            };
            let decoded = match_block(&block_hash, &filter, &query);
            assert_eq!(
                decoded,
                Some(if oracle {
                    FilterMatch::Hit
                } else {
                    FilterMatch::Miss
                }),
                "filter {case} ({size} items)"
            );
            hits += usize::from(oracle);
        }
    }
    assert_eq!(
        hits,
        2 * FILTERS as usize,
        "members in queries 0 and 2 only"
    );
}

/// - encoder = zingod's golden filter byte for byte, `00` for no items
/// - 300 random-ish items (3-byte CompactSize) round-trip through the decoder and rust-bitcoin's writer
/// - `block_items`: output scripts minus empty / `OP_RETURN`, inputs of non-coinbase transactions only, deduplicated
#[test]
fn encoder_reproduces_golden_filters_and_block_items_follow_the_spec() {
    use std::collections::BTreeSet;

    use super::{block_items, encode_filter, filter_item_count};
    use crate::proto::{Block, Transaction, TxIn, TxOut};

    let vector: serde_json::Value = serde_json::from_str(ZINGOD_GOLDEN).expect("golden JSON");
    let text = |key: &str| vector[key].as_str().expect("string field").to_string();
    let zingod_items = vector["items"]
        .as_array()
        .expect("items array")
        .iter()
        .map(|item| hex(item.as_str().expect("hex item")))
        .collect::<BTreeSet<_>>();
    let zingod_hash = hex(&text("block_hash_internal"));
    assert_eq!(
        encode_filter(&zingod_hash, &zingod_items),
        Some(hex(&text("filter"))),
        "zingod vector"
    );
    assert_eq!(
        encode_filter(&zingod_hash, &BTreeSet::new()),
        Some(hex(&text("empty_filter")))
    );
    assert_eq!(encode_filter(&[0; 15], &zingod_items), None, "short key");

    let many = (0u32..300)
        .map(|seed| [&[0x10][..], &seed.wrapping_mul(2_654_435_761).to_le_bytes()].concat())
        .collect::<BTreeSet<_>>();
    let encoded = encode_filter(&zingod_hash, &many).expect("32-byte key");
    assert_eq!(filter_item_count(&encoded), 300);
    assert_eq!(
        encoded,
        rust_bitcoin_filter(&zingod_hash, &many.iter().cloned().collect::<Vec<_>>())
    );
    let query = TransparentQuery {
        items: many.iter().cloned().collect(),
        ..TransparentQuery::default()
    };
    assert_eq!(
        match_block(&zingod_hash, &encoded, &query),
        Some(FilterMatch::Hit)
    );

    let input = |txid: u8, index| TxIn {
        prevout_txid: vec![txid; 32],
        prevout_index: index,
    };
    let output = |script: &[u8]| TxOut {
        value: 1,
        script_pub_key: script.to_vec(),
    };
    let tx = |index, vin, vout| Transaction {
        index,
        vin,
        vout,
        ..Transaction::default()
    };
    let block = Block {
        vtx: vec![
            tx(
                0,
                vec![input(0, u32::MAX)],
                vec![output(&[0x51]), output(&[])],
            ),
            tx(
                1,
                vec![input(7, 2), input(7, 2)],
                vec![output(&[0x6a, 0x01]), output(&[0x51]), output(&[0x52])],
            ),
        ],
        ..Block::default()
    };
    let expected = [
        vec![0x10, 0x51],
        vec![0x10, 0x52],
        [&[0x11][..], &[7; 32], &2u32.to_le_bytes()].concat(),
    ]
    .into_iter()
    .collect::<BTreeSet<_>>();
    assert_eq!(block_items(&block), expected);
}
