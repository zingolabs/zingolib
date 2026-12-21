//! Session's network: the indexer it names + while online one [`NetworkAccess`] and the indexer
//! channel over it (the only place zingolib says "indexer" to the network layer)

use http::Uri;
use tokio::sync::watch;
use tokio::task::AbortHandle;
use zl_netutils::uplink::{Limits, NymConfig, NymStatus, ServerStatus, UplinkStatus};
use zl_netutils::{
    GetClientError, GrpcIndexer, Indexer as _, NAKEDNET_SENDS, NetworkAccess, TransmitterRoute,
};

/// Indexer label (path + the indexer's own status) and the Nym client (`None` = mixnet off)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkStatus {
    pub indexer: UplinkStatus,
    pub nym: Option<NymStatus>,
}

impl NetworkStatus {
    pub fn transmitter_route(status: Option<&Self>) -> TransmitterRoute {
        match status {
            Some(Self { nym: Some(_), .. }) => TransmitterRoute::Mixnet,
            Some(Self { nym: None, .. }) => TransmitterRoute::Nakednet,
            None if NAKEDNET_SENDS => TransmitterRoute::Nakednet,
            None => TransmitterRoute::Mixnet,
        }
    }
}

/// - `status`: `None` while offline; outlives each [`Online`] (one subscription spans reconnects)
#[derive(Debug)]
pub(crate) struct Session {
    indexer_uri: Option<Uri>,
    nym: NymConfig,
    online: Option<Online>,
    status: watch::Sender<Option<NetworkStatus>>,
}

/// `nym` = setting `access` started with (changed setting = a new access at the next connect)
#[derive(Debug)]
struct Online {
    access: NetworkAccess,
    nym: NymConfig,
    indexer: GrpcIndexer,
    forward: AbortHandle,
}

impl Session {
    pub(crate) fn offline(indexer_uri: Option<Uri>, nym: NymConfig) -> Self {
        Self {
            indexer_uri,
            nym,
            online: None,
            status: watch::Sender::new(None),
        }
    }

    pub(crate) fn indexer_uri(&self) -> Option<&Uri> {
        self.indexer_uri.as_ref()
    }

    pub(crate) fn is_online(&self) -> bool {
        self.online.is_some()
    }

    pub(crate) fn indexer(&self) -> Option<&GrpcIndexer> {
        self.online.as_ref().map(|online| &online.indexer)
    }

    pub(crate) fn connected(&self) -> Option<(&Uri, &GrpcIndexer)> {
        self.indexer_uri.as_ref().zip(self.indexer())
    }

    pub(crate) fn access(&self) -> Option<&NetworkAccess> {
        self.online.as_ref().map(|online| &online.access)
    }

    pub(crate) fn nym(&self) -> &NymConfig {
        &self.nym
    }

    pub(crate) fn set_nym(&mut self, nym: NymConfig) {
        self.nym = nym;
    }

    pub(crate) fn status(&self) -> watch::Receiver<Option<NetworkStatus>> {
        self.status.subscribe()
    }

    pub(crate) fn transmitter(&self) -> Option<Result<zl_netutils::Transmitter, GetClientError>> {
        let online = self.online.as_ref()?;
        let uri = self.indexer_uri.clone()?;
        Some(online.access.transmitter(uri))
    }

    pub(crate) async fn go_online(&mut self) -> Result<Uri, GetClientError> {
        let uri = self
            .indexer_uri
            .clone()
            .ok_or(GetClientError::NoIndexerUri)?;
        self.connect_to(uri.clone()).await?;
        Ok(uri)
    }

    #[cfg(any(test, feature = "testutils"))]
    pub(crate) async fn go_online_over(
        &mut self,
        access: NetworkAccess,
    ) -> Result<Uri, GetClientError> {
        let uri = self
            .indexer_uri
            .clone()
            .ok_or(GetClientError::NoIndexerUri)?;
        self.connect_over(access, true, uri.clone()).await?;
        Ok(uri)
    }

