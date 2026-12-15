use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rand::{SeedableRng as _, rngs::StdRng};

use super::{BatchRecord, Retriever, WINDOW_LENGTH, WindowBlock, draw_decoy, window_of};
use crate::{
    client::BlockTransport,
    error::SyncError,
    filter::{TransparentOutPoint, TransparentQuery, block_items, encode_filter},
    proto::{Block, Transaction, TxIn, TxOut},
};

/// In-memory `GetBlock` server (best chain by height) recording every request (height, time since start)
#[derive(Clone)]
struct MapTransport {
    blocks: Arc<Mutex<BTreeMap<u64, Block>>>,
    log: Arc<Mutex<Vec<(u64, Duration)>>>,
    started: tokio::time::Instant,
}

impl BlockTransport for MapTransport {
    async fn get_block(&self, height: u64) -> Result<Block, tonic::Status> {
        self.log
            .lock()
            .expect("log lock")
            .push((height, self.started.elapsed()));
        self.blocks
            .lock()
            .expect("blocks lock")
            .get(&height)
            .cloned()
            .ok_or_else(|| tonic::Status::not_found("no such block"))
    }
}

fn hash(height: u64) -> Vec<u8> {
    [&height.to_le_bytes()[..], &[0xc3; 24]].concat()
}

/// - window 0: 30 blocks, items only in two (weights 3 and 1), 6 real requests while still open
/// - window 1: 10 blocks, items only in one, no real request
/// - shape: window 0 = 2 batches (4 reals, 2 reals + 2 decoys), window 1 = 1 batch of 4 decoys
/// - decoys only from item-holding blocks of their own window; every request delayed within `[0, 60 s]`
/// - decoy draw ∝ items (3:1 → ~75%), uniform over blocks when the window holds no items
#[tokio::test(start_paused = true)]
async fn windows_send_fixed_batches_with_item_weighted_decoys_and_bounded_delays() {
    let base = 122 * WINDOW_LENGTH;
    let next = base + WINDOW_LENGTH;
    let weight = |height: u64| match height {
        _ if height == base + 10 => 3,
        _ if height == base + 20 => 1,
        _ if height == next + 3 => 5,
        _ => 0,
    };
    let heights = (base..base + 30).chain(next..next + 10).collect::<Vec<_>>();
    let blocks = heights
        .iter()
        .map(|&height| {
            (
                height,
                Block {
                    height,
                    hash: hash(height),
                    ..Block::default()
                },
            )
        })
        .collect::<BTreeMap<_, _>>();
    let window_block = |height: u64| WindowBlock {
        height,
        hash: hash(height),
        filter: Vec::new(),
        weight: weight(height),
    };
    let log = Arc::new(Mutex::new(Vec::new()));
    let transport = MapTransport {
        blocks: Arc::new(Mutex::new(blocks)),
        log: log.clone(),
        started: tokio::time::Instant::now(),
    };
    let mut retriever = Retriever::new(
        transport,
        Duration::from_secs(60),
        StdRng::seed_from_u64(7),
        false,
    );

    retriever.record((base..base + 30).map(window_block));
    for real in base + 1..=base + 6 {
        retriever.request(real, false);
    }
    assert!(retriever.batches.is_empty(), "open window sends nothing");
    retriever.record((next..next + 10).map(window_block));
    retriever.close_all();
    let mut retrieved = Vec::new();
    while let Some(blocks) = retriever.next().await {
        retrieved.extend(
            blocks
                .expect("all blocks served")
                .into_iter()
                .map(|block| block.height),
        );
    }
    retrieved.sort_unstable();

    let shape = retriever
        .batches
        .iter()
        .map(|batch| {
            (
                batch.window - window_of(base),
                batch.heights.len(),
                batch.real,
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(shape, vec![(0, 4, 4), (0, 4, 2), (1, 4, 0)]);
    assert_eq!(retrieved, (base + 1..=base + 6).collect::<Vec<_>>());
    let reals = (base + 1..=base + 6).collect::<BTreeSet<_>>();
    let decoys = retriever
        .batches
        .iter()
        .flat_map(
            |BatchRecord {
                 window, heights, ..
             }| {
                heights
                    .iter()
                    .filter(|height| !reals.contains(height))
                    .map(move |height| (*window, *height))
            },
        )
        .collect::<Vec<_>>();
    assert_eq!(
        decoys.len(),
        6,
        "2 fill window 0's second batch, 4 fill window 1's"
    );
    for (window, decoy) in decoys {
        assert_eq!(
            window_of(decoy),
            window,
            "decoy {decoy} from its own window"
        );
        assert!(weight(decoy) > 0, "decoy {decoy} holds items");
    }
    let requests = log.lock().expect("log lock").clone();
    assert_eq!(
        requests.len(),
        12,
        "every batch request sent, decoys included"
    );
    assert!(
        requests
            .iter()
            .all(|(_, delay)| *delay <= Duration::from_secs(60)),
        "{requests:?}"
    );
    assert!(
        requests.iter().any(|(_, delay)| *delay > Duration::ZERO),
        "delay applied: {requests:?}"
    );
    assert!(retriever.is_idle());

    let mut rng = StdRng::seed_from_u64(11);
    let weighted = [window_block(base + 10), window_block(base + 20)];
    let draws = 20_000;
    let heavy = (0..draws)
        .filter(|_| draw_decoy(&weighted, &[3, 4], &mut rng) == base + 10)
        .count();
    assert!(
        (14_600..15_400).contains(&heavy),
        "{heavy} of {draws} ≈ 3/4"
    );
    let itemless = [window_block(base + 1), window_block(base + 2)];
    let drawn = (0..100)
        .map(|_| draw_decoy(&itemless, &[0, 0], &mut rng))
        .collect::<BTreeSet<_>>();
    assert_eq!(drawn, BTreeSet::from([base + 1, base + 2]));
}

/// - filter-matched block whose transactions reproduce its filter → retrieved once (4 requests of it)
/// - outpoint found later matching the same block → held copy handed back, no further request
/// - same height served with an extra output → `FilterMismatch` (server not to be used again)
/// - same height served under another hash (chain reorganized) → block discarded, retrieval still owed and not
///   sent again by itself; `retry_discarded` (scanned chain confirmed) sends it again: the scanned block now →
///   retrieved, another hash again → `RetrievedBlockMismatch`
#[tokio::test]
async fn retrieved_blocks_must_be_the_scanned_block_and_reproduce_its_filter() {
    let height = 122 * WINDOW_LENGTH + 5;
    let wallet_script = vec![0x76, 0xa9, 0x14, 0x42];
    let honest = Block {
        height,
        hash: hash(height),
        vtx: vec![
            Transaction {
                index: 0,
                txid: vec![1; 32],
                vin: vec![TxIn {
                    prevout_txid: vec![0; 32],
                    prevout_index: u32::MAX,
                }],
                vout: vec![TxOut {
                    value: 5,
                    script_pub_key: vec![0x51],
                }],
                ..Transaction::default()
            },
            Transaction {
                index: 1,
                txid: vec![2; 32],
                vin: vec![TxIn {
                    prevout_txid: vec![9; 32],
                    prevout_index: 1,
                }],
                vout: vec![TxOut {
                    value: 7,
                    script_pub_key: wallet_script,
                }],
                ..Transaction::default()
            },
        ],
        ..Block::default()
    };
    let filter = encode_filter(&honest.hash, &block_items(&honest)).expect("32-byte hash");
    let mut tampered = honest.clone();
    tampered.vtx[1].vout.push(TxOut {
        value: 1,
        script_pub_key: vec![0x52],
    });
    let rehashed = Block {
        hash: hash(height + 1),
        ..honest.clone()
    };
    let log = Arc::new(Mutex::new(Vec::new()));
    let serving = |block: &Block| Arc::new(Mutex::new(BTreeMap::from([(height, block.clone())])));
    let retrieve = async |blocks: Arc<Mutex<BTreeMap<u64, Block>>>| {
        let transport = MapTransport {
            blocks,
            log: log.clone(),
            started: tokio::time::Instant::now(),
        };
        let mut retriever =
            Retriever::new(transport, Duration::ZERO, StdRng::seed_from_u64(3), false);
        retriever.record([WindowBlock {
            height,
            hash: hash(height),
            filter: filter.clone(),
            weight: 3,
        }]);
        retriever.request(height, true);
        retriever.close_all();
        let mut retrieved = Vec::new();
        while let Some(blocks) = retriever.next().await {
            retrieved.extend(blocks?);
        }
        Ok::<_, SyncError>((retrieved, retriever))
    };

    let (retrieved, mut retriever) = retrieve(serving(&honest)).await.expect("honest block");
    assert_eq!(retrieved, vec![honest.clone()]);
    let spent_here = TransparentQuery::new(
        [],
        [TransparentOutPoint {
            txid: [9; 32],
            index: 1,
        }],
    );
    let rematch = retriever
        .rematch(height - 1, &spent_here)
        .expect("valid filter");
    assert_eq!(
        (rematch.hits, rematch.held),
        (vec![height], vec![honest.clone()])
    );
    assert!(retriever.is_idle(), "held block not requested again");
    assert_eq!(log.lock().expect("log lock").len(), 4);
    assert!(matches!(
        retrieve(serving(&tampered)).await.map(|(retrieved, _)| retrieved),
        Err(SyncError::FilterMismatch { height: failed }) if failed == height
    ));

    for (case, served_on_retry, expected) in [
        ("server back on the scanned chain", &honest, Some(&honest)),
        ("another hash again", &rehashed, None),
    ] {
        let served = serving(&rehashed);
        log.lock().expect("log lock").clear();
        let (retrieved, mut retriever) = retrieve(served.clone())
            .await
            .expect("discarded block fails nothing");
        assert_eq!(
            (
                retrieved,
                retriever.is_idle(),
                log.lock().expect("log lock").len()
            ),
            (Vec::new(), false, 4),
            "{case}: discarded, still owed, not sent again unprompted"
        );
        served
            .lock()
            .expect("blocks lock")
            .insert(height, served_on_retry.clone());
        retriever.retry_discarded(height + 1);
        let retried = retriever.next().await.expect("batch sent again");
        match expected {
            Some(block) => {
                assert_eq!(
                    retried.expect("scanned block served"),
                    vec![block.clone()],
                    "{case}"
                );
                assert!(retriever.is_idle(), "{case}");
            }
            None => assert!(
                matches!(retried, Err(SyncError::RetrievedBlockMismatch { height: failed }) if failed == height),
                "{case}"
            ),
        }
        assert_eq!(
            log.lock().expect("log lock").len(),
            8,
            "{case}: one more batch of 4"
        );
    }
}

/// `GetBlock` server answering `code` for `fails_for`, then the block; logs each request's time since start
#[derive(Clone)]
struct FailingTransport {
    block: Block,
    code: tonic::Code,
    fails_for: Duration,
    started: tokio::time::Instant,
    log: Arc<Mutex<Vec<Duration>>>,
}

impl BlockTransport for FailingTransport {
    async fn get_block(&self, _: u64) -> Result<Block, tonic::Status> {
        let at = self.started.elapsed();
        self.log.lock().expect("log lock").push(at);
        match at < self.fails_for {
            true => Err(tonic::Status::new(self.code, "scripted")),
            false => Ok(self.block.clone()),
        }
    }
}

/// One batch (the real request and 3 decoys of the window's only block), no request delay:
/// - `UNAVAILABLE` for 5 s → each request sent again 3 s after its failure, the block retrieved on the third
/// - `UNAVAILABLE` throughout → `Retrieval` naming the height after 3 attempts per request, no fourth
/// - `NOT_FOUND` → `Retrieval` at once (a retry cannot change it)
#[tokio::test(start_paused = true)]
async fn failed_retrievals_are_sent_again_twice_unless_the_status_is_permanent() {
    let height = 122 * WINDOW_LENGTH + 5;
    let block = Block {
        height,
        hash: hash(height),
        ..Block::default()
    };
    let seconds = Duration::from_secs;
    let cases = [
        (
            tonic::Code::Unavailable,
            seconds(5),
            Ok(vec![block.clone()]),
            [[seconds(0); 4], [seconds(3); 4], [seconds(6); 4]].concat(),
        ),
        (
            tonic::Code::Unavailable,
            Duration::MAX,
            Err(tonic::Code::Unavailable),
            [[seconds(0); 4], [seconds(3); 4], [seconds(6); 4]].concat(),
        ),
        (
            tonic::Code::NotFound,
            Duration::MAX,
            Err(tonic::Code::NotFound),
            vec![seconds(0); 4],
        ),
    ];
    for (code, fails_for, expected, requests) in cases {
        let log = Arc::new(Mutex::new(Vec::new()));
        let transport = FailingTransport {
            block: block.clone(),
            code,
            fails_for,
            started: tokio::time::Instant::now(),
            log: log.clone(),
        };
        let mut retriever =
            Retriever::new(transport, Duration::ZERO, StdRng::seed_from_u64(3), false);
        retriever.record([WindowBlock {
            height,
            hash: hash(height),
            filter: Vec::new(),
            weight: 1,
        }]);
        retriever.request(height, false);
        retriever.close_all();

        let retrieved = retriever.next().await.expect("one batch in flight");

        let outcome = match retrieved {
            Ok(blocks) => Ok(blocks),
            Err(SyncError::Retrieval {
                height: failed,
                status,
            }) if failed == height => Err(status.code()),
            Err(other) => panic!("{code:?} for {fails_for:?}: {other}"),
        };
        assert_eq!(
            (outcome, log.lock().expect("log lock").clone()),
            (expected, requests),
            "{code:?} for {fails_for:?}"
        );
    }
}

/// A tip refusal rescans via `reset()`, which may run with a fetch task from the
/// previous window still in flight. `reset()` must abort and drain it, not just
/// assert it's already gone — otherwise the rescan records a fresh window at the
/// same index with `in_flight` starting at 0, and the stale task's completion
/// later underflows that counter in `finish()`.
#[tokio::test(start_paused = true)]
async fn reset_drains_a_task_left_in_flight_before_forgetting_its_window() {
    let height = 10;
    let block = || WindowBlock {
        height,
        hash: hash(height),
        filter: Vec::new(),
        weight: 1,
    };
    let transport = MapTransport {
        blocks: Arc::new(Mutex::new(BTreeMap::from([(
            height,
            Block {
                height,
                hash: hash(height),
                ..Block::default()
            },
        )]))),
        log: Arc::new(Mutex::new(Vec::new())),
        started: tokio::time::Instant::now(),
    };
    let mut retriever = Retriever::new(
        transport,
        Duration::from_secs(60),
        StdRng::seed_from_u64(1),
        false,
    );

    // Window 0 gets a real request launched and closed (a window only
    // launches a fetch once closed — `needs_batch()` requires it); nothing
    // has yielded to the runtime yet, so the spawned fetch task is still
    // outstanding (in_flight == 1) when reset() runs below.
    retriever.record([block()]);
    retriever.request(height, false);
    retriever.close_all();
    assert_eq!(retriever.tasks.len(), 1, "fetch launched on close");

    // A tip refusal rescans via reset(): it must abort and drain that task
    // before clearing windows, so a stale completion can never surface
    // against whatever window gets recorded next at the same index, nor
    // underflow that fresh window's in_flight.
    retriever.reset().await;
    assert!(
        retriever.tasks.is_empty(),
        "reset leaves no stale task behind"
    );
    assert!(retriever.windows.is_empty());

    // The rescan after the refusal records and closes a fresh window at the
    // SAME index, unaffected by the discarded stale task.
    retriever.record([block()]);
    retriever.close_all();
    assert_eq!(
        retriever
            .windows
            .iter()
            .map(|w| (w.index, w.in_flight))
            .collect::<Vec<_>>(),
        vec![(0, 1)],
        "the fresh window's own batch, not any stale remnant"
    );

    let result = retriever.next().await;
    assert!(
        matches!(result, Some(Ok(_))),
        "the fresh window's batch completes cleanly: {result:?}"
    );
    assert_eq!(
        retriever
            .windows
            .iter()
            .map(|w| (w.index, w.in_flight))
            .collect::<Vec<_>>(),
        vec![(0, 0)],
        "no underflow: in_flight returns to exactly 0"
    );
}
