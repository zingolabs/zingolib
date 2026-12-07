//! Error types for the [`Indexer`](super::Indexer) and
//! `TransparentIndexer` traits.
//!
/// ```
/// use zl_netutils::GetClientError;
///
/// let e = GetClientError::InvalidScheme;
/// assert_eq!(e.to_string(), "bad uri: invalid scheme");
///
/// let e = GetClientError::InvalidAuthority;
/// assert_eq!(e.to_string(), "bad uri: invalid authority");
///
/// // Transport variant accepts From<tonic::transport::Error>
/// let _: fn(tonic::transport::Error) -> GetClientError = GetClientError::from;
/// ```
#[derive(Debug, thiserror::Error)]
pub enum GetClientError {
    #[error("bad uri: invalid scheme")]
    InvalidScheme,

    #[error("bad uri: invalid authority")]
    InvalidAuthority,

    #[error("no indexer uri: nothing to attach to")]
    NoIndexerUri,

    #[error(transparent)]
    Transport(#[from] tonic::transport::Error),
}

/// Error from [`NymProxy`](crate::NymProxy) lifecycle operations. Gated on
/// the `nym` feature, whose dependencies resolve only in this crate's own
/// lockfile (ADR 0011).
#[cfg(feature = "nym")]
#[derive(Debug, thiserror::Error)]
pub enum NymProxyError {
    /// Failed to build the Nym mixnet client. The cause rides in
    /// `source()`, not the message, so a chain walk
    /// ([`crate::diag::chain_texts`]) sees one text per layer.
    #[error("failed to build Nym client")]
    Build(#[source] Box<nym_sdk::Error>),

    /// Failed to connect to the Nym mixnet. The cause rides in `source()`,
    /// as on [`Self::Build`].
    #[error("failed to connect to Nym mixnet")]
    Connect(#[source] Box<nym_sdk::Error>),

    /// Failed to query the Nym API for Exit Nodes.
    #[error("Nym API query failed: {0}")]
    DiscoveryApi(String),

    /// No public Exit Node could be discovered.
    #[error("no public Nym exit gateway found")]
    NoExitNode,

    /// End-to-end connectivity check through the SOCKS5 tunnel failed.
    #[error("connectivity check failed: {0}")]
    ConnectivityCheck(String),

    /// A single Exit Node connect attempt exceeded its per-attempt timeout.
    #[error("exit node connect attempt timed out after {0}s")]
    AttemptTimeout(u64),

    #[error("the exit node did not bind: {0}")]
    ExitNodeBind(crate::diag::NetOpFailure),

    #[error("the Exit Node identity is not a Nym address")]
    MalformedExitNode,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_from_conversion() {
        // Verify the From impl exists at compile time.
        let _: fn(tonic::transport::Error) -> GetClientError = GetClientError::from;
    }
}
