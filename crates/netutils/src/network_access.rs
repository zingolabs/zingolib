use http::Uri;

use tokio::sync::watch;
use tokio::task::AbortHandle;

use crate::uplink::{NymConfig, NymStatus, Transmitter, Uplink, UplinkConfig, UplinkStatus};
use crate::{GetClientError, GrpcIndexer};

/// Online session's network state: `indexer` = the clearnet indexer link, `nym` = the Nym client
/// (`None` = mixnet off)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkStatus {
    pub indexer: UplinkStatus,
    pub nym: Option<NymStatus>,
}

/// ```
/// use zl_netutils::{GetClientError, NetworkAccess};
///
/// // The lazy `indexer` still needs a runtime to live in.
/// # tokio::runtime::Builder::new_current_thread().enable_all().build().expect("a current-thread runtime builds in a doc-test").block_on(async {
/// let named: http::Uri = "https://indexer.test:443".parse().expect("the literal is a well-formed https URI");
/// let mut session = NetworkAccess::offline(Some(named.clone()));
/// assert!(!session.is_online());
/// assert_eq!(session.indexer_uri(), Some(&named));
///
/// // The lazy connect builds `indexer` without dialing.
/// session.connect_to_lazy(named.clone()).expect("a lazy connect to an https URI dials nothing");
/// assert!(session.is_online());
///
/// session.go_offline().await;
/// assert!(!session.is_online());
/// assert_eq!(session.indexer_uri(), Some(&named), "offline keeps the URI");
///
/// // Nothing to attach to refuses typed.
/// let mut bare = NetworkAccess::offline(None);
/// assert!(matches!(
///     bare.connect_to_lazy("ftp://indexer.test:21".parse().expect("the literal is a well-formed URI")),
///     Err(GetClientError::InvalidScheme)
/// ));
/// assert!(!bare.is_online());
/// assert_eq!(bare.indexer_uri(), None, "a failed connect changes nothing");
/// # });
/// ```
/// Session's network: the indexer it names and, while online, the [`Uplink`] every connection goes through
///
/// - `status`: `None` while offline; outlives each uplink, so one subscription spans reconnects
#[derive(Debug)]
pub struct NetworkAccess {
    indexer_uri: Option<Uri>,
    nym: Option<NymConfig>,
    online: Option<Online>,
    status: watch::Sender<Option<NetworkStatus>>,
}

impl std::fmt::Debug for Online {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Online")
            .field("indexer", &self.indexer)
            .finish_non_exhaustive()
    }
}

struct Online {
    uplink: Uplink,
    indexer: GrpcIndexer,
    status_forward: AbortHandle,
}

impl NetworkAccess {
    pub fn offline(indexer_uri: Option<Uri>) -> Self {
        Self {
            indexer_uri,
            nym: None,
            online: None,
            status: watch::Sender::new(None),
        }
    }

    pub async fn online(indexer_uri: Uri) -> Result<Self, GetClientError> {
        let mut session = Self::offline(Some(indexer_uri));
        session.go_online().await?;
        Ok(session)
    }

    pub fn is_online(&self) -> bool {
        self.online.is_some()
    }

    pub fn indexer_uri(&self) -> Option<&Uri> {
        self.indexer_uri.as_ref()
    }

    pub fn indexer(&self) -> Option<&GrpcIndexer> {
        self.online.as_ref().map(|online| &online.indexer)
    }

    pub fn connected(&self) -> Option<(&Uri, &GrpcIndexer)> {
        self.indexer_uri.as_ref().zip(self.indexer())
    }

    pub fn uplink(&self) -> Option<&Uplink> {
        self.online.as_ref().map(|online| &online.uplink)
    }

    pub fn nym(&self) -> Option<&NymConfig> {
        self.nym.as_ref()
    }

    /// Applies from the next connect (an open uplink keeps the setting it started with)
    pub fn set_nym(&mut self, nym: Option<NymConfig>) {
        self.nym = nym;
    }

    pub fn status(&self) -> watch::Receiver<Option<NetworkStatus>> {
        self.status.subscribe()
    }

    /// `None`: offline
    pub fn transmitter(&self) -> Option<Result<Transmitter, GetClientError>> {
        self.uplink().map(Uplink::transmitter)
    }

    pub async fn go_online(&mut self) -> Result<Uri, GetClientError> {
        let uri = self
            .indexer_uri
            .clone()
            .ok_or(GetClientError::NoIndexerUri)?;
        self.connect_to(uri.clone()).await?;
        Ok(uri)
    }

    pub async fn go_offline(&mut self) -> bool {
        let Some(online) = self.online.take() else {
            return false;
        };
        online.status_forward.abort();
        online.uplink.shutdown().await;
        self.status.send_replace(None);
        true
    }

