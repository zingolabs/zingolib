//! Light client protocol v2 sync (`pepper-sync-v2`)
//!
//! - separate client: own note, coin and tree state, writes no v1 wallet records
//! - state persisted beside the wallet file ([`LightClient::lcp_v2_store_path`]), resumed by the next sync

use std::path::PathBuf;
use std::time::Instant;

use pepper_sync::wallet::OutputInterface as _;
use pepper_sync::wallet::traits::{SyncTransactions as _, SyncWallet as _};
#[cfg(feature = "lcp-v2-nym")]
pub use pepper_sync_v2::IndexerServer;
pub use pepper_sync_v2::{
    BlockTransport, GrpcTransport, SyncOptions, SyncReport, TipMode, WalletStore,
};
use pepper_sync_v2::{SyncRequest, TransparentOutPoint, TransparentQuery};

/// Appended to the wallet file name (`zingo-wallet.dat` → `zingo-wallet.dat.lcp-v2`)
const STORE_SUFFIX: &str = ".lcp-v2";

use super::LightClient;
use super::sync::{SYNC_SPAN_CLOSE, SYNC_SPAN_OPEN};

#[derive(Debug, thiserror::Error)]
pub enum LcpV2SyncError {
    #[error("no indexer is bound to the session")]
    NoIndexer,
    #[error("indexer channel: {0}")]
    Channel(#[source] zl_netutils::GetClientError),
    #[error("wallet keys or transparent records unavailable: {0}")]
    Wallet(String),
    #[error(transparent)]
    Sync(#[from] pepper_sync_v2::SyncError),
    #[error("lcp v2 store: {0}")]
    Store(#[from] std::io::Error),
}

impl LightClient {
    pub fn lcp_v2_store_path(&self) -> PathBuf {
        let mut path = self.wallet.wallet_path.clone().into_os_string();
        path.push(STORE_SUFFIX);
        PathBuf::from(path)
    }

    /// Store as last saved by a v2 sync (`None` before the first)
    pub async fn lcp_v2_store(&self) -> Result<Option<WalletStore>, LcpV2SyncError> {
        let path = self.lcp_v2_store_path();
        Ok(
            tokio::task::spawn_blocking(move || WalletStore::load(&path))
                .await
                .map_err(std::io::Error::other)??,
        )
    }

    /// v2 sync through the uplink: tip range, tip stream, then history; `GetBlock` retrievals to it too
    ///
    /// - store beside the wallet file resumed, saved (atomic) each time more is settled and on success
    /// - store of another birthday or other viewing keys set aside (sync from the birthday)
    pub async fn sync_lcp_v2_with(
        &self,
        options: SyncOptions,
    ) -> Result<SyncReport, LcpV2SyncError> {
        let server = self.indexer_uri().ok_or(LcpV2SyncError::NoIndexer)?;
        let transport = GrpcTransport::new(vec![server]).expect("one server");
        self.sync_lcp_v2_via(options, transport).await
    }

    /// [`Self::sync_lcp_v2_with`], `GetBlock` retrievals over `transport` (session RPCs stay on the uplink's channel)
    pub async fn sync_lcp_v2_via<T: BlockTransport>(
        &self,
        options: SyncOptions,
        transport: T,
    ) -> Result<SyncReport, LcpV2SyncError> {
        let index = self.network.uplink().ok_or(LcpV2SyncError::NoIndexer)?;
        let index = index.channel().map_err(LcpV2SyncError::Channel)?;
        let synced = |request| pepper_sync_v2::sync_with_transport(request, index, transport);
        self.sync_lcp_v2_running(options, synced).await
    }

    /// Whole sync over Nym call framing (draft ZIP `TRANSPORT_NYM`) to `server` (bound indexer URI unused)
    #[cfg(feature = "lcp-v2-nym")]
    pub async fn sync_lcp_v2_over_nym(
        &self,
        options: SyncOptions,
        server: IndexerServer,
    ) -> Result<SyncReport, LcpV2SyncError> {
        let synced = |request| async move { server.sync(request).await };
        self.sync_lcp_v2_running(options, synced).await
    }

    /// Wallet → [`SyncRequest`], `sync` it, store saved (`SYNC_SPAN` markers around the sync alone)
    async fn sync_lcp_v2_running<F, Fut>(
        &self,
        options: SyncOptions,
        sync: F,
    ) -> Result<SyncReport, LcpV2SyncError>
    where
        F: FnOnce(SyncRequest<crate::config::ChainType>) -> Fut,
        Fut:
            std::future::Future<Output = Result<pepper_sync_v2::Synced, pepper_sync_v2::SyncError>>,
    {
        let params = self.chain_type();
        let (ufvks, birthday, transparent) = {
            let wallet = self.wallet().read().await;
            let wallet_error = |error: crate::wallet::error::WalletError| {
                LcpV2SyncError::Wallet(error.to_string())
            };
            let ufvks = wallet
                .get_unified_full_viewing_keys()
                .map_err(wallet_error)?;
            let scripts = wallet
                .get_transparent_addresses()
                .map_err(wallet_error)?
                .values()
                .map(
                    |encoded| match pepper_sync::keys::decode_address(&params, encoded) {
                        Ok(zcash_keys::address::Address::Transparent(address)) => {
                            Ok(zcash_transparent::address::Script::from(address.script())
                                .0
                                .0)
                        }
                        _ => Err(LcpV2SyncError::Wallet(format!(
                            "transparent address {encoded} does not decode"
                        ))),
                    },
                )
                .collect::<Result<Vec<_>, _>>()?;
            let unspent_outpoints = wallet
                .get_wallet_transactions()
                .map_err(wallet_error)?
                .values()
                .flat_map(|transaction| transaction.transparent_coins())
                .filter(|coin| coin.spending_transaction().is_none())
                .map(|coin| TransparentOutPoint {
                    txid: *coin.output_id().txid().as_ref(),
                    index: coin.output_id().output_index(),
                })
                .collect::<Vec<_>>();
            (
                ufvks.into_iter().collect::<Vec<_>>(),
                wallet.birthday(),
                TransparentQuery::new(scripts, unspent_outpoints),
            )
        };
        let store = self.lcp_v2_store().await?.filter(|store| {
            let usable = store.can_resume_from(&params, birthday, &ufvks, &transparent);
            if !usable {
                tracing::warn!(
                    "lcp v2 store built for another birthday or viewing keys, syncing from the birthday"
                );
            }
            usable
        });
        let path = self.lcp_v2_store_path();
        let save = |store: WalletStore, path: PathBuf| async move {
            tokio::task::spawn_blocking(move || store.save(&path))
                .await
                .map_err(std::io::Error::other)?
        };
        // saved in the order reported, sync waiting on a save in progress (sender drops with the sync)
        let (progress, mut reported) = tokio::sync::mpsc::channel::<WalletStore>(1);
        let saver = tokio::spawn({
            let path = path.clone();
            async move {
                while let Some(store) = reported.recv().await {
                    save(store, path.clone()).await?;
                }
                Ok::<(), std::io::Error>(())
            }
        });
        let started = Instant::now();
        tracing::info!("{SYNC_SPAN_OPEN}");
        let request = SyncRequest {
            params,
            ufvks,
            birthday,
            transparent,
            options,
            store,
            progress: Some(progress),
        };
        let outcome = sync(request).await;
        tracing::info!(
            "{SYNC_SPAN_CLOSE} {}ms {}",
            started.elapsed().as_millis(),
            if outcome.is_ok() { "ok" } else { "err" }
        );
        let saved = saver.await.map_err(std::io::Error::other);
        let synced = outcome?;
        saved??;
        save(synced.store, path).await?;
        Ok(synced.report)
    }
}
