//! The consumer funnel over `zl-netutils` (ADR 0024, decision 7).
//!
//! Consumers declare exactly one wallet dependency — zingolib, pinned by
//! git rev — and reach every netutils item they legitimately need through
//! these re-exports instead of holding a second direct dependency. One
//! dependent means one feature configuration and one compiled copy, which
//! is the fix for zingo-mobile's capability-less duplicate netutils copy
//! (issue #2566).
//!
//! The funnel's root is zingolib itself — the shallow option of issue
//! #2578's deferred choice. The deeper alternative (pepper-sync as the
//! sole direct dependent, re-exporting netutils verbatim) was declined at
//! implementation time: it would graft the transmit surface onto the sync
//! engine's public API for no consumer-visible gain, since out-of-repo
//! consumers see only zingolib either way.
//!
//! The set is curated, not the whole crate: what consumers legitimately
//! need is the indexer client and its trait, the process-level crypto
//! provider hook, the curated indexer lists, and the temporal calibration.
//! Widening the set is a deliberate API decision, not a convenience.
#![forbid(unsafe_code)]

// GetClientError joins the set deliberately: zingolib-cli's `network on`
// consent act connects mid-session via `set_indexer_uri` and models the
// failure as a typed variant rather than a rendered string.
pub use zl_netutils::{
    GetClientError, GrpcIndexer, Indexer, ensure_default_crypto_provider, indexer_channel,
};

pub use zl_netutils::time;

pub use zl_netutils::dns;

// Status joins on the same terms, and for the same reason: an RPC rejection
// is the indexer's own verdict, so a consumer carries that verdict rather
// than a rendering of it. A consumer holding a typed rejection cannot reach
// it without this, because the funnel is a consumer's only path to the crate.
pub use zl_netutils::{IndexerError, IndexerStream, SendRejection, SendTransactionError, Status};

// Session network: mixnet setting + the indexer label apps show
pub use crate::lightclient::NetworkStatus;
pub use zl_netutils::uplink::{
    NymConfig, NymStatus, RequestTiming, SendRoute, Severity, UplinkStatus,
};

// HTTPS over Nym (`LightClient::https_get`/`https_post`, `update_current_price`)
pub use zl_netutils::uplink::{
    Bytes, HeaderRefusal, HeaderRefused, HttpError, HttpLimits, HttpResponse,
};

// Any unary lightwallet-protocol method over Nym, JSON in and out (`LightClient::grpc_json`)
pub use zl_netutils::JsonCallError;

// In-process Nym client
pub use zl_netutils::nym;
