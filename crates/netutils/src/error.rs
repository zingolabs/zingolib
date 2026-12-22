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

    #[error("mixnet off: no Nym client to route through")]
    MixnetOff,

    #[error(transparent)]
    Transport(#[from] tonic::transport::Error),

    #[error("indexer probe (GetLightdInfo) failed")]
    ProbeFailed(#[from] IndexerError),
}

/// One indexer call's failure, classified once by the channel that carried it
///
/// - `Unreached`: nothing sent (no exit, dial or TLS failed)
/// - `Lost`: sent, connection gone before the server's final `grpc-status` (server may have acted)
/// - `Answered`: the server's own `grpc-status`, or a proxy's HTTP status in front of it
/// - `source()` = the status's own cause (transport / hyper error), never the status again
#[derive(Clone, Debug)]
pub enum IndexerError {
    Unreached(tonic::Status),
    Lost(tonic::Status),
    Deadline(tonic::Status),
    Answered(tonic::Status),
}

impl std::fmt::Display for IndexerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let what = match self {
            Self::Unreached(_) => "indexer not reached",
            Self::Lost(_) => "connection lost mid-call",
            Self::Deadline(_) => "no answer within the call's deadline",
            Self::Answered(_) => "indexer answered",
        };
        let status = self.status();
        write!(f, "{what}: {:?}: {}", status.code(), status.message())
    }
}

impl std::error::Error for IndexerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        std::error::Error::source(self.status())
    }
}

impl IndexerError {
    /// From the typed causes tonic keeps in `status`'s source chain (never its code or message)
    ///
    /// - [`tonic::ConnectError`] = connector failed
    /// - [`hyper::Error::is_canceled`] = request handed back unsent (connection closed / not ready)
    /// - [`tonic::TimeoutExpired`] = the call's own `grpc-timeout` ran out client-side
    /// - other transport / hyper error or [`StreamCut`] = connection failed after the request left
    /// - no such cause = decoded from the server's trailers or HTTP status
    pub(crate) fn of(status: tonic::Status) -> Self {
        if cause::<tonic::ConnectError>(&status).is_some() {
            return Self::Unreached(status);
        }
        if cause::<hyper::Error>(&status).is_some_and(hyper::Error::is_canceled) {
            return Self::Unreached(status);
        }
        if cause::<tonic::TimeoutExpired>(&status).is_some() {
            return Self::Deadline(status);
        }
        if cause::<tonic::transport::Error>(&status).is_some() {
            return Self::Lost(status);
        }
        if cause::<hyper::Error>(&status).is_some() {
            return Self::Lost(status);
        }
        if cause::<StreamCut>(&status).is_some() {
            return Self::Lost(status);
        }
        Self::Answered(status)
    }

    pub fn status(&self) -> &tonic::Status {
        match self {
            Self::Unreached(status)
            | Self::Lost(status)
            | Self::Deadline(status)
            | Self::Answered(status) => status,
        }
    }
}

/// Response body ended with no `grpc-status` from the server (exit or proxy cut it): never a clean
/// end of stream
#[derive(Debug, thiserror::Error)]
#[error("response ended before the server's grpc-status")]
pub(crate) struct StreamCut;

fn cause<E: std::error::Error + 'static>(status: &tonic::Status) -> Option<&E> {
    let mut link: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(status);
    while let Some(cause) = link {
        if let Some(typed) = cause.downcast_ref::<E>() {
            return Some(typed);
        }
        link = cause.source();
    }
    None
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
