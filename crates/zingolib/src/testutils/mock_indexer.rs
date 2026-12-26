//! In-process stateful mock of the `CompactTxStreamer` service, a
//! fabricated chain the real sync pipeline can scan, with no zebrad or
//! zingod involved.
//!
//! [`MockChain`] holds compact blocks (with correct `prev_hash` linkage
//! and cumulative `chain_metadata` tree sizes), full transaction bytes
//! by txid, and per-height serialized commitment-tree states, plus a
//! mempool that [`MockChain::mine_mempool`] turns into the next block.
//! [`MockIndexerService`] serves that state over the wire protocol
//! `GrpcIndexer` speaks (the zaino-proto codegen is wire-identical to
//! the lightwallet-protocol codegen. Zingo-cli's log_file test already
//! proves the pairing). [`MockNet`] launches the server on an ephemeral
//! localhost port and builds `LightClient`s pointed at it.
//!
//! Funding: a "faucet" is a [`SyntheticWalletBuilder`] wallet whose
//! BUILT transactions (via the build-without-transmit seam) are
//! cryptographically real: the recipient can decrypt and later spend
//! their outputs once they are mined into mock blocks, because the mock
//! appends every output to its commitment trees and the wallet's scan
//! of those blocks reconstructs the same tree.
//!
//! Available to zingolib's own unit tests and, via the
//! `experimental` feature, to downstream test crates (e.g. libtonode-tests), the
//! rescan-idempotence family's offline seam.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt;
use std::pin::Pin;
use std::sync::atomic;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use tokio::sync::{RwLock, mpsc};
use tokio_stream::Stream;

use tonic::{Code, Request, Response, Status};
use zl_netutils::lightwallet_protocol::{
    Address, AddressList, Balance, BlockId, BlockRange, ChainMetadata, ChainSpec, CompactBlock,
    CompactOrchardAction, CompactPqTxOut, CompactSaplingOutput, CompactSaplingSpend, CompactTx,
    CompactTxIn, CompactTxStreamer, CompactTxStreamerServer, Duration as ProtoDuration, Empty,
    GetAddressUtxosArg, GetAddressUtxosReply, GetAddressUtxosReplyList, GetMempoolTxRequest,
    GetSubtreeRootsArg, LightdInfo, PingResponse, PoolType as ProtoPoolType, RawTransaction,
    SendResponse, StandardFee, SubtreeRoot, TransparentAddressBlockFilter, TreeState, TxFilter,
    TxOut as CompactTxOut,
};

use incrementalmerkletree::Hashable as _;
use incrementalmerkletree::frontier::CommitmentTree;
use orchard::circuit::{OrchardCircuitVersion, VerifyingKey as OrchardVerifyingKey};
use orchard::tree::MerkleHashOrchard;
use sapling_crypto::circuit::{OutputVerifyingKey, SpendVerifyingKey};
use zcash_keys::address::TransparentReceiver;
use zcash_primitives::merkle_tree::{HashSer, read_commitment_tree, write_commitment_tree};
use zcash_primitives::transaction::components::transparent::read_script;
use zcash_primitives::transaction::fees::transparent::{
    InputSize, OutputView, standard_p2pkh_input_size,
};
use zcash_primitives::transaction::fees::zip317::{
    P2PKH_STANDARD_INPUT_SIZE, P2PKH_STANDARD_OUTPUT_SIZE, REVISION_3_INPUT_BYTES_PER_ACTION,
};
use zcash_primitives::transaction::sighash::{
    PrecomputedSighashData, SignableInput, V7SighashData, V7SignatureContext,
};
use zcash_primitives::transaction::{
    Authorized, Transaction, TransactionData, TxId, TxVersion, coinbase,
};
use zcash_protocol::consensus::{
    BlockHeight, BranchId, COINBASE_MATURITY_BLOCKS, NetworkUpgrade, Parameters,
};
use zcash_protocol::local_consensus::LocalNetwork;
use zcash_protocol::value::{ZatBalance, Zatoshis};
use zcash_protocol::{PoolType, ShieldedPool};
use zcash_transparent::address::Script;
use zcash_transparent::bundle::pq::verification::BonsaiSignatureChecker;
use zcash_transparent::bundle::{
    Authorization as TransparentAuthorization, Authorized as TransparentAuthorized,
    MapAuth as TransparentMapAuth, OutPoint, TxIn, pq,
};
use zcash_transparent::sighash::{TransparentAuthorizingContext, TransparentSigningContext};

use pepper_sync::wallet::{
    OnChainTransparentOutput, OutputId, TransactionRecord, TransparentOutput, post_quantum_output,
};
use zcash_address::unified::PqP2shReceiver;
use zl_common::engine::TransparentOutputOps;
use zl_common::status::ConfirmationStatus;

use crate::config::{ChainType, ClientConfig, ClientConfigBuilder, WalletConfig};
use crate::lightclient::LightClient;
use crate::testutils::chain_generics::conduct_chain::ConductChain;
use crate::testutils::default_test_wallet_settings;
use crate::testutils::fee_tables;
use crate::testutils::lightclient::{from_inputs, get_base_address};
use crate::testutils::synthetic_wallet::SyntheticWalletBuilder;
use crate::wallet::WalletSettings;
#[cfg(test)]
use crate::wallet::fees::REVISION_1_MARGINAL_FEE;
use crate::wallet::fees::StandardFeeSummary;
use crate::wallet::transparent::{MAX_OP_RETURN_BYTES, null_data_payload};

type SaplingTree =
    CommitmentTree<sapling_crypto::Node, { sapling_crypto::NOTE_COMMITMENT_TREE_DEPTH }>;
type OrchardTree = CommitmentTree<MerkleHashOrchard, 32>;
type TxOut = zcash_transparent::bundle::TxOut<Zatoshis>;
type TransparentBundle<A> = zcash_transparent::bundle::Bundle<A, Zatoshis>;

const MIN_MEMPOOL_FEE_RATE_ZAT_PER_KB: u64 = 100;
const BYTES_PER_KB: u64 = 1000;
const BLOCK_UNPAID_ACTION_LIMIT: usize = 50;
/// ZIP 317 Revision 3: post-quantum input bytes that weigh as one legacy input byte
const PQ_INPUT_BYTES_PER_LEGACY_INPUT_BYTE: usize = 5;
pub(crate) const VALIDATOR_MISC_CODE: i32 = -1;
const VALIDATOR_DESERIALIZATION_CODE: i32 = -22;
pub(crate) const VALIDATOR_VERIFY_CODE: i32 = -25;
#[cfg(test)]
pub(crate) const VALIDATOR_REJECTED_CODE: i32 = -26;
const STREAM_EOF_MESSAGE: &str = "Unexpected EOF decoding stream.";
const STREAM_RESET_MESSAGE: &str = "mock stream reset";
const MEMPOOL_RAW_TRANSACTION_HEIGHT: u64 = 0;
const BLOCK_TIME_BASE: u32 = 1_700_000_000;
const OP_SMALL_INTEGER_BASE: u8 = 0x50;
const SMALL_INTEGER_MAX: u32 = 16;
const SIGN_BIT: u8 = 0x80;
const GENESIS_HEIGHT: BlockHeight = BlockHeight::from_u32(0);
const NO_PREDECESSOR_HASH: [u8; 32] = [0u8; 32];
const NO_EXPIRY: BlockHeight = BlockHeight::from_u32(0);
const FAUCET_FUNDING: u64 = 1_000_000_000;
const FAUCET_MIN_TIP: u32 = 3;
const FAUCET_HEADROOM: u64 = 1_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// The set of consensus checks applied to a submitted transaction.
pub struct Rules {
    /// Whether the consensus branch id must match the next block's.
    pub branch_id: bool,
    /// Whether the expiry height must be at or above the next block.
    pub expiry: bool,
    /// Whether every nullifier must be unrevealed on chain and in the mempool.
    pub nullifiers: bool,
    /// Whether every anchor must be a past tree root.
    pub anchors: bool,
    /// Whether every transparent input must exist and be unspent.
    pub transparent_inputs: bool,
    /// Whether a spent coinbase output must have reached maturity.
    pub coinbase_maturity: bool,
    /// Whether the fee must satisfy the ZIP 317 mempool policy.
    pub fees: bool,
    pub sapling_bundles: bool,
    pub orchard_bundles: bool,
    pub standard_scripts: bool,
    /// Whether every post-quantum input must satisfy the output it spends (ZIP 273).
    pub post_quantum_spends: bool,
}

impl Rules {
    /// The rule set with every check enabled.
    pub const STRICT: Self = Self {
        branch_id: true,
        expiry: true,
        nullifiers: true,
        anchors: true,
        transparent_inputs: true,
        coinbase_maturity: true,
        fees: true,
        sapling_bundles: true,
        orchard_bundles: true,
        standard_scripts: true,
        post_quantum_spends: true,
    };

    /// The rule set with every check disabled.
    pub const LAX: Self = Self {
        branch_id: false,
        expiry: false,
        nullifiers: false,
        anchors: false,
        transparent_inputs: false,
        coinbase_maturity: false,
        fees: false,
        sapling_bundles: false,
        orchard_bundles: false,
        standard_scripts: false,
        post_quantum_spends: false,
    };
}