    pub(crate) async fn go_offline(&mut self) -> bool {
        let Some(online) = self.online.take() else {
            return false;
        };
        online.forward.abort();
        online.access.shutdown().await;
        self.status.send_replace(None);
        true
    }

    /// Channel to `uri` over the running access (same Nym client), answered once before it replaces
    /// the current one (unreachable = an error, nothing changed)
    pub(crate) async fn connect_to(&mut self, uri: Uri) -> Result<(), GetClientError> {
        let (access, fresh) = self.access_for_setting();
        self.connect_over(access, fresh, uri).await
    }

    async fn connect_over(
        &mut self,
        access: NetworkAccess,
        fresh: bool,
        uri: Uri,
    ) -> Result<(), GetClientError> {
        let connected = async {
            let channel = access.grpc(uri.clone())?;
            let server = channel.status();
            let mut indexer = GrpcIndexer::over_channel(channel);
            let answer = indexer
                .get_lightd_info(super::DEFAULT_REQUEST_TIMEOUT)
                .await;
            answer.map_err(GetClientError::Unreachable)?;
            Ok::<_, GetClientError>((indexer, server))
        };
        match connected.await {
            Ok((indexer, server)) => {
                if let Some(retired) = self.put_online(access, fresh, indexer, server) {
                    retired.shutdown().await;
                }
                self.indexer_uri = Some(uri);
                Ok(())
            }
            Err(error) => {
                if fresh {
                    access.shutdown().await;
                }
                Err(error)
            }
        }
    }

    /// As [`Self::connect_to`], dialling on first use; a retired access's shutdown not awaited
    #[cfg(any(test, feature = "testutils"))]
    pub(crate) fn connect_to_lazy(&mut self, uri: Uri) -> Result<(), GetClientError> {
        let (access, fresh) = self.access_for_setting();
        let channel = match access.grpc(uri.clone()) {
            Ok(channel) => channel,
            Err(error) => {
                if fresh {
                    tokio::spawn(async move { access.shutdown().await });
                }
                return Err(error);
            }
        };
        let server = channel.status();
        let indexer = GrpcIndexer::over_channel(channel);
        if let Some(retired) = self.put_online(access, fresh, indexer, server) {
            tokio::spawn(async move { retired.shutdown().await });
        }
        self.indexer_uri = Some(uri);
        Ok(())
    }

    /// Running access while the `nym` setting = the one it started with, else a fresh one (`true`)
    fn access_for_setting(&self) -> (NetworkAccess, bool) {
        match &self.online {
            Some(online) if online.nym == self.nym => (online.access.clone(), false),
            _ => {
                let nym = (!NAKEDNET_SENDS).then(|| self.nym.clone());
                (NetworkAccess::start(nym), true)
            }
        }
    }

    /// Returns the access this retires (to shut down): the previous one, if `access` is `fresh`
    fn put_online(
        &mut self,
        access: NetworkAccess,
        fresh: bool,
        indexer: GrpcIndexer,
        server: Option<watch::Receiver<ServerStatus>>,
    ) -> Option<NetworkAccess> {
        // online ⇒ `Some` at once (not after the forwarder's first poll)
        let shared = access.status().borrow().clone();
        let server_now = server
            .as_ref()
            .map_or(ServerStatus::Unknown, |server| *server.borrow());
        self.status.send_replace(Some(NetworkStatus {
            indexer: UplinkStatus::of(shared.path, server_now, Limits::NAKEDNET),
            nym: shared.nym,
        }));
        let forward = forward_status(access.status(), server, self.status.clone());
        let forward = tokio::spawn(forward).abort_handle();
        let online = Online {
            access,
            nym: self.nym.clone(),
            indexer,
            forward,
        };
        let previous = self.online.replace(online)?;
        previous.forward.abort();
        fresh.then_some(previous.access)
    }
}

