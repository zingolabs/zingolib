use std::collections::{BTreeMap, VecDeque};
use std::num::NonZeroU32;
use std::ops::Range;
use std::sync::{Arc, Mutex};

use incrementalmerkletree::{Hashable, Level, Position};
use orchard::{
    Note, NoteVersion,
    keys::FullViewingKey,
    note::{ExtractedNoteCommitment, RandomSeed, Rho},
    note_encryption::{OrchardDomain, OrchardNoteEncryption},
    tree::MerkleHashOrchard,
    value::NoteValue,
};
use rand::{SeedableRng as _, rngs::StdRng};
use zcash_keys::keys::{UnifiedFullViewingKey, UnifiedSpendingKey};
use zcash_note_encryption::Domain as _;
use zcash_protocol::{
    ShieldedPool,
    consensus::{BlockHeight, MainNetwork, NetworkType, TestNetwork},
    value::Zatoshis,
};
use zip32::{AccountId, Scope};

use super::{SWITCH_DEPTH, SessionInfo, SyncOptions, SyncReport, SyncRequest, TipMode, run};
use crate::{
    client::{BlockTransport, Index, MessageStream, SubtreeRoot},
    error::SyncError,
    filter::{TransparentOutPoint, TransparentQuery, block_items, encode_filter},
    full::{MEMO_SIZE, compact_block},
    proto::{
        Block, BlockId, Capability, ChainMetadata, CompactBlock, GetServerInfoResponse,
        GetStandardFeeResponse, NetworkUpgrade, OrchardAction, StreamTipResponse, Transaction,
        TreeFrontier, TreeFrontiers, TreeNodes, TxIn, TxOut, stream_tip_response::Event,
    },
    retrieval::WINDOW_LENGTH,
    scan::{
        KeyOwner, MempoolTx, NoteWitness, ReceivedNote, ScanKeys, ScanState, Spendability, Zone,
    },
    segment::{RECENT_DEPTH, SEGMENT_LENGTH},
    transparent::{TransparentCoin, TransparentSpend},
};

const SAPLING_ACTIVATION: u64 = 419_200;

// ── fake v2 server (infrastructure) ────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Call {
    Roots(ShieldedPool, u32),
    Range(u64, u64),
    Tip(u64),
    GetBlock(u64),
}

#[derive(Default)]
struct Chain {
    /// Best chain
    blocks: BTreeMap<u64, Block>,
    info_tip: u64,
    protocol_version: &'static str,
    capabilities: Vec<i32>,
    marginal_fee_zat: u64,
    /// Complete Orchard level-16 roots
    roots: Vec<SubtreeRoot>,
    /// `GetCompactBlockRange` starting in this range answered `UNAVAILABLE`
    ranges_down: Option<Range<u64>>,
    /// Sent as `mempool_add` on every stream after the best-chain blocks above `from`
    mempool: Vec<Transaction>,
    /// Messages with no event this client knows, first on every stream
    unknown_events: usize,
    /// `StreamTip` events after the mempool, first stream only (then silence); blocks and rollbacks
    /// become the best chain
    tip_events: Vec<Event>,
    /// Chain as of each `StreamTip` call, applied before it is answered: `(blocks from the first height, tip)`
    chain_changes: VecDeque<(BTreeMap<u64, Block>, u64)>,
    stale_blocks: BTreeMap<u64, Stale>,
    log: Vec<Call>,
}

/// `GetBlock(height)` answers a block of another hash (a server on another branch) while this holds for `(log, height)`
type Stale = fn(&[Call], u64) -> bool;

const LIGHT_CLIENT: i32 = Capability::LightClient as i32;
const VERIFICATION: i32 = Capability::Verification as i32;
/// ZIP 317 marginal fee below mainnet's `FEE_REDUCTION_HEIGHT` (every chain here)
const MARGINAL_FEE_ZAT: u64 = 5_000;

#[derive(Clone)]
struct FakeServer(Arc<Mutex<Chain>>);

impl FakeServer {
    fn log(&self) -> Vec<Call> {
        self.0.lock().expect("chain lock").log.clone()
    }
}

/// Scripted messages, then a stream that never ends (a live tip stream)
struct Scripted<T>(VecDeque<T>);

impl<T: Send + 'static> MessageStream<T> for Scripted<T> {
    async fn message(&mut self) -> Result<Option<T>, tonic::Status> {
        match self.0.pop_front() {
            Some(message) => Ok(Some(message)),
            None => std::future::pending().await,
        }
    }
}

/// Scripted messages, then end of stream
struct Finite<T>(VecDeque<T>);

impl<T: Send + 'static> MessageStream<T> for Finite<T> {
    async fn message(&mut self) -> Result<Option<T>, tonic::Status> {
        Ok(self.0.pop_front())
    }
}

fn compact(block: &Block) -> CompactBlock {
    CompactBlock {
        transparent_filter: encode_filter(&block.hash, &block_items(block)).expect("32-byte hash"),
        ..compact_block(block)
    }
}

impl Index for FakeServer {
    type Blocks = Finite<CompactBlock>;
    type Tip = Scripted<StreamTipResponse>;

    async fn server_info(&mut self) -> Result<GetServerInfoResponse, SyncError> {
        let chain = self.0.lock().expect("chain lock");
        Ok(GetServerInfoResponse {
            protocol_version: chain.protocol_version.to_string(),
            genesis_hash: super::genesis_hash(NetworkType::Main).0.to_vec(),
            capabilities: chain.capabilities.clone(),
            tip: Some(BlockId {
                height: chain.info_tip,
                hash: Vec::new(),
            }),
            upgrades: vec![NetworkUpgrade {
                name: "Sapling".to_string(),
                consensus_branch_id: 0x76b8_09bb,
                activation_height: SAPLING_ACTIVATION,
            }],
            ..GetServerInfoResponse::default()
        })
    }

    async fn standard_fee(&mut self) -> Result<GetStandardFeeResponse, SyncError> {
        Ok(GetStandardFeeResponse {
            marginal_fee_zat: self.0.lock().expect("chain lock").marginal_fee_zat,
            estimator_version: 0,
        })
    }

    async fn subtree_roots(
        &mut self,
        pool: ShieldedPool,
        held: u32,
    ) -> Result<Vec<SubtreeRoot>, SyncError> {
        let mut chain = self.0.lock().expect("chain lock");
        chain.log.push(Call::Roots(pool, held));
        let roots = match pool {
            ShieldedPool::Orchard => chain.roots.iter().skip(held as usize).cloned().collect(),
            _ => Vec::new(),
        };
        Ok(roots)
    }

    async fn compact_block_range(
        &mut self,
        heights: Range<u64>,
    ) -> Result<Finite<CompactBlock>, tonic::Status> {
        let mut chain = self.0.lock().expect("chain lock");
        chain.log.push(Call::Range(heights.start, heights.end));
        if chain
            .ranges_down
            .as_ref()
            .is_some_and(|down| down.contains(&heights.start))
        {
            return Err(tonic::Status::unavailable(""));
        }
        Ok(Finite(
            chain
                .blocks
                .range(heights)
                .map(|(_, block)| compact(block))
                .collect(),
        ))
    }

    async fn stream_tip(
        &mut self,
        from: BlockId,
    ) -> Result<Scripted<StreamTipResponse>, tonic::Status> {
        let mut chain = self.0.lock().expect("chain lock");
        chain.log.push(Call::Tip(from.height));
        if let Some((blocks, tip)) = chain.chain_changes.pop_front() {
            let first = *blocks.keys().next().expect("non-empty change");
            chain.blocks.split_off(&first);
            chain.blocks.extend(blocks);
            chain.info_tip = tip;
        }
        if chain
            .blocks
            .get(&from.height)
            .is_none_or(|block| block.hash != from.hash)
        {
            return Err(tonic::Status::not_found(""));
        }
        // ZIP "Tip stream": only a `from` at most 100 below the best tip has to be accepted
        if chain.info_tip - from.height > RECENT_DEPTH {
            return Err(tonic::Status::out_of_range(""));
        }
        let blocks = chain
            .blocks
            .range(from.height + 1..)
            .map(|(_, block)| Event::Block(block.clone()))
            .collect::<Vec<_>>();
        let mempool = chain.mempool.clone().into_iter().map(Event::MempoolAdd);
        let events = std::mem::take(&mut chain.tip_events);
        for event in &events {
            match event {
                Event::Block(block) => {
                    chain.blocks.insert(block.height, block.clone());
                }
                Event::Rollback(to) => drop(chain.blocks.split_off(&(to.height + 1))),
                _ => {}
            }
        }
        let unknown = std::iter::repeat_n(StreamTipResponse { event: None }, chain.unknown_events);
        Ok(Scripted(
            unknown
                .chain(
                    blocks
                        .into_iter()
                        .chain(mempool)
                        .chain(events)
                        .map(|event| StreamTipResponse { event: Some(event) }),
                )
                .collect(),
        ))
    }
}

impl BlockTransport for FakeServer {
    async fn get_block(&self, height: u64) -> Result<Block, tonic::Status> {
        let mut chain = self.0.lock().expect("chain lock");
        let stale = chain
            .stale_blocks
            .get(&height)
            .is_some_and(|stale| stale(&chain.log, height));
        chain.log.push(Call::GetBlock(height));
        let block = chain.blocks.get(&height).cloned();
        block
            .map(|block| match stale {
                true => Block {
                    hash: block_hash(height, 0xee),
                    ..block
                },
                false => block,
            })
            .ok_or_else(|| tonic::Status::not_found(""))
    }
}

/// Orchard chain state while assembling blocks (clone at a fork point)
#[derive(Clone)]
struct Assembler {
    /// Node `(ℓ, size >> ℓ − 1)` per set bit `ℓ` of `size`
    frontier: [Option<MerkleHashOrchard>; 32],
    size: u64,
    prev_hash: Vec<u8>,
    /// Complete level-16 nodes with their completing blocks
    roots: Vec<SubtreeRoot>,
}

fn block_hash(height: u64, branch: u8) -> Vec<u8> {
    [&height.to_le_bytes()[..], &[branch], &[0xd1; 23]].concat()
}

impl Assembler {
    fn new() -> Self {
        Self {
            frontier: [None; 32],
            size: 0,
            prev_hash: vec![0; 32],
            roots: Vec::new(),
        }
    }

    /// Appends `leaf`: every node it completes as `(level, index, node)`, one hash per node
    fn append(&mut self, leaf: MerkleHashOrchard) -> Vec<(u8, u64, MerkleHashOrchard)> {
        let mut completed = Vec::new();
        let (mut level, mut node) = (0u8, leaf);
        self.size += 1;
        while let Some(left) = self.frontier[usize::from(level)].take() {
            node = MerkleHashOrchard::combine(Level::from(level), &left, &node);
            level += 1;
            completed.push((level, (self.size >> level) - 1, node));
        }
        self.frontier[usize::from(level)] = Some(node);
        completed
    }

    /// Root of the depth-32 tree over the leaves so far
    fn root(&self) -> MerkleHashOrchard {
        let mut partial: Option<MerkleHashOrchard> = None;
        for (level, complete) in (0u8..).zip(self.frontier) {
            let level = Level::from(level);
            let empty = MerkleHashOrchard::empty_root(level);
            partial = match (complete, partial) {
                (Some(left), Some(right)) => Some(MerkleHashOrchard::combine(level, &left, &right)),
                (Some(only), None) | (None, Some(only)) => {
                    Some(MerkleHashOrchard::combine(level, &only, &empty))
                }
                (None, None) => None,
            };
        }
        partial.unwrap_or(MerkleHashOrchard::empty_root(Level::from(32)))
    }

