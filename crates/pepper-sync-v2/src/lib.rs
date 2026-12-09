//! Sync client for light client protocol v2 (`zcash.lightclient.v2`)
//!
//! - order: tip range first (compact, then `StreamTip` + mempool), then history oldest first
//! - commitment trees from streamed `tree_nodes` and `GetSubtreeRoots` (no `GetTreeState`)
//! - wallet hits retrieved with `GetBlock` in ZIP-shaped batches with decoys (memos, transparent coins)

pub use lcpv2 as proto;

mod client;
mod error;
mod fee;
mod filter;
mod full;
#[cfg(feature = "nym")]
mod nym;
mod retrieval;
mod scan;
mod segment;
mod store;
mod sync;
mod timings;
mod transparent;
mod tree;

pub use client::{BlockTransport, Direct, GrpcTransport};
pub use error::SyncError;
pub use filter::{TransparentOutPoint, TransparentQuery};
#[cfg(feature = "nym")]
pub use nym::IndexerServer;
pub use scan::{KeyOwner, MempoolTx, NoteWitness, ReceivedNote, Spendability};
pub use store::{Balance, LatestView, WalletStore};
pub use sync::{
    SessionInfo, SyncOptions, SyncReport, SyncRequest, Synced, TipMode, sync_with_transport,
};
pub use timings::{PhaseTimings, SYNC_PHASES_MARKER};
pub use transparent::{TransparentCoin, TransparentSpend};