impl Default for Rules {
    fn default() -> Self {
        Self::STRICT
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
/// A nullifier tagged with its shielded pool.
pub enum PoolNullifier {
    /// A Sapling nullifier.
    Sapling(sapling_crypto::Nullifier),
    /// An Orchard nullifier.
    Orchard(orchard::note::Nullifier),
    /// An Ironwood nullifier.
    Ironwood(orchard::note::Nullifier),
}

impl PoolNullifier {
    /// Returns the pool this value belongs to.
    pub fn pool(&self) -> ShieldedPool {
        match self {
            Self::Sapling(_) => ShieldedPool::Sapling,
            Self::Orchard(_) => ShieldedPool::Orchard,
            Self::Ironwood(_) => ShieldedPool::Ironwood,
        }
    }

    /// Returns the 32-byte encoding.
    pub fn to_bytes(self) -> [u8; 32] {
        match self {
            Self::Sapling(nullifier) => nullifier.0,
            Self::Orchard(nullifier) | Self::Ironwood(nullifier) => nullifier.to_bytes(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// A tree root tagged with its shielded pool.
pub enum PoolAnchor {
    /// A Sapling anchor.
    Sapling(sapling_crypto::Anchor),
    /// An Orchard anchor.
    Orchard(orchard::Anchor),
    /// An Ironwood anchor.
    Ironwood(orchard::Anchor),
}

impl PoolAnchor {
    /// Returns the pool this value belongs to.
    pub fn pool(&self) -> ShieldedPool {
        match self {
            Self::Sapling(_) => ShieldedPool::Sapling,
            Self::Orchard(_) => ShieldedPool::Orchard,
            Self::Ironwood(_) => ShieldedPool::Ironwood,
        }
    }

    /// Returns the 32-byte encoding.
    pub fn to_bytes(self) -> [u8; 32] {
        match self {
            Self::Sapling(anchor) => anchor.to_bytes(),
            Self::Orchard(anchor) | Self::Ironwood(anchor) => anchor.to_bytes(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
/// The reason the mock refused a submitted transaction.
pub enum Rejection {
    /// The bytes did not parse as a transaction.
    Unparseable(String),
    /// The consensus branch id is not the next block's.
    BranchId {
        /// The branch id at the next block height.
        expected: BranchId,
        /// The branch id in the transaction.
        found: BranchId,
    },
    /// The expiry height is below the next block.
    Expired {
        /// The transaction's expiry height.
        expiry: BlockHeight,
        /// The height of the next block.
        next_height: BlockHeight,
    },
    /// The nullifier was already revealed.
    DuplicateNullifier(PoolNullifier),
    /// The anchor is not a past tree root.
    UnknownAnchor(PoolAnchor),
    /// The transparent input does not exist.
    UnknownInput(OutPoint),
    /// The transparent input was already spent.
    SpentInput(OutPoint),
    /// A legacy input names a post-quantum output, or a post-quantum input names a legacy output.
    WrongInputFormat(OutPoint),
    /// The post-quantum input does not satisfy the output it spends (ZIP 273).
    InvalidPostQuantumSpend(OutPoint),
    /// A coinbase output was spent before maturity.
    ImmatureCoinbase {
        /// The height of the coinbase block.
        mined_at: BlockHeight,
        /// The height of the next block.
        next_height: BlockHeight,
    },
    /// Outputs exceed inputs by this amount.
    NegativeFee(Zatoshis),
    /// The fee is below the minimum rate for the transaction size.
    FeeBelowMinimumRate {
        /// The fee paid.
        fee: Zatoshis,
        /// The minimum fee for the size.
        required: Zatoshis,
    },
    /// More unpaid logical actions than the mempool admits.
    UnpaidActions {
        /// Unpaid logical actions.
        unpaid: usize,
        /// The block limit on unpaid actions.
        limit: usize,
    },
    InvalidSaplingBundle,
    InvalidOrchardBundle(ShieldedPool),
    NonStandardScript {
        index: usize,
    },
    MultipleNullDataOutputs {
        count: usize,
    },
}

impl fmt::Display for Rejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unparseable(error) => write!(f, "transaction failed to deserialize: {error}"),
            Self::BranchId { expected, found } => write!(
                f,
                "transaction consensus branch id {:08x} does not match the branch id {:08x} at \
                 the next block height",
                u32::from(*found),
                u32::from(*expected)
            ),
            Self::Expired {
                expiry,
                next_height,
            } => write!(
                f,
                "transaction has expired: expiry height {expiry} is below the next block \
                 height {next_height}"
            ),
            Self::DuplicateNullifier(nullifier) => write!(
                f,
                "{:?} nullifier {} was already revealed",
                nullifier.pool(),
                hex::encode(nullifier.to_bytes())
            ),
            Self::UnknownAnchor(anchor) => write!(
                f,
                "{:?} anchor {} is not the note commitment tree root of any block",
                anchor.pool(),
                hex::encode(anchor.to_bytes())
            ),
            Self::UnknownInput(outpoint) => write!(
                f,
                "transparent input {}:{} does not exist",
                TxId::from_bytes(*outpoint.hash()),
                outpoint.n()
            ),
            Self::SpentInput(outpoint) => write!(
                f,
                "transparent input {}:{} was already spent",
                TxId::from_bytes(*outpoint.hash()),
                outpoint.n()
            ),
            Self::WrongInputFormat(outpoint) => write!(
                f,
                "transparent input {}:{} names an output of the other format",
                TxId::from_bytes(*outpoint.hash()),
                outpoint.n()
            ),
            Self::InvalidPostQuantumSpend(outpoint) => write!(
                f,
                "post-quantum input {}:{} does not satisfy the output it spends",
                TxId::from_bytes(*outpoint.hash()),
                outpoint.n()
            ),
            Self::ImmatureCoinbase {
                mined_at,
                next_height,
            } => write!(
                f,
                "coinbase output mined at height {mined_at} is immature at height {next_height}"
            ),
            Self::NegativeFee(deficit) => write!(
                f,
                "transaction outputs exceed inputs by {} zatoshis",
                deficit.into_u64()
            ),
            Self::FeeBelowMinimumRate { fee, required } => write!(
                f,
                "transaction fee {} is below the minimum {} for its size",
                fee.into_u64(),
                required.into_u64()
            ),
            Self::UnpaidActions { unpaid, limit } => write!(
                f,
                "transaction has {unpaid} unpaid actions, above the mempool limit of {limit}"
            ),
            Self::InvalidSaplingBundle => {
                write!(f, "sapling bundle proofs or signatures do not verify")
            }
            Self::InvalidOrchardBundle(pool) => {
                write!(f, "{pool:?} bundle proofs or signatures do not verify")
            }
            Self::NonStandardScript { index } => {
                write!(f, "transparent output {index} has a non-standard script")
            }
            Self::MultipleNullDataOutputs { count } => write!(
                f,
                "transaction has {count} null-data outputs, above the limit of one"
            ),
        }
    }
}

impl Rejection {
    pub fn code(&self) -> i32 {
        match self {
            Self::Unparseable(_) => VALIDATOR_DESERIALIZATION_CODE,
            _ => VALIDATOR_VERIFY_CODE,
        }
    }

    pub fn reply(&self) -> SendResponse {
        refusal(self.code(), &self.to_string())
    }
}

fn refusal(code: i32, text: &str) -> SendResponse {
    SendResponse {
        error_code: code,
        error_message: text.to_string(),
    }
}

/// Applies zebra's ZIP 317 mempool checks: minimum fee rate and unpaid action limit.
pub fn check_zip317_mempool_policy(
    logical_actions: usize,
    fee: Zatoshis,
    size_bytes: usize,
) -> Result<(), Rejection> {
    let required = Zatoshis::const_from_u64(
        (size_bytes as u64 * MIN_MEMPOOL_FEE_RATE_ZAT_PER_KB).div_ceil(BYTES_PER_KB),
    );
    if fee < required {
        return Err(Rejection::FeeBelowMinimumRate { fee, required });
    }
    let conventional_actions = fee_tables::conventional_actions(logical_actions);
    let paid_actions = fee_tables::paid_actions(fee);
    let unpaid = conventional_actions.saturating_sub(paid_actions);
    if unpaid > BLOCK_UNPAID_ACTION_LIMIT {
        return Err(Rejection::UnpaidActions {
            unpaid,
            limit: BLOCK_UNPAID_ACTION_LIMIT,
        });
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
/// A `CompactTxStreamer` method a fault can target.
pub enum Rpc {
    /// `GetLatestBlock`.
    LatestBlock,
    /// `GetBlock` and `GetBlockNullifiers`.
    Block,
    /// `GetBlockRange` and `GetBlockRangeNullifiers`.
    BlockRange,
    /// `GetTreeState`.
    TreeState,
    /// `GetLatestTreeState`.
    LatestTreeState,
    /// `GetSubtreeRoots`.
    SubtreeRoots,
    /// `GetTransaction`.
    Transaction,
    /// `SendTransaction`.
    SendTransaction,
    /// `GetTaddressTxids` and `GetTaddressTransactions`.
    TaddressTxids,
    /// `GetMempoolTx`.
    MempoolTx,
    /// `GetMempoolStream`.
    MempoolStream,
    /// `GetLightdInfo`.
    LightdInfo,
    /// `GetStandardFee`.
    StandardFee,
    /// `GetTaddressBalance` and its stream variant.
    TaddressBalance,
    /// `GetAddressUtxos` and its stream variant.
    AddressUtxos,
    /// `Ping`.
    Ping,
}

#[derive(Clone, Debug, PartialEq, Eq)]
/// One injected failure, consumed by the next call to its RPC.
pub enum Fault {
    /// A call that fails with this gRPC status.
    Fail(Code, String),
    /// A call that is delayed by this duration before it answers.
    Delay(Duration),
    /// A stream that ends with an EOF error after this many items.
    TruncateStream {
        /// The number of items streamed before the error.
        after: usize,
    },
    ResetStream {
        after: usize,
        code: Code,
    },
    /// A stream that ends cleanly after this many items.
    EndStream {
        /// The number of items streamed before the end.
        after: usize,
    },
}

#[derive(Debug, Default)]
/// Per-RPC queues of injected faults.
pub struct Faults {
    queued: HashMap<Rpc, VecDeque<Fault>>,
}

impl Faults {
    /// Queues a fault for the next call to `rpc`.
    pub fn inject(&mut self, rpc: Rpc, fault: Fault) {
        self.queued.entry(rpc).or_default().push_back(fault);
    }

    /// Returns the number of faults still queued for `rpc`.
    pub fn pending(&self, rpc: Rpc) -> usize {
        self.queued.get(&rpc).map_or(0, VecDeque::len)
    }

    /// Removes every queued fault for `rpc` and returns how many were removed.
    pub fn clear(&mut self, rpc: Rpc) -> usize {
        self.queued.remove(&rpc).map_or(0, |queued| queued.len())
    }

    fn take(&mut self, rpc: Rpc) -> Option<Fault> {
        self.queued.get_mut(&rpc).and_then(VecDeque::pop_front)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Roots {
    sapling: sapling_crypto::Anchor,
    orchard: orchard::Anchor,
    ironwood: orchard::Anchor,
}

impl Roots {
    fn contains(&self, anchor: PoolAnchor) -> bool {
        match anchor {
            PoolAnchor::Sapling(anchor) => self.sapling == anchor,
            PoolAnchor::Orchard(anchor) => self.orchard == anchor,
            PoolAnchor::Ironwood(anchor) => self.ironwood == anchor,
        }
    }
}

struct Mined {
    height: BlockHeight,
    bytes: Vec<u8>,
}

type MempoolSubscriber = mpsc::UnboundedSender<Result<RawTransaction, Status>>;

#[derive(Default)]
struct MempoolState {
    nullifiers: BTreeSet<PoolNullifier>,
    spends: HashSet<OutPoint>,
    outputs: HashMap<OutPoint, OnChainTransparentOutput>,
}

/// Output of `bundle` at ZIP 248 outpoint index `n` (legacy outputs first, then post-quantum outputs).
fn output_at<A: TransparentAuthorization>(
    bundle: &TransparentBundle<A>,
    n: u32,
) -> Option<OnChainTransparentOutput> {
    let index = n as usize;
    if let Some(txout) = bundle.vout().get(index) {
        return Some(OnChainTransparentOutput::Legacy(txout.clone()));
    }
    let post_quantum_index = index.checked_sub(bundle.vout().len())?;
    let output = bundle.pq_outputs().get(post_quantum_index)?;

    Some(OnChainTransparentOutput::PostQuantum(output.clone()))
}

#[derive(Debug, Default)]
struct ServeCounters {
    transparent_blocks: atomic::AtomicUsize,
    reply_bytes: atomic::AtomicUsize,
}

impl ServeCounters {
    /// - Adds the encoded length of `message` to the reply byte count.
    fn reply<T: prost::Message>(&self, message: T) -> Response<T> {
        self.reply_bytes
            .fetch_add(message.encoded_len(), atomic::Ordering::Relaxed);
        Response::new(message)
    }

    /// - Adds the encoded length of every item to the reply byte count.
    fn stream<T: prost::Message>(&self, items: &[T]) {
        let stream_bytes = items.iter().map(|item| item.encoded_len()).sum();
        self.reply_bytes
            .fetch_add(stream_bytes, atomic::Ordering::Relaxed);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServeCounts {
    pub transaction_requests: usize,
    pub transparent_blocks: usize,
    pub reply_bytes: usize,
}

/// The fabricated chain: blocks, transactions, tree states, mempool.
pub struct MockChain {
    activation_heights: LocalNetwork,
    /// `blocks[i]` is the block at height `i + 1`.
    blocks: Vec<CompactBlock>,
    transactions: HashMap<TxId, Mined>,
    /// `tree_states[h]` is the serialized (sapling, orchard, ironwood)
    /// tree state hex as of the END of height `h`. Index 0 is the empty
    /// pre-chain state.
    tree_states: Vec<(String, String, String)>,
    roots: Vec<Roots>,
    sapling_tree: SaplingTree,
    orchard_tree: OrchardTree,
    /// The Ironwood pool's note commitment tree is orchard-shaped (the
    /// pool shares the Orchard cryptography).
    ironwood_tree: OrchardTree,
    mempool: Vec<Vec<u8>>,
    mempool_subscribers: Vec<MempoolSubscriber>,
    revealed_nullifiers: BTreeSet<PoolNullifier>,
    spent_outpoints: HashSet<OutPoint>,
    /// The checks applied to submitted transactions.
    pub rules: Rules,
    /// The queued RPC faults.
    pub faults: Faults,
    /// Raw transactions delivered but still in the validator's
    /// download/verification queue: present enough to reject a
    /// resubmission ("already queued for download"), not yet in the
    /// mempool. [`MockChain::promote_download_queue`] is the validator
    /// finishing verification.
    download_queue: Vec<Vec<u8>>,
    /// One-shot fault: the next `send_transaction` takes the bytes
    /// (into the mempool or the download queue per the destination)
    /// but answers with an error. The accepted-but-unanswered
    /// submission of issue #2450, in either of the validator's two
    /// pre-mining phases. Cleared on use.
    pub lose_next_send_response: Option<LostSendDestination>,
    /// The verification delay, made deterministic: how many "already
    /// queued for download" rejections the mock answers before the
    /// download queue promotes to the mempool. Decremented on each
    /// duplicate probe of a queued transaction. At zero the probe is
    /// answered with the mempool-phase rejection instead.
    pub queued_rejections_before_promotion: u8,
    /// Standing fault: every `send_transaction` is refused with an internal status.
    pub reject_all_sends: bool,
    /// Standing fault: every `send_transaction` is answered with this error code.
    pub answer_sends_with_error_code: Option<i32>,
    /// How many submissions the standing faults refused.
    pub rejected_sends: u32,
    /// One entry per `GetTaddressTxids` request served: the address, the
    /// requested range, and how many transactions were streamed back.
    /// Diagnostic surface for transparent-detection failures.
    taddr_request_log: Vec<String>,
    transaction_request_log: Vec<TxId>,
    serve_counters: ServeCounters,
    /// The `lightwalletProtocolVersion` reported by `GetLightdInfo`. Defaults to v0.5.0, the minimum version sync
    /// accepts. Set it lower, or empty for a server pre-dating the field, to exercise the rejection of old servers.
    pub lightwallet_protocol_version: String,
    /// The `StandardFee` `GetStandardFee` serves. Defaults to the ZIP 317
    /// standard marginal fee, estimator version 0, so every test prices by
    /// the standard rule unless it sets this to a backend the wallet must
    /// pay more than standard.
    pub standard_fee: StandardFeeSummary,
    /// Bumped by [`MockChain::reorg_to`]. Folded into the hashes of
    /// blocks mined afterwards so a re-mined branch is distinguishable
    /// from the branch it replaced. A wallet detects the reorg by hash
    /// mismatch, exactly as against a real chain.
    branch_seed: u32,
}

/// The pools a `BlockRange` requests data for.
#[derive(Clone, Copy)]
struct RequestedPools {
    transparent: bool,
    sapling: bool,
    orchard: bool,
    ironwood: bool,
    pq_transparent: bool,
}

impl RequestedPools {
    /// Parses the request's pool types. An empty pool type list requests the shielded pools only.
    fn from_range(range: &BlockRange) -> Result<Self, Status> {
        if range.pool_types.is_empty() {
            return Ok(Self {
                transparent: false,
                sapling: true,
                orchard: true,
                ironwood: true,
                pq_transparent: false,
            });
        }
        let mut pools = Self {
            transparent: false,
            sapling: false,
            orchard: false,
            ironwood: false,
            pq_transparent: false,
        };
        for pool_type in &range.pool_types {
            match ProtoPoolType::try_from(*pool_type) {
                Ok(ProtoPoolType::Transparent) => pools.transparent = true,
                Ok(ProtoPoolType::Sapling) => pools.sapling = true,
                Ok(ProtoPoolType::Orchard) => pools.orchard = true,
                Ok(ProtoPoolType::Ironwood) => pools.ironwood = true,
                Ok(ProtoPoolType::PqTransparent) => pools.pq_transparent = true,
                Ok(ProtoPoolType::Invalid) | Err(_) => {
                    return Err(Status::invalid_argument(format!(
                        "invalid pool type {pool_type}"
                    )));
                }
            }
        }
        Ok(pools)
    }

    /// Prunes `block` to the data of the requested pools, as a server does. Transactions left with no data are
    /// omitted.
    fn prune(self, block: &mut CompactBlock) {
        for tx in &mut block.vtx {
            if !self.transparent {
                tx.vin.clear();
                tx.vout.clear();
            }
            if !self.sapling {
                tx.spends.clear();
                tx.outputs.clear();
            }
            if !self.orchard {
                tx.actions.clear();
            }
            if !self.ironwood {
                tx.ironwood_actions.clear();
            }
            if !self.pq_transparent {
                tx.pq_vin.clear();
                tx.pq_vout.clear();
            }
        }
        block.vtx.retain(|tx| {
            !(tx.vin.is_empty()
                && tx.vout.is_empty()
                && tx.pq_vin.is_empty()
                && tx.pq_vout.is_empty()
                && tx.spends.is_empty()
                && tx.outputs.is_empty()
                && tx.actions.is_empty()
                && tx.ironwood_actions.is_empty())
        });
    }
}

/// Reduces `block` to the shielded nullifiers, as a server does for `GetBlockNullifiers` and
/// `GetBlockRangeNullifiers`: Sapling spend nullifiers and Orchard and Ironwood action nullifiers only. Transparent
/// data, Sapling outputs, the rest of the action data and the commitment tree sizes are removed. Transactions left
/// with no nullifiers are omitted.
fn reduce_to_nullifiers(block: &mut CompactBlock) {
    block.chain_metadata = None;
    for tx in &mut block.vtx {
        tx.vin.clear();
        tx.vout.clear();
        tx.outputs.clear();
        for action in tx.actions.iter_mut().chain(tx.ironwood_actions.iter_mut()) {
            *action = CompactOrchardAction {
                nullifier: std::mem::take(&mut action.nullifier),
                ..Default::default()
            };
        }
    }
    block.vtx.retain(|tx| {
        !(tx.spends.is_empty() && tx.actions.is_empty() && tx.ironwood_actions.is_empty())
    });
}

fn fabricated_block_hash(height: u32) -> Vec<u8> {
    fabricated_branch_hash(height, 0)
}

/// The bytes of a note ciphertext a compact output carries.
const COMPACT_CIPHERTEXT_LENGTH: usize = 52;

/// The branch seed the filler transactions' ids are fabricated under, apart from any block's.
const FILLER_TXID_SEED: u32 = 0xF111;

fn block_time(height: u32) -> u32 {
    BLOCK_TIME_BASE + height
}

fn chain_metadata(
    sapling_tree: &SaplingTree,
    orchard_tree: &OrchardTree,
    ironwood_tree: &OrchardTree,
) -> ChainMetadata {
    ChainMetadata {
        sapling_commitment_tree_size: sapling_tree.size() as u32,
        orchard_commitment_tree_size: orchard_tree.size() as u32,
        ironwood_commitment_tree_size: ironwood_tree.size() as u32,
    }
}

fn decode_tree<Node: HashSer, const DEPTH: u8>(tree_hex: &str) -> CommitmentTree<Node, DEPTH> {
    read_commitment_tree(
        hex::decode(tree_hex)
            .expect("the chain stores every tree state as the hex it encoded itself")
            .as_slice(),
    )
    .expect("the chain stores every tree state as the bytes it serialized itself")
}

/// Where a lost-response submission lands, mirroring the validator's
/// two pre-mining phases: zebra queues a submission for download and
/// verification before accepting it into the mempool, and rejects a
/// duplicate differently in each phase.
#[derive(Clone, Copy, Debug)]
pub enum LostSendDestination {
    /// Verification already finished: the duplicate rejection reads
    /// "transaction already exists in mempool".
    Mempool,
    /// Verification still pending: the duplicate rejection reads
    /// "transaction dropped because it is already queued for download".
    DownloadQueue,
}

/// Height- and branch-seeded fabricated hash. Seed 0 reproduces the
/// pre-reorg hashes byte for byte, so chains that never reorg are
/// unchanged by the branching machinery.
fn fabricated_branch_hash(height: u32, branch_seed: u32) -> Vec<u8> {
    let mut hash = vec![0x5a; 32];
    hash[..4].copy_from_slice(&height.to_le_bytes());
    if branch_seed != 0 {
        hash[4..8].copy_from_slice(&branch_seed.to_le_bytes());
    }
    hash
}

fn tree_state_hex(
    sapling_tree: &SaplingTree,
    orchard_tree: &OrchardTree,
    ironwood_tree: &OrchardTree,
) -> (String, String, String) {
    let mut sapling_bytes = vec![];
    write_commitment_tree(sapling_tree, &mut sapling_bytes)
        .expect("in-memory serialization is infallible");
    let mut orchard_bytes = vec![];
    write_commitment_tree(orchard_tree, &mut orchard_bytes)
        .expect("in-memory serialization is infallible");
    let mut ironwood_bytes = vec![];
    write_commitment_tree(ironwood_tree, &mut ironwood_bytes)
        .expect("in-memory serialization is infallible");
    (
        hex::encode(sapling_bytes),
        hex::encode(orchard_bytes),
        hex::encode(ironwood_bytes),
    )
}

fn tree_roots(
    sapling_tree: &SaplingTree,
    orchard_tree: &OrchardTree,
    ironwood_tree: &OrchardTree,
) -> Roots {
    Roots {
        sapling: sapling_crypto::Anchor::from(sapling_tree.root()),
        orchard: orchard::Anchor::from(orchard_tree.root()),
        ironwood: orchard::Anchor::from(ironwood_tree.root()),
    }
}

fn nullifiers_of(transaction: &Transaction) -> Vec<PoolNullifier> {
    let sapling = transaction
        .sapling_bundle()
        .into_iter()
        .flat_map(|bundle| bundle.shielded_spends())
        .map(|spend| PoolNullifier::Sapling(*spend.nullifier()));
    let orchard = transaction
        .orchard_bundle()
        .into_iter()
        .flat_map(|bundle| bundle.actions())
        .map(|action| PoolNullifier::Orchard(*action.nullifier()));
    let ironwood = transaction
        .ironwood_bundle()
        .into_iter()
        .flat_map(|bundle| bundle.actions())
        .map(|action| PoolNullifier::Ironwood(*action.nullifier()));
    sapling.chain(orchard).chain(ironwood).collect()
}

fn anchors_of(transaction: &Transaction) -> Vec<PoolAnchor> {
    let sapling = transaction
        .sapling_bundle()
        .into_iter()
        .flat_map(|bundle| bundle.shielded_spends())
        .map(|spend| PoolAnchor::Sapling(sapling_crypto::Anchor::from(*spend.anchor())));
    let orchard = transaction
        .orchard_bundle()
        .map(|bundle| PoolAnchor::Orchard(*bundle.anchor()));
    let ironwood = transaction
        .ironwood_bundle()
        .map(|bundle| PoolAnchor::Ironwood(*bundle.anchor()));
    sapling.chain(orchard).chain(ironwood).collect()
}

fn spent_outpoints_of(transaction: &Transaction) -> Vec<OutPoint> {
    transaction
        .transparent_bundle()
        .filter(|_| !coinbase::is_coinbase(transaction))
        .into_iter()
        .flat_map(|bundle| bundle.prevouts())
        .cloned()
        .collect()
}

/// `revision_3` = NU8 active at the mining height (ZIP 317 Revision 3 input weights)
fn logical_actions(transaction: &Transaction, revision_3: bool) -> usize {
    // ZIP 317: transparent actions from sizes (legacy input & output at their standard sizes,
    // post-quantum input & output at their serialized sizes)
    let (transparent_inputs, transparent_outputs) =
        transaction.transparent_bundle().map_or((0, 0), |bundle| {
            let legacy_input_bytes =
                bundle.vin().len() * standard_p2pkh_input_size(transaction.version());
            let mut pq_input_bytes = 0;
            for input in bundle.pq_inputs() {
                let InputSize::Pq(bytes) = InputSize::from(input) else {
                    unreachable!("a post-quantum input converts to `InputSize::Pq`");
                };
                pq_input_bytes += bytes;
            }
            let input_actions = if revision_3 {
                (legacy_input_bytes * PQ_INPUT_BYTES_PER_LEGACY_INPUT_BYTE + pq_input_bytes)
                    .div_ceil(
                        REVISION_3_INPUT_BYTES_PER_ACTION * PQ_INPUT_BYTES_PER_LEGACY_INPUT_BYTE,
                    )
            } else {
                (legacy_input_bytes + pq_input_bytes).div_ceil(P2PKH_STANDARD_INPUT_SIZE)
            };
            let mut output_bytes = bundle.vout().len() * P2PKH_STANDARD_OUTPUT_SIZE;
            for output in bundle.pq_outputs() {
                output_bytes += output.serialized_size();
            }

            (
                input_actions,
                output_bytes.div_ceil(P2PKH_STANDARD_OUTPUT_SIZE),
            )
        });
    let (sapling_spends, sapling_outputs) = transaction.sapling_bundle().map_or((0, 0), |bundle| {
        (
            bundle.shielded_spends().len(),
            bundle.shielded_outputs().len(),
        )
    });
    let orchard_actions = transaction
        .orchard_bundle()
        .map_or(0, |bundle| bundle.actions().len());
    let ironwood_actions = transaction
        .ironwood_bundle()
        .map_or(0, |bundle| bundle.actions().len());
    transparent_inputs.max(transparent_outputs)
        + sapling_spends.max(sapling_outputs)
        + orchard_actions
        + ironwood_actions
}

fn shielded_value_balance(transaction: &Transaction) -> ZatBalance {
    let orchard = transaction
        .orchard_bundle()
        .map_or(ZatBalance::zero(), |bundle| *bundle.value_balance());
    let ironwood = transaction
        .ironwood_bundle()
        .map_or(ZatBalance::zero(), |bundle| *bundle.value_balance());
    (transaction.sapling_value_balance() + orchard + ironwood)
        .expect("bundle value balances stay within the money range")
}

fn transparent_output_total(transaction: &Transaction) -> Zatoshis {
    transaction
        .transparent_bundle()
        .into_iter()
        .flat_map(|bundle| bundle.output_values())
        .try_fold(Zatoshis::ZERO, |total, value| total + value)
        .expect("chain values stay within the money range")
}

fn coinbase_script_sig(height: BlockHeight) -> Script {
    let height = u32::from(height);
    let push = if (1..=SMALL_INTEGER_MAX).contains(&height) {
        vec![OP_SMALL_INTEGER_BASE + height as u8]
    } else {
        let mut little_endian = height.to_le_bytes().to_vec();
        while little_endian.len() > 1 && little_endian.last() == Some(&0) {
            little_endian.pop();
        }
        if little_endian
            .last()
            .is_some_and(|byte| byte & SIGN_BIT != 0)
        {
            little_endian.push(0);
        }
        let mut push = vec![little_endian.len() as u8];
        push.extend(little_endian);
        push
    };
    let mut encoded = vec![push.len() as u8];
    encoded.extend(push);
    read_script(encoded.as_slice()).expect("a height push is a valid script")
}

/// Serializes an unsigned transparent-only transaction for the branch at `height`.
pub fn transparent_only_transaction(
    chain_type: &ChainType,
    height: BlockHeight,
    inputs: Vec<TxIn<TransparentAuthorized>>,
    outputs: Vec<TxOut>,
) -> Vec<u8> {
    transparent_only_transaction_expiring(chain_type, height, NO_EXPIRY, inputs, outputs)
}

/// Serializes an unsigned transparent-only transaction for the branch at `height` with `expiry`, which a
/// coinbase sets to its block height, the rule that keeps consecutive coinbases' txids distinct.
pub fn transparent_only_transaction_expiring(
    chain_type: &ChainType,
    height: BlockHeight,
    expiry: BlockHeight,
    inputs: Vec<TxIn<TransparentAuthorized>>,
    outputs: Vec<TxOut>,
) -> Vec<u8> {
    let bundle = TransparentBundle::from_legacy_parts(inputs, outputs, TransparentAuthorized);
    transaction_bytes_for_branch(
        BranchId::for_height(chain_type, height),
        expiry,
        bundle,
        None,
        None,
        None,
    )
}

type SaplingBundle = sapling_crypto::Bundle<sapling_crypto::bundle::Authorized, ZatBalance>;
type OrchardBundle = orchard::Bundle<orchard::bundle::Authorized, ZatBalance>;

/// - Panics when `ironwood` is given for a branch whose transaction version predates V6.
fn transaction_bytes_for_branch(
    branch_id: BranchId,
    expiry: BlockHeight,
    transparent: TransparentBundle<TransparentAuthorized>,
    sapling: Option<SaplingBundle>,
    orchard: Option<OrchardBundle>,
    ironwood: Option<OrchardBundle>,
) -> Vec<u8> {
    let data = match TxVersion::suggested_for_branch(branch_id) {
        TxVersion::V6 => TransactionData::<Authorized>::from_parts_v6(
            branch_id,
            0,
            expiry,
            Some(transparent),
            sapling,
            orchard,
            ironwood,
        ),
        version => {
            assert!(
                ironwood.is_none(),
                "an Ironwood bundle needs a V6 transaction, not {version:?}"
            );
            TransactionData::<Authorized>::from_parts(
                version,
                branch_id,
                0,
                expiry,
                Some(transparent),
                None,
                sapling,
                orchard,
            )
            .expect("the suggested version of a released branch precedes V7")
        }
    };
    let mut bytes = vec![];
    data.freeze()
        .expect("a transaction with authorized bundles freezes")
        .write(&mut bytes)
        .expect("in-memory serialization is infallible");
    bytes
}

impl Default for MockChain {
    fn default() -> Self {
        Self::new()
    }
}

impl MockChain {
    /// An empty regtest chain at height 0 in the in-process era
    /// ([`crate::testutils::mock_activation_heights`]: everything through
    /// NU7 at height 1), matching [`SyntheticWalletBuilder`]'s default and
    /// [`MockNet::client`]'s config.
    pub fn new() -> Self {
        Self::with_activation_heights(crate::testutils::mock_activation_heights())
    }

    /// Creates an empty regtest chain with the given activation schedule.
    pub fn with_activation_heights(activation_heights: LocalNetwork) -> Self {
        let sapling_tree = SaplingTree::empty();
        let orchard_tree = OrchardTree::empty();
        let ironwood_tree = OrchardTree::empty();
        let genesis_state = tree_state_hex(&sapling_tree, &orchard_tree, &ironwood_tree);
        let genesis_roots = tree_roots(&sapling_tree, &orchard_tree, &ironwood_tree);
        Self {
            activation_heights,
            blocks: Vec::new(),
            transactions: HashMap::new(),
            tree_states: vec![genesis_state],
            roots: vec![genesis_roots],
            sapling_tree,
            orchard_tree,
            ironwood_tree,
            mempool: Vec::new(),
            mempool_subscribers: Vec::new(),
            revealed_nullifiers: BTreeSet::new(),
            spent_outpoints: HashSet::new(),
            rules: Rules::STRICT,
            faults: Faults::default(),
            download_queue: Vec::new(),
            lose_next_send_response: None,
            queued_rejections_before_promotion: 0,
            reject_all_sends: false,
            answer_sends_with_error_code: None,
            rejected_sends: 0,
            taddr_request_log: Vec::new(),
            transaction_request_log: Vec::new(),
            serve_counters: ServeCounters::default(),
            lightwallet_protocol_version: "v0.5.0".to_string(),
            standard_fee: StandardFeeSummary::default(),
            branch_seed: 0,
        }
    }

    /// Returns the chain type.
    pub fn chain_type(&self) -> ChainType {
        ChainType::Regtest(self.activation_heights)
    }

    /// Returns the activation schedule.
    pub fn activation_heights(&self) -> LocalNetwork {
        self.activation_heights
    }

    /// The `GetTaddressTxids` requests served so far, for diagnosing
    /// transparent-detection failures in tests.
    pub fn taddr_request_log(&self) -> &[String] {
        &self.taddr_request_log
    }

    pub fn transaction_request_log(&self) -> &[TxId] {
        &self.transaction_request_log
    }

    pub fn serve_counts(&self) -> ServeCounts {
        ServeCounts {
            transaction_requests: self.transaction_request_log.len(),
            transparent_blocks: self
                .serve_counters
                .transparent_blocks
                .load(atomic::Ordering::Relaxed),
            reply_bytes: self
                .serve_counters
                .reply_bytes
                .load(atomic::Ordering::Relaxed),
        }
    }

    /// The height of the chain tip (0 on an empty chain).
    /// The nullifiers of every transaction mined into a block.
    pub fn revealed_nullifiers(&self) -> BTreeSet<PoolNullifier> {
        self.revealed_nullifiers.clone()
    }

    pub fn tip(&self) -> u32 {
        self.blocks.len() as u32
    }

    /// The height of the next block.
    pub fn next_height(&self) -> BlockHeight {
        BlockHeight::from_u32(self.tip() + 1)
    }

    /// - Runs the Sapling and Halo2 provers for the built bundles.
    pub async fn funding_transaction(&self, receivers: Vec<(&str, u64, Option<&str>)>) -> Vec<u8> {
        faucet_funding_transaction_on(self.activation_heights(), self.next_height(), receivers)
            .await
    }

    /// Returns the number of transactions in the mempool.
    pub fn mempool_len(&self) -> usize {
        self.mempool.len()
    }

    /// Returns the number of mempool streams a client still holds open.
    pub fn open_mempool_streams(&self) -> usize {
        self.mempool_subscribers
            .iter()
            .filter(|subscriber| !subscriber.is_closed())
            .count()
    }

    /// Validates `bytes` under the chain's rules and enters the mempool on success.
    pub fn submit_transaction(&mut self, bytes: Vec<u8>) -> Result<TxId, Rejection> {
        let transaction = self.validate(&bytes)?;
        let txid = transaction.txid();
        self.enter_mempool(bytes);
        Ok(txid)
    }

    /// Adds `bytes` to the mempool without validation.
    pub fn enter_mempool(&mut self, bytes: Vec<u8>) {
        let raw = RawTransaction {
            data: bytes.clone(),
            height: MEMPOOL_RAW_TRANSACTION_HEIGHT,
        };
        self.mempool_subscribers
            .retain(|subscriber| subscriber.send(Ok(raw.clone())).is_ok());
        self.mempool.push(bytes);
    }

    /// Checks `bytes` against the chain's rules for the next block.
    pub fn validate(&self, bytes: &[u8]) -> Result<Transaction, Rejection> {
        let next_height = self.next_height();
        let expected_branch = BranchId::for_height(&self.chain_type(), next_height);
        let transaction = Transaction::read(bytes, expected_branch)
            .map_err(|error| Rejection::Unparseable(error.to_string()))?;

        if self.rules.branch_id
            && matches!(
                transaction.version(),
                TxVersion::V5 | TxVersion::V6 | TxVersion::V7
            )
            && transaction.consensus_branch_id() != expected_branch
        {
            return Err(Rejection::BranchId {
                expected: expected_branch,
                found: transaction.consensus_branch_id(),
            });
        }

        let expiry = transaction.expiry_height();
        if self.rules.expiry && expiry != NO_EXPIRY && expiry < next_height {
            return Err(Rejection::Expired {
                expiry,
                next_height,
            });
        }

        if self.rules.anchors {
            for anchor in anchors_of(&transaction) {
                if !self.roots.iter().any(|roots| roots.contains(anchor)) {
                    return Err(Rejection::UnknownAnchor(anchor));
                }
            }
        }

        let mempool = self.mempool_state(next_height);
        if self.rules.nullifiers {
            for nullifier in nullifiers_of(&transaction) {
                if self.revealed_nullifiers.contains(&nullifier)
                    || mempool.nullifiers.contains(&nullifier)
                {
                    return Err(Rejection::DuplicateNullifier(nullifier));
                }
            }
        }

        let transparent_input_total =
            self.check_transparent_inputs(&transaction, next_height, &mempool)?;

        if let (true, Some(input_total)) = (self.rules.fees, transparent_input_total) {
            let revision_3 = self
                .activation_heights
                .is_nu_active(NetworkUpgrade::Nu8, next_height);
            check_fee(&transaction, input_total, bytes.len(), revision_3)?;
        }

        if self.rules.standard_scripts {
            check_standard_scripts(&transaction)?;
        }

        if self.rules.post_quantum_spends {
            self.verify_post_quantum_spends(&transaction, next_height, &mempool)?;
        }

        let verifies_sapling = self.rules.sapling_bundles && transaction.sapling_bundle().is_some();
        let verifies_orchard = self.rules.orchard_bundles
            && (transaction.orchard_bundle().is_some() || transaction.ironwood_bundle().is_some());
        if verifies_sapling || verifies_orchard {
            let sighashes = if transaction.version() == TxVersion::V7 {
                let spent = self.v7_spent_outputs(&transaction, next_height, &mempool)?;
                let data = V7SighashData::from_transaction(&transaction, &(), &spent)
                    .map_err(|error| Rejection::Unparseable(error.to_string()))?;
                ShieldedSighashes::PerSignature(Box::new(data))
            } else {
                let inputs = self.spent_outputs(&transaction, next_height, &mempool)?;
                let sighash = shielded_sighash(self.parse_transaction(bytes, next_height), inputs);
                ShieldedSighashes::Whole(sighash)
            };
            if verifies_sapling {
                verify_sapling_bundle(&transaction, &sighashes)?;
            }
            if verifies_orchard {
                if let Some(bundle) = transaction.orchard_bundle() {
                    verify_orchard_bundle(bundle, &sighashes, ShieldedPool::Orchard)?;
                }
                if let Some(bundle) = transaction.ironwood_bundle() {
                    verify_orchard_bundle(bundle, &sighashes, ShieldedPool::Ironwood)?;
                }
            }
        }

        Ok(transaction)
    }

    fn spent_outputs(
        &self,
        transaction: &Transaction,
        next_height: BlockHeight,
        mempool: &MempoolState,
    ) -> Result<Vec<(OutPoint, TxOut)>, Rejection> {
        let Some(bundle) = transaction.transparent_bundle() else {
            return Ok(Vec::new());
        };
        bundle
            .vin()
            .iter()
            .map(|txin| {
                let outpoint = txin.prevout();
                let output = self
                    .previous_output(outpoint, next_height, mempool)?
                    .ok_or_else(|| Rejection::UnknownInput(outpoint.clone()))?;
                let OnChainTransparentOutput::Legacy(txout) = output else {
                    return Err(Rejection::WrongInputFormat(outpoint.clone()));
                };
                Ok((outpoint.clone(), txout))
            })
            .collect()
    }

    fn post_quantum_spent_outputs(
        &self,
        transaction: &Transaction,
        next_height: BlockHeight,
        mempool: &MempoolState,
    ) -> Result<Vec<(OutPoint, pq::Output<Zatoshis>)>, Rejection> {
        let Some(bundle) = transaction.transparent_bundle() else {
            return Ok(Vec::new());
        };
        bundle
            .pq_inputs()
            .iter()
            .map(|input| {
                let outpoint = input.prevout();
                let output = self
                    .previous_output(outpoint, next_height, mempool)?
                    .ok_or_else(|| Rejection::UnknownInput(outpoint.clone()))?;
                let OnChainTransparentOutput::PostQuantum(output) = output else {
                    return Err(Rejection::WrongInputFormat(outpoint.clone()));
                };
                Ok((outpoint.clone(), output))
            })
            .collect()
    }

    /// Outputs the inputs spend, legacy and post-quantum apart (what every V7 signature hash commits to).
    fn v7_spent_outputs(
        &self,
        transaction: &Transaction,
        next_height: BlockHeight,
        mempool: &MempoolState,
    ) -> Result<TransparentSigningContext<Zatoshis>, Rejection> {
        Ok(TransparentSigningContext::new(
            self.spent_outputs(transaction, next_height, mempool)?,
            self.post_quantum_spent_outputs(transaction, next_height, mempool)?,
        ))
    }

    /// ZIP 273 spend check of each post-quantum input against the output it names.
    fn verify_post_quantum_spends(
        &self,
        transaction: &Transaction,
        next_height: BlockHeight,
        mempool: &MempoolState,
    ) -> Result<(), Rejection> {
        let Some(bundle) = transaction.transparent_bundle() else {
            return Ok(());
        };
        let Some(first_input) = bundle.pq_inputs().first() else {
            return Ok(());
        };

        let post_quantum_spent =
            self.post_quantum_spent_outputs(transaction, next_height, mempool)?;
        let spent = self.v7_spent_outputs(transaction, next_height, mempool)?;
        let sighashes = V7SighashData::from_transaction(transaction, &(), &spent)
            .map_err(|_| Rejection::InvalidPostQuantumSpend(first_input.prevout().clone()))?;

        for (index, input) in bundle.pq_inputs().iter().enumerate() {
            let (outpoint, output) = &post_quantum_spent[index];
            let digest = sighashes
                .signature_hash(&V7SignatureContext::Pq { index })
                .map_err(|_| Rejection::InvalidPostQuantumSpend(outpoint.clone()))?;
            let checker = BonsaiSignatureChecker::new(
                *digest.as_ref(),
                transaction.lock_time(),
                input.sequence(),
            );
            output
                .verify_spend(input.script_sig(), &checker)
                .map_err(|_| Rejection::InvalidPostQuantumSpend(outpoint.clone()))?;
        }

        Ok(())
    }

    fn mempool_state(&self, next_height: BlockHeight) -> MempoolState {
        let mut state = MempoolState::default();
        for bytes in self.mempool.iter().chain(self.download_queue.iter()) {
            let transaction = self.parse_transaction(bytes, next_height);
            state.nullifiers.extend(nullifiers_of(&transaction));
            state.spends.extend(spent_outpoints_of(&transaction));
            let txid = transaction.txid();
            let Some(bundle) = transaction.transparent_bundle() else {
                continue;
            };
            let output_count =
                u32::try_from(bundle.output_count()).expect("a transaction holds few outputs");
            for n in 0..output_count {
                let output = output_at(bundle, n).expect("an index below the output count");
                state
                    .outputs
                    .insert(OutPoint::new(*txid.as_ref(), n), output);
            }
        }
        state
    }

    fn check_transparent_inputs(
        &self,
        transaction: &Transaction,
        next_height: BlockHeight,
        mempool: &MempoolState,
    ) -> Result<Option<Zatoshis>, Rejection> {
        let Some(bundle) = transaction.transparent_bundle() else {
            return Ok(Some(Zatoshis::ZERO));
        };
        if coinbase::is_coinbase(transaction) {
            return Ok(Some(Zatoshis::ZERO));
        }
        let mut total = Zatoshis::ZERO;
        let mut all_known = true;
        for outpoint in bundle.prevouts() {
            let Some(previous_output) = self.previous_output(outpoint, next_height, mempool)?
            else {
                if self.rules.transparent_inputs {
                    return Err(Rejection::UnknownInput(outpoint.clone()));
                }
                all_known = false;
                continue;
            };
            if self.rules.transparent_inputs
                && (self.spent_outpoints.contains(outpoint) || mempool.spends.contains(outpoint))
            {
                return Err(Rejection::SpentInput(outpoint.clone()));
            }
            total = (total + previous_output.value())
                .expect("chain values stay within the money range");
        }
        Ok(all_known.then_some(total))
    }

    fn previous_output(
        &self,
        outpoint: &OutPoint,
        next_height: BlockHeight,
        mempool: &MempoolState,
    ) -> Result<Option<OnChainTransparentOutput>, Rejection> {
        let Some(mined) = self.transactions.get(&TxId::from_bytes(*outpoint.hash())) else {
            return Ok(mempool.outputs.get(outpoint).cloned());
        };
        let previous = self.parse_transaction(&mined.bytes, mined.height);
        let Some(previous_bundle) = previous.transparent_bundle() else {
            return Ok(None);
        };
        if self.rules.coinbase_maturity
            && coinbase::is_coinbase(&previous)
            && next_height - mined.height < COINBASE_MATURITY_BLOCKS
        {
            return Err(Rejection::ImmatureCoinbase {
                mined_at: mined.height,
                next_height,
            });
        }
        Ok(output_at(previous_bundle, outpoint.n()))
    }

    /// The validator finishing verification: queued transactions enter
    /// the mempool.
    pub fn promote_download_queue(&mut self) {
        let verified = std::mem::take(&mut self.download_queue);
        for bytes in verified {
            self.enter_mempool(bytes);
        }
    }

    /// Mines every mempool transaction into the next block.
    pub fn mine_mempool(&mut self) {
        let pending = std::mem::take(&mut self.mempool);
        self.mine_block(pending);
    }

    /// - Mines every mempool transaction into one block under `coinbase`, a transaction the caller built for the
    ///   next height, as a miner collecting the block's fees would.
    pub fn mine_mempool_with_coinbase(&mut self, coinbase: Vec<u8>) {
        let pending = std::mem::take(&mut self.mempool);
        self.mine_block_with_coinbase(coinbase, pending);
    }

    /// Mines the given raw transactions (plus nothing else) into the
    /// next block.
    pub fn mine_block(&mut self, raw_transactions: Vec<Vec<u8>>) {
        self.mine(None, raw_transactions);
    }

    /// Mines the given raw transactions (plus a coinbase transaction).
    pub fn mine_block_rewarding(
        &mut self,
        miner: &str,
        reward: Zatoshis,
        raw_transactions: Vec<Vec<u8>>,
    ) -> Vec<u8> {
        let coinbase = self.coinbase_transaction(miner, reward);
        self.mine_block_with_coinbase(coinbase.clone(), raw_transactions);
        coinbase
    }

    /// - Mines one block under `coinbase`, a transaction the caller built for the next height, with `raw_transactions`.
    pub fn mine_block_with_coinbase(&mut self, coinbase: Vec<u8>, raw_transactions: Vec<Vec<u8>>) {
        self.mine(Some(coinbase), raw_transactions);
    }

    fn coinbase_transaction(&self, miner: &str, reward: Zatoshis) -> Vec<u8> {
        let height = self.next_height();
        let script_pubkey = taddr_script(miner, &self.chain_type())
            .expect("the miner address is a transparent address of this chain");
        let input = TxIn::from_parts(OutPoint::NULL, coinbase_script_sig(height), u32::MAX);
        let output = TxOut::new(reward, script_pubkey);
        transparent_only_transaction_expiring(
            &self.chain_type(),
            height,
            height,
            vec![input],
            vec![output],
        )
    }

    fn mine(&mut self, coinbase: Option<Vec<u8>>, raw_transactions: Vec<Vec<u8>>) {
        let height = self.next_height();
        let mut vtx = Vec::new();
        let coinbase_slot = coinbase.into_iter().map(|bytes| (0u64, bytes));
        let ordinary = raw_transactions
            .into_iter()
            .enumerate()
            .map(|(i, bytes)| (i as u64 + 1, bytes));
        for (index, bytes) in coinbase_slot.chain(ordinary) {
            let transaction = self.parse_transaction(&bytes, height);
            for output in transaction
                .sapling_bundle()
                .iter()
                .flat_map(|bundle| bundle.shielded_outputs())
            {
                self.sapling_tree
                    .append(sapling_crypto::Node::from_cmu(output.cmu()))
                    .expect("the fabricated chain stays far below tree capacity");
            }
            for action in transaction
                .orchard_bundle()
                .iter()
                .flat_map(|bundle| bundle.actions())
            {
                self.orchard_tree
                    .append(MerkleHashOrchard::from_cmx(action.cmx()))
                    .expect("the fabricated chain stays far below tree capacity");
            }
            for action in transaction
                .ironwood_bundle()
                .iter()
                .flat_map(|bundle| bundle.actions())
            {
                self.ironwood_tree
                    .append(MerkleHashOrchard::from_cmx(action.cmx()))
                    .expect("the fabricated chain stays far below tree capacity");
            }
            self.revealed_nullifiers.extend(nullifiers_of(&transaction));
            self.spent_outpoints
                .extend(spent_outpoints_of(&transaction));
            vtx.push(compact_transaction(index, &transaction));
            self.transactions
                .insert(transaction.txid(), Mined { height, bytes });
        }
        self.push_block(height, vtx);
    }

    /// - Appends the block of `vtx` at `height` to the chain, with the tree states and roots as of it.
    /// - Drops the mempool subscribers and the expired mempool transactions.
    fn push_block(&mut self, height: BlockHeight, vtx: Vec<CompactTx>) {
        // Chain from the stored predecessor hash rather than recomputing
        // it: after a reorg the predecessor may belong to a different
        // branch seed than this block.
        let prev_hash = self.block_hash_at(self.tip());
        self.blocks.push(CompactBlock {
            height: u64::from(u32::from(height)),
            hash: fabricated_branch_hash(u32::from(height), self.branch_seed),
            prev_hash,
            time: block_time(u32::from(height)),
            header: vec![],
            vtx,
            chain_metadata: Some(chain_metadata(
                &self.sapling_tree,
                &self.orchard_tree,
                &self.ironwood_tree,
            )),
        });
        self.tree_states.push(tree_state_hex(
            &self.sapling_tree,
            &self.orchard_tree,
            &self.ironwood_tree,
        ));
        self.roots.push(tree_roots(
            &self.sapling_tree,
            &self.orchard_tree,
            &self.ironwood_tree,
        ));
        self.mempool_subscribers.clear();
        self.evict_expired_from_mempool();
    }

    fn evict_expired_from_mempool(&mut self) {
        let next_height = self.next_height();
        let chain_type = self.chain_type();
        self.mempool.retain(|bytes| {
            let expiry = Transaction::read(
                bytes.as_slice(),
                BranchId::for_height(&chain_type, next_height),
            )
            .expect("mempool transactions parse")
            .expiry_height();
            expiry == NO_EXPIRY || expiry >= next_height
        });
    }

    /// Mines `count` empty blocks, advancing the tip without new outputs.
    pub fn mine_empty_blocks(&mut self, count: u32) {
        for _ in 0..count {
            self.mine_block(vec![]);
        }
    }

    /// Mines one block of `actions` orchard actions no wallet decrypts, so a scan task over the chain splits
    /// into loads by output count. Each action carries the empty leaf as its commitment and its nullifier, both
    /// valid field elements, the ephemeral key of an earlier real action so trial decryption runs, and a random
    /// ciphertext so it fails.
    /// - Appends the commitments to the orchard tree.
    /// - Appends one block to the chain.
    pub fn mine_filler_orchard_block(&mut self, actions: usize) {
        let ephemeral_key = self
            .blocks
            .iter()
            .flat_map(|block| block.vtx.iter())
            .flat_map(|tx| tx.actions.iter().chain(tx.ironwood_actions.iter()))
            .map(|action| action.ephemeral_key.clone())
            .next()
            .expect("a real orchard or ironwood action precedes the filler blocks");
        let leaf = MerkleHashOrchard::empty_leaf().to_bytes().to_vec();
        let filler = (0..actions)
            .map(|_| CompactOrchardAction {
                nullifier: leaf.clone(),
                cmx: leaf.clone(),
                ephemeral_key: ephemeral_key.clone(),
                ciphertext: rand::random_iter()
                    .take(COMPACT_CIPHERTEXT_LENGTH)
                    .collect(),
            })
            .collect();
        for _ in 0..actions {
            self.orchard_tree
                .append(MerkleHashOrchard::empty_leaf())
                .expect("the fabricated chain stays far below tree capacity");
        }
        let height = self.next_height();
        self.push_block(
            height,
            vec![CompactTx {
                index: 0,
                txid: fabricated_branch_hash(u32::from(height), FILLER_TXID_SEED),
                actions: filler,
                ..Default::default()
            }],
        );
    }

    /// Rewinds the chain to `height`, discarding every block above it,
    /// the reorg primitive. Blocks mined afterwards carry a new branch
    /// seed in their hashes, so a syncing wallet sees a hash mismatch
    /// above `height` and truncates, exactly as against a real reorg.
    /// Returns the raw bytes of the discarded transactions in mined
    /// order. The caller models miner behavior by resubmitting them to
    /// the mempool, re-mining them at new heights, or dropping them to
    /// let the wallet expire them.
    pub fn reorg_to(&mut self, height: u32) -> Vec<Vec<u8>> {
        assert!(
            height <= self.tip(),
            "reorg_to({height}) above the tip {}",
            self.tip()
        );
        self.blocks.truncate(height as usize);
        self.tree_states.truncate(height as usize + 1);
        self.roots.truncate(height as usize + 1);
        let (sapling_tree, orchard_tree, ironwood_tree) = self.trees_at(height);
        self.sapling_tree = sapling_tree;
        self.orchard_tree = orchard_tree;
        self.ironwood_tree = ironwood_tree;
        let cutoff = BlockHeight::from_u32(height);
        let mut evicted: Vec<(BlockHeight, Vec<u8>)> = Vec::new();
        self.transactions.retain(|_, mined| {
            if mined.height > cutoff {
                evicted.push((mined.height, mined.bytes.clone()));
                false
            } else {
                true
            }
        });
        evicted.sort_by_key(|(mined_height, _)| *mined_height);
        self.rebuild_spend_sets();
        self.branch_seed += 1;
        evicted.into_iter().map(|(_, bytes)| bytes).collect()
    }

    fn rebuild_spend_sets(&mut self) {
        self.revealed_nullifiers.clear();
        self.spent_outpoints.clear();
        for compact in self.blocks.iter().flat_map(|block| block.vtx.iter()) {
            let sapling = compact
                .spends
                .iter()
                .map(|spend| PoolNullifier::Sapling(sapling_crypto::Nullifier(bytes32(&spend.nf))));
            let orchard = compact
                .actions
                .iter()
                .map(|action| PoolNullifier::Orchard(orchard_nullifier(&action.nullifier)));
            let ironwood = compact
                .ironwood_actions
                .iter()
                .map(|action| PoolNullifier::Ironwood(orchard_nullifier(&action.nullifier)));
            self.revealed_nullifiers
                .extend(sapling.chain(orchard).chain(ironwood));
            let spent = compact
                .vin
                .iter()
                .map(|txin| OutPoint::new(bytes32(&txin.prevout_txid), txin.prevout_index))
                .filter(|outpoint| *outpoint != OutPoint::NULL);
            self.spent_outpoints.extend(spent);
        }
    }

    fn parse_transaction(&self, bytes: &[u8], height: BlockHeight) -> Transaction {
        Transaction::read(bytes, BranchId::for_height(&self.chain_type(), height))
            .expect("fabricated and wallet-built transactions parse")
    }

    /// Returns the unspent transparent outputs paying `address` mined at or above `start_height`.
    pub fn unspent_outputs(
        &self,
        address: &str,
        start_height: BlockHeight,
    ) -> Result<Vec<GetAddressUtxosReply>, String> {
        let target_script = taddr_script(address, &self.chain_type())?;
        let mut unspent = Vec::new();
        for (txid, mined) in &self.transactions {
            if mined.height < start_height {
                continue;
            }
            let transaction = self.parse_transaction(&mined.bytes, mined.height);
            let Some(bundle) = transaction.transparent_bundle() else {
                continue;
            };
            for (index, txout) in bundle.vout().iter().enumerate() {
                let outpoint = OutPoint::new(*txid.as_ref(), index as u32);
                if *txout.script_pubkey() != target_script
                    || self.spent_outpoints.contains(&outpoint)
                {
                    continue;
                }
                unspent.push(GetAddressUtxosReply {
                    address: address.to_string(),
                    txid: txid.as_ref().to_vec(),
                    index: index as i32,
                    script: target_script.0.0.clone(),
                    value_zat: i64::from(ZatBalance::from(txout.value())),
                    height: u64::from(u32::from(mined.height)),
                    pq: None,
                });
            }
        }
        unspent.sort_by(|a, b| (a.height, &a.txid, a.index).cmp(&(b.height, &b.txid, b.index)));
        Ok(unspent)
    }

    fn tree_state_at(&self, height: u32) -> Option<TreeState> {
        let (sapling_tree, orchard_tree, ironwood_tree) =
            self.tree_states.get(height as usize)?.clone();
        Some(TreeState {
            network: "regtest".to_string(),
            height: u64::from(height),
            hash: hex::encode(self.block_hash_at(height)),
            time: block_time(height),
            sapling_tree,
            orchard_tree,
            ironwood_tree,
        })
    }

    fn trees_at(&self, height: u32) -> (SaplingTree, OrchardTree, OrchardTree) {
        let (sapling_hex, orchard_hex, ironwood_hex) = &self.tree_states[height as usize];
        (
            decode_tree(sapling_hex),
            decode_tree(orchard_hex),
            decode_tree(ironwood_hex),
        )
    }

    // The stored block's own hash, so tree states and predecessors follow
    // the current branch after a reorg. The genesis block is fabricated on
    // demand and never stored.
    fn block_hash_at(&self, height: u32) -> Vec<u8> {
        if height == u32::from(GENESIS_HEIGHT) {
            fabricated_block_hash(height)
        } else {
            self.blocks[height as usize - 1].hash.clone()
        }
    }

    fn tip_hash(&self) -> Vec<u8> {
        self.block_hash_at(self.tip())
    }

    pub fn genesis_compact_block(&self) -> CompactBlock {
        let genesis = u32::from(GENESIS_HEIGHT);
        let (sapling_tree, orchard_tree, ironwood_tree) = self.trees_at(genesis);
        CompactBlock {
            height: u64::from(genesis),
            hash: self.block_hash_at(genesis),
            prev_hash: NO_PREDECESSOR_HASH.to_vec(),
            time: block_time(genesis),
            header: vec![],
            vtx: vec![],
            chain_metadata: Some(chain_metadata(&sapling_tree, &orchard_tree, &ironwood_tree)),
        }
    }
}

fn check_fee(
    transaction: &Transaction,
    transparent_input_total: Zatoshis,
    size_bytes: usize,
    revision_3: bool,
) -> Result<(), Rejection> {
    let fee = (ZatBalance::from(transparent_input_total)
        - ZatBalance::from(transparent_output_total(transaction))
        + shielded_value_balance(transaction))
    .expect("chain values stay within the money range");
    let fee = Zatoshis::try_from(fee).map_err(|_| {
        Rejection::NegativeFee(Zatoshis::const_from_u64(i64::from(fee).unsigned_abs()))
    })?;
    check_zip317_mempool_policy(logical_actions(transaction, revision_3), fee, size_bytes)
}

#[derive(Debug)]
struct SighashInputs {
    inputs: Vec<(OutPoint, TxOut)>,
}

impl TransparentAuthorization for SighashInputs {
    type ScriptSig = ();
}

impl TransparentAuthorizingContext<Zatoshis> for SighashInputs {
    fn spent_outputs<'a>(&'a self) -> impl ExactSizeIterator<Item = (&'a OutPoint, &'a TxOut)>
    where
        Zatoshis: 'a,
    {
        self.inputs
            .iter()
            .map(|(outpoint, output)| (outpoint, output))
    }
}

#[derive(Debug)]
struct SighashAuthorization;

impl zcash_primitives::transaction::Authorization for SighashAuthorization {
    type TransparentAuth = SighashInputs;
    type SaplingAuth = sapling_crypto::bundle::Authorized;
    type OrchardAuth = orchard::bundle::Authorized;
}

struct ToSighashInputs(Vec<(OutPoint, TxOut)>);

impl TransparentMapAuth<TransparentAuthorized, SighashInputs> for ToSighashInputs {
    fn map_script_sig(&self, _: Script) {}

    fn map_authorization(&self, _: TransparentAuthorized) -> SighashInputs {
        SighashInputs {
            inputs: self.0.clone(),
        }
    }
}

/// - Panics on V7 transaction (mock chain mines none)
fn shielded_sighash(transaction: Transaction, inputs: Vec<(OutPoint, TxOut)>) -> [u8; 32] {
    let data: TransactionData<SighashAuthorization> =
        transaction
            .into_data()
            .map_authorization(ToSighashInputs(inputs), (), ());
    *PrecomputedSighashData::new(data, &())
        .expect("the mock chain mines pre-V7 transactions and holds every output they spend")
        .signature_hash(&SignableInput::Shielded)
        .expect("the mock chain mines transactions from Overwinter on")
        .as_ref()
}

/// - Parses the embedded Sapling parameters on the first call and caches the verifying keys for the process.
fn sapling_verifying_keys() -> &'static (SpendVerifyingKey, OutputVerifyingKey) {
    static KEYS: OnceLock<(SpendVerifyingKey, OutputVerifyingKey)> = OnceLock::new();
    KEYS.get_or_init(|| {
        let params = crate::wallet::sapling_params::load()
            .expect("the mock indexer runs where the Sapling parameters load");
        zcash_proofs::prover::LocalTxProver::from_bytes(&params.spend, &params.output)
            .verifying_keys()
    })
}

/// - Builds the verifying key of `version` on its first call and caches it for the process.
fn orchard_verifying_key(version: OrchardCircuitVersion) -> &'static OrchardVerifyingKey {
    static INSECURE_PRE_NU6_2: OnceLock<OrchardVerifyingKey> = OnceLock::new();
    static FIXED_POST_NU6_2: OnceLock<OrchardVerifyingKey> = OnceLock::new();
    static POST_NU6_3: OnceLock<OrchardVerifyingKey> = OnceLock::new();
    let key = match version {
        OrchardCircuitVersion::InsecurePreNu6_2 => &INSECURE_PRE_NU6_2,
        OrchardCircuitVersion::FixedPostNu6_2 => &FIXED_POST_NU6_2,
        OrchardCircuitVersion::PostNu6_3 => &POST_NU6_3,
    };
    key.get_or_init(|| OrchardVerifyingKey::build(version))
}

/// Signature messages of one shielded bundle: one per spend or action, and that of the binding signature.
struct BundleSighashes {
    items: Vec<[u8; 32]>,
    binding: [u8; 32],
}

/// - `Whole` = one digest signs everything (transaction before V7)
/// - `PerSignature` = ZIP 248 digest of each spend, action and binding signature (V7)
enum ShieldedSighashes {
    Whole([u8; 32]),
    PerSignature(Box<V7SighashData>),
}

impl ShieldedSighashes {
    /// `None` = `PerSignature` holds no digest for a signature of the bundle
    fn of_bundle(
        &self,
        item_count: usize,
        item: fn(usize) -> V7SignatureContext,
        binding: V7SignatureContext,
    ) -> Option<BundleSighashes> {
        match self {
            Self::Whole(sighash) => Some(BundleSighashes {
                items: vec![*sighash; item_count],
                binding: *sighash,
            }),
            Self::PerSignature(data) => {
                let mut items = Vec::with_capacity(item_count);
                for index in 0..item_count {
                    items.push(*data.signature_hash(&item(index)).ok()?.as_ref());
                }
                let binding = *data.signature_hash(&binding).ok()?.as_ref();

                Some(BundleSighashes { items, binding })
            }
        }
    }
}

fn verify_sapling_bundle(
    transaction: &Transaction,
    sighashes: &ShieldedSighashes,
) -> Result<(), Rejection> {
    let Some(bundle) = transaction.sapling_bundle() else {
        return Ok(());
    };
    let sighashes = sighashes
        .of_bundle(
            bundle.shielded_spends().len(),
            |index| V7SignatureContext::SaplingSpend { index },
            V7SignatureContext::SaplingBinding,
        )
        .ok_or(Rejection::InvalidSaplingBundle)?;
    let mut validator = sapling_crypto::BatchValidator::new();
    if !validator.check_bundle_with_sighashes(bundle.clone(), &sighashes.items, sighashes.binding) {
        return Err(Rejection::InvalidSaplingBundle);
    }
    let (spend_key, output_key) = sapling_verifying_keys();
    if validator.validate(spend_key, output_key, crate::utils::system_rng()) {
        Ok(())
    } else {
        Err(Rejection::InvalidSaplingBundle)
    }
}

fn verify_orchard_bundle(
    bundle: &OrchardBundle,
    sighashes: &ShieldedSighashes,
    pool: ShieldedPool,
) -> Result<(), Rejection> {
    let item: fn(usize) -> V7SignatureContext = match pool {
        ShieldedPool::Ironwood => |index| V7SignatureContext::IronwoodAction { index },
        _ => |index| V7SignatureContext::OrchardAction { index },
    };
    let binding = match pool {
        ShieldedPool::Ironwood => V7SignatureContext::IronwoodBinding,
        _ => V7SignatureContext::OrchardBinding,
    };
    let sighashes = sighashes
        .of_bundle(bundle.actions().len(), item, binding)
        .ok_or(Rejection::InvalidOrchardBundle(pool))?;
    let key = orchard_verifying_key(bundle.bundle_version().circuit_version());
    let mut validator = orchard::bundle::BatchValidator::new(key);
    let valid = validator
        .add_bundle_with_sighashes(bundle, &sighashes.items, sighashes.binding)
        .is_ok()
        && validator.validate(crate::utils::system_rng());
    if valid {
        Ok(())
    } else {
        Err(Rejection::InvalidOrchardBundle(pool))
    }
}

const OP_DUP: u8 = 0x76;
const OP_EQUAL: u8 = 0x87;
const OP_EQUALVERIFY: u8 = 0x88;
const OP_HASH160: u8 = 0xa9;
const OP_CHECKSIG: u8 = 0xac;
const HASH160_PUSH: u8 = 20;
const P2PKH_SCRIPT_LEN: usize = 25;
const P2SH_SCRIPT_LEN: usize = 23;

fn is_p2pkh(script: &[u8]) -> bool {
    script.len() == P2PKH_SCRIPT_LEN
        && script[0] == OP_DUP
        && script[1] == OP_HASH160
        && script[2] == HASH160_PUSH
        && script[23] == OP_EQUALVERIFY
        && script[24] == OP_CHECKSIG
}

fn is_p2sh(script: &[u8]) -> bool {
    script.len() == P2SH_SCRIPT_LEN
        && script[0] == OP_HASH160
        && script[1] == HASH160_PUSH
        && script[22] == OP_EQUAL
}

fn check_standard_scripts(transaction: &Transaction) -> Result<(), Rejection> {
    let Some(bundle) = transaction.transparent_bundle() else {
        return Ok(());
    };
    let mut null_data_outputs = 0;
    for (index, output) in bundle.vout().iter().enumerate() {
        let script = output.script_pubkey().0.0.as_slice();
        if is_p2pkh(script) || is_p2sh(script) {
            continue;
        }
        match null_data_payload(script) {
            Some(payload) if payload.len() <= MAX_OP_RETURN_BYTES => null_data_outputs += 1,
            _ => return Err(Rejection::NonStandardScript { index }),
        }
    }
    if null_data_outputs > 1 {
        return Err(Rejection::MultipleNullDataOutputs {
            count: null_data_outputs,
        });
    }
    Ok(())
}

fn bytes32(raw: &[u8]) -> [u8; 32] {
    <[u8; 32]>::try_from(raw).expect("compact block hashes and nullifiers are 32 bytes")
}

fn orchard_nullifier(raw: &[u8]) -> orchard::note::Nullifier {
    Option::from(orchard::note::Nullifier::from_bytes(&bytes32(raw)))
        .expect("a mined orchard nullifier is a valid field element")
}

fn compact_transaction(index: u64, transaction: &Transaction) -> CompactTx {
    let spends = transaction
        .sapling_bundle()
        .iter()
        .flat_map(|bundle| bundle.shielded_spends())
        .map(|spend| CompactSaplingSpend {
            nf: spend.nullifier().as_ref().to_vec(),
        })
        .collect();
    let outputs = transaction
        .sapling_bundle()
        .iter()
        .flat_map(|bundle| bundle.shielded_outputs())
        .map(|output| CompactSaplingOutput {
            cmu: output.cmu().to_bytes().to_vec(),
            ephemeral_key: output.ephemeral_key().0.to_vec(),
            ciphertext: output.enc_ciphertext()[..COMPACT_CIPHERTEXT_LENGTH].to_vec(),
        })
        .collect();
    let actions = transaction
        .orchard_bundle()
        .iter()
        .flat_map(|bundle| bundle.actions())
        .map(|action| CompactOrchardAction {
            nullifier: action.nullifier().to_bytes().to_vec(),
            cmx: action.cmx().to_bytes().to_vec(),
            ephemeral_key: action.encrypted_note().epk_bytes.to_vec(),
            ciphertext: action.encrypted_note().enc_ciphertext.as_ref()
                [..COMPACT_CIPHERTEXT_LENGTH]
                .to_vec(),
        })
        .collect();
    let ironwood_actions = transaction
        .ironwood_bundle()
        .iter()
        .flat_map(|bundle| bundle.actions())
        .map(|action| CompactOrchardAction {
            nullifier: action.nullifier().to_bytes().to_vec(),
            cmx: action.cmx().to_bytes().to_vec(),
            ephemeral_key: action.encrypted_note().epk_bytes.to_vec(),
            ciphertext: action.encrypted_note().enc_ciphertext.as_ref()
                [..COMPACT_CIPHERTEXT_LENGTH]
                .to_vec(),
        })
        .collect();
    let vin = transaction
        .transparent_bundle()
        .iter()
        .flat_map(|bundle| bundle.vin())
        .map(|input| CompactTxIn {
            prevout_txid: input.prevout().hash().to_vec(),
            prevout_index: input.prevout().n(),
        })
        .collect();
    let pq_vin = transaction
        .transparent_bundle()
        .iter()
        .flat_map(|bundle| bundle.pq_inputs())
        .map(|input| CompactTxIn {
            prevout_txid: input.prevout().hash().to_vec(),
            prevout_index: input.prevout().n(),
        })
        .collect();
    let mut pq_vout = Vec::new();
    if let Some(bundle) = transaction.transparent_bundle() {
        for (position, output) in bundle.pq_outputs().iter().enumerate() {
            pq_vout.push(CompactPqTxOut {
                value: u64::from(output.value()),
                format: u32::from(pq::Format::V0.to_byte()),
                scheme: u32::from(output.scheme().to_byte()),
                commitment: output.commitment().as_bytes().to_vec(),
                index: bundle
                    .pq_output_index(position)
                    .expect("a transaction holds fewer than 2^32 outputs"),
            });
        }
    }
    let vout = transaction
        .transparent_bundle()
        .iter()
        .flat_map(|bundle| bundle.vout())
        .map(|txout| CompactTxOut {
            value: u64::from(txout.value()),
            script_pub_key: txout.script_pubkey().0.0.clone(),
        })
        .collect();
    CompactTx {
        index,
        txid: transaction.txid().as_ref().to_vec(),
        fee: 0,
        spends,
        outputs,
        actions,
        ironwood_actions,
        vin,
        vout,
        pq_vin,
        pq_vout,
    }
}

type ResponseStream<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send>>;

fn stream_with_fault<T: Send + 'static>(items: Vec<T>, fault: Option<Fault>) -> ResponseStream<T> {
    let (served, ending) = match fault {
        Some(Fault::TruncateStream { after }) => {
            (after, Some(Status::unavailable(STREAM_EOF_MESSAGE)))
        }
        Some(Fault::ResetStream { after, code }) => {
            (after, Some(Status::new(code, STREAM_RESET_MESSAGE)))
        }
        Some(Fault::EndStream { after }) => (after, None),
        _ => (items.len(), None),
    };
    let items: Vec<Result<T, Status>> = items
        .into_iter()
        .take(served)
        .map(Ok)
        .chain(ending.map(Err))
        .collect();
    Box::pin(tokio_stream::iter(items))
}

/// Serves a [`MockChain`] over the `CompactTxStreamer` protocol.
pub struct MockIndexerService {
    chain: Arc<RwLock<MockChain>>,
}

impl MockIndexerService {
    /// Creates a service that serves `chain`.
    pub fn new(chain: Arc<RwLock<MockChain>>) -> Self {
        Self { chain }
    }

    async fn fault_for(&self, rpc: Rpc) -> Result<Option<Fault>, Status> {
        let fault = self.chain.write().await.faults.take(rpc);
        match fault {
            Some(Fault::Fail(code, message)) => Err(Status::new(code, message)),
            Some(Fault::Delay(delay)) => {
                tokio::time::sleep(delay).await;
                Ok(None)
            }
            other => Ok(other),
        }
    }

    /// Serves the blocks of `range` for `GetBlockRange`, or reduced to the shielded nullifiers for
    /// `GetBlockRangeNullifiers` if `nullifiers_only` is true.
    async fn block_range(
        &self,
        range: BlockRange,
        nullifiers_only: bool,
    ) -> Result<Response<ResponseStream<CompactBlock>>, Status> {
        let fault = self.fault_for(Rpc::BlockRange).await?;
        let start = range.start.as_ref().map_or(0, |id| id.height) as usize;
        let end = range.end.as_ref().map_or(0, |id| id.height) as usize;
        if end < start {
            return Err(Status::invalid_argument("the mock serves ascending ranges"));
        }
        let chain = self.chain.read().await;
        if end > chain.blocks.len() {
            return Err(Status::not_found(format!("no block at height {end}")));
        }
        let pools = RequestedPools::from_range(&range)?;
        let mut blocks: Vec<_> = (start == 0)
            .then(|| chain.genesis_compact_block())
            .into_iter()
            .chain(chain.blocks[start.max(1) - 1..end].iter().cloned())
            .collect();
        for block in &mut blocks {
            pools.prune(block);
            if nullifiers_only {
                reduce_to_nullifiers(block);
            }
        }
        if pools.transparent {
            chain
                .serve_counters
                .transparent_blocks
                .fetch_add(blocks.len(), atomic::Ordering::Relaxed);
        }
        chain.serve_counters.stream(&blocks);
        Ok(Response::new(stream_with_fault(blocks, fault)))
    }

    async fn address_utxos(
        &self,
        arg: GetAddressUtxosArg,
    ) -> Result<Vec<GetAddressUtxosReply>, Status> {
        let chain = self.chain.read().await;
        let start_height = BlockHeight::from_u32(arg.start_height as u32);
        let mut address_utxos = Vec::new();
        for address in &arg.addresses {
            address_utxos.extend(
                chain
                    .unspent_outputs(address, start_height)
                    .map_err(Status::invalid_argument)?,
            );
        }
        address_utxos
            .sort_by(|a, b| (a.height, &a.txid, a.index).cmp(&(b.height, &b.txid, b.index)));
        if arg.max_entries > 0 {
            address_utxos.truncate(arg.max_entries as usize);
        }
        Ok(address_utxos)
    }
}

#[tonic::async_trait]
impl CompactTxStreamer for MockIndexerService {
    async fn get_latest_block(
        &self,
        _request: Request<ChainSpec>,
    ) -> Result<Response<BlockId>, Status> {
        self.fault_for(Rpc::LatestBlock).await?;
        let chain = self.chain.read().await;
        Ok(chain.serve_counters.reply(BlockId {
            height: u64::from(chain.tip()),
            hash: chain.tip_hash(),
        }))
    }

    async fn get_block(&self, request: Request<BlockId>) -> Result<Response<CompactBlock>, Status> {
        self.fault_for(Rpc::Block).await?;
        let height = request.into_inner().height;
        let chain = self.chain.read().await;
        if height == u64::from(u32::from(GENESIS_HEIGHT)) {
            return Ok(chain.serve_counters.reply(chain.genesis_compact_block()));
        }
        chain
            .blocks
            .get(height as usize - 1)
            .cloned()
            .map(|block| chain.serve_counters.reply(block))
            .ok_or_else(|| Status::not_found(format!("no block at height {height}")))
    }

    async fn get_block_nullifiers(
        &self,
        request: Request<BlockId>,
    ) -> Result<Response<CompactBlock>, Status> {
        let mut block = self.get_block(request).await?.into_inner();
        reduce_to_nullifiers(&mut block);

        Ok(Response::new(block))
    }

    type GetBlockRangeStream = ResponseStream<CompactBlock>;
    async fn get_block_range(
        &self,
        request: Request<BlockRange>,
    ) -> Result<Response<Self::GetBlockRangeStream>, Status> {
        self.block_range(request.into_inner(), false).await
    }

    type GetBlockRangeNullifiersStream = ResponseStream<CompactBlock>;
    async fn get_block_range_nullifiers(
        &self,
        request: Request<BlockRange>,
    ) -> Result<Response<Self::GetBlockRangeNullifiersStream>, Status> {
        self.block_range(request.into_inner(), true).await
    }

    async fn get_tree_state(
        &self,
        request: Request<BlockId>,
    ) -> Result<Response<TreeState>, Status> {
        self.fault_for(Rpc::TreeState).await?;
        let height = request.into_inner().height as u32;
        let chain = self.chain.read().await;
        chain
            .tree_state_at(height)
            .map(|tree_state| chain.serve_counters.reply(tree_state))
            .ok_or_else(|| Status::not_found(format!("no tree state at height {height}")))
    }

    async fn get_latest_tree_state(
        &self,
        _request: Request<Empty>,
    ) -> Result<Response<TreeState>, Status> {
        self.fault_for(Rpc::LatestTreeState).await?;
        let chain = self.chain.read().await;
        let tip = chain.tip();
        chain
            .tree_state_at(tip)
            .map(|tree_state| chain.serve_counters.reply(tree_state))
            .ok_or_else(|| Status::internal("tip tree state always exists"))
    }

    type GetSubtreeRootsStream = ResponseStream<SubtreeRoot>;
    async fn get_subtree_roots(
        &self,
        _request: Request<GetSubtreeRootsArg>,
    ) -> Result<Response<Self::GetSubtreeRootsStream>, Status> {
        let fault = self.fault_for(Rpc::SubtreeRoots).await?;
        // A short regtest chain has no completed shards; an empty stream
        // is exactly what zingod serves in the live suites.
        Ok(Response::new(stream_with_fault(Vec::new(), fault)))
    }

    async fn get_transaction(
        &self,
        request: Request<TxFilter>,
    ) -> Result<Response<RawTransaction>, Status> {
        let txid: [u8; 32] = request
            .into_inner()
            .hash
            .try_into()
            .map_err(|_| Status::invalid_argument("txid must be 32 bytes"))?;
        let txid = TxId::from_bytes(txid);
        self.chain.write().await.transaction_request_log.push(txid);
        self.fault_for(Rpc::Transaction).await?;
        let chain = self.chain.read().await;
        chain
            .transactions
            .get(&txid)
            .map(|mined| {
                chain.serve_counters.reply(RawTransaction {
                    data: mined.bytes.clone(),
                    height: u64::from(u32::from(mined.height)),
                })
            })
            .ok_or_else(|| Status::not_found("transaction not mined on the mock chain"))
    }

    async fn send_transaction(
        &self,
        request: Request<RawTransaction>,
    ) -> Result<Response<SendResponse>, Status> {
        self.fault_for(Rpc::SendTransaction).await?;
        let mut chain = self.chain.write().await;
        let bytes = request.into_inner().data;
        if chain.reject_all_sends {
            chain.rejected_sends += 1;
            return Err(Status::internal(
                "mock fault: this Destination suppresses every transaction",
            ));
        }
        if let Some(error_code) = chain.answer_sends_with_error_code {
            chain.rejected_sends += 1;
            return Ok(Response::new(SendResponse {
                error_code,
                error_message: "mock fault: this Destination rejects the transaction".to_string(),
            }));
        }
        // The validator rejects resubmitted bytes rather than
        // re-accepting them, with a phase-specific message.
        if chain.mempool.contains(&bytes) {
            return Ok(Response::new(refusal(
                VALIDATOR_MISC_CODE,
                "transaction already exists in mempool",
            )));
        }
        if chain.download_queue.contains(&bytes) {
            if chain.queued_rejections_before_promotion == 0 {
                // Verification finished between probes: the queue
                // promotes and this probe already sees the
                // mempool-phase rejection.
                chain.promote_download_queue();
                return Ok(Response::new(refusal(
                    VALIDATOR_MISC_CODE,
                    "transaction already exists in mempool",
                )));
            }
            chain.queued_rejections_before_promotion -= 1;
            return Ok(Response::new(refusal(
                VALIDATOR_MISC_CODE,
                "transaction dropped because it is already queued for download",
            )));
        }
        // The fault of issue #2450: delivery happened, the caller
        // never learns.
        match chain.lose_next_send_response.take() {
            Some(LostSendDestination::Mempool) => match chain.submit_transaction(bytes) {
                Ok(_) => Err(Status::deadline_exceeded(
                    "mock fault: response lost after mempool acceptance",
                )),
                Err(rejection) => Ok(Response::new(rejection.reply())),
            },
            Some(LostSendDestination::DownloadQueue) => match chain.validate(&bytes) {
                Ok(_) => {
                    chain.download_queue.push(bytes);
                    Err(Status::deadline_exceeded(
                        "mock fault: response lost while queued for download",
                    ))
                }
                Err(rejection) => Ok(Response::new(rejection.reply())),
            },
            None => Ok(Response::new(match chain.submit_transaction(bytes) {
                Ok(txid) => SendResponse {
                    error_code: 0,
                    error_message: txid.to_string(),
                },
                Err(rejection) => rejection.reply(),
            })),
        }
    }

    type GetTaddressTxidsStream = ResponseStream<RawTransaction>;
    async fn get_taddress_txids(
        &self,
        request: Request<TransparentAddressBlockFilter>,
    ) -> Result<Response<Self::GetTaddressTxidsStream>, Status> {
        let fault = self.fault_for(Rpc::TaddressTxids).await?;
        let filter = request.into_inner();
        let range = filter
            .range
            .ok_or_else(|| Status::invalid_argument("missing block range"))?;
        let start = BlockHeight::from_u32(range.start.map_or(1, |id| id.height) as u32);
        let end = BlockHeight::from_u32(range.end.map_or(u64::MAX, |id| id.height) as u32);
        let chain = self.chain.read().await;
        let target = transparent_receiver(&filter.address, &chain.chain_type())
            .map_err(Status::invalid_argument)?;
        // A transaction involves the receiver if an output pays it, or an
        // input spends an output that paid it.
        let mut involved: Vec<(BlockHeight, usize, Vec<u8>)> = Vec::new();
        for mined in chain.transactions.values() {
            if mined.height < start || mined.height > end {
                continue;
            }
            let transaction = chain.parse_transaction(&mined.bytes, mined.height);
            let Some(bundle) = transaction.transparent_bundle() else {
                continue;
            };
            let output_count =
                u32::try_from(bundle.output_count()).expect("a transaction holds few outputs");
            let pays = (0..output_count).any(|n| {
                let output = output_at(bundle, n).expect("an index below the output count");
                output.receiver() == Some(target)
            });
            let spends = bundle.prevouts().any(|prevout| {
                let Some(previous) = chain.transactions.get(&TxId::from_bytes(*prevout.hash()))
                else {
                    return false;
                };
                let previous = chain.parse_transaction(&previous.bytes, previous.height);
                let Some(previous_bundle) = previous.transparent_bundle() else {
                    return false;
                };
                let Some(spent) = output_at(previous_bundle, prevout.n()) else {
                    return false;
                };
                spent.receiver() == Some(target)
            });
            if pays || spends {
                let block = &chain.blocks[u32::from(mined.height) as usize - 1];
                let index = block
                    .vtx
                    .iter()
                    .position(|compact| compact.txid == transaction.txid().as_ref())
                    .expect("mined transactions appear in their block");
                involved.push((mined.height, index, mined.bytes.clone()));
            }
        }
        involved.sort_by_key(|(height, index, _)| (*height, *index));
        let raw: Vec<_> = involved
            .into_iter()
            .map(|(height, _, data)| RawTransaction {
                data,
                height: u64::from(u32::from(height)),
            })
            .collect();
        let served = raw.len();
        chain.serve_counters.stream(&raw);
        drop(chain);
        self.chain.write().await.taddr_request_log.push(format!(
            "address={} range=[{start},{end}] served={served}",
            filter.address
        ));
        Ok(Response::new(stream_with_fault(raw, fault)))
    }

    type GetTaddressTransactionsStream = ResponseStream<RawTransaction>;
    async fn get_taddress_transactions(
        &self,
        request: Request<TransparentAddressBlockFilter>,
    ) -> Result<Response<Self::GetTaddressTransactionsStream>, Status> {
        self.get_taddress_txids(request).await
    }

    type GetMempoolTxStream = ResponseStream<CompactTx>;
    async fn get_mempool_tx(
        &self,
        _request: Request<GetMempoolTxRequest>,
    ) -> Result<Response<Self::GetMempoolTxStream>, Status> {
        let fault = self.fault_for(Rpc::MempoolTx).await?;
        let chain = self.chain.read().await;
        let height = chain.next_height();
        let compact: Vec<_> = chain
            .mempool
            .iter()
            .enumerate()
            .map(|(i, bytes)| {
                compact_transaction(i as u64 + 1, &chain.parse_transaction(bytes, height))
            })
            .collect();
        chain.serve_counters.stream(&compact);
        Ok(Response::new(stream_with_fault(compact, fault)))
    }

    type GetMempoolStreamStream = ResponseStream<RawTransaction>;
    async fn get_mempool_stream(
        &self,
        _request: Request<Empty>,
    ) -> Result<Response<Self::GetMempoolStreamStream>, Status> {
        self.fault_for(Rpc::MempoolStream).await?;
        let mut chain = self.chain.write().await;
        let (sender, receiver) = mpsc::unbounded_channel();
        for bytes in &chain.mempool {
            let _already_closed = sender.send(Ok(RawTransaction {
                data: bytes.clone(),
                height: MEMPOOL_RAW_TRANSACTION_HEIGHT,
            }));
        }
        chain.mempool_subscribers.push(sender);
        Ok(Response::new(Box::pin(
            tokio_stream::wrappers::UnboundedReceiverStream::new(receiver),
        )))
    }

    async fn get_lightd_info(
        &self,
        _request: Request<Empty>,
    ) -> Result<Response<LightdInfo>, Status> {
        self.fault_for(Rpc::LightdInfo).await?;
        let chain = self.chain.read().await;
        let tip = chain.tip();
        let branch_id: u32 =
            BranchId::for_height(&chain.chain_type(), BlockHeight::from_u32(tip.max(1))).into();
        let sapling_activation_height = chain
            .chain_type()
            .activation_height(NetworkUpgrade::Sapling)
            .map_or(0, |height| u64::from(u32::from(height)));
        Ok(chain.serve_counters.reply(LightdInfo {
            version: "mock-indexer".to_string(),
            vendor: "zingolib test".to_string(),
            taddr_support: true,
            chain_name: "regtest".to_string(),
            sapling_activation_height,
            consensus_branch_id: format!("{branch_id:08x}"),
            block_height: u64::from(tip),
            estimated_height: u64::from(tip),
            lightwallet_protocol_version: chain.lightwallet_protocol_version.clone(),
            ..Default::default()
        }))
    }

    async fn get_standard_fee(
        &self,
        _request: Request<Empty>,
    ) -> Result<Response<StandardFee>, Status> {
        self.fault_for(Rpc::StandardFee).await?;
        let chain = self.chain.read().await;
        Ok(chain.serve_counters.reply(StandardFee {
            fee_zat: chain.standard_fee.fee_zat,
            estimator_version: chain.standard_fee.estimator_version,
        }))
    }

    async fn get_taddress_balance(
        &self,
        request: Request<AddressList>,
    ) -> Result<Response<Balance>, Status> {
        self.fault_for(Rpc::TaddressBalance).await?;
        let chain = self.chain.read().await;
        let mut value_zat = 0i64;
        for address in &request.into_inner().addresses {
            value_zat += chain
                .unspent_outputs(address, GENESIS_HEIGHT)
                .map_err(Status::invalid_argument)?
                .iter()
                .map(|utxo| utxo.value_zat)
                .sum::<i64>();
        }
        Ok(chain.serve_counters.reply(Balance { value_zat }))
    }

    async fn get_taddress_balance_stream(
        &self,
        request: Request<tonic::Streaming<Address>>,
    ) -> Result<Response<Balance>, Status> {
        self.fault_for(Rpc::TaddressBalance).await?;
        let mut addresses = request.into_inner();
        let chain = self.chain.read().await;
        let mut value_zat = 0i64;
        while let Some(address) = addresses.message().await? {
            value_zat += chain
                .unspent_outputs(&address.address, GENESIS_HEIGHT)
                .map_err(Status::invalid_argument)?
                .iter()
                .map(|utxo| utxo.value_zat)
                .sum::<i64>();
        }
        Ok(chain.serve_counters.reply(Balance { value_zat }))
    }

    async fn get_address_utxos(
        &self,
        request: Request<GetAddressUtxosArg>,
    ) -> Result<Response<GetAddressUtxosReplyList>, Status> {
        self.fault_for(Rpc::AddressUtxos).await?;
        let address_utxos = self.address_utxos(request.into_inner()).await?;
        Ok(Response::new(GetAddressUtxosReplyList { address_utxos }))
    }

    type GetAddressUtxosStreamStream = ResponseStream<GetAddressUtxosReply>;
    async fn get_address_utxos_stream(
        &self,
        request: Request<GetAddressUtxosArg>,
    ) -> Result<Response<Self::GetAddressUtxosStreamStream>, Status> {
        let fault = self.fault_for(Rpc::AddressUtxos).await?;
        let address_utxos = self.address_utxos(request.into_inner()).await?;
        Ok(Response::new(stream_with_fault(address_utxos, fault)))
    }

    async fn ping(
        &self,
        request: Request<ProtoDuration>,
    ) -> Result<Response<PingResponse>, Status> {
        self.fault_for(Rpc::Ping).await?;
        let entry = unix_micros();
        let interval = u64::try_from(request.into_inner().interval_us).unwrap_or(0);
        tokio::time::sleep(Duration::from_micros(interval)).await;
        Ok(Response::new(PingResponse {
            entry,
            exit: unix_micros(),
        }))
    }
}

fn unix_micros() -> i64 {
    i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("the clock is after the epoch")
            .as_micros(),
    )
    .expect("microseconds since the epoch fit in i64")
}

/// Receiver that `address` names: a transparent address, or the transparent receiver of a unified address.
fn transparent_receiver(
    address: &str,
    chain_type: &ChainType,
) -> Result<TransparentReceiver, String> {
    match zcash_keys::address::Address::decode(chain_type, address) {
        Some(zcash_keys::address::Address::Transparent(legacy)) => {
            Ok(TransparentReceiver::Legacy(legacy))
        }
        Some(zcash_keys::address::Address::Unified(unified)) => unified
            .transparent()
            .copied()
            .ok_or_else(|| format!("{address} holds no transparent receiver")),
        _ => Err(format!("{address} names no transparent receiver")),
    }
}

fn taddr_script(address: &str, chain_type: &ChainType) -> Result<Script, String> {
    use zcash_keys::encoding::AddressCodec;
    use zcash_transparent::address::TransparentAddress;

    TransparentAddress::decode(chain_type, address)
        .map(|taddr| taddr.script().into())
        .map_err(|e| format!("{address} is not a transparent address: {e:?}"))
}

/// A launched mock network: the chain handle, the serving task, and a
/// factory for `LightClient`s dialed at it.
pub struct MockNet {
    /// The fabricated chain the server reads and the test mutates.
    pub chain: Arc<RwLock<MockChain>>,
    chain_type: ChainType,
    indexer_uri: http::Uri,
    addr: std::net::SocketAddr,
    wallet_dirs: Vec<tempfile::TempDir>,
    _server: tokio::task::JoinHandle<()>,
}

impl MockNet {
    pub const DEFAULT_BIRTHDAY: u32 = 1;

    /// - Takes the chain's read lock to read its activation schedule and next height, and
    ///   releases it before running the Sapling and Halo2 provers for the built bundles.
    pub async fn funding_transaction(&self, receivers: Vec<(&str, u64, Option<&str>)>) -> Vec<u8> {
        let (activation_heights, height) = {
            let chain = self.chain.read().await;
            (chain.activation_heights(), chain.next_height())
        };
        faucet_funding_transaction_on(activation_heights, height, receivers).await
    }

    /// Launches the mock server on an ephemeral localhost port with an
    /// empty chain.
    pub async fn launch() -> Self {
        Self::launch_with(MockChain::new()).await
    }

    /// Launches the mock server on an ephemeral localhost port serving `chain`.
    pub async fn launch_with(chain: MockChain) -> Self {
        Self::serve(chain, None).await
    }

    /// - Holds the chain's write lock from reading the next height until the block is mined, proof included.
    /// - Appends one block carrying the shielded coinbase and `raw_transactions`.
    pub async fn mine_block_rewarding_shielded(
        &self,
        miner: &str,
        reward: Zatoshis,
        raw_transactions: Vec<Vec<u8>>,
    ) -> Vec<u8> {
        let mut chain = self.chain.write().await;
        let coinbase = next_shielded_coinbase(&chain, miner, reward).await;
        chain.mine_block_with_coinbase(coinbase.clone(), raw_transactions);
        coinbase
    }

    /// - Holds the chain's write lock from reading the next height until the block is mined, proof included.
    /// - Appends one block carrying the shielded coinbase and every mempool transaction.
    pub async fn mine_mempool_rewarding_shielded(&self, miner: &str, reward: Zatoshis) -> Vec<u8> {
        let mut chain = self.chain.write().await;
        let coinbase = next_shielded_coinbase(&chain, miner, reward).await;
        chain.mine_mempool_with_coinbase(coinbase.clone());
        coinbase
    }

    /// Launches the mock over TLS with the committed localhost certificate.
    pub async fn launch_tls() -> Self {
        zl_netutils::ensure_default_crypto_provider();
        Self::serve(
            MockChain::new(),
            Some(tonic::transport::Identity::from_pem(
                zl_netutils::test_tls::LOCALHOST_CERT_PEM,
                zl_netutils::test_tls::LOCALHOST_KEY_PEM,
            )),
        )
        .await
    }

    async fn serve(chain: MockChain, tls: Option<tonic::transport::Identity>) -> Self {
        let chain_type = chain.chain_type();
        let chain = Arc::new(RwLock::new(chain));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("an ephemeral localhost port binds");
        let addr = listener.local_addr().expect("bound socket has an address");
        let service = MockIndexerService::new(chain.clone());
        let scheme = if tls.is_some() { "https" } else { "http" };
        let mut builder = tonic::transport::Server::builder();
        if let Some(identity) = tls {
            builder = builder
                .tls_config(tonic::transport::ServerTlsConfig::new().identity(identity))
                .expect("the committed localhost identity loads");
        }
        let server = tokio::spawn(async move {
            builder
                .add_service(CompactTxStreamerServer::new(service))
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
                .await
                .ok();
        });
        let indexer_uri: http::Uri = format!("{scheme}://127.0.0.1:{}", addr.port())
            .parse()
            .expect("a localhost uri parses");
        Self {
            chain,
            chain_type,
            indexer_uri,
            addr,
            wallet_dirs: Vec::new(),
            _server: server,
        }
    }

    /// The socket the mock listens on.
    pub fn addr(&self) -> std::net::SocketAddr {
        self.addr
    }

    /// Returns the chain type.
    pub fn chain_type(&self) -> ChainType {
        self.chain_type
    }

    /// Returns the URI clients connect to.
    pub fn indexer_uri(&self) -> http::Uri {
        self.indexer_uri.clone()
    }

    fn config_builder(&mut self) -> ClientConfigBuilder {
        let wallet_dir = tempfile::tempdir().expect("a tempdir is creatable");
        let builder = ClientConfig::builder()
            .set_chain_type(self.chain_type)
            .set_indexer_uri(self.indexer_uri.clone())
            .send_over_nakednet_if_compiled()
            .set_wallet_dir(wallet_dir.path().to_path_buf());
        self.wallet_dirs.push(wallet_dir);
        builder
    }

    /// - Keeps the new wallet's directory alive in this net, as [`MockNet::client_with_birthday`] does.
    pub async fn client(
        &mut self,
        mnemonic: &str,
        wallet_settings_opt: Option<WalletSettings>,
    ) -> LightClient {
        self.client_with_birthday(mnemonic, Self::DEFAULT_BIRTHDAY, wallet_settings_opt)
            .await
    }

    /// Builds a `LightClient` for `mnemonic` with `birthday` dialed at the
    /// mock, with its wallet directory in a tempdir this net keeps
    /// alive. A birthday above the mock's sapling activation makes the
    /// first sync session fetch the birthday frontier.
    pub async fn client_with_birthday(
        &mut self,
        mnemonic: &str,
        birthday: u32,
        wallet_settings_opt: Option<WalletSettings>,
    ) -> LightClient {
        let config = self
            .config_builder()
            .set_wallet_config(WalletConfig::MnemonicPhrase {
                mnemonic_phrase: mnemonic.to_string(),
                no_of_accounts: 1.try_into().expect("hard-coded non-zero"),
                birthday,
                wallet_settings: wallet_settings_opt.unwrap_or_else(default_test_wallet_settings),
            })
            .build()
            .unwrap();
        let mut lightclient = LightClient::new(config, true)
            .await
            .expect("mock-net client construction succeeds");
        // Mirror the live scenarios' build_client: a sapling-only UA at
        // index 1, which get_base_address's sapling arm pins.
        lightclient
            .generate_unified_address(
                crate::wallet::keys::unified::ReceiverSelection::sapling_only(),
                zip32::AccountId::ZERO,
            )
            .await
            .expect("sapling-only address generation succeeds");
        lightclient
    }

    /// Builds a `LightClient` from wallet file saved in wallet directory at position `client_index` in `self.wallet_dirs`.
    pub async fn client_from_file(&mut self, client_index: usize) -> LightClient {
        let wallet_dir = self
            .wallet_dirs
            .get(client_index)
            .expect("client at given index should exist");
        let config = ClientConfig::builder()
            .set_chain_type(self.chain_type)
            .set_indexer_uri(self.indexer_uri.clone())
            .send_over_nakednet_if_compiled()
            .set_wallet_dir(wallet_dir.path().to_path_buf())
            .set_wallet_config(WalletConfig::Read)
            .build()
            .unwrap();
        LightClient::new(config, true)
            .await
            .expect("mock-net client construction succeeds")
    }
}

impl ConductChain for MockNet {
    async fn setup() -> Self {
        Self::launch().await
    }

    fn lightserver_uri(&self) -> Option<http::Uri> {
        Some(self.indexer_uri.clone())
    }

    async fn create_faucet(&mut self) -> LightClient {
        let mut faucet = self.create_client().await;
        let address = get_base_address(&faucet, PoolType::Shielded(ShieldedPool::Orchard)).await;
        let funding = self
            .funding_transaction(vec![(&address, FAUCET_FUNDING, None)])
            .await;
        self.chain.write().await.mine_block(vec![funding]);
        faucet
            .sync_and_await()
            .await
            .expect("the faucet syncs its funding block");
        faucet
    }

    async fn zingo_config(&mut self) -> ClientConfig {
        self.config_builder()
            .set_wallet_config(WalletConfig::NewSeed {
                no_of_accounts: 1.try_into().expect("hard-coded non-zero"),
                chain_height: 1,
                wallet_settings: default_test_wallet_settings(),
            })
            .build()
            .unwrap()
    }

    async fn increase_chain_height(&mut self) {
        self.chain.write().await.mine_mempool();
    }

    fn confirmation_patience_blocks(&self) -> usize {
        1
    }
}

fn ironwood_era(activation_heights: LocalNetwork, height: BlockHeight) -> bool {
    let branch_id = BranchId::for_height(&ChainType::Regtest(activation_heights), height);
    matches!(TxVersion::suggested_for_branch(branch_id), TxVersion::V6)
}

fn faucet_tip(height: BlockHeight) -> u32 {
    u32::from(height).saturating_sub(1).max(FAUCET_MIN_TIP)
}

/// Version 7 transaction for `height` that pays `value` to post-quantum `receiver`.
/// - Faucet wallet spends a post-quantum output no chain holds → mine with `mine_block`, never submit
/// - Panics unless NU8 is active at `height`
pub fn post_quantum_funding_transaction(
    activation_heights: LocalNetwork,
    height: BlockHeight,
    receiver: &PqP2shReceiver,
    value: u64,
) -> Vec<u8> {
    let mut faucet =
        SyntheticWalletBuilder::new(crate::testutils::test_vectors::seeds::ABANDON_ART_SEED)
            .activation_heights(activation_heights)
            .tip(faucet_tip(height))
            .build();
    let (faucet_address_id, faucet_address) = faucet
        .post_quantum_address(zip32::AccountId::ZERO)
        .expect("a seeded regtest wallet holds a post-quantum address");
    let faucet_receiver = faucet_address
        .pq_p2sh()
        .expect("the address holds its post-quantum receiver");
    let held_txid = TxId::from_bytes([0xFA; 32]);
    let held = post_quantum_output(
        faucet_receiver,
        Zatoshis::const_from_u64(value + FAUCET_HEADROOM),
    );
    faucet.wallet_transactions.insert(
        held_txid,
        TransactionRecord::new_for_test(
            held_txid,
            ConfirmationStatus::Confirmed(BlockHeight::from_u32(2)),
        )
        .with_transparent_outputs_for_test(vec![TransparentOutput::from_parts(
            OutputId::new(held_txid, 0),
            faucet_address_id,
            OnChainTransparentOutput::PostQuantum(held),
        )]),
    );

    faucet
        .build_post_quantum_send_raw(
            zip32::AccountId::ZERO,
            &TransparentReceiver::PqP2sh(*receiver),
            Zatoshis::const_from_u64(value),
            height,
        )
        .expect("the faucet's post-quantum payment builds")
}

/// - Runs the Halo2 prover for the Ironwood bundle.
/// - Panics unless NU8 is active at `height`.
pub async fn post_quantum_and_ironwood_funding_transaction(
    activation_heights: LocalNetwork,
    height: BlockHeight,
    receiver: &PqP2shReceiver,
    unified_address: &str,
    value: u64,
) -> Vec<u8> {
    let branch_id = BranchId::for_height(&ChainType::Regtest(activation_heights), height);
    let parse = |bytes: Vec<u8>| {
        Transaction::read(bytes.as_slice(), branch_id)
            .expect("the faucet's own transaction parses on the branch it was aimed at")
    };
    let post_quantum = parse(post_quantum_funding_transaction(
        activation_heights,
        height,
        receiver,
        value,
    ));
    let shielded = parse(
        faucet_funding_transaction_on(
            activation_heights,
            height,
            vec![(unified_address, value, None)],
        )
        .await,
    );
    let transparent_fee = post_quantum
        .fee_amount()
        .expect("a version 7 transaction states its fee");
    let held_by_the_faucet = Zatoshis::const_from_u64(value + FAUCET_HEADROOM);
    let mut bytes = vec![];
    TransactionData::<Authorized>::from_parts_v7_balanced(
        branch_id,
        post_quantum.lock_time(),
        post_quantum.expiry_height(),
        ZatBalance::from(transparent_fee),
        |_| Some(held_by_the_faucet),
        Zatoshis::ZERO,
        post_quantum.transparent_bundle().cloned(),
        None,
        None,
        shielded.ironwood_bundle().cloned(),
    )
    .expect("each bundle pays its own fee, so their sum is a fee in range")
    .freeze()
    .expect("a transaction with authorized bundles freezes")
    .write(&mut bytes)
    .expect("in-memory serialization is infallible");
    bytes
}

/// - Runs the Sapling and Halo2 provers for the built bundles.
/// - Panics when an activation in `activation_heights` falls between `height` and the faucet's
///   proposal height, one above its clamped tip.
pub async fn faucet_funding_transaction_on(
    activation_heights: LocalNetwork,
    height: BlockHeight,
    receivers: Vec<(&str, u64, Option<&str>)>,
) -> Vec<u8> {
    let tip = faucet_tip(height);
    let ironwood = ironwood_era(activation_heights, height);
    assert_eq!(
        ironwood,
        ironwood_era(activation_heights, BlockHeight::from_u32(tip + 1)),
        "the faucet proposes for height {} while the transaction is aimed at {height}, \
         and an activation falls between them",
        tip + 1
    );
    let total: u64 = receivers.iter().map(|(_, value, _)| value).sum();
    let builder =
        SyntheticWalletBuilder::new(crate::testutils::test_vectors::seeds::ABANDON_ART_SEED)
            .activation_heights(activation_heights)
            .tip(tip);
    let wallet = if ironwood {
        builder.ironwood_note(total + FAUCET_HEADROOM)
    } else {
        builder.orchard_note(total + FAUCET_HEADROOM)
    }
    .build();
    let mut faucet = LightClient::new_for_test(wallet).await;
    let proposal = from_inputs::propose(&mut faucet, receivers)
        .await
        .expect("the faucet's funding proposal succeeds");
    let txids = faucet
        .wallet()
        .write()
        .await
        .calculate_transactions(proposal, zip32::AccountId::ZERO)
        .await
        .expect("the faucet's funding transaction builds");
    assert_eq!(txids.len(), 1, "funding sends are single-step");
    let wallet = faucet.wallet();
    let wallet = wallet.read().await;
    let mut bytes = vec![];
    wallet
        .wallet_transactions
        .get(&txids[0])
        .expect("the built transaction is stored")
        .transaction()
        .write(&mut bytes)
        .expect("in-memory serialization is infallible");
    bytes
}

/// - Runs the Sapling and Halo2 provers for the built bundles.
async fn next_shielded_coinbase(chain: &MockChain, miner: &str, reward: Zatoshis) -> Vec<u8> {
    shielded_coinbase_transaction(
        chain.activation_heights(),
        chain.next_height(),
        miner,
        reward,
    )
    .await
}

/// - Runs the Sapling and Halo2 provers for the built bundles.
/// - Panics when an activation in `activation_heights` falls between `height` and the faucet's
///   proposal height, one above its clamped tip.
pub async fn shielded_coinbase_transaction(
    activation_heights: LocalNetwork,
    height: BlockHeight,
    miner: &str,
    reward: Zatoshis,
) -> Vec<u8> {
    let branch_id = BranchId::for_height(&ChainType::Regtest(activation_heights), height);
    let built_bytes = faucet_funding_transaction_on(
        activation_heights,
        height,
        vec![(miner, reward.into_u64(), None)],
    )
    .await;
    let built = Transaction::read(built_bytes.as_slice(), branch_id)
        .expect("the faucet's own transaction parses on the branch it was aimed at");
    let input = TxIn::from_parts(OutPoint::NULL, coinbase_script_sig(height), u32::MAX);
    let transparent =
        TransparentBundle::from_legacy_parts(vec![input], vec![], TransparentAuthorized);
    transaction_bytes_for_branch(
        branch_id,
        height,
        transparent,
        built.sapling_bundle().cloned(),
        built.orchard_bundle().cloned(),
        built.ironwood_bundle().cloned(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutils::synthetic_wallet;
    use crate::wallet::transparent::{OP_PUSHDATA1, OP_RETURN};
    use tokio_stream::StreamExt as _;

    const REWARD: Zatoshis = Zatoshis::const_from_u64(1_000_000);
    const SPEND_VALUE: Zatoshis = Zatoshis::const_from_u64(990_000);
    const OVERSPEND_BY: Zatoshis = Zatoshis::const_from_u64(1);
    const PAYMENT: u64 = 10_000;
    const HEIGHT_ONE: BlockHeight = BlockHeight::from_u32(1);
    const HEIGHT_TWO: BlockHeight = BlockHeight::from_u32(2);

    async fn funding_bytes(chain: &MockChain) -> Vec<u8> {
        chain
            .funding_transaction(vec![(
                &synthetic_wallet::external_address(PoolType::ORCHARD),
                PAYMENT,
                None,
            )])
            .await
    }

    fn lax_anchors() -> MockChain {
        let mut chain = MockChain::new();
        chain.rules.anchors = false;
        chain
    }

    fn pre_ironwood_activation_heights() -> LocalNetwork {
        crate::testutils::mock_activation_heights_deferring_nu6_3(1_000)
    }

    fn transparent_spend(
        chain: &MockChain,
        outpoint: OutPoint,
        value: Zatoshis,
        recipient: &str,
    ) -> Vec<u8> {
        let empty_script = read_script([0u8].as_slice()).expect("an empty script reads");
        let input = TxIn::from_parts(outpoint, empty_script, u32::MAX);
        let output = TxOut::new(value, taddr_script(recipient, &chain.chain_type()).unwrap());
        transparent_only_transaction(
            &chain.chain_type(),
            chain.next_height(),
            vec![input],
            vec![output],
        )
    }

    fn txid_of(chain: &MockChain, bytes: &[u8]) -> TxId {
        chain.parse_transaction(bytes, chain.next_height()).txid()
    }

    fn first_output(txid: TxId) -> OutPoint {
        OutPoint::new(*txid.as_ref(), 0)
    }

    #[test]
    fn zip317_check_rejects_fee_below_minimum_rate() {
        let size = 2_000;
        assert_eq!(
            check_zip317_mempool_policy(4, Zatoshis::const_from_u64(100), size),
            Err(Rejection::FeeBelowMinimumRate {
                fee: Zatoshis::const_from_u64(100),
                required: Zatoshis::const_from_u64(200),
            })
        );
        assert_eq!(
            check_zip317_mempool_policy(4, Zatoshis::const_from_u64(200), size),
            Ok(())
        );
    }

    #[test]
    fn zip317_check_rejects_unpaid_actions_above_block_limit() {
        assert_eq!(
            check_zip317_mempool_policy(
                BLOCK_UNPAID_ACTION_LIMIT + 2,
                REVISION_1_MARGINAL_FEE,
                100
            ),
            Err(Rejection::UnpaidActions {
                unpaid: BLOCK_UNPAID_ACTION_LIMIT + 1,
                limit: BLOCK_UNPAID_ACTION_LIMIT
            })
        );
        assert_eq!(
            check_zip317_mempool_policy(
                BLOCK_UNPAID_ACTION_LIMIT + 1,
                REVISION_1_MARGINAL_FEE,
                100
            ),
            Ok(())
        );
    }

    #[tokio::test]
    async fn faucet_transaction_is_rejected_for_unknown_anchor() {
        let mut chain = MockChain::new();
        let bytes = funding_bytes(&chain).await;
        let rejection = chain.submit_transaction(bytes).unwrap_err();
        assert!(
            matches!(rejection, Rejection::UnknownAnchor(_)),
            "{rejection}"
        );
        assert_eq!(chain.mempool_len(), 0);
    }

    #[tokio::test]
    async fn resubmission_with_revealed_nullifier_is_rejected() {
        let mut chain = lax_anchors();
        let bytes = funding_bytes(&chain).await;
        chain.submit_transaction(bytes.clone()).unwrap();
        let in_mempool = chain.submit_transaction(bytes.clone()).unwrap_err();
        assert!(matches!(in_mempool, Rejection::DuplicateNullifier(_)));
        chain.mine_mempool();
        let mined = chain.submit_transaction(bytes).unwrap_err();
        assert!(matches!(mined, Rejection::DuplicateNullifier(_)), "{mined}");
    }

    #[tokio::test]
    async fn reorg_removes_nullifiers_of_evicted_blocks() {
        let mut chain = lax_anchors();
        let bytes = funding_bytes(&chain).await;
        chain.mine_empty_blocks(2);
        chain.submit_transaction(bytes.clone()).unwrap();
        chain.mine_mempool();
        assert!(chain.submit_transaction(bytes.clone()).is_err());
        let evicted = chain.reorg_to(2);
        assert_eq!(evicted, vec![bytes.clone()]);
        chain.submit_transaction(bytes).unwrap();
    }

    #[tokio::test]
    async fn expired_mempool_transactions_are_evicted_when_a_block_is_mined() {
        let mut chain = lax_anchors();
        let bytes = funding_bytes(&chain).await;
        let expiry = chain.parse_transaction(&bytes, HEIGHT_ONE).expiry_height();
        chain.submit_transaction(bytes).unwrap();
        chain.mine_empty_blocks(u32::from(expiry) - 1);
        assert_eq!(chain.mempool_len(), 1);
        chain.mine_empty_blocks(1);
        assert_eq!(chain.mempool_len(), 0);
    }

    #[tokio::test]
    async fn expired_transaction_is_rejected() {
        let mut chain = lax_anchors();
        let bytes = funding_bytes(&chain).await;
        let expiry = chain.parse_transaction(&bytes, HEIGHT_ONE).expiry_height();
        assert!(expiry > NO_EXPIRY);
        chain.mine_empty_blocks(u32::from(expiry));
        let rejection = chain.submit_transaction(bytes).unwrap_err();
        assert_eq!(
            rejection,
            Rejection::Expired {
                expiry,
                next_height: expiry + 1
            }
        );
    }

    #[tokio::test]
    async fn transaction_with_wrong_branch_id_is_rejected() {
        let mut chain = MockChain::with_activation_heights(pre_ironwood_activation_heights());
        chain.rules.anchors = false;
        let bytes = faucet_funding_transaction_on(
            crate::testutils::mock_activation_heights(),
            chain.next_height(),
            vec![(
                &synthetic_wallet::external_address(PoolType::ORCHARD),
                PAYMENT,
                None,
            )],
        )
        .await;
        let rejection = chain.submit_transaction(bytes).unwrap_err();
        assert!(
            matches!(
                rejection,
                Rejection::BranchId { .. } | Rejection::Unparseable(_)
            ),
            "{rejection}"
        );
    }

    #[test]
    fn coinbase_outputs_mature_after_one_hundred_blocks() {
        let mut chain = MockChain::new();
        let miner = synthetic_wallet::external_address(PoolType::Transparent);
        let coinbase = chain.mine_block_rewarding(&miner, REWARD, vec![]);
        let coinbase_outpoint = first_output(txid_of(&chain, &coinbase));
        assert!(coinbase::is_coinbase(
            &chain.parse_transaction(&coinbase, HEIGHT_ONE)
        ));

        let spend = transparent_spend(&chain, coinbase_outpoint.clone(), SPEND_VALUE, &miner);
        assert_eq!(
            chain.submit_transaction(spend.clone()).unwrap_err(),
            Rejection::ImmatureCoinbase {
                mined_at: HEIGHT_ONE,
                next_height: HEIGHT_TWO
            }
        );
        chain.mine_empty_blocks(COINBASE_MATURITY_BLOCKS - 2);
        assert!(matches!(
            chain.submit_transaction(spend.clone()).unwrap_err(),
            Rejection::ImmatureCoinbase { .. }
        ));
        chain.mine_empty_blocks(1);
        chain.submit_transaction(spend.clone()).unwrap();
        assert_eq!(
            chain.submit_transaction(spend.clone()).unwrap_err(),
            Rejection::SpentInput(coinbase_outpoint.clone())
        );
        chain.mine_mempool();
        assert_eq!(
            chain.submit_transaction(spend).unwrap_err(),
            Rejection::SpentInput(coinbase_outpoint)
        );
    }

    #[test]
    fn the_genesis_block_precedes_the_first_block_and_follows_nothing() {
        let mut chain = MockChain::new();
        chain.mine_empty_blocks(1);
        let genesis = chain.genesis_compact_block();
        assert_eq!(genesis.height, 0);
        assert_eq!(genesis.prev_hash, NO_PREDECESSOR_HASH.to_vec());
        assert_eq!(
            genesis.chain_metadata,
            Some(chain_metadata(
                &SaplingTree::empty(),
                &OrchardTree::empty(),
                &OrchardTree::empty()
            ))
        );
        assert_eq!(chain.blocks[0].prev_hash, genesis.hash);
        assert_eq!(
            chain.tree_state_at(0).map(|state| state.hash),
            Some(hex::encode(&genesis.hash))
        );
    }

    #[test]
    fn unknown_transparent_input_is_rejected() {
        let mut chain = MockChain::new();
        let miner = synthetic_wallet::external_address(PoolType::Transparent);
        let outpoint = OutPoint::new([7; 32], 0);
        let spend = transparent_spend(&chain, outpoint.clone(), SPEND_VALUE, &miner);
        assert_eq!(
            chain.submit_transaction(spend).unwrap_err(),
            Rejection::UnknownInput(outpoint)
        );
    }

    #[test]
    fn mempool_outputs_are_spendable_before_they_are_mined() {
        let mut chain = MockChain::new();
        let miner = synthetic_wallet::external_address(PoolType::Transparent);
        let coinbase = chain.mine_block_rewarding(&miner, REWARD, vec![]);
        chain.mine_empty_blocks(COINBASE_MATURITY_BLOCKS);
        let first = transparent_spend(
            &chain,
            first_output(txid_of(&chain, &coinbase)),
            SPEND_VALUE,
            &miner,
        );
        let first_txid = chain.submit_transaction(first).unwrap();
        let chained_value = Zatoshis::const_from_u64(980_000);
        let second = transparent_spend(&chain, first_output(first_txid), chained_value, &miner);
        chain.submit_transaction(second.clone()).unwrap();
        assert_eq!(
            chain.submit_transaction(second).unwrap_err(),
            Rejection::SpentInput(first_output(first_txid))
        );
        assert_eq!(chain.mempool_len(), 2);
        chain.mine_mempool();
        let unspent = chain.unspent_outputs(&miner, HEIGHT_ONE).unwrap();
        assert_eq!(unspent.len(), 1);
        assert_eq!(
            unspent[0].value_zat,
            i64::from(ZatBalance::from(chained_value))
        );
    }

    #[test]
    fn outputs_above_inputs_are_rejected() {
        let mut chain = MockChain::new();
        let miner = synthetic_wallet::external_address(PoolType::Transparent);
        let coinbase = chain.mine_block_rewarding(&miner, REWARD, vec![]);
        let coinbase_outpoint = first_output(txid_of(&chain, &coinbase));
        chain.mine_empty_blocks(COINBASE_MATURITY_BLOCKS);
        let overspend = transparent_spend(
            &chain,
            coinbase_outpoint,
            (REWARD + OVERSPEND_BY).unwrap(),
            &miner,
        );
        assert_eq!(
            chain.submit_transaction(overspend).unwrap_err(),
            Rejection::NegativeFee(OVERSPEND_BY)
        );
    }

    #[test]
    fn unspent_outputs_exclude_spent_outpoints() {
        let mut chain = MockChain::new();
        let miner = synthetic_wallet::external_address(PoolType::Transparent);
        let coinbase = chain.mine_block_rewarding(&miner, REWARD, vec![]);
        let coinbase_txid = txid_of(&chain, &coinbase);
        let unspent = chain.unspent_outputs(&miner, HEIGHT_ONE).unwrap();
        assert_eq!(unspent.len(), 1);
        assert_eq!(unspent[0].value_zat, i64::from(ZatBalance::from(REWARD)));
        assert_eq!(unspent[0].txid, coinbase_txid.as_ref().to_vec());
        assert_eq!(unspent[0].height, 1);
        assert!(
            chain
                .unspent_outputs(&miner, HEIGHT_TWO)
                .unwrap()
                .is_empty()
        );

        chain.mine_empty_blocks(COINBASE_MATURITY_BLOCKS);
        let spend = transparent_spend(&chain, first_output(coinbase_txid), SPEND_VALUE, &miner);
        chain.submit_transaction(spend).unwrap();
        chain.mine_mempool();
        let unspent = chain.unspent_outputs(&miner, HEIGHT_ONE).unwrap();
        assert_eq!(unspent.len(), 1);
        assert_eq!(
            unspent[0].value_zat,
            i64::from(ZatBalance::from(SPEND_VALUE))
        );
        assert_eq!(unspent[0].height, u64::from(chain.tip()));
    }

    #[tokio::test]
    async fn mempool_stream_yields_new_transactions_and_closes_on_new_block() {
        let chain = Arc::new(RwLock::new(lax_anchors()));
        let service = MockIndexerService::new(chain.clone());
        let bytes = funding_bytes(&*chain.read().await).await;
        let mut stream = service
            .get_mempool_stream(Request::new(Empty {}))
            .await
            .unwrap()
            .into_inner();
        chain
            .write()
            .await
            .submit_transaction(bytes.clone())
            .unwrap();
        let arrived = stream.next().await.unwrap().unwrap();
        assert_eq!(arrived.data, bytes);
        chain.write().await.mine_mempool();
        assert!(stream.next().await.is_none());

        let mut replayed = service
            .get_mempool_stream(Request::new(Empty {}))
            .await
            .unwrap()
            .into_inner();
        assert!(
            tokio::time::timeout(Duration::from_millis(50), replayed.next())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn mempool_stream_yields_existing_mempool_on_subscription() {
        let chain = Arc::new(RwLock::new(lax_anchors()));
        let service = MockIndexerService::new(chain.clone());
        let bytes = funding_bytes(&*chain.read().await).await;
        chain
            .write()
            .await
            .submit_transaction(bytes.clone())
            .unwrap();
        let mut stream = service
            .get_mempool_stream(Request::new(Empty {}))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(stream.next().await.unwrap().unwrap().data, bytes);
    }

    #[tokio::test]
    async fn address_utxos_stream_applies_injected_stream_faults() {
        let chain = Arc::new(RwLock::new(MockChain::new()));
        let miner = synthetic_wallet::external_address(PoolType::Transparent);
        {
            let mut chain = chain.write().await;
            chain.mine_block_rewarding(&miner, REWARD, vec![]);
            chain.mine_block_rewarding(&miner, REWARD, vec![]);
            chain
                .faults
                .inject(Rpc::AddressUtxos, Fault::TruncateStream { after: 1 });
        }
        let service = MockIndexerService::new(chain.clone());
        let arg = GetAddressUtxosArg {
            addresses: vec![miner],
            start_height: 1,
            max_entries: 0,
        };
        let mut stream = service
            .get_address_utxos_stream(Request::new(arg))
            .await
            .unwrap()
            .into_inner();
        assert!(stream.next().await.unwrap().is_ok());
        assert_eq!(
            stream.next().await.unwrap().unwrap_err().code(),
            Code::Unavailable
        );
        assert!(stream.next().await.is_none());
        assert_eq!(chain.read().await.faults.pending(Rpc::AddressUtxos), 0);
    }

    #[tokio::test]
    async fn injected_faults_fail_delay_and_truncate_rpcs() {
        let chain = Arc::new(RwLock::new(MockChain::new()));
        chain.write().await.mine_empty_blocks(3);
        let service = MockIndexerService::new(chain.clone());
        {
            let mut chain = chain.write().await;
            chain.faults.inject(
                Rpc::LatestBlock,
                Fault::Fail(Code::Unavailable, "mock outage".to_string()),
            );
            chain
                .faults
                .inject(Rpc::LatestBlock, Fault::Delay(Duration::from_millis(20)));
            chain
                .faults
                .inject(Rpc::BlockRange, Fault::TruncateStream { after: 1 });
            chain
                .faults
                .inject(Rpc::BlockRange, Fault::EndStream { after: 2 });
        }

        let outage = service
            .get_latest_block(Request::new(ChainSpec {}))
            .await
            .unwrap_err();
        assert_eq!(outage.code(), Code::Unavailable);
        let started = std::time::Instant::now();
        let tip = service
            .get_latest_block(Request::new(ChainSpec {}))
            .await
            .unwrap()
            .into_inner();
        assert!(started.elapsed() >= Duration::from_millis(20));
        assert_eq!(tip.height, 3);
        assert_eq!(chain.read().await.faults.pending(Rpc::LatestBlock), 0);

        let range = BlockRange {
            start: Some(BlockId {
                height: 1,
                hash: vec![],
            }),
            end: Some(BlockId {
                height: 3,
                hash: vec![],
            }),
            pool_types: vec![],
        };
        let mut truncated = service
            .get_block_range(Request::new(range.clone()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(truncated.next().await.unwrap().unwrap().height, 1);
        let eof = truncated.next().await.unwrap().unwrap_err();
        assert!(eof.message().contains(STREAM_EOF_MESSAGE));
        assert!(truncated.next().await.is_none());

        let mut ended = service
            .get_block_range(Request::new(range.clone()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(ended.next().await.unwrap().unwrap().height, 1);
        assert_eq!(ended.next().await.unwrap().unwrap().height, 2);
        assert!(ended.next().await.is_none());

        let mut whole = service
            .get_block_range(Request::new(range))
            .await
            .unwrap()
            .into_inner();
        let mut served = 0;
        while let Some(block) = whole.next().await {
            block.unwrap();
            served += 1;
        }
        assert_eq!(served, 3);
    }

    #[tokio::test]
    async fn serve_counts_record_requests_blocks_and_bytes() -> Result<(), Status> {
        const MINED_BLOCKS: u32 = 3;
        const UNMINED_TXID_BYTE: u8 = 7;
        let chain = Arc::new(RwLock::new(MockChain::new()));
        chain.write().await.mine_empty_blocks(MINED_BLOCKS);
        let service = MockIndexerService::new(chain.clone());
        let unmined = TxId::from_bytes([UNMINED_TXID_BYTE; 32]);
        let range = |pool_types| BlockRange {
            start: Some(BlockId {
                height: 1,
                hash: Vec::new(),
            }),
            end: Some(BlockId {
                height: u64::from(MINED_BLOCKS),
                hash: Vec::new(),
            }),
            pool_types,
        };

        let refusal = service
            .get_transaction(Request::new(TxFilter {
                hash: unmined.as_ref().to_vec(),
                ..Default::default()
            }))
            .await;
        let _shielded_stream = service
            .get_block_range(Request::new(range(Vec::new())))
            .await?;
        let shielded_only = chain.read().await.serve_counts();
        let _transparent_stream = service
            .get_block_range(Request::new(range(vec![ProtoPoolType::Transparent as i32])))
            .await?;
        let with_transparent = chain.read().await.serve_counts();

        assert!(refusal.is_err());
        assert_eq!(chain.read().await.transaction_request_log(), [unmined]);
        assert_eq!(shielded_only.transaction_requests, 1);
        assert_eq!(shielded_only.transparent_blocks, 0);
        assert!(shielded_only.reply_bytes > 0);
        assert_eq!(
            u32::try_from(with_transparent.transparent_blocks),
            Ok(MINED_BLOCKS)
        );
        assert!(with_transparent.reply_bytes > shielded_only.reply_bytes);

        Ok(())
    }

    #[tokio::test]
    async fn send_transaction_answers_a_rejection_with_a_reply_as_zingod_does() {
        let chain = Arc::new(RwLock::new(MockChain::new()));
        let service = MockIndexerService::new(chain.clone());
        let bytes = funding_bytes(&*chain.read().await).await;
        let rejection = chain
            .read()
            .await
            .validate(&bytes)
            .expect_err("a fresh mock chain holds no anchor the funding transaction can name");
        assert!(matches!(rejection, Rejection::UnknownAnchor(_)));
        let reply = service
            .send_transaction(Request::new(RawTransaction {
                data: bytes,
                height: 0,
            }))
            .await
            .expect("the mock answers a rejection with a reply, never a status")
            .into_inner();
        assert_eq!(reply.error_code, VALIDATOR_VERIFY_CODE);
        assert_eq!(reply, rejection.reply());
        assert_eq!(
            crate::lightclient::transmit::classify_rejection(&reply.error_message),
            crate::lightclient::transmit::RejectionClass::Transient
        );
        assert_eq!(chain.read().await.mempool_len(), 0);
    }

    #[tokio::test]
    async fn lightd_info_returns_sapling_activation_height_and_branch_id() {
        let chain = Arc::new(RwLock::new(MockChain::with_activation_heights(
            pre_ironwood_activation_heights(),
        )));
        let service = MockIndexerService::new(chain.clone());
        let info = service
            .get_lightd_info(Request::new(Empty {}))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(info.sapling_activation_height, 1);
        let expected: u32 = BranchId::Nu6_2.into();
        assert_eq!(info.consensus_branch_id, format!("{expected:08x}"));
    }

    fn with_expiry(chain: &MockChain, bytes: &[u8], expiry: BlockHeight) -> Vec<u8> {
        let data = chain
            .parse_transaction(bytes, chain.next_height())
            .into_data();
        let transparent = data.transparent_bundle().cloned().unwrap_or_else(|| {
            TransparentBundle::from_legacy_parts(vec![], vec![], TransparentAuthorized)
        });
        transaction_bytes_for_branch(
            data.consensus_branch_id(),
            expiry,
            transparent,
            data.sapling_bundle().cloned(),
            data.orchard_bundle().cloned(),
            data.ironwood_bundle().cloned(),
        )
    }

    fn with_corrupted_slice(bytes: &[u8], slice: &[u8]) -> Vec<u8> {
        let offset = bytes
            .windows(slice.len())
            .position(|window| window == slice)
            .expect("a bundle's proof is serialized verbatim inside its transaction");
        let mut corrupted = bytes.to_vec();
        corrupted[offset] ^= 1;
        corrupted
    }

    fn null_data_transaction(chain: &MockChain, payloads: &[usize]) -> Vec<u8> {
        let outputs = payloads
            .iter()
            .map(|&payload| {
                let mut script = vec![OP_RETURN, OP_PUSHDATA1, payload as u8];
                script.extend(std::iter::repeat_n(0xab, payload));
                let mut serialized = vec![script.len() as u8];
                serialized.extend(&script);
                TxOut::new(
                    Zatoshis::ZERO,
                    read_script(serialized.as_slice())
                        .expect("a length-prefixed byte vector reads as a script"),
                )
            })
            .collect();
        let input = TxIn::from_parts(
            OutPoint::new([0; 32], 0),
            read_script([0u8].as_slice()).expect("an empty script reads"),
            u32::MAX,
        );
        transparent_only_transaction(
            &chain.chain_type(),
            chain.next_height(),
            vec![input],
            outputs,
        )
    }

    fn only_standard_scripts() -> MockChain {
        let mut chain = MockChain::new();
        chain.rules = Rules::LAX;
        chain.rules.standard_scripts = true;
        chain
    }

    #[tokio::test]
    async fn orchard_bundle_signed_over_another_sighash_is_rejected() {
        let mut chain = lax_anchors();
        let bytes = funding_bytes(&chain).await;
        let expiry = chain.parse_transaction(&bytes, HEIGHT_ONE).expiry_height();
        let resigned = with_expiry(&chain, &bytes, expiry + 1);
        let rejection = chain
            .submit_transaction(resigned)
            .expect_err("signatures over the old header do not verify over the new one");
        assert!(
            matches!(rejection, Rejection::InvalidOrchardBundle(_)),
            "{rejection}"
        );
        assert_eq!(chain.mempool_len(), 0);
    }

    #[tokio::test]
    async fn orchard_bundle_with_corrupted_proof_is_rejected() {
        let mut chain = lax_anchors();
        let bytes = funding_bytes(&chain).await;
        let transaction = chain.parse_transaction(&bytes, HEIGHT_ONE);
        let bundle = transaction
            .ironwood_bundle()
            .or(transaction.orchard_bundle())
            .expect("the faucet pays an orchard-family receiver through an orchard-family bundle");
        let corrupted = with_corrupted_slice(&bytes, bundle.authorization().proof().as_ref());
        let rejection = chain
            .submit_transaction(corrupted)
            .expect_err("a corrupted proof does not verify");
        assert!(
            matches!(rejection, Rejection::InvalidOrchardBundle(_)),
            "{rejection}"
        );
    }

    #[tokio::test]
    async fn sapling_bundle_signed_over_another_sighash_is_rejected() {
        let mut chain = lax_anchors();
        let bytes = chain
            .funding_transaction(vec![(
                &synthetic_wallet::external_address(PoolType::SAPLING),
                PAYMENT,
                None,
            )])
            .await;
        let expiry = chain.parse_transaction(&bytes, HEIGHT_ONE).expiry_height();
        let resigned = with_expiry(&chain, &bytes, expiry + 1);
        let rejection = chain
            .submit_transaction(resigned)
            .expect_err("the binding signature over the old header does not verify");
        assert_eq!(rejection, Rejection::InvalidSaplingBundle);
    }

    #[tokio::test]
    async fn sapling_bundle_with_corrupted_output_proof_is_rejected() {
        let mut chain = lax_anchors();
        let bytes = chain
            .funding_transaction(vec![(
                &synthetic_wallet::external_address(PoolType::SAPLING),
                PAYMENT,
                None,
            )])
            .await;
        let transaction = chain.parse_transaction(&bytes, HEIGHT_ONE);
        let output = transaction
            .sapling_bundle()
            .and_then(|bundle| bundle.shielded_outputs().first())
            .expect("the faucet pays a sapling receiver through a sapling output");
        let corrupted = with_corrupted_slice(&bytes, output.zkproof().as_slice());
        let rejection = chain
            .submit_transaction(corrupted)
            .expect_err("a corrupted output proof does not verify");
        assert_eq!(rejection, Rejection::InvalidSaplingBundle);
    }

    #[tokio::test]
    async fn valid_sapling_and_orchard_bundles_are_accepted_under_verification() {
        let mut chain = lax_anchors();
        let bytes = chain
            .funding_transaction(vec![(
                &synthetic_wallet::external_address(PoolType::SAPLING),
                PAYMENT,
                None,
            )])
            .await;
        chain
            .submit_transaction(bytes)
            .expect("the faucet's own proofs and signatures verify");
        assert_eq!(chain.mempool_len(), 1);
    }

    #[test]
    fn null_data_output_within_the_payload_limit_is_standard() {
        let chain = only_standard_scripts();
        let bytes = null_data_transaction(&chain, &[MAX_OP_RETURN_BYTES]);
        assert!(chain.validate(&bytes).is_ok());
    }

    #[test]
    fn null_data_output_above_the_payload_limit_is_rejected() {
        let chain = only_standard_scripts();
        let bytes = null_data_transaction(&chain, &[MAX_OP_RETURN_BYTES + 1]);
        let rejection = chain
            .validate(&bytes)
            .expect_err("an oversized null-data output is non-standard");
        assert_eq!(rejection, Rejection::NonStandardScript { index: 0 });
    }

    #[test]
    fn two_null_data_outputs_are_rejected() {
        let chain = only_standard_scripts();
        let bytes = null_data_transaction(&chain, &[1, 1]);
        let rejection = chain
            .validate(&bytes)
            .expect_err("a second null-data output is non-standard");
        assert_eq!(rejection, Rejection::MultipleNullDataOutputs { count: 2 });
    }

    #[test]
    fn pay_to_public_key_hash_outputs_are_standard() {
        let chain = only_standard_scripts();
        let output = TxOut::new(
            REWARD,
            taddr_script(
                &synthetic_wallet::external_address(PoolType::Transparent),
                &chain.chain_type(),
            )
            .expect("a synthetic wallet's transparent address encodes a script"),
        );
        let input = TxIn::from_parts(
            OutPoint::new([0; 32], 0),
            read_script([0u8].as_slice()).expect("an empty script reads"),
            u32::MAX,
        );
        let bytes = transparent_only_transaction(
            &chain.chain_type(),
            chain.next_height(),
            vec![input],
            vec![output],
        );
        assert!(chain.validate(&bytes).is_ok());
    }
}