/// Access status + the indexer channel's → `to`, republished whenever either changes
async fn forward_status(
    mut access: watch::Receiver<zl_netutils::NetworkStatus>,
    mut server: Option<watch::Receiver<ServerStatus>>,
    to: watch::Sender<Option<NetworkStatus>>,
) {
    loop {
        let shared = access.borrow_and_update().clone();
        let indexer = server
            .as_mut()
            .map_or(ServerStatus::Unknown, |server| *server.borrow_and_update());
        to.send_replace(Some(NetworkStatus {
            indexer: UplinkStatus::of(shared.path, indexer, Limits::NAKEDNET),
            nym: shared.nym,
        }));
        let server_changed = async {
            match server.as_mut() {
                Some(server) => server.changed().await,
                None => std::future::pending().await,
            }
        };
        let changed = tokio::select! {
            changed = access.changed() => changed,
            changed = server_changed => changed,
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

    fn offers_a_transmitter(session: &Session) -> bool {
        matches!(session.transmitter(), Some(Ok(_)))
    }

    #[cfg(feature = "nakednet")]
    #[tokio::test]
    async fn a_nakednet_build_goes_online_without_a_nym_client_and_offers_a_transmitter() {
        let mut session = Session::offline(None, NymConfig::default());
        session
            .connect_to_lazy(uri("https://indexer.test:443"))
            .expect("a lazy connect to an https URI dials nothing");

        assert!(
            session
                .access()
                .is_some_and(|access| access.nym().is_none())
        );
        assert!(offers_a_transmitter(&session));
    }

    #[test]
    fn a_status_with_a_nym_client_names_the_mixnet_route() {
        let with_nym = NetworkStatus {
            indexer: UplinkStatus::Connected,
            nym: Some(NymStatus::Ready),
        };
        let without_nym = NetworkStatus {
            indexer: UplinkStatus::Connected,
            nym: None,
        };

        assert_eq!(
            NetworkStatus::transmitter_route(Some(&with_nym)),
            TransmitterRoute::Mixnet
        );
        assert_eq!(
            NetworkStatus::transmitter_route(Some(&without_nym)),
            TransmitterRoute::Nakednet
        );
    }

    #[test]
    fn an_offline_session_names_the_route_of_its_build() {
        let expected = if NAKEDNET_SENDS {
            TransmitterRoute::Nakednet
        } else {
            TransmitterRoute::Mixnet
        };

        assert_eq!(NetworkStatus::transmitter_route(None), expected);
    }

    /// Lazy connects only (no dial): URI + indexer move together, a refused URI changes nothing,
    /// offline keeps the URI, no URI = typed refusal
    #[tokio::test]
    async fn a_session_keeps_its_uri_and_indexer_together() {
        let mut bare = Session::offline(None, NymConfig::default());
        assert!(matches!(
            bare.go_online().await,
            Err(GetClientError::NoIndexerUri)
        ));
        assert!(!bare.is_online());

        let mut session =
            Session::offline(Some(uri("https://first.test:443")), NymConfig::default());
        session
            .connect_to_lazy(uri("https://second.test:443"))
            .expect("a lazy connect to an https URI dials nothing");
        assert_eq!(
            session.connected().map(|(uri, _)| uri.clone()),
            Some(uri("https://second.test:443"))
        );
        assert_eq!(
            session
                .status()
                .borrow()
                .as_ref()
                .map(|status| status.nym.clone()),
            Some(None)
        );

        assert!(matches!(
            session.connect_to_lazy(uri("ftp://bad.test:21")),
            Err(GetClientError::InvalidScheme)
        ));
        assert!(matches!(
            session.connect_to(uri("ftp://bad.test:21")).await,
            Err(GetClientError::InvalidScheme)
        ));
        assert_eq!(
            session.indexer_uri(),
            Some(&uri("https://second.test:443")),
            "refused = unchanged"
        );
        assert!(session.is_online());

        assert!(session.go_offline().await);
        assert!(!session.is_online());
        assert!(session.status().borrow().is_none());
        assert_eq!(
            session.indexer_uri(),
            Some(&uri("https://second.test:443")),
            "offline keeps the URI"
        );
    }
}