    /// Coinbase (index 0, one output) then `txs` (indices from 1); frontiers on segment starts
    fn block(&mut self, height: u64, branch: u8, txs: Vec<Transaction>) -> Block {
        let coinbase = Transaction {
            index: 0,
            txid: [&height.to_le_bytes()[..], &[branch], &[0xcb; 23]].concat(),
            vin: vec![TxIn {
                prevout_txid: vec![0; 32],
                prevout_index: u32::MAX,
            }],
            vout: vec![TxOut {
                value: 625_000_000,
                script_pub_key: [&[0x51][..], &height.to_le_bytes()].concat(),
            }],
            ..Transaction::default()
        };
        let vtx = std::iter::once(coinbase)
            .chain(txs.into_iter().enumerate().map(|(index, tx)| Transaction {
                index: index as u64 + 1,
                ..tx
            }))
            .collect::<Vec<_>>();
        let frontier = height
            .is_multiple_of(SEGMENT_LENGTH)
            .then(|| TreeFrontiers {
                sapling: Some(TreeFrontier::default()),
                orchard: Some(TreeFrontier {
                    nodes: self
                        .frontier
                        .iter()
                        .flatten()
                        .map(|node| node.to_bytes().to_vec())
                        .collect(),
                }),
                ironwood: Some(TreeFrontier::default()),
            });
        let hash = block_hash(height, branch);
        let mut completed = Vec::new();
        for action in vtx.iter().flat_map(|tx| &tx.actions) {
            let cmx = action.cmx.clone().try_into().expect("32-byte cmx");
            completed.extend(self.append(MerkleHashOrchard::from_bytes(&cmx).expect("valid leaf")));
        }
        completed.retain(|(level, _, _)| *level >= 8);
        completed.sort_by_key(|(level, index, _)| (*level, *index));
        self.roots
            .extend(
                completed
                    .iter()
                    .filter(|(level, _, _)| *level == 16)
                    .map(|(_, _, root)| SubtreeRoot {
                        root: root.to_bytes(),
                        completing_height: BlockHeight::from(height as u32),
                    }),
            );
        Block {
            height,
            hash: hash.clone(),
            prev_hash: std::mem::replace(&mut self.prev_hash, hash),
            vtx,
            chain_metadata: Some(ChainMetadata {
                orchard_commitment_tree_size: self.size,
                ..ChainMetadata::default()
            }),
            tree_nodes: Some(TreeNodes {
                orchard: completed
                    .into_iter()
                    .map(|(_, _, node)| node.to_bytes().to_vec())
                    .collect(),
                ..TreeNodes::default()
            }),
            frontiers: frontier,
            ..Block::default()
        }
    }
}

fn base(seed: u64) -> [u8; 32] {
    let mut bytes = [0; 32];
    bytes[..8].copy_from_slice(&seed.to_le_bytes());
    bytes
}

/// Action paying `fvk` (full 580-byte ciphertext) and the note it carries
fn orchard_receive(
    fvk: &FullViewingKey,
    seed: u64,
    value: u64,
    memo: [u8; MEMO_SIZE],
) -> (OrchardAction, Note) {
    let rho = Rho::from_bytes(&base(seed)).expect("small integers are canonical");
    let rseed = (0u8..)
        .find_map(|byte| RandomSeed::from_bytes([byte; 32], &rho).into_option())
        .expect("a valid seed exists");
    let note = Note::from_parts(
        fvk.address_at(0u32, Scope::External),
        NoteValue::from_raw(value),
        rho,
        rseed,
        NoteVersion::V2,
    )
    .expect("valid note parts");
    let encryption = OrchardNoteEncryption::new(None, note, memo);
    let action = OrchardAction {
        nullifier: base(seed).to_vec(),
        cmx: ExtractedNoteCommitment::from(note.commitment())
            .to_bytes()
            .to_vec(),
        ephemeral_key: OrchardDomain::epk_bytes(encryption.epk()).0.to_vec(),
        enc_ciphertext: encryption.encrypt_note_plaintext().as_ref().to_vec(),
        cv_net: vec![0; 32],
        out_ciphertext: vec![0; 80],
    };
    (action, note)
}

/// Action of a foreign note (leaf `base(seed)`, spending `nullifier`)
fn orchard_noise(seed: u64, nullifier: [u8; 32]) -> OrchardAction {
    OrchardAction {
        nullifier: nullifier.to_vec(),
        cmx: base(seed).to_vec(),
        ephemeral_key: vec![0; 32],
        enc_ciphertext: vec![0; 580],
        cv_net: vec![0; 32],
        out_ciphertext: vec![0; 80],
    }
}

fn memo(text: &[u8]) -> [u8; MEMO_SIZE] {
    let mut memo = [0; MEMO_SIZE];
    memo[..text.len()].copy_from_slice(text);
    memo
}

fn wallet() -> (FullViewingKey, Vec<(AccountId, UnifiedFullViewingKey)>) {
    let ufvk = UnifiedSpendingKey::from_seed(&MainNetwork, &[7; 32], AccountId::ZERO)
        .expect("32-byte seed")
        .to_unified_full_viewing_key();
    let fvk = ufvk.orchard().expect("orchard key derived").clone();
    (fvk, vec![(AccountId::ZERO, ufvk)])
}

// ── scenarios ──────────────────────────────────────────────────────────────────────────────────