    pub async fn connect_to(&mut self, uri: Uri) -> Result<(), GetClientError> {
        let uplink = self.start_uplink(&uri)?;
        match uplink.connect().await {
            Ok(channel) => {
                self.replace_online(uplink, GrpcIndexer::over(channel))
                    .await;
                self.indexer_uri = Some(uri);
                Ok(())
            }
            Err(error) => {
                uplink.shutdown().await;
                Err(error)
            }
        }
    }

    /// As [`Self::connect_to`], dialling on first use; the previous uplink ends without its Nym
    /// client's disconnect being awaited
    pub fn connect_to_lazy(&mut self, uri: Uri) -> Result<(), GetClientError> {
        let uplink = self.start_uplink(&uri)?;
        let indexer = uplink.indexer()?;
        if let Some(previous) = self.put_online(uplink, indexer) {
            tokio::spawn(async move { previous.uplink.shutdown().await });
        }
        self.indexer_uri = Some(uri);
        Ok(())
    }

    /// Scheme and authority checked before any task starts (a refused URI changes nothing)
    fn start_uplink(&self, uri: &Uri) -> Result<Uplink, GetClientError> {
        crate::indexer_endpoint(
            uri.clone(),
            crate::mozilla_roots(),
            crate::dns::Resolver::Encrypted,
        )?;
        Ok(Uplink::start(UplinkConfig {
            indexer: uri.clone(),
            nym: self.nym.clone(),
        }))
    }

    async fn replace_online(&mut self, uplink: Uplink, indexer: GrpcIndexer) {
        if let Some(previous) = self.put_online(uplink, indexer) {
            previous.uplink.shutdown().await;
        }
    }

    fn put_online(&mut self, uplink: Uplink, indexer: GrpcIndexer) -> Option<Online> {
        let status_forward =
            tokio::spawn(forward_status(uplink.clone(), self.status.clone())).abort_handle();
        let previous = self.online.replace(Online {
            uplink,
            indexer,
            status_forward,
        });
        if let Some(previous) = &previous {
            previous.status_forward.abort();
        }
        previous
    }
}

/// `uplink`'s two statuses → `to`, republished whenever either changes, until `uplink` shuts down
async fn forward_status(uplink: Uplink, to: watch::Sender<Option<NetworkStatus>>) {
    let mut indexer = uplink.status();
    let mut nym = uplink.nym_status();
    loop {
        let status = NetworkStatus {
            indexer: *indexer.borrow_and_update(),
            nym: nym.as_mut().map(|nym| nym.borrow_and_update().clone()),
        };
        to.send_replace(Some(status));
        let nym_changed = async {
            match nym.as_mut() {
                Some(nym) => nym.changed().await,
                None => std::future::pending().await,
            }
        };
        let changed = tokio::select! {
            changed = indexer.changed() => changed,
            changed = nym_changed => changed,
        };
        if changed.is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uri(raw: &str) -> Uri {
        raw.parse().expect("a static test uri")
    }

    #[tokio::test]
    async fn no_uri_cannot_go_online() {
        let mut session = NetworkAccess::offline(None);
        assert!(matches!(
            session.go_online().await,
            Err(GetClientError::NoIndexerUri)
        ));
        assert!(!session.is_online());
        assert_eq!(session.indexer_uri(), None);
        assert!(session.connected().is_none());
    }

    // The lazy `indexer` still needs a runtime to live in, hence tokio tests.
    #[tokio::test]
    async fn connect_to_lazy_sets_the_uri_and_the_indexer_together() {
        let mut session = NetworkAccess::offline(Some(uri("https://first.test:443")));
        session
            .connect_to_lazy(uri("https://second.test:443"))
            .expect("a lazy connect to an https URI dials nothing");
        let (held, _indexer) = session.connected().expect("online");
        assert_eq!(held, &uri("https://second.test:443"));
        assert!(session.is_online());
    }

    #[tokio::test]
    async fn go_offline_keeps_the_uri() {
        let mut session = NetworkAccess::offline(None);
        session
            .connect_to_lazy(uri("https://named.test:443"))
            .expect("a lazy connect to an https URI dials nothing");
        session.go_offline().await;
        assert!(!session.is_online());
        assert!(session.indexer().is_none());
        assert_eq!(session.indexer_uri(), Some(&uri("https://named.test:443")));
    }

    #[tokio::test]
    async fn a_failed_connect_changes_nothing() {
        let mut session = NetworkAccess::offline(None);
        session
            .connect_to_lazy(uri("https://named.test:443"))
            .expect("a lazy connect to an https URI dials nothing");

        assert!(matches!(
            session.connect_to_lazy(uri("ftp://bad.test:21")),
            Err(GetClientError::InvalidScheme)
        ));
        assert!(matches!(
            session.connect_to(uri("ftp://bad.test:21")).await,
            Err(GetClientError::InvalidScheme)
        ));
        assert!(session.is_online(), "the previous `indexer` survives");
        assert_eq!(session.indexer_uri(), Some(&uri("https://named.test:443")));
    }
}
