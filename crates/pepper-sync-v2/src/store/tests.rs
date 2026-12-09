use incrementalmerkletree::Position;
use zcash_protocol::{ShieldedPool, consensus::BlockHeight};
use zip32::{AccountId, Scope};

use orchard::tree::MerkleHashOrchard;

use super::{Balance, LatestView, StagedWrite, WalletStore};
use crate::{
    filter::TransparentOutPoint,
    scan::{KeyOwner, MempoolTx, NoteWitness, ReceivedNote, Spendability},
    transparent::{TransparentCoin, TransparentSpend},
};

/// - every record kind round-trips through `write` / `read` and `save` / `load`; balance from the latest view
/// - crash after staging (synced `.tmp`, no rename) → the previous file still loads, unchanged
/// - next save replaces both; a torn, foreign, newer-version or out-of-range file fails to load instead of loading wrong
#[test]
fn saves_are_atomic_and_round_trip_every_record() {
    let height = BlockHeight::from_u32;
    let note = |pool, value, spent_at: Option<u32>, memo: Option<u8>| ReceivedNote {
        pool,
        owner: KeyOwner {
            account: AccountId::ZERO,
            scope: Scope::Internal,
        },
        height: height(2_000_100),
        txid: vec![0x21; 32],
        position: Position::from(77),
        value,
        commitment: [0x33; 32],
        nullifier: [0x44; 32],
        spent_at: spent_at.map(height),
        memo: memo.map(|byte| [byte; 512]),
        spendability: match spent_at {
            Some(_) => Spendability::Spent,
            None => Spendability::Unchecked,
        },
    };
    let node = |seed: u8| {
        let mut bytes = [0; 32];
        bytes[0] = seed;
        bytes
    };
    let sapling_witness = NoteWitness::Sapling(
        sapling_crypto::MerklePath::from_parts(
            (0..32)
                .map(|level| sapling_crypto::Node::from_bytes(node(level)).expect("valid node"))
                .collect(),
            Position::from(77),
        )
        .expect("32 siblings"),
    );
    let orchard_witness = NoteWitness::Orchard(
        incrementalmerkletree::MerklePath::from_parts(
            (0..32)
                .map(|level| MerkleHashOrchard::from_bytes(&node(100 + level)).expect("valid node"))
                .collect(),
            Position::from(77),
        )
        .expect("32 siblings"),
    );
    let outpoint = TransparentOutPoint {
        txid: [0x55; 32],
        index: 3,
    };
    let store = |tip: u32, resume: &[u8]| WalletStore {
        sapling_activation: 419_200,
        birthday: 2_000_000,
        keys: [0x5a; 16],
        resume: Some((2_001_920, resume.to_vec())),
        latest: LatestView {
            tip: Some(height(tip)),
            tip_hash: vec![0xab; 32],
            anchor: Some(height(tip)),
            anchor_roots: [None, Some([0x88; 32]), None],
            notes: vec![
                ReceivedNote {
                    spendability: Spendability::Witnessed(sapling_witness.clone()),
                    ..note(ShieldedPool::Sapling, 10, None, Some(7))
                },
                note(ShieldedPool::Orchard, 20, Some(2_000_200), None),
                ReceivedNote {
                    spendability: Spendability::Witnessed(orchard_witness.clone()),
                    ..note(ShieldedPool::Ironwood, 30, None, None)
                },
                ReceivedNote {
                    spendability: Spendability::AboveAnchor,
                    ..note(ShieldedPool::Orchard, 1, None, None)
                },
                ReceivedNote {
                    spendability: Spendability::SubtreeUnscanned,
                    ..note(ShieldedPool::Orchard, 2, None, None)
                },
                note(ShieldedPool::Orchard, 4, None, None),
            ],
            coins: vec![
                TransparentCoin {
                    outpoint,
                    height: height(2_000_150),
                    value: 40,
                    script: vec![0x76, 0xa9],
                    spent_at: None,
                },
                TransparentCoin {
                    outpoint: TransparentOutPoint {
                        index: 4,
                        ..outpoint
                    },
                    height: height(2_000_150),
                    value: 50,
                    script: vec![0x76, 0xa9],
                    spent_at: Some(height(2_000_160)),
                },
            ],
            spends: vec![TransparentSpend {
                outpoint: TransparentOutPoint {
                    index: 4,
                    ..outpoint
                },
                height: height(2_000_160),
                txid: [0x66; 32],
            }],
            mempool: vec![MempoolTx {
                txid: vec![0x77; 32],
                received: [1, 2, 3],
                notes_spent: 1,
                transparent: true,
            }],
        },
    };
    let first = store(2_003_000, &[1, 2, 3]);
    let mut bytes = Vec::new();
    first.write(&mut bytes).expect("in-memory write");
    assert_eq!(WalletStore::read(&bytes[..]).expect("own bytes"), first);
    assert_eq!(
        first.balance(),
        Balance {
            sapling: 10,
            orchard: 7,
            ironwood: 30,
            transparent: 40
        }
    );
    assert_eq!(first.resume_height(), Some(height(2_001_920)));
    let mut unwitnessed = first.clone();
    unwitnessed.latest.notes[0].spendability = Spendability::Unchecked;
    let mut unwitnessed_bytes = Vec::new();
    unwitnessed
        .write(&mut unwitnessed_bytes)
        .expect("in-memory write");
    assert_eq!(
        bytes.len() - unwitnessed_bytes.len(),
        32 * 32,
        "a witness: its 32 siblings after the note's one-byte standing"
    );

    let directory = tempfile::tempdir().expect("scratch directory");
    let path = directory.path().join("zingo-wallet.dat.lcp-v2");
    let staged_path = directory.path().join("zingo-wallet.dat.lcp-v2.tmp");
    assert_eq!(WalletStore::load(&path).expect("absent file"), None);
    first.save(&path).expect("first save");
    assert_eq!(
        WalletStore::load(&path).expect("saved file"),
        Some(first.clone())
    );

    let second = store(2_003_500, &[4, 5, 6, 7]);
    drop(StagedWrite::stage(&path, &second).expect("staged"));
    assert!(staged_path.exists(), "crash leaves the staged file");
    assert_eq!(
        WalletStore::load(&path).expect("previous file intact"),
        Some(first.clone())
    );

    second.save(&path).expect("second save");
    assert_eq!(
        WalletStore::load(&path).expect("replaced file"),
        Some(second)
    );
    assert!(!staged_path.exists(), "staged file renamed into place");

    for (case, corrupt) in [
        ("torn", bytes[..bytes.len() / 2].to_vec()),
        ("foreign", [b"ZWLT".as_slice(), &bytes[4..]].concat()),
        ("newer version", [&bytes[..4], &[2], &bytes[5..]].concat()),
        ("trailing", [bytes.as_slice(), &[0]].concat()),
        (
            "birthday past u32",
            [&bytes[..13], &(1u64 << 32).to_le_bytes()[..], &bytes[21..]].concat(),
        ),
    ] {
        std::fs::write(&path, corrupt).expect("scratch write");
        assert!(WalletStore::load(&path).is_err(), "{case} file loaded");
    }
}