/// Chain over 3 retrieval windows, 150 blocks above the last deep segment:
/// - Orchard notes A (memo) and B received; B spent deep → both retrieved, memos recovered, A witnessed
/// - transparent coin received at `h1` (wallet script) and spent at `h2` (outpoint known only once `h1` is retrieved)
/// - outpoint the wallet already held spent at `h3`; coin received in a recent block (direct `vout` match)
/// - every retrieval batch exactly 4 `GetBlock`s; `h1` first answered with a block of another hash: discarded, then
///   retrieved once the scanned history is confirmed
/// - tip range first: compact from the last deep segment boundary to 50 below the tip, `StreamTip` from there;
///   then history; then `StreamTip` again from the tip; mempool tracked
/// - `tip` heartbeat at the stream's last block changes nothing
/// - session start: `protocol_version` not `2.MINOR.PATCH`, server without `CAPABILITY_LIGHT_CLIENT`, testnet
///   wallet on the server's mainnet `genesis_hash`, tip height past `u32`, each refused before any other request; `2.3.7` → minor 3;
///   unknown capability ignored; ZIP 317 fee quote kept
/// - two tip stream messages with no known event at the head of each stream: ignored
#[tokio::test(start_paused = true)]
async fn sync_retrieves_hits_follows_transparent_chains_and_streams_the_tip() {
    let start = 122 * WINDOW_LENGTH;
    let tip = start + 2 * WINDOW_LENGTH + 2 * SEGMENT_LENGTH + 150;
    let tip_start = start + 2 * WINDOW_LENGTH + 2 * SEGMENT_LENGTH;
    let (h1, h2, h3, h4) = (
        start + 100,
        start + WINDOW_LENGTH + 500,
        start + 2 * WINDOW_LENGTH + 700,
        start + WINDOW_LENGTH + 3000,
    );
    let recent_receive = tip - 10;
    let (fvk, ufvks) = wallet();
    let (note_a_action, note_a) = orchard_receive(&fvk, 1, 50_000, memo(b"hello v2"));
    let (note_b_action, note_b) = orchard_receive(&fvk, 2, 70_000, memo(b"change"));
    let note_b_nullifier = note_b.nullifier(&fvk).to_bytes();
    let wallet_script = [&[0x76, 0xa9, 0x14][..], &[0x42; 20], &[0x88, 0xac]].concat();
    let other_script = vec![0xa9, 0x14, 0x07, 0x87];
    let held = TransparentOutPoint {
        txid: [0x77; 32],
        index: 2,
    };
    let paying = |txid: u8, script: &[u8], value| Transaction {
        txid: vec![txid; 32],
        vin: vec![TxIn {
            prevout_txid: vec![0x99; 32],
            prevout_index: 0,
        }],
        vout: vec![TxOut {
            value,
            script_pub_key: script.to_vec(),
        }],
        ..Transaction::default()
    };
    let spending = |txid: u8, outpoint: TransparentOutPoint| Transaction {
        txid: vec![txid; 32],
        vin: vec![TxIn {
            prevout_txid: outpoint.txid.to_vec(),
            prevout_index: outpoint.index,
        }],
        vout: vec![TxOut {
            value: 1,
            script_pub_key: other_script.clone(),
        }],
        ..Transaction::default()
    };
    let shielded = |txid: u8, actions| Transaction {
        txid: vec![txid; 32],
        actions,
        ..Transaction::default()
    };
    let coin = TransparentOutPoint {
        txid: [0x31; 32],
        index: 0,
    };
    let mut txs = BTreeMap::from([
        (start + 5, vec![shielded(0x21, vec![note_a_action])]),
        (start + 6, vec![shielded(0x22, vec![note_b_action])]),
        (h1, vec![paying(0x31, &wallet_script, 40_000)]),
        (h2, vec![spending(0x32, coin)]),
        (h3, vec![spending(0x33, held)]),
        (
            h4,
            vec![shielded(0x34, vec![orchard_noise(500, note_b_nullifier)])],
        ),
        (recent_receive, vec![paying(0x35, &wallet_script, 9_000)]),
    ]);
    let mut assembler = Assembler::new();
    let chain = (start..=tip)
        .map(|height| {
            (
                height,
                assembler.block(height, 0, txs.remove(&height).unwrap_or_default()),
            )
        })
        .collect::<BTreeMap<_, _>>();
    let mempool = vec![
        paying(0x55, &wallet_script, 3_000),
        paying(0x56, &other_script, 3_000),
    ];
    let tip_events = Vec::from([
        Event::Tip(BlockId {
            height: tip,
            hash: block_hash(tip, 0),
        }),
        Event::MempoolAdd(paying(0x57, &wallet_script, 4_000)),
        Event::MempoolRemove(vec![0x57; 32]),
    ]);
    let server = FakeServer(Arc::new(Mutex::new(Chain {
        blocks: chain,
        info_tip: tip,
        protocol_version: "2.0.0",
        unknown_events: 2,
        capabilities: vec![VERIFICATION],
        marginal_fee_zat: MARGINAL_FEE_ZAT,
        mempool,
        tip_events,
        // first `GetBlock` of `h1` answered from another branch
        stale_blocks: BTreeMap::from([(
            h1,
            (|log, height| !log.contains(&Call::GetBlock(height))) as Stale,
        )]),
        ..Chain::default()
    })));

    let refused = async || {
        run(
            SyncRequest {
                params: MainNetwork,
                ufvks: ufvks.clone(),
                birthday: BlockHeight::from(start as u32 + 3),
                transparent: TransparentQuery::new([wallet_script.clone()], [held]),
                options: SyncOptions {
                    tip: TipMode::UntilTip,
                    ..SyncOptions::default()
                },
                store: None,
                progress: None,
            },
            server.clone(),
            server.clone(),
            StdRng::seed_from_u64(5),
        )
        .await
        .map(|synced| synced.report.tip)
    };
    for version in ["3.0.0", "1.9.0", "2.0", "2.0.0.1", "v2.0.0", "2.x.0", ""] {
        server.0.lock().expect("chain lock").protocol_version = version;
        let other_protocol = refused().await;
        assert!(
            matches!(&other_protocol, Err(SyncError::NotProtocolV2(served)) if served == version),
            "{version:?}: {other_protocol:?}"
        );
    }
    server.0.lock().expect("chain lock").protocol_version = "2.3.7";
    let proofs_only = refused().await;
    assert!(
        matches!(proofs_only, Err(SyncError::NotLightClient)),
        "{proofs_only:?}"
    );
    assert_eq!(
        server.log(),
        Vec::new(),
        "nothing requested past GetServerInfo"
    );
    server.0.lock().expect("chain lock").capabilities = vec![VERIFICATION, 99, LIGHT_CLIENT];

    let past_u32 = u64::from(u32::MAX) + 1;
    server.0.lock().expect("chain lock").info_tip = past_u32;
    let unreachable_tip = refused().await;
    assert!(
        matches!(unreachable_tip, Err(SyncError::HeightOutOfRange { height }) if height == past_u32),
        "{unreachable_tip:?}"
    );
    server.0.lock().expect("chain lock").info_tip = tip;

    assert_eq!(
        [NetworkType::Main, NetworkType::Test, NetworkType::Regtest]
            .map(|network| super::genesis_hash(network).to_string()),
        [
            "00040fe8ec8471911baa1db1266ea15dd06b4a8a5c453883c000b031973dce08",
            "05a60a92d99d85997cce3b87616c089f6124d7342af37106edc76126334a2c38",
            "029f11d80ef9765602235e1bc9727e3eb6ba20839319f761fee920d63401e327",
        ],
        "genesis block hashes, display order"
    );
    let wrong_network = run(
        SyncRequest {
            params: TestNetwork,
            ufvks: ufvks.clone(),
            birthday: BlockHeight::from(start as u32 + 3),
            transparent: TransparentQuery::new([wallet_script.clone()], [held]),
            options: SyncOptions {
                tip: TipMode::UntilTip,
                ..SyncOptions::default()
            },
            store: None,
            progress: None,
        },
        server.clone(),
        server.clone(),
        StdRng::seed_from_u64(5),
    )
    .await
    .map(|synced| synced.report.tip)
    .map_err(|error| error.to_string());
    assert_eq!(
        wrong_network,
        Err("server's genesis block \
             00040fe8ec8471911baa1db1266ea15dd06b4a8a5c453883c000b031973dce08 is not the Test \
             network's 05a60a92d99d85997cce3b87616c089f6124d7342af37106edc76126334a2c38"
            .to_string()),
        "testnet wallet, mainnet server"
    );
    assert_eq!(
        server.log(),
        Vec::new(),
        "nothing requested past GetServerInfo"
    );

    let report = run(
        SyncRequest {
            params: MainNetwork,
            ufvks,
            birthday: BlockHeight::from(start as u32 + 3),
            transparent: TransparentQuery::new([wallet_script.clone()], [held]),
            options: SyncOptions {
                tip: TipMode::UntilTip,
                ..SyncOptions::default()
            },
            store: None,
            progress: None,
        },
        server.clone(),
        server.clone(),
        StdRng::seed_from_u64(5),
    )
    .await
    .expect("sync completes")
    .report;
    let log = server.log();

    let height = |height: u64| BlockHeight::from(height as u32);
    let owner = KeyOwner {
        account: AccountId::ZERO,
        scope: Scope::External,
    };
    let commitment = |note: &Note| ExtractedNoteCommitment::from(note.commitment()).to_bytes();
    // no Orchard leaf after `h4`: the root at the anchor is the root of all of them
    let anchor_root = assembler.root();
    let Some(NoteWitness::Orchard(witness_a)) = report.notes[0].witness() else {
        panic!("A unwitnessed: {:?}", report.notes[0].spendability);
    };
    assert_eq!(
        (
            witness_a
                .root(MerkleHashOrchard::from_bytes(&commitment(&note_a)).expect("valid leaf")),
            witness_a.path_elems().len(),
            report.anchor_roots[1],
        ),
        (anchor_root, 32, Some(anchor_root.to_bytes())),
        "A's reported path hashes to the root of every leaf, the reported anchor root"
    );
    assert_eq!(
        report.notes,
        vec![
            ReceivedNote {
                pool: ShieldedPool::Orchard,
                owner,
                height: height(start + 5),
                txid: vec![0x21; 32],
                position: Position::from(0),
                value: 50_000,
                commitment: commitment(&note_a),
                nullifier: note_a.nullifier(&fvk).to_bytes(),
                spent_at: None,
                memo: Some(memo(b"hello v2")),
                spendability: Spendability::Witnessed(NoteWitness::Orchard(witness_a.clone())),
            },
            ReceivedNote {
                pool: ShieldedPool::Orchard,
                owner,
                height: height(start + 6),
                txid: vec![0x22; 32],
                position: Position::from(1),
                value: 70_000,
                commitment: commitment(&note_b),
                nullifier: note_b_nullifier,
                spent_at: Some(height(h4)),
                memo: Some(memo(b"change")),
                spendability: Spendability::Spent,
            },
        ]
    );
    assert_eq!(
        report.transparent_coins,
        vec![
            TransparentCoin {
                outpoint: coin,
                height: height(h1),
                value: 40_000,
                script: wallet_script.clone(),
                spent_at: Some(height(h2)),
            },
            TransparentCoin {
                outpoint: TransparentOutPoint {
                    txid: [0x35; 32],
                    index: 0
                },
                height: height(recent_receive),
                value: 9_000,
                script: wallet_script.clone(),
                spent_at: None,
            },
        ]
    );
    let mut spends = report.transparent_spends.clone();
    spends.sort_by_key(|spend| spend.height);
    assert_eq!(
        spends,
        vec![
            TransparentSpend {
                outpoint: coin,
                height: height(h2),
                txid: [0x32; 32]
            },
            TransparentSpend {
                outpoint: held,
                height: height(h3),
                txid: [0x33; 32]
            },
        ]
    );
    assert_eq!(
        report.transparent_hits,
        vec![height(h1), height(h2), height(h3)]
    );
    assert_eq!(
        (
            report.scan_range.clone(),
            report.tip,
            report.tip_blocks,
            report.rollbacks,
            report.anchor
        ),
        (
            height(start)..height(tip_start),
            height(tip),
            SWITCH_DEPTH,
            0,
            Some(height(tip - 2))
        ),
        "anchor 3 confirmations deep by default"
    );
    assert_eq!(report.witnesses_verified, 1, "A unspent");
    assert_eq!(
        report.mempool,
        vec![MempoolTx {
            txid: vec![0x55; 32],
            received: [0; 3],
            notes_spent: 0,
            transparent: true,
        }]
    );

    // retrieval: A, B, h1, h4 at first; h2 once h1's coin is known; h3 by the held outpoint
    let retrieved = log
        .iter()
        .filter_map(|call| match call {
            Call::GetBlock(height) => Some(*height),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(report.blocks_retrieved, 6);
    assert_eq!(
        retrieved.len(),
        4 * report.retrieval_batches,
        "batches of exactly 4"
    );
    for real in [start + 5, start + 6, h1, h2, h3, h4] {
        assert!(retrieved.contains(&real), "{real} retrieved");
    }
    assert_eq!(
        retrieved.iter().filter(|height| **height == h1).count(),
        2,
        "`h1` first served with another hash: discarded, requested again once the tip range chains to the \
         scanned history (its coin and the spend at `h2` above came from that second answer)"
    );
    assert_eq!(
        log.iter()
            .filter(|call| matches!(call, Call::Tip(_)))
            .collect::<Vec<_>>(),
        vec![&Call::Tip(tip - SWITCH_DEPTH), &Call::Tip(tip)],
        "tip range first, the tip again once history is scanned"
    );
    assert_eq!(
        log[..4],
        [
            Call::Roots(ShieldedPool::Sapling, 0),
            Call::Roots(ShieldedPool::Orchard, 0),
            Call::Roots(ShieldedPool::Ironwood, 0),
            Call::Range(tip_start, tip - SWITCH_DEPTH + 1),
        ],
        "roots from index 0, then the tip range before any history"
    );
    assert_eq!(
        report.session,
        SessionInfo {
            protocol_minor: 3,
            marginal_fee: Some(Zatoshis::const_from_u64(MARGINAL_FEE_ZAT)),
            verification: true,
        }
    );
}

/// Deep note A, then the tip stream from 50 below the tip: 2 best-chain blocks, a block paying the wallet (note B,
/// transparent coin) and 2 more, rollback below them, new branch with a foreign Orchard leaf at the same tree position
/// - B, the coin and its leaf unwound (a stale leaf would conflict with the new branch's)
/// - A still witnessed at the new tip; `StreamTip` rollback to an unknown block fails sync
/// - fee quote ZIP 317 does not permit at this height (1000 zat below mainnet's 3,590,000) ignored, sync unaffected
/// - same events arriving block by block at the tip: every reported witness hashes to the Orchard root at the
///   reported anchor (3 confirmations), B witnessed only once that deep, anchor and witnesses recomputed after the
///   rollback below it
#[tokio::test(start_paused = true)]
async fn tip_rollback_unwinds_notes_coins_and_trees_before_the_new_branch() {
    let start = 122 * WINDOW_LENGTH;
    let tip_start = start + SEGMENT_LENGTH;
    let tip = tip_start + 105;
    let fork_at = tip - SWITCH_DEPTH + 2;
    let (fvk, ufvks) = wallet();
    let (note_a_action, note_a) = orchard_receive(&fvk, 1, 50_000, memo(b"deep"));
    let (note_b_action, note_b) = orchard_receive(&fvk, 2, 70_000, memo(b"orphaned"));
    let wallet_script = vec![0x76, 0xa9, 0x14, 0x42, 0x88, 0xac];
    let mut assembler = Assembler::new();
    let mut chain = BTreeMap::new();
    // Orchard root after each block, per branch
    let mut orphaned_roots = BTreeMap::new();
    for height in start..=fork_at {
        let txs = if height == start + 10 {
            vec![Transaction {
                txid: vec![0x21; 32],
                actions: vec![note_a_action.clone()],
                ..Transaction::default()
            }]
        } else {
            Vec::new()
        };
        chain.insert(height, assembler.block(height, 0, txs));
        orphaned_roots.insert(height, assembler.root());
    }
    let mut fork = assembler.clone();
    let mut branch_roots = orphaned_roots.clone();
    let orphaned = (fork_at + 1..=fork_at + 3)
        .map(|height| {
            let txs = if height == fork_at + 1 {
                vec![Transaction {
                    txid: vec![0x41; 32],
                    actions: vec![note_b_action.clone()],
                    vout: vec![TxOut {
                        value: 8_000,
                        script_pub_key: wallet_script.clone(),
                    }],
                    ..Transaction::default()
                }]
            } else {
                Vec::new()
            };
            let block = assembler.block(height, 0, txs);
            orphaned_roots.insert(height, assembler.root());
            block
        })
        .collect::<Vec<_>>();
    let branch = (fork_at + 1..=tip)
        .map(|height| {
            let txs = if height == fork_at + 2 {
                vec![Transaction {
                    txid: vec![0x51; 32],
                    actions: vec![orchard_noise(600, base(9_000))],
                    ..Transaction::default()
                }]
            } else {
                Vec::new()
            };
            let block = fork.block(height, 1, txs);
            branch_roots.insert(height, fork.root());
            block
        })
        .collect::<Vec<_>>();
    let tip_events = orphaned
        .iter()
        .cloned()
        .map(Event::Block)
        .chain([Event::Rollback(BlockId {
            height: fork_at,
            hash: block_hash(fork_at, 0),
        })])
        .chain(branch.iter().cloned().map(Event::Block))
        .collect::<Vec<_>>();
    let sync = async |tip_events: Vec<Event>| {
        let server = FakeServer(Arc::new(Mutex::new(Chain {
            blocks: chain.clone(),
            info_tip: tip,
            protocol_version: "2.0.0",
            capabilities: vec![LIGHT_CLIENT],
            marginal_fee_zat: 1_000,
            tip_events,
            ..Chain::default()
        })));
        run(
            SyncRequest {
                params: MainNetwork,
                ufvks: ufvks.clone(),
                birthday: BlockHeight::from(start as u32),
                transparent: TransparentQuery::new([wallet_script.clone()], []),
                options: SyncOptions {
                    tip: TipMode::UntilTip,
                    ..SyncOptions::default()
                },
                store: None,
                progress: None,
            },
            server.clone(),
            server,
            StdRng::seed_from_u64(9),
        )
        .await
        .map(|synced| synced.report)
    };

    let report: SyncReport = sync(tip_events.clone()).await.expect("sync completes");

    let height = |height: u64| BlockHeight::from(height as u32);
    assert_eq!(
        report
            .notes
            .iter()
            .map(|note| (note.height, note.value, note.spent_at, note.memo))
            .collect::<Vec<_>>(),
        vec![(height(start + 10), 50_000, None, Some(memo(b"deep")))]
    );
    assert_eq!(
        report.notes[0].commitment,
        ExtractedNoteCommitment::from(note_a.commitment()).to_bytes()
    );
    assert!(
        report.transparent_coins.is_empty(),
        "{:?}",
        report.transparent_coins
    );
    assert_eq!(
        (
            report.tip,
            report.anchor,
            report.tip_blocks,
            report.rollbacks,
            report.orchard_outputs
        ),
        (
            height(tip),
            Some(height(tip - 2)),
            2 + 3 + (tip - fork_at),
            1,
            3
        )
    );
    assert_eq!(report.witnesses_verified, 1);
    assert_eq!(
        report.session,
        SessionInfo {
            protocol_minor: 0,
            marginal_fee: None,
            verification: false,
        }
    );

    let unknown = Vec::from([Event::Rollback(BlockId {
        height: fork_at - 1,
        hash: block_hash(fork_at - 1, 7),
    })]);
    assert!(matches!(
        sync(unknown).await,
        Err(SyncError::UnknownRollback { height: failed }) if failed == fork_at - 1
    ));

    // server tip at the fork block: orphaned blocks, rollback and branch each arrive at the tip, one report each
    let server = FakeServer(Arc::new(Mutex::new(Chain {
        blocks: chain.clone(),
        info_tip: fork_at,
        protocol_version: "2.0.0",
        capabilities: vec![LIGHT_CLIENT],
        marginal_fee_zat: MARGINAL_FEE_ZAT,
        tip_events,
        ..Chain::default()
    })));
    let (progress, mut stores) = tokio::sync::mpsc::channel(1);
    let collected = tokio::spawn(async move {
        let mut reported = Vec::new();
        while let Some(store) = stores.recv().await {
            reported.push(store);
        }
        reported
    });
    let synced = run(
        SyncRequest {
            params: MainNetwork,
            ufvks: ufvks.clone(),
            birthday: BlockHeight::from(start as u32),
            transparent: TransparentQuery::default(),
            options: SyncOptions {
                tip: TipMode::UntilTip,
                ..SyncOptions::default()
            },
            store: None,
            progress: Some(progress),
        },
        server.clone(),
        server,
        StdRng::seed_from_u64(9),
    )
    .await
    .expect("sync completes");
    let mut reported = collected.await.expect("collector runs to the end of sync");
    reported.push(synced.store);
    let leaf = |bytes: [u8; 32]| MerkleHashOrchard::from_bytes(&bytes).expect("valid leaf");
    let commitment_b = ExtractedNoteCommitment::from(note_b.commitment()).to_bytes();
    // per report: (tip, anchor, [(note height, sibling leaf of a witnessed note | standing of another)])
    let views = reported
        .iter()
        .zip(0..)
        .map(|(store, report)| {
            let view = store.latest();
            let anchor = view.anchor.map(u64::from).expect("tip range scanned");
            let roots = match report {
                0..3 => &orphaned_roots,
                _ => &branch_roots,
            };
            let notes = view
                .notes
                .iter()
                .map(|note| {
                    let standing = match note.witness() {
                        Some(NoteWitness::Orchard(path)) => {
                            assert_eq!(
                                (path.root(leaf(note.commitment)), view.anchor_roots[1]),
                                (roots[&anchor], Some(roots[&anchor].to_bytes())),
                                "report {report}: witness of the note at {:?} against the root at anchor {anchor}",
                                note.height
                            );
                            Ok(path.path_elems()[0])
                        }
                        _ => Err(note.spendability.clone()),
                    };
                    (u64::from(note.height), standing)
                })
                .collect::<Vec<_>>();
            (view.tip.map(u64::from), anchor, notes)
        })
        .collect::<Vec<_>>();
    let empty = MerkleHashOrchard::empty_leaf();
    assert_eq!(
        views[..5],
        [
            (
                Some(fork_at + 1),
                fork_at - 1,
                vec![
                    (start + 10, Ok(empty)),
                    (fork_at + 1, Err(Spendability::AboveAnchor))
                ]
            ),
            (
                Some(fork_at + 2),
                fork_at,
                vec![
                    (start + 10, Ok(empty)),
                    (fork_at + 1, Err(Spendability::AboveAnchor))
                ]
            ),
            (
                Some(fork_at + 3),
                fork_at + 1,
                vec![
                    (start + 10, Ok(leaf(commitment_b))),
                    (
                        fork_at + 1,
                        Ok(leaf(
                            ExtractedNoteCommitment::from(note_a.commitment()).to_bytes()
                        ))
                    )
                ]
            ),
            (Some(fork_at), fork_at - 2, vec![(start + 10, Ok(empty))]),
            (
                Some(fork_at + 1),
                fork_at - 1,
                vec![(start + 10, Ok(empty))]
            ),
        ],
        "B unspendable until 3 confirmations deep, then witnessed; rollback below the anchor: anchor and \
         witnesses recomputed on the common chain"
    );
    assert_eq!(
        (views.len() as u64, views.last()),
        (
            3 + 1 + (tip - fork_at) + 1,
            Some(&(Some(tip), tip - 2, vec![(start + 10, Ok(leaf(base(600))))]))
        ),
        "one report per block at the tip and per rollback, then the result: A beside the branch's leaf"
    );
}

/// Tip stream delivers every block up to `GetServerInfo`'s tip, a `tip` heartbeat one block ahead, then nothing:
/// - heartbeat ahead of the stream = block still due → no stop at the mempool settle
/// - 90 s without an event → stream reopened at the last block, 3 s later; third silent stream fails sync
#[tokio::test(start_paused = true)]
async fn silent_tip_stream_is_reopened_after_90_seconds_and_fails_sync_the_third_time() {
    let start = 122 * WINDOW_LENGTH;
    let tip_start = start + SEGMENT_LENGTH;
    let tip = tip_start + 105;
    let (_, ufvks) = wallet();
    let mut assembler = Assembler::new();
    let chain = (start..=tip)
        .map(|height| (height, assembler.block(height, 0, Vec::new())))
        .collect::<BTreeMap<_, _>>();
    let tip_events = Vec::from([Event::Tip(BlockId {
        height: tip + 1,
        hash: block_hash(tip + 1, 0),
    })]);
    let server = FakeServer(Arc::new(Mutex::new(Chain {
        blocks: chain,
        info_tip: tip,
        protocol_version: "2.0.0",
        capabilities: vec![LIGHT_CLIENT],
        marginal_fee_zat: MARGINAL_FEE_ZAT,
        tip_events,
        ..Chain::default()
    })));

    let started = tokio::time::Instant::now();
    let failed = run(
        SyncRequest {
            params: MainNetwork,
            ufvks,
            birthday: BlockHeight::from(start as u32),
            transparent: TransparentQuery::default(),
            options: SyncOptions {
                tip: TipMode::UntilTip,
                ..SyncOptions::default()
            },
            store: None,
            progress: None,
        },
        server.clone(),
        server.clone(),
        StdRng::seed_from_u64(21),
    )
    .await
    .map(|synced| synced.report.tip);

    assert!(
        matches!(
            &failed,
            Err(SyncError::StreamRetriesExhausted { attempts: 3, height, status })
                if *height == tip && status.code() == tonic::Code::Unavailable
        ),
        "{failed:?}"
    );
    assert_eq!(
        started.elapsed(),
        std::time::Duration::from_secs(90 + 3 + 90 + 3 + 90),
        "three 90 s silences, a 3 s pause before each reopening"
    );
    assert_eq!(
        server
            .log()
            .into_iter()
            .filter(|call| matches!(call, Call::Tip(_)))
            .collect::<Vec<_>>(),
        vec![
            Call::Tip(tip - SWITCH_DEPTH),
            Call::Tip(tip),
            Call::Tip(tip)
        ]
    );
}

/// Default options, birthday on the tip range's segment boundary (no history below), tip stream delivering 2
/// blocks beyond the server's tip, then quiet:
/// - each new block reported to `progress` as it arrives, tip and anchor advanced
/// - sync still running past the mempool settle (an `UntilTip` sync would have returned), one stream held
#[tokio::test(start_paused = true)]
async fn continuous_sync_reports_each_new_tip_block_and_keeps_following() {
    let tip_start = 122 * WINDOW_LENGTH + SEGMENT_LENGTH;
    let tip = tip_start + 105;
    let (_, ufvks) = wallet();
    let mut assembler = Assembler::new();
    let chain = (tip_start..=tip)
        .map(|height| (height, assembler.block(height, 0, Vec::new())))
        .collect::<BTreeMap<_, _>>();
    let tip_events = Vec::from([
        Event::Block(assembler.block(tip + 1, 0, Vec::new())),
        Event::Block(assembler.block(tip + 2, 0, Vec::new())),
    ]);
    let server = FakeServer(Arc::new(Mutex::new(Chain {
        blocks: chain,
        info_tip: tip,
        protocol_version: "2.0.0",
        capabilities: vec![LIGHT_CLIENT],
        marginal_fee_zat: MARGINAL_FEE_ZAT,
        tip_events,
        ..Chain::default()
    })));
    let (progress, mut reported) = tokio::sync::mpsc::channel(1);

    let sync = run(
        SyncRequest {
            params: MainNetwork,
            ufvks,
            birthday: BlockHeight::from(tip_start as u32),
            transparent: TransparentQuery::default(),
            options: SyncOptions::default(),
            store: None,
            progress: Some(progress),
        },
        server.clone(),
        server.clone(),
        StdRng::seed_from_u64(22),
    );
    tokio::pin!(sync);
    let mut views = Vec::new();
    while views.last() != Some(&(Some(tip + 2), Some(tip))) {
        tokio::select! {
            outcome = &mut sync => panic!(
                "continuous sync returned: {:?}",
                outcome.map(|synced| synced.report.tip)
            ),
            store = reported.recv() => {
                let latest = store.expect("sync holds the sender").latest().clone();
                views.push((
                    latest.tip.map(|tip| u64::from(u32::from(tip))),
                    latest.anchor.map(|anchor| u64::from(u32::from(anchor))),
                ));
            }
        }
    }

    assert_eq!(
        views[views.len() - 2..],
        [(Some(tip + 1), Some(tip - 1)), (Some(tip + 2), Some(tip))],
        "one report per block beyond the server's tip: {views:?}"
    );
    assert!(
        tokio::time::timeout(2 * super::MEMPOOL_SETTLE, &mut sync)
            .await
            .is_err(),
        "sync returned while the tip stream was open"
    );
    assert_eq!(
        server
            .log()
            .into_iter()
            .filter(|call| matches!(call, Call::Tip(_)))
            .collect::<Vec<_>>(),
        vec![Call::Tip(tip - SWITCH_DEPTH)]
    );
}

/// Wallet notes: deep (N1), 60 below the first tip (N2), 3 below the second tip on the branch that loses (N3),
/// same height on the branch that wins (N4). The chain changes under each `StreamTip`:
/// - tip 200 blocks further by the first call → `OUT_OF_RANGE`: tip range scanned again, compact from the last
///   deep boundary to 50 below the new tip, stream reopened there
/// - the 6 blocks up to that `from` replaced by the second call → `NOT_FOUND`: tip range again over the new
///   branch, N3 gone, N4 found, stream accepted; only then history below the boundary, and the tip once more
/// - `GetBlock` for N2's block answered with another hash during the first and third scans of the tip range:
///   discarded both times; after the refusal the rescan requests it anew, after the accepted stream it is sent again
/// - a server refusing three fresh `from`s in a row fails sync with `TipStreamRefused`
#[tokio::test(start_paused = true)]
async fn refused_tip_stream_start_is_rescanned_compact_from_the_last_deep_boundary() {
    let start = 122 * WINDOW_LENGTH;
    let base = start + SEGMENT_LENGTH;
    let tip_1 = base + 105;
    let tip_2 = tip_1 + 200;
    let tip_3 = tip_2 + 3;
    let fork_at = tip_2 - SWITCH_DEPTH - 5;
    let (fvk, ufvks) = wallet();
    let receive = |seed: u64, txid: u8, text: &[u8]| Transaction {
        txid: vec![txid; 32],
        actions: vec![orchard_receive(&fvk, seed, 10_000 * seed, memo(text)).0],
        ..Transaction::default()
    };
    let contents = |height: u64, branch: u8| match (height, branch) {
        _ if height == start + 10 => vec![receive(1, 0x21, b"N1")],
        _ if height == tip_1 - 60 => vec![receive(2, 0x22, b"N2")],
        (_, 0) if height == tip_2 - 3 => vec![receive(3, 0x23, b"N3")],
        (_, 1) if height == tip_2 - 3 => vec![receive(4, 0x24, b"N4")],
        _ => Vec::new(),
    };
    let mut assembler = Assembler::new();
    let mut losing = BTreeMap::new();
    let mut winning = BTreeMap::new();
    for height in start..=tip_2 {
        if height == fork_at + 1 {
            let mut fork = assembler.clone();
            winning.extend(
                (height..=tip_3).map(|height| (height, fork.block(height, 1, contents(height, 1)))),
            );
        }
        losing.insert(height, assembler.block(height, 0, contents(height, 0)));
    }
    let extension = losing.split_off(&(tip_1 + 1));
    let first = losing;
    let sync = async |chain_changes: VecDeque<(BTreeMap<u64, Block>, u64)>| {
        let server = FakeServer(Arc::new(Mutex::new(Chain {
            blocks: first.clone(),
            info_tip: tip_1,
            protocol_version: "2.0.0",
            capabilities: vec![LIGHT_CLIENT],
            marginal_fee_zat: MARGINAL_FEE_ZAT,
            chain_changes,
            // N2's block from a server on another branch during the first and the third scan of the tip range
            stale_blocks: BTreeMap::from([(
                tip_1 - 60,
                (|log, _| {
                    let streams = log.iter().filter(|call| matches!(call, Call::Tip(_)));
                    [0, 2].contains(&streams.count())
                }) as Stale,
            )]),
            ..Chain::default()
        })));
        let synced = run(
            SyncRequest {
                params: MainNetwork,
                ufvks: ufvks.clone(),
                birthday: BlockHeight::from(start as u32),
                transparent: TransparentQuery::default(),
                options: SyncOptions {
                    tip: TipMode::UntilTip,
                    ..SyncOptions::default()
                },
                store: None,
                progress: None,
            },
            server.clone(),
            server.clone(),
            StdRng::seed_from_u64(17),
        )
        .await;
        let log = server.log();
        let scans = log
            .iter()
            .copied()
            .filter(|call| !matches!(call, Call::GetBlock(_)))
            .collect::<Vec<_>>();
        (synced, scans, log)
    };

    let (synced, scans, log) = sync(VecDeque::from([
        (extension.clone(), tip_2),
        (winning.clone(), tip_3),
    ]))
    .await;
    let synced = synced.expect("third `from` accepted");

    assert_eq!(
        scans,
        vec![
            Call::Roots(ShieldedPool::Sapling, 0),
            Call::Roots(ShieldedPool::Orchard, 0),
            Call::Roots(ShieldedPool::Ironwood, 0),
            Call::Range(base, tip_1 - SWITCH_DEPTH + 1),
            Call::Tip(tip_1 - SWITCH_DEPTH),
            Call::Range(base, tip_2 - SWITCH_DEPTH + 1),
            Call::Tip(tip_2 - SWITCH_DEPTH),
            Call::Range(base, tip_3 - SWITCH_DEPTH + 1),
            Call::Tip(tip_3 - SWITCH_DEPTH),
            Call::Range(start, base),
            Call::Tip(tip_3),
        ]
    );
    let report = &synced.report;
    assert_eq!(
        report
            .notes
            .iter()
            .map(|note| (u64::from(note.height), note.value, note.memo))
            .collect::<Vec<_>>(),
        vec![
            (start + 10, 10_000, Some(memo(b"N1"))),
            (tip_1 - 60, 20_000, Some(memo(b"N2"))),
            (tip_2 - 3, 40_000, Some(memo(b"N4"))),
        ]
    );
    let accepted = log
        .iter()
        .position(|call| *call == Call::Tip(tip_3 - SWITCH_DEPTH))
        .expect("third stream");
    assert!(
        log[accepted..].contains(&Call::GetBlock(tip_1 - 60)),
        "N2's block discarded in the third scan of the tip range: requested again once the stream accepted \
         `from` (its memo above from that answer)"
    );
    assert_eq!(
        (
            u64::from(report.tip),
            report.anchor.map(u64::from),
            report.tip_blocks,
            report.witnesses_verified,
            synced.store.latest.tip_hash.clone(),
            synced.store.resume_height().map(u64::from),
        ),
        (
            tip_3,
            Some(tip_3 - 2),
            SWITCH_DEPTH,
            3,
            block_hash(tip_3, 1),
            Some(base)
        )
    );

    let (refused, _, _) = sync(VecDeque::from([
        (extension.clone(), tip_2),
        (winning.clone(), tip_3),
        (first.clone(), tip_1),
    ]))
    .await;
    assert!(
        matches!(
            refused,
            Err(SyncError::TipStreamRefused {
                height,
                code: tonic::Code::NotFound,
            }) if height == tip_3 - SWITCH_DEPTH
        ),
        "{:?}",
        refused.map(|synced| synced.report.tip)
    );
}

/// Orchard tree over three level-16 subtrees: 0 complete in the first history pass, 1 complete in the blocks
/// between it and the tip range, 2 partial at the tip. Notes: D in subtree 0; X and Y in subtree 1, X spent in the
/// compact part of the tip range, Y in a streamed block; T in a streamed block. Coins: K1 paid in the first pass
/// and spent in the compact part of the tip range, K2 paid in the middle and spent in a streamed block.
/// - server down for the middle: sync fails, the store reported last holds history up to the first pass. There
///   D is spendable with the middle unscanned (subtree 1 = held root), at the true anchor root; X, Y and K2
///   unknown; K1 spent (its spend scanned before it)
/// - resumed from that store: roots asked from the held count, nothing below the first pass scanned again,
///   result = a sync in one go: X and Y found spent (spends scanned before the notes), K2 spent, same balance
/// - store reported while the middle was being scanned (trees ahead of its resume point): resumed from, same result
/// - history trees = one linear scan of the same blocks: root and every note's witness at the last history block;
///   reported witnesses at the anchor = that scan's, continued to the tip
/// - server with a wrong root 1: refused at the tip range's first block, whose frontier (a node over subtrees 0
///   and 1) contradicts it; the store reported last has no history and nothing spendable
/// - store holding a wrong root 1: contradicted by the scanned level-16 node, roots and trees dropped, roots asked
///   again from 0, synced from the birthday in the same call = a sync in one go; against the server with the
///   wrong root the second run fails too
#[tokio::test(start_paused = true)]
async fn history_notes_are_spendable_from_subtree_roots_before_the_blocks_between_are_scanned() {
    const NOISE_BLOCKS: u64 = 64;
    const NOISE_PER_BLOCK: u64 = 1 << 10;
    let start = 122 * WINDOW_LENGTH;
    let first_pass_end = 128 * WINDOW_LENGTH;
    let tip_base = first_pass_end + 2 * SEGMENT_LENGTH;
    let tip = tip_base + 150;
    let (fvk, ufvks) = wallet();
    let wallet_script = vec![0x76, 0xa9, 0x14, 0x42, 0x88, 0xac];
    let (d_action, _) = orchard_receive(&fvk, 1, 50_000, memo(b"D"));
    let (x_action, x) = orchard_receive(&fvk, 2, 20_000, memo(b"X"));
    let (y_action, y) = orchard_receive(&fvk, 3, 30_000, memo(b"Y"));
    let (t_action, _) = orchard_receive(&fvk, 4, 40_000, memo(b"T"));
    let shielded = |txid: u8, action: OrchardAction| Transaction {
        txid: vec![txid; 32],
        actions: vec![action],
        ..Transaction::default()
    };
    let paying = |txid: u8, value: u64| Transaction {
        txid: vec![txid; 32],
        vout: vec![TxOut {
            value,
            script_pub_key: wallet_script.clone(),
        }],
        ..Transaction::default()
    };
    let spending = |txid: u8, coin_txid: u8| Transaction {
        txid: vec![txid; 32],
        vin: vec![TxIn {
            prevout_txid: vec![coin_txid; 32],
            prevout_index: 0,
        }],
        ..Transaction::default()
    };
    let noise = |first_seed: u64| Transaction {
        txid: base(first_seed).to_vec(),
        actions: (first_seed..first_seed + NOISE_PER_BLOCK)
            .map(|seed| orchard_noise(seed, base(seed + (1 << 40))))
            .collect(),
        ..Transaction::default()
    };
    let noise_blocks = |from: u64| from + 100..from + 100 + NOISE_BLOCKS;
    let contents = |height: u64| match height {
        _ if height == start + 10 => vec![shielded(0x21, d_action.clone())],
        _ if height == start + 30 => vec![paying(0x31, 7_000)],
        _ if noise_blocks(start).contains(&height) => vec![noise(height << 12)],
        _ if height == first_pass_end + 50 => vec![shielded(0x22, x_action.clone())],
        _ if height == first_pass_end + 60 => vec![shielded(0x23, y_action.clone())],
        _ if height == first_pass_end + 70 => vec![paying(0x32, 9_000)],
        _ if noise_blocks(first_pass_end).contains(&height) => vec![noise(height << 12)],
        _ if height == tip - 80 => vec![spending(0x41, 0x31)],
        _ if height == tip - 70 => vec![shielded(
            0x42,
            orchard_noise(500, x.nullifier(&fvk).to_bytes()),
        )],
        _ if height == tip - 30 => vec![shielded(0x24, t_action.clone())],
        _ if height == tip - 25 => vec![spending(0x43, 0x32)],
        _ if height == tip - 20 => vec![shielded(
            0x44,
            orchard_noise(501, y.nullifier(&fvk).to_bytes()),
        )],
        _ => Vec::new(),
    };
    let mut assembler = Assembler::new();
    let chain = (start..=tip)
        .map(|height| (height, assembler.block(height, 0, contents(height))))
        .collect::<BTreeMap<_, _>>();
    let anchor_root = assembler.root().to_bytes();
    let roots = assembler.roots.clone();
    assert_eq!(
        roots
            .iter()
            .map(|root| u64::from(root.completing_height))
            .collect::<Vec<_>>(),
        vec![start + 163, first_pass_end + 163],
        "subtree 0 complete in the first pass, subtree 1 in the middle"
    );
    let sync = async |roots: Vec<SubtreeRoot>,
                      ranges_down: Option<Range<u64>>,
                      store: Option<crate::store::WalletStore>| {
        let server = FakeServer(Arc::new(Mutex::new(Chain {
            blocks: chain.clone(),
            info_tip: tip,
            protocol_version: "2.0.0",
            capabilities: vec![LIGHT_CLIENT],
            marginal_fee_zat: MARGINAL_FEE_ZAT,
            roots,
            ranges_down,
            ..Chain::default()
        })));
        let (progress, mut stores) = tokio::sync::mpsc::channel(1);
        let collected = tokio::spawn(async move {
            let mut reported = Vec::new();
            while let Some(store) = stores.recv().await {
                reported.push(store);
            }
            reported
        });
        let synced = run(
            SyncRequest {
                params: MainNetwork,
                ufvks: ufvks.clone(),
                birthday: BlockHeight::from(start as u32),
                transparent: TransparentQuery::new([wallet_script.clone()], []),
                options: SyncOptions {
                    tip: TipMode::UntilTip,
                    anchor_confirmations: NonZeroU32::MIN,
                    ..SyncOptions::default()
                },
                store,
                progress: Some(progress),
            },
            server.clone(),
            server.clone(),
            StdRng::seed_from_u64(23),
        )
        .await;
        let reported = collected.await.expect("collector runs to the end of sync");
        (synced, reported, server.log())
    };
    let height = |height: u64| BlockHeight::from(height as u32);
    let notes = |view: &crate::store::LatestView| {
        view.notes
            .iter()
            .map(|note| {
                (
                    u64::from(note.height),
                    note.value,
                    note.spent_at.map(u64::from),
                    note.spendable(),
                    note.memo.is_some(),
                )
            })
            .collect::<Vec<_>>()
    };
    let coins = |view: &crate::store::LatestView| {
        view.coins
            .iter()
            .map(|coin| {
                (
                    u64::from(coin.height),
                    coin.value,
                    coin.spent_at.map(u64::from),
                )
            })
            .collect::<Vec<_>>()
    };
    let scans = |log: &[Call]| {
        log.iter()
            .filter(|call| !matches!(call, Call::GetBlock(_)))
            .cloned()
            .collect::<Vec<_>>()
    };

    let (interrupted, reported, log) =
        sync(roots.clone(), Some(first_pass_end..tip_base), None).await;
    assert!(
        matches!(
            &interrupted,
            Err(SyncError::StreamRetriesExhausted { attempts: 3, height, .. }) if *height == first_pass_end
        ),
        "{:?}",
        interrupted.map(|synced| synced.report.tip)
    );
    assert_eq!(
        scans(&log),
        vec![
            Call::Roots(ShieldedPool::Sapling, 0),
            Call::Roots(ShieldedPool::Orchard, 0),
            Call::Roots(ShieldedPool::Ironwood, 0),
            Call::Range(tip_base, tip - SWITCH_DEPTH + 1),
            Call::Tip(tip - SWITCH_DEPTH),
            Call::Range(start, start + 4 * SEGMENT_LENGTH),
        ]
        .into_iter()
        .chain((1..24).map(|stream| {
            let from = start + 4 * SEGMENT_LENGTH * stream;
            Call::Range(from, from + 4 * SEGMENT_LENGTH)
        }))
        .chain([Call::Range(first_pass_end, tip_base); 3])
        .collect::<Vec<_>>(),
        "tip range, then history oldest first, the middle refused three times"
    );
    assert_eq!(
        reported
            .iter()
            .map(|store| store.resume_height().map(u64::from))
            .collect::<Vec<_>>(),
        vec![None, Some(first_pass_end)],
        "stores reported: tip range scanned, then the first pass scanned and retrieved"
    );
    let stored = reported.last().expect("two stores").clone();
    let view = stored.latest();
    assert_eq!(
        notes(view),
        vec![
            (start + 10, 50_000, None, true, true),
            (tip - 30, 40_000, None, true, true),
        ],
        "D spendable with the middle unscanned"
    );
    // root each reported Orchard path hashes its note's commitment to (hashing of `MerklePath`, not the trees')
    let witnessed_roots = |view: &crate::store::LatestView| {
        view.notes
            .iter()
            .filter_map(|note| match note.witness() {
                Some(NoteWitness::Orchard(path)) => Some(
                    path.root(MerkleHashOrchard::from_bytes(&note.commitment).expect("valid leaf"))
                        .to_bytes(),
                ),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        (
            view.anchor,
            view.anchor_roots[1],
            view.tip,
            witnessed_roots(view)
        ),
        (
            Some(height(tip)),
            Some(anchor_root),
            Some(height(tip)),
            vec![anchor_root; 2]
        ),
        "anchor 1 confirmation deep = the tip; D's and T's paths hash to the root of the whole chain"
    );
    assert_eq!(coins(view), vec![(start + 30, 7_000, Some(tip - 80))]);
    assert_eq!(
        stored.balance(),
        crate::store::Balance {
            orchard: 90_000,
            ..crate::store::Balance::default()
        }
    );

    let (resumed, _, resumed_log) = sync(roots.clone(), None, Some(stored.clone())).await;
    let (full, full_reported, _) = sync(roots.clone(), None, None).await;
    let (resumed, full) = (
        resumed.expect("resumed sync"),
        full.expect("sync in one go"),
    );
    let mid_pass = full_reported
        .iter()
        .find(|store| store.resume_height() == Some(height(first_pass_end)))
        .expect("first pass stored on the way")
        .clone();
    assert!(
        notes(mid_pass.latest()).contains(&(
            first_pass_end + 50,
            20_000,
            Some(tip - 70),
            false,
            false
        )),
        "stored while the middle was being scanned: X found, its block not retrieved, trees ahead of the stored point"
    );
    let (mid_pass_resumed, _, _) = sync(roots.clone(), None, Some(mid_pass)).await;
    let mid_pass_resumed = mid_pass_resumed.expect("sync resumed below scanned leaves");
    assert_eq!(mid_pass_resumed.store.latest, full.store.latest);
    assert_eq!(
        scans(&resumed_log),
        vec![
            Call::Roots(ShieldedPool::Sapling, 0),
            Call::Roots(ShieldedPool::Orchard, 2),
            Call::Roots(ShieldedPool::Ironwood, 0),
            Call::Range(tip_base, tip - SWITCH_DEPTH + 1),
            Call::Tip(tip - SWITCH_DEPTH),
            Call::Range(first_pass_end, tip_base),
            Call::Tip(tip),
        ]
    );
    assert_eq!(resumed.store.latest, full.store.latest);
    assert_eq!(
        notes(&resumed.store.latest),
        vec![
            (start + 10, 50_000, None, true, true),
            (first_pass_end + 50, 20_000, Some(tip - 70), false, true),
            (first_pass_end + 60, 30_000, Some(tip - 20), false, true),
            (tip - 30, 40_000, None, true, true),
        ]
    );
    assert_eq!(
        coins(&resumed.store.latest),
        vec![
            (start + 30, 7_000, Some(tip - 80)),
            (first_pass_end + 70, 9_000, Some(tip - 25)),
        ]
    );
    assert_eq!(
        resumed
            .store
            .latest
            .spends
            .iter()
            .map(|spend| (u64::from(spend.height), spend.txid[0]))
            .collect::<Vec<_>>(),
        vec![(tip - 80, 0x41), (tip - 25, 0x43)]
    );
    assert_eq!(
        (
            resumed.store.balance(),
            resumed.store.latest.anchor_roots[1],
            resumed.report.witnesses_verified,
            resumed.report.orchard_outputs,
            full.report.orchard_outputs,
        ),
        (
            crate::store::Balance {
                orchard: 90_000,
                ..crate::store::Balance::default()
            },
            Some(anchor_root),
            2,
            6 + 2 * NOISE_BLOCKS * NOISE_PER_BLOCK,
            6 + 2 * NOISE_BLOCKS * NOISE_PER_BLOCK,
        ),
        "outputs: stored first pass + middle + tip range = every output once"
    );

    let mut linear = ScanState::new(
        MainNetwork,
        ScanKeys::from_ufvks(&ufvks),
        TransparentQuery::default(),
        None,
    );
    let history = chain
        .range(start..tip_base)
        .map(|(_, block)| compact(block))
        .collect::<Vec<_>>();
    linear
        .begin_range(&history[0], Zone::History)
        .expect("segment start carries frontiers");
    for batch in history.chunks(SEGMENT_LENGTH as usize) {
        linear
            .scan_batch(batch, Zone::History)
            .expect("valid blocks");
    }
    let last_history = height(tip_base - 1);
    let linear_notes = linear.notes();
    assert_eq!(linear_notes.len(), 3, "D, X, Y");
    let history_trees = |tree: &crate::tree::PoolTree<MerkleHashOrchard>| {
        (
            tree.root_at_checkpoint_id(&last_history)
                .expect("root query"),
            linear_notes
                .iter()
                .map(|note| {
                    tree.witness_at_checkpoint_id(note.position, &last_history)
                        .expect("witness query")
                })
                .collect::<Vec<_>>(),
        )
    };
    let reference = history_trees(&linear.orchard.settled);
    assert!(
        reference.0.is_some() && reference.1.iter().all(Option::is_some),
        "linear scan witnesses every note"
    );
    for (case, synced) in [
        ("resumed", &resumed),
        ("in one go", &full),
        ("resumed mid-pass", &mid_pass_resumed),
    ] {
        let (resume_height, bytes) = synced.store.resume.clone().expect("history stored");
        assert_eq!(resume_height, tip_base, "{case}");
        let point = crate::store::ResumePoint::decode(&bytes).expect("resume point");
        assert_eq!(history_trees(&point.trees.orchard), reference, "{case}");
        assert_eq!(
            (
                point.roots.clone().map(|roots| roots.len()),
                point.roots[1].clone()
            ),
            ([0, 2, 0], roots.clone()),
            "{case}: roots held"
        );
        let records = |notes: &[ReceivedNote]| {
            notes
                .iter()
                .map(|note| {
                    (
                        note.height,
                        note.position,
                        note.value,
                        note.commitment,
                        note.nullifier,
                        note.spent_at,
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            records(&point.notes),
            records(&linear_notes),
            "{case}: stored history notes (spends above the stored point left to the next scan)"
        );
    }
    // linear scan continued to the tip: its witnesses at the tip = the reported ones (tip range scanned first)
    for batch in chain
        .range(tip_base..)
        .map(|(_, block)| compact(block))
        .collect::<Vec<_>>()
        .chunks(SEGMENT_LENGTH as usize)
    {
        linear
            .scan_batch(batch, Zone::History)
            .expect("valid blocks");
    }
    let reported_paths = full
        .store
        .latest
        .notes
        .iter()
        .filter_map(|note| match note.witness() {
            Some(NoteWitness::Orchard(path)) => Some((note.position, path.clone())),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        (reported_paths.len(), witnessed_roots(&full.store.latest)),
        (2, vec![anchor_root; 2])
    );
    for (position, path) in reported_paths {
        assert_eq!(
            linear
                .orchard
                .settled
                .witness_at_checkpoint_id(position, &height(tip))
                .expect("witness query"),
            Some(path),
            "note at {position:?}"
        );
    }

    let wrong_roots = vec![
        roots[0].clone(),
        SubtreeRoot {
            root: base(77),
            ..roots[1].clone()
        },
    ];
    let distrusted = |store: &crate::store::WalletStore| {
        (
            store.resume_height(),
            store.latest().anchor_roots,
            notes(store.latest())
                .into_iter()
                .filter(|(.., spendable, _)| *spendable)
                .count(),
        ) == (None, [None; 3], 0)
    };
    let (wrong, reported, _) = sync(wrong_roots.clone(), None, None).await;
    assert!(
        matches!(
            wrong,
            Err(SyncError::FrontierMismatch {
                pool: ShieldedPool::Orchard,
                height
            }) if height == tip_base
        ),
        "{:?}",
        wrong.map(|synced| synced.report.tip)
    );
    assert!(
        reported.last().is_some_and(distrusted),
        "nothing left stored on top of the wrong root"
    );

    let (resume_height, bytes) = stored.resume.clone().expect("first pass stored");
    let mut point = crate::store::ResumePoint::decode(&bytes).expect("resume point");
    point.roots[1][1].root = base(77);
    let wrongly_held = crate::store::WalletStore {
        resume: Some((resume_height, point.encode().expect("in-memory write"))),
        ..stored.clone()
    };
    let (recovered, reported, log) = sync(roots.clone(), None, Some(wrongly_held.clone())).await;
    assert_eq!(
        log.iter()
            .filter(|call| matches!(call, Call::Roots(..)))
            .copied()
            .collect::<Vec<_>>(),
        vec![
            Call::Roots(ShieldedPool::Sapling, 0),
            Call::Roots(ShieldedPool::Orchard, 2),
            Call::Roots(ShieldedPool::Ironwood, 0),
            Call::Roots(ShieldedPool::Sapling, 0),
            Call::Roots(ShieldedPool::Orchard, 0),
            Call::Roots(ShieldedPool::Ironwood, 0),
        ],
        "held root 1 contradicted by the scanned node: roots dropped, asked again from 0"
    );
    let dropped = reported
        .iter()
        .find(|store| distrusted(store))
        .expect("store without the contradicted history reported");
    assert_eq!(
        notes(dropped.latest()),
        vec![
            (start + 10, 50_000, None, false, true),
            (tip - 30, 40_000, None, false, true),
        ],
        "notes kept, none spendable against the dropped roots"
    );
    assert_eq!(
        recovered
            .expect("second run from the birthday")
            .store
            .latest,
        full.store.latest
    );

    let (still_wrong, reported, _) = sync(wrong_roots, None, Some(wrongly_held)).await;
    assert!(
        matches!(
            still_wrong,
            Err(SyncError::FrontierMismatch {
                pool: ShieldedPool::Orchard,
                height
            }) if height == tip_base
        ),
        "{:?}",
        still_wrong.map(|synced| synced.report.tip)
    );
    assert!(
        reported.last().is_some_and(distrusted),
        "server still contradicting: session fails, nothing left stored on top of its roots"
    );
}

/// Chain from `start` to `tip`: `branch` and transactions per height (infrastructure)
fn assemble(
    start: u64,
    tip: u64,
    mut block: impl FnMut(u64) -> (u8, Vec<Transaction>),
) -> BTreeMap<u64, Block> {
    let mut assembler = Assembler::new();
    (start..=tip)
        .map(|height| {
            let (branch, txs) = block(height);
            (height, assembler.block(height, branch, txs))
        })
        .collect()
}

/// One sync against `chain`
async fn sync_chain(
    chain: &BTreeMap<u64, Block>,
    ufvks: &[(AccountId, UnifiedFullViewingKey)],
    birthday: u64,
    transparent: TransparentQuery,
    store: Option<crate::store::WalletStore>,
) -> (Result<super::Synced, SyncError>, Vec<Call>) {
    let tip = *chain.keys().last().expect("non-empty chain");
    let server = FakeServer(Arc::new(Mutex::new(Chain {
        blocks: chain.clone(),
        info_tip: tip,
        protocol_version: "2.0.0",
        capabilities: vec![LIGHT_CLIENT],
        marginal_fee_zat: MARGINAL_FEE_ZAT,
        ..Chain::default()
    })));
    let synced = run(
        SyncRequest {
            params: MainNetwork,
            ufvks: ufvks.to_vec(),
            birthday: BlockHeight::from(birthday as u32),
            transparent,
            options: SyncOptions {
                tip: TipMode::UntilTip,
                ..SyncOptions::default()
            },
            store,
            progress: None,
        },
        server.clone(),
        server.clone(),
        StdRng::seed_from_u64(13),
    )
    .await;
    (synced, server.log())
}

/// Sync 1 over chain C1 stores its state; C2 extends C1 by more than a window; sync 2 resumes over C2:
/// - wallet records found only in sync 1 (retrieved coin `k1`, notes) carry over: `k1` and note `n1`, both
///   received below the resume point, are spent above it
/// - resumed sync = full sync from the birthday over C2: notes, coins, spends, hits, latest view, and every
///   unspent witness at the new resume point
/// - stored bytes round-trip (store file, resume point); sync 2 scans from the resume point, not the birthday
/// - other viewing keys or birthday → store refused (`StoreMismatch`), never resumed
#[tokio::test(start_paused = true)]
async fn resumed_sync_matches_a_full_sync_from_the_birthday() {
    let start = 122 * WINDOW_LENGTH;
    let tip_1 = start + WINDOW_LENGTH + 2 * SEGMENT_LENGTH + 150;
    let resume_1 = start + WINDOW_LENGTH + 2 * SEGMENT_LENGTH;
    let tip_2 = start + 2 * WINDOW_LENGTH + 3 * SEGMENT_LENGTH + 150;
    let resume_2 = start + 2 * WINDOW_LENGTH + 3 * SEGMENT_LENGTH;
    let (fvk, ufvks) = wallet();
    let (n1_action, n1) = orchard_receive(&fvk, 1, 50_000, memo(b"n1"));
    let (n2_action, _) = orchard_receive(&fvk, 2, 60_000, memo(b"n2"));
    let (n3_action, _) = orchard_receive(&fvk, 3, 70_000, memo(b"n3 recent in sync 1"));
    let (n4_action, _) = orchard_receive(&fvk, 4, 80_000, memo(b"n4 after sync 1"));
    let wallet_script = vec![0x76, 0xa9, 0x14, 0x42, 0x88, 0xac];
    let k1 = TransparentOutPoint {
        txid: [0x31; 32],
        index: 0,
    };
    let tx = |txid: u8| Transaction {
        txid: vec![txid; 32],
        ..Transaction::default()
    };
    let pays_wallet = |txid: u8, value| Transaction {
        vout: vec![TxOut {
            value,
            script_pub_key: wallet_script.clone(),
        }],
        ..tx(txid)
    };
    let contents = |height: u64| -> Vec<Transaction> {
        match height {
            _ if height == start + 5 => vec![Transaction {
                actions: vec![n1_action.clone()],
                ..tx(0x21)
            }],
            _ if height == start + 9_000 => vec![Transaction {
                actions: vec![n2_action.clone()],
                ..tx(0x22)
            }],
            _ if height == start + 100 => vec![pays_wallet(0x31, 40_000)],
            _ if height == resume_1 + 20 => vec![Transaction {
                actions: vec![n3_action.clone()],
                ..tx(0x23)
            }],
            _ if height == resume_1 + 30 => vec![pays_wallet(0x32, 9_000)],
            _ if height == resume_1 + 40 => vec![Transaction {
                vin: vec![TxIn {
                    prevout_txid: k1.txid.to_vec(),
                    prevout_index: k1.index,
                }],
                ..tx(0x33)
            }],
            _ if height == resume_1 + 50 => vec![Transaction {
                actions: vec![orchard_noise(700, n1.nullifier(&fvk).to_bytes())],
                ..tx(0x34)
            }],
            _ if height == tip_1 + 3_000 => vec![Transaction {
                actions: vec![n4_action.clone()],
                ..tx(0x24)
            }],
            _ => Vec::new(),
        }
    };
    let chain_1 = assemble(start, tip_1, |height| (0, contents(height)));
    let chain_2 = assemble(start, tip_2, |height| (0, contents(height)));
    let query = || TransparentQuery::new([wallet_script.clone()], []);

    let (first, _) = sync_chain(&chain_1, &ufvks, start, query(), None).await;
    let first = first.expect("sync 1");
    let mut bytes = Vec::new();
    first.store.write(&mut bytes).expect("in-memory write");
    let stored = crate::store::WalletStore::read(&bytes[..]).expect("own bytes");
    assert_eq!(stored, first.store);
    let (resume_height, resume_bytes) = stored.resume.clone().expect("resume point stored");
    assert_eq!(resume_height, resume_1);
    let mut point = crate::store::ResumePoint::decode(&resume_bytes).expect("resume point");
    assert_eq!(point.encode().expect("re-encode"), resume_bytes);
    assert_eq!(
        stored
            .latest
            .notes
            .iter()
            .map(|note| note.value)
            .collect::<Vec<_>>(),
        vec![50_000, 60_000, 70_000],
        "latest view holds the recent note"
    );

    let other_ufvks = vec![(
        AccountId::ZERO,
        UnifiedSpendingKey::from_seed(&MainNetwork, &[8; 32], AccountId::ZERO)
            .expect("32-byte seed")
            .to_unified_full_viewing_key(),
    )];
    let birthday = BlockHeight::from(start as u32);
    assert!(stored.can_resume_from(&MainNetwork, birthday, &ufvks, &query()));
    assert!(!stored.can_resume_from(&MainNetwork, birthday, &other_ufvks, &query()));
    assert!(!stored.can_resume_from(&MainNetwork, birthday + 1, &ufvks, &query()));
    // Same network, birthday and viewing keys, but the wallet has since derived a new
    // transparent address: the store must NOT be treated as resumable, because the history
    // range it already marked settled was only ever checked against the old, smaller address
    // set — a payment to the new address in that range would otherwise never be looked at again.
    let grown_query = TransparentQuery::new(
        [
            wallet_script.clone(),
            vec![0x76, 0xa9, 0x14, 0x99, 0x88, 0xac],
        ],
        [],
    );
    assert!(!stored.can_resume_from(&MainNetwork, birthday, &ufvks, &grown_query));
    let (other_keys, _) =
        sync_chain(&chain_2, &other_ufvks, start, query(), Some(stored.clone())).await;
    assert!(matches!(
        other_keys,
        Err(SyncError::StoreMismatch {
            keys_changed: true,
            ..
        })
    ));

    let (resumed, resumed_log) = sync_chain(&chain_2, &ufvks, start, query(), Some(stored)).await;
    let (full, _) = sync_chain(&chain_2, &ufvks, start, query(), None).await;
    let (resumed, full) = (resumed.expect("resumed sync"), full.expect("full sync"));

    let lowest_range = resumed_log
        .iter()
        .filter_map(|call| match call {
            Call::Range(from, _) => Some(*from),
            _ => None,
        })
        .min();
    assert_eq!(
        lowest_range,
        Some(resume_1),
        "nothing below the stored point scanned again"
    );
    let records = |synced: &super::Synced| {
        let report = &synced.report;
        (
            report.notes.clone(),
            report.transparent_coins.clone(),
            report.transparent_spends.clone(),
            report.transparent_hits.clone(),
            report.witnesses_verified,
            report.anchor,
            report.tip,
            [
                report.sapling_outputs,
                report.orchard_outputs,
                report.ironwood_outputs,
            ],
        )
    };
    assert_eq!(records(&resumed), records(&full));
    assert_eq!(resumed.store.latest, full.store.latest);
    assert_eq!(
        resumed
            .report
            .notes
            .iter()
            .map(|note| (note.value, note.spent_at.is_some()))
            .collect::<Vec<_>>(),
        vec![
            (50_000, true),
            (60_000, false),
            (70_000, false),
            (80_000, false)
        ]
    );
    assert_eq!(
        resumed
            .report
            .transparent_coins
            .iter()
            .map(|coin| (coin.value, coin.spent_at.map(u64::from)))
            .collect::<Vec<_>>(),
        vec![(40_000, Some(resume_1 + 40)), (9_000, None)]
    );

    let decode = |synced: &super::Synced| {
        let (height, bytes) = synced.store.resume.clone().expect("resume point stored");
        assert_eq!(height, resume_2);
        crate::store::ResumePoint::decode(&bytes).expect("resume point")
    };
    let (resumed_point, full_point) = (decode(&resumed), decode(&full));
    let below = BlockHeight::from((resume_2 - 1) as u32);
    assert_eq!(resumed_point.roots, full_point.roots);
    assert_eq!(
        resumed_point
            .trees
            .orchard
            .root_at_checkpoint_id(&below)
            .expect("root"),
        full_point
            .trees
            .orchard
            .root_at_checkpoint_id(&below)
            .expect("root")
    );
    for note in full_point
        .notes
        .iter()
        .filter(|note| note.spent_at.is_none())
    {
        let witness = |point: &crate::store::ResumePoint| {
            point
                .trees
                .orchard
                .witness_at_checkpoint_id(note.position, &below)
                .expect("witness query")
                .expect("witness retained")
        };
        assert_eq!(
            witness(&resumed_point),
            witness(&full_point),
            "note at {:?}",
            note.position
        );
    }
}

/// Stored tip on a branch that loses: the latest view's recent note and coin sit 2 blocks below the old tip
/// - resume over the winning branch (fork 5 blocks below the old tip) = full sync over it: orphaned records gone,
///   the branch's coin and tip present
/// - a block below the resume point replaced (reorg deeper than recent blocks) → `ResumePointOffChain`
#[tokio::test(start_paused = true)]
async fn rollback_across_a_stored_tip_unwinds_on_resume() {
    let start = 122 * WINDOW_LENGTH;
    let tip_1 = start + SEGMENT_LENGTH + 150;
    let resume = start + SEGMENT_LENGTH;
    let fork = tip_1 - 5;
    let tip_2 = tip_1 + 10;
    let (fvk, ufvks) = wallet();
    let (deep_action, _) = orchard_receive(&fvk, 1, 50_000, memo(b"deep"));
    let (orphaned_action, _) = orchard_receive(&fvk, 2, 60_000, memo(b"orphaned"));
    let wallet_script = vec![0x76, 0xa9, 0x14, 0x42, 0x88, 0xac];
    let contents = |height: u64, branch: u8| -> Vec<Transaction> {
        match (height, branch) {
            (_, _) if height == start + 7 => vec![Transaction {
                txid: vec![0x21; 32],
                actions: vec![deep_action.clone()],
                ..Transaction::default()
            }],
            (_, 0) if height == tip_1 - 2 => vec![Transaction {
                txid: vec![0x41; 32],
                actions: vec![orphaned_action.clone()],
                vout: vec![TxOut {
                    value: 8_000,
                    script_pub_key: wallet_script.clone(),
                }],
                ..Transaction::default()
            }],
            (_, 1) if height == tip_1 + 4 => vec![Transaction {
                txid: vec![0x51; 32],
                vout: vec![TxOut {
                    value: 3_000,
                    script_pub_key: wallet_script.clone(),
                }],
                ..Transaction::default()
            }],
            _ => Vec::new(),
        }
    };
    let losing = assemble(start, tip_1, |height| (0, contents(height, 0)));
    let winning = assemble(start, tip_2, |height| {
        let branch = u8::from(height > fork);
        (branch, contents(height, branch))
    });
    let query = || TransparentQuery::new([wallet_script.clone()], []);

    let (first, _) = sync_chain(&losing, &ufvks, start, query(), None).await;
    let stored = first.expect("sync on the losing branch").store;
    assert_eq!(
        (
            stored.latest.notes.len(),
            stored.latest.coins.len(),
            stored.latest.tip.map(u64::from),
            stored.resume_height().map(u64::from)
        ),
        (2, 1, Some(tip_1), Some(resume))
    );

    let (resumed, _) = sync_chain(&winning, &ufvks, start, query(), Some(stored.clone())).await;
    let (full, _) = sync_chain(&winning, &ufvks, start, query(), None).await;
    let (resumed, full) = (resumed.expect("resumed sync"), full.expect("full sync"));
    assert_eq!(resumed.store.latest, full.store.latest);
    assert_eq!(
        (
            resumed
                .store
                .latest
                .notes
                .iter()
                .map(|note| note.value)
                .collect::<Vec<_>>(),
            resumed
                .store
                .latest
                .coins
                .iter()
                .map(|coin| coin.value)
                .collect::<Vec<_>>(),
            resumed.store.latest.tip.map(u64::from),
            resumed.store.latest.tip_hash.clone(),
        ),
        (vec![50_000], vec![3_000], Some(tip_2), block_hash(tip_2, 1))
    );
    assert_eq!(
        resumed.report.witnesses_verified,
        full.report.witnesses_verified
    );

    let rewritten = assemble(start, tip_2, |height| {
        let branch = u8::from(height == resume - 1);
        (branch, contents(height, 0))
    });
    let (deep_reorg, _) = sync_chain(&rewritten, &ufvks, start, query(), Some(stored)).await;
    assert!(matches!(
        deep_reorg,
        Err(SyncError::ResumePointOffChain { height }) if height == resume
    ));
}

// ── block stream failures (fetch_batches) ──────────────────────────────────────────────────────

/// Per `GetCompactBlockRange` attempt: `None` = whole range, `Some(h)` = blocks below `h` then `failure`
struct FlakyServer {
    script: VecDeque<Option<u64>>,
    failure: tonic::Code,
    requests: Arc<Mutex<Vec<Range<u64>>>>,
}

struct FlakyStream(VecDeque<Result<CompactBlock, tonic::Status>>);

impl MessageStream<CompactBlock> for FlakyStream {
    async fn message(&mut self) -> Result<Option<CompactBlock>, tonic::Status> {
        self.0.pop_front().transpose()
    }
}

impl Index for FlakyServer {
    type Blocks = FlakyStream;
    type Tip = Finite<StreamTipResponse>;

    async fn server_info(&mut self) -> Result<GetServerInfoResponse, SyncError> {
        unreachable!("fetch_batches streams blocks only")
    }

    async fn standard_fee(&mut self) -> Result<GetStandardFeeResponse, SyncError> {
        unreachable!("fetch_batches streams blocks only")
    }

    async fn subtree_roots(
        &mut self,
        _: ShieldedPool,
        _: u32,
    ) -> Result<Vec<SubtreeRoot>, SyncError> {
        unreachable!("fetch_batches streams blocks only")
    }

    async fn compact_block_range(
        &mut self,
        heights: Range<u64>,
    ) -> Result<FlakyStream, tonic::Status> {
        self.requests
            .lock()
            .expect("requests lock")
            .push(heights.clone());
        let fail_at = self.script.pop_front().flatten();
        let block = |height: u64| CompactBlock {
            height,
            hash: height.to_le_bytes().to_vec(),
            prev_hash: (height - 1).to_le_bytes().to_vec(),
            vtx: vec![crate::proto::CompactTx {
                actions: vec![crate::proto::CompactOrchardAction::default(); 3],
                ..crate::proto::CompactTx::default()
            }],
            ..CompactBlock::default()
        };
        let delivered = heights.start..fail_at.map_or(heights.end, |at| at.min(heights.end));
        let failure = fail_at.map(|_| Err(tonic::Status::new(self.failure, "")));
        Ok(FlakyStream(
            delivered.map(block).map(Ok).chain(failure).collect(),
        ))
    }

    async fn stream_tip(&mut self, _: BlockId) -> Result<Finite<StreamTipResponse>, tonic::Status> {
        unreachable!("fetch_batches streams blocks only")
    }
}

/// Six segments from 8192, 3 outputs per block, cap 1000 outputs (= 334 blocks per batch):
/// - drops mid-segment → reopened at the next block's segment, replay dropped; progress resets the retry count
/// - every request segment-aligned; every block delivered once, in order; no batch over cap + one block
/// - 3 failures without a new block → `StreamRetriesExhausted` at the reopen height
/// - `OUT_OF_RANGE` (a status no retry changes) → failed at once, one request
#[tokio::test(start_paused = true)]
async fn failed_block_streams_reopen_segment_aligned_and_deliver_each_block_once() {
    const START: u64 = 8 * SEGMENT_LENGTH;
    const END: u64 = START + 6 * SEGMENT_LENGTH;
    const MAX_OUTPUTS: usize = 1000;
    let requests = Arc::new(Mutex::new(Vec::new()));
    let server = FlakyServer {
        // 9000, 9500: drops after progress (count reset); 9216: drop before any block; then whole
        script: VecDeque::from([Some(9000), Some(9500), Some(9216), None, None]),
        failure: tonic::Code::Unavailable,
        requests: requests.clone(),
    };
    let (sender, mut receiver) = tokio::sync::mpsc::channel(2);
    let fetcher = tokio::spawn(super::fetch_batches(
        server,
        START..END,
        Some((START - 1).to_le_bytes().to_vec()),
        MAX_OUTPUTS,
        sender,
    ));
    let mut batches = Vec::new();
    while let Some(batch) = receiver.recv().await {
        batches.push(batch);
    }
    fetcher
        .await
        .expect("fetch task")
        .expect("stream recovered");

    assert_eq!(
        *requests.lock().expect("requests lock"),
        vec![
            START..START + 4 * SEGMENT_LENGTH,
            START..START + 4 * SEGMENT_LENGTH,
            9216..9216 + 4 * SEGMENT_LENGTH,
            9216..9216 + 4 * SEGMENT_LENGTH,
            13_312..END,
        ],
        "reopened at the segment holding the next block (9001 → 8192, 9501 → 9216)"
    );
    let heights = batches
        .iter()
        .flatten()
        .map(|block| block.height)
        .collect::<Vec<_>>();
    assert_eq!(heights, (START..END).collect::<Vec<_>>());
    let outputs = batches
        .iter()
        .map(|batch| {
            batch
                .iter()
                .map(|block| block.vtx[0].actions.len())
                .sum::<usize>()
        })
        .collect::<Vec<_>>();
    assert!(
        outputs[..outputs.len() - 1].iter().all(|&n| n == 1002),
        "full batches close on the block reaching 1000 outputs: {outputs:?}"
    );

    let dead = FlakyServer {
        script: VecDeque::from([Some(START), Some(START), Some(START), None]),
        failure: tonic::Code::Unavailable,
        requests: Arc::new(Mutex::new(Vec::new())),
    };
    let (sender, mut receiver) = tokio::sync::mpsc::channel(2);
    let fetcher = tokio::spawn(super::fetch_batches(
        dead,
        START..END,
        None,
        MAX_OUTPUTS,
        sender,
    ));
    while receiver.recv().await.is_some() {}
    assert!(matches!(
        fetcher.await.expect("fetch task"),
        Err(SyncError::StreamRetriesExhausted {
            attempts: 3,
            height: START,
            ..
        })
    ));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let shortened = FlakyServer {
        script: VecDeque::from([Some(START + 5), None]),
        failure: tonic::Code::OutOfRange,
        requests: requests.clone(),
    };
    let (sender, mut receiver) = tokio::sync::mpsc::channel(2);
    let fetcher = tokio::spawn(super::fetch_batches(
        shortened,
        START..END,
        None,
        MAX_OUTPUTS,
        sender,
    ));
    while receiver.recv().await.is_some() {}
    let failed = fetcher.await.expect("fetch task").map(|_| ());
    assert!(
        matches!(&failed, Err(SyncError::Request(status)) if status.code() == tonic::Code::OutOfRange),
        "{failed:?}"
    );
    assert_eq!(requests.lock().expect("requests lock").len(), 1);
}
