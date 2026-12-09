use incrementalmerkletree::Address;
use zcash_primitives::block::BlockHash;
use zcash_protocol::{
    ShieldedPool,
    consensus::{BlockHeight, NetworkType},
};

/// Hex of internal-order hash bytes in display order (reversed)
fn display_order(bytes: &[u8]) -> String {
    bytes
        .iter()
        .rev()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    #[error("block {height} carries an undecodable transparent filter")]
    InvalidTransparentFilter { height: u64 },
    #[error("invalid server uri: {0}")]
    InvalidUri(String),
    #[error("connecting to the server failed: {0}")]
    Connect(#[from] tonic::transport::Error),
    #[error("server request failed: {0}")]
    Request(#[from] tonic::Status),
    #[error(
        "compact block stream failed {attempts} times in a row, last at height {height}: {status}"
    )]
    StreamRetriesExhausted {
        attempts: u32,
        height: u64,
        status: tonic::Status,
    },
    #[error("server protocol version '{0}' is not 2.MINOR.PATCH")]
    NotProtocolV2(String),
    #[error("server does not list CAPABILITY_LIGHT_CLIENT")]
    NotLightClient,
    #[error("server refused to stream the tip from freshly scanned block {height} ({code:?})")]
    TipStreamRefused { height: u64, code: tonic::Code },
    #[error(
        "server's genesis block {} is not the {network:?} network's {expected}",
        display_order(.served)
    )]
    WrongNetwork {
        network: NetworkType,
        expected: BlockHash,
        served: Vec<u8>,
    },
    #[error("server reported no chain tip")]
    NoTip,
    #[error("server reports block height {height}, above any a chain can reach")]
    HeightOutOfRange { height: u64 },
    #[error("server activates Sapling at {server}, the wallet's network at {local}")]
    NetworkMismatch { server: u64, local: u64 },
    #[error("server sent block {height} where block {expected} on the same chain was expected")]
    Discontinuity { height: u64, expected: u64 },
    #[error("segment start block {height} carries no frontier")]
    MissingFrontier { height: u64 },
    #[error("block {height} has invalid {pool:?} tree sizes")]
    InvalidTreeSize { height: u64, pool: ShieldedPool },
    #[error("block {height} carries {served} {pool:?} tree nodes, expected {expected}")]
    TreeNodeCount {
        height: u64,
        pool: ShieldedPool,
        expected: usize,
        served: usize,
    },
    #[error("invalid {pool:?} tree node at {address:?}")]
    InvalidTreeNode {
        pool: ShieldedPool,
        address: Address,
    },
    #[error("{pool:?} frontier for tree size {size} carries {served} nodes, expected {expected}")]
    FrontierNodeCount {
        pool: ShieldedPool,
        size: u64,
        expected: usize,
        served: usize,
    },
    #[error("{pool:?} subtree root {index} is out of order or has an invalid encoding")]
    InvalidSubtreeRoot { pool: ShieldedPool, index: u64 },
    #[error(
        "{pool:?} frontier of block {height} contradicts the held subtree roots or the scanned tree nodes"
    )]
    FrontierMismatch { pool: ShieldedPool, height: u64 },
    #[error(
        "{pool:?} subtree root {index} from GetSubtreeRoots contradicts the scanned tree nodes"
    )]
    SubtreeRootMismatch { pool: ShieldedPool, index: u64 },
    #[error("block {height} holds an invalid {pool:?} output")]
    InvalidOutput {
        height: BlockHeight,
        pool: ShieldedPool,
    },
    #[error("{pool:?} shard tree: {message}")]
    ShardTree { pool: ShieldedPool, message: String },
    #[error("{pool:?} note at position {position} has no valid witness at the anchor")]
    WitnessUnavailable { pool: ShieldedPool, position: u64 },
    #[error("{pool:?} note at position {position}: witness does not hash to the anchor root")]
    WitnessMismatch { pool: ShieldedPool, position: u64 },
    #[error("block fetch task ended: {0}")]
    FetchTask(String),
    #[error("retrieving block {height} failed: {status}")]
    Retrieval { height: u64, status: tonic::Status },
    #[error(
        "retrieved block {height} again differs from the scanned block, which the sync server still serves \
         on its best chain"
    )]
    RetrievedBlockMismatch { height: u64 },
    #[error("block {height}'s transparent filter disagrees with its transactions")]
    FilterMismatch { height: u64 },
    #[error("rollback to block {height} is below the retained tip checkpoints")]
    RollbackTooDeep { height: u64 },
    #[error("rollback to unknown block {height}")]
    UnknownRollback { height: u64 },
    #[error(
        "stored state (Sapling activation, birthday) {store:?} differs from the request's {request:?} \
         or was built from other viewing keys ({keys_changed})"
    )]
    StoreMismatch {
        store: (u64, u64),
        request: (u64, u64),
        keys_changed: bool,
    },
    #[error("stored state: {0}")]
    Store(String),
    #[error("block {height} no longer chains to the stored resume point")]
    ResumePointOffChain { height: u64 },
}
