//! Sync implementations for [`crate::lightclient::LightClient`] and related types.

use std::borrow::BorrowMut;

use futures::FutureExt;
use pepper_sync::config::SyncConfig;
use pepper_sync::error::{SyncError, SyncModeError, SyncRecoveryObservables};
use pepper_sync::wallet::{SyncMode, SyncModeHandle};
use tokio::time::timeout;

use crate::data::PollReport;
use crate::wallet::error::WalletError;

use super::LightClient;
use super::SyncResult;
use super::error::LightClientError;

use zl_netutils::time::SYNC_START_TIMEOUT;

/// A change of mode a consumer requests of the sync engine through [`LightClient::request_sync_mode`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncModeRequest {
    /// Pause a running engine, releasing the wallet lock until it is resumed.
    Pause,
    /// Resume a paused engine.
    Resume,
}

/// The transition a [`SyncModeRequest`] specifies for the engine.
struct SyncModeTransition {
    /// The mode the request moves the engine from.
    from: SyncMode,
    /// The mode the request moves the engine to.
    to: SyncMode,
    /// The error the request fails with when the engine holds a mode other than `from`.
    error: SyncModeError,
}

impl SyncModeRequest {
    fn transition(self) -> SyncModeTransition {
        match self {
            Self::Pause => SyncModeTransition {
                from: SyncMode::Running,
                to: SyncMode::Paused,
                error: SyncModeError::SyncNotRunning,
            },
            Self::Resume => SyncModeTransition {
                from: SyncMode::Paused,
                to: SyncMode::Running,
                error: SyncModeError::SyncNotPaused,
            },
        }
    }
}

/// Minted log marker opening the sync engine's span.
pub const SYNC_SPAN_OPEN: &str = "SYNC_SPAN=open";

/// Minted log marker closing the sync engine's span, carrying its duration.
pub const SYNC_SPAN_CLOSE: &str = "SYNC_SPAN=close";

impl LightClient {
    /// Launches a task for syncing the wallet to the latest state of the block chain, storing the handle in the
    /// `sync_handle` field.
    // TODO: add realtime sync updates to zingolib-cli when it can handle printing during user input
    pub async fn sync(&mut self) -> Result<(), LightClientError> {
        let sync_config = self
            .wallet()
            .read()
            .await
            .wallet_settings
            .sync_config
            .clone();
        self.sync_with_config(sync_config).await
    }

    /// Launches sync as [`Self::sync`] does, with `sync_config` in place of the wallet's
    /// stored sync config. The stored config is not modified.
    async fn sync_with_config(&mut self, sync_config: SyncConfig) -> Result<(), LightClientError> {
        if self.sync_mode() != SyncMode::NotRunning {
            return Err(LightClientError::SyncModeError(
                SyncModeError::SyncAlreadyRunning,
            ));
        }

        let client = self
            .require_indexer()?
            .clone()
            .with_vocabulary::<pepper_sync::vocabulary::Zcash>();
        let chain_type = self.chain_type();
        let wallet = self.wallet().clone();
        let sync_mode = self.sync_mode.clone();
        let (progress_sender, progress_receiver) = tokio::sync::watch::channel(None);
        self.sync_progress = progress_receiver;
        let sync_handle = tokio::spawn(async move {
            // The engine times its own span, so a measurement reads one
            // clock inside the task that does the work rather than polling
            // a status or watching a prompt redraw.
            let started = std::time::Instant::now();
            tracing::info!("{SYNC_SPAN_OPEN}");
            let outcome = pepper_sync::sync(
                client,
                &chain_type,
                wallet,
                sync_mode,
                progress_sender,
                sync_config,
            )
            .await;
            tracing::info!(
                "{SYNC_SPAN_CLOSE} {}ms {}",
                started.elapsed().as_millis(),
                if outcome.is_ok() { "ok" } else { "err" }
            );
            outcome
        });
        self.sync_handle = Some(sync_handle);

        let mut sync_mode_changes = self.sync_mode.subscribe();
        if timeout(
            SYNC_START_TIMEOUT,
            sync_mode_changes.wait_for(|mode| *mode != SyncMode::NotRunning),
        )
        .await
        .is_err()
        {
            match self.poll_sync() {
                PollReport::Ready(sync_result) => {
                    // sync can only return an error in this context so ignore success and return errror.
                    let _ignore_sync_success = sync_result?;
                }
                PollReport::Panicked(text) => {
                    return Err(LightClientError::SyncPanicked(text));
                }
                PollReport::NotReady => {
                    // this error should never be reached.
                    // timeout only occurs when sync has returned an error so handle will always be ready.
                    // cleans up sync handle and sets sync mode back to 'not running'.
                    if let Some(sync_handle) = self.sync_handle.take() {
                        sync_handle.abort();
                        let _ignore_cancelled = sync_handle.await;
                    }
                    self.sync_mode.set(SyncMode::NotRunning);
                    return Err(LightClientError::SyncLaunchError);
                }
                PollReport::NoHandle => {
                    // this error should never be reached.
                    // sync handle must exist in this scope.
                    return Err(LightClientError::SyncLaunchError);
                }
            }
        }

        Ok(())
    }

    /// Clear the wallet data obtained from the blockchain and launch sync from wallet birthday.
    ///
    /// If sync is already running, stops sync and waits for it to shutdown before clearing the wallet and rescanning.
    pub async fn rescan(&mut self) -> Result<(), LightClientError> {
        self.shutdown_sync().await;
        self.wallet().write().await.clear_all();
        self.sync().await
    }

    /// Stops any in-flight Sync Session with [`Self::stop_sync`] and waits for the engine to
    /// return, so the session ends between batches with the wallet as the last batch left it.
    /// The session's result is discarded.
    pub(crate) async fn shutdown_sync(&mut self) {
        if self.sync_mode() != SyncMode::NotRunning {
            self.stop_sync().expect("infallible in this scope");
        }
        if let Some(sync_handle) = self.sync_handle.take() {
            let _session_outcome = sync_handle.await;
        }
        self.sync_mode.set(SyncMode::NotRunning);
    }

    /// Returns the sync engine's most recently published status without touching the wallet lock.
    // TODO: should hold a result with either a sync status or the error returned when calling sync status.
    // when the lightclient is created it should call sync status to update the channel with the stored
    // sync status. this will be from the sync state stored in the wallet, either new or restored from file.
    pub fn latest_sync_status(&self) -> Option<pepper_sync::sync::SyncStatus> {
        self.sync_progress.borrow().clone()
    }

    /// Computes the sync status directly from the wallet's current sync state. Unlike
    /// [`Self::latest_sync_status`], this does not read the sync engine's published progress
    /// channel, so it also answers while no sync task is running.
    pub async fn sync_status(
        &self,
    ) -> Result<pepper_sync::sync::SyncStatus, pepper_sync::error::SyncStatusError<WalletError>>
    {
        pepper_sync::sync_status(&*self.wallet().read().await).await
    }

    /// Subscribes to the status updates the sync engine pushes during the Sync Session the
    /// latest [`Self::sync`] launched.
    ///
    /// The receiver covers that one session. Subscribe again after each [`Self::sync`].
    pub fn subscribe_sync_status(
        &self,
    ) -> tokio::sync::watch::Receiver<Option<pepper_sync::sync::SyncStatus>> {
        self.sync_progress.clone()
    }

    /// Returns the lightclient's sync mode.
    pub fn sync_mode(&self) -> SyncMode {
        self.sync_mode.get()
    }

    /// Pauses or resumes the sync engine as `request` specifies.
    ///
    /// Fails with [`SyncModeError::SyncNotRunning`] for a pause of an engine that is not running. Fails with
    /// [`SyncModeError::SyncNotPaused`] for a resume of an engine that is not paused.
    pub fn request_sync_mode(&self, request: SyncModeRequest) -> Result<(), SyncModeError> {
        let SyncModeTransition { from, to, error } = request.transition();
        if self.sync_mode.transition(from, to) == from {
            Ok(())
        } else {
            Err(error)
        }
    }

    /// Stop the sync engine after the next batch is scanned.
    ///
    /// Returns an error if sync is not running.
    pub fn stop_sync(&self) -> Result<(), SyncModeError> {
        let stop_unless_idle = |mode| match mode {
            SyncMode::NotRunning => SyncMode::NotRunning,
            _ => SyncMode::Shutdown,
        };
        match self.sync_mode.apply(stop_unless_idle) {
            SyncMode::NotRunning => Err(SyncModeError::SyncNotRunning),
            _ => Ok(()),
        }
    }

    /// Polls the sync task, returning [`self::PollReport`].
    pub fn poll_sync(&mut self) -> PollReport<SyncResult, SyncError<WalletError>> {
        if let Some(mut sync_handle) = self.sync_handle.take() {
            if let Some(sync_result) = sync_handle.borrow_mut().now_or_never() {
                self.sync_mode.set(SyncMode::NotRunning);
                PollReport::from_join(sync_result)
            } else {
                self.sync_handle = Some(sync_handle);
                PollReport::NotReady
            }
        } else {
            self.sync_mode.set(SyncMode::NotRunning);
            PollReport::NoHandle
        }
    }

    /// Waits until the engine of the Sync Session the latest [`Self::sync`] launched has
    /// returned, and resolves at once when no engine runs.
    ///
    /// The session's result remains with the client for [`Self::await_sync`], which collects
    /// it and refreshes the migration part witnesses.
    pub async fn wait_for_sync(&self) {
        let mut status = self.subscribe_sync_status();
        while status.changed().await.is_ok() {}
    }

    /// Awaits until sync has successfully completed or failed.
    /// Returns [`pepper_sync::sync::SyncResult`] if successful.
    /// Returns [`crate::lightclient::error::LightClientError`] on failure.
    ///
    /// A continuous Sync Session, one with `shutdown_on_completion` unset,
    /// completes once it is stopped with [`Self::stop_sync`], so this waits
    /// until then.
    /// [`Self::sync_to_tip_and_await`] syncs to the chain tip and returns
    /// whatever that setting is.
    ///
    /// A successful session's return is also when the migration part
    /// witnesses are captured. See [`Self::capture_migration_witnesses`] for
    /// capturing them while a continuous Sync Session runs.
    pub async fn await_sync(&mut self) -> Result<SyncResult, LightClientError> {
        let Some(sync_handle) = self.sync_handle.as_mut() else {
            self.sync_mode.set(SyncMode::NotRunning);
            return Err(LightClientError::SyncNotRunning);
        };
        let joined = sync_handle.await;
        self.sync_handle = None;
        self.sync_mode.set(SyncMode::NotRunning);
        let result = match PollReport::from_join(joined) {
            PollReport::Ready(result) => result.map_err(LightClientError::SyncError),
            PollReport::Panicked(text) => return Err(LightClientError::SyncPanicked(text)),
            PollReport::NoHandle | PollReport::NotReady => {
                unreachable!("a joined task reports its result or its panic")
            }
        };
        if result.is_ok() {
            // Boundary checkpoints are only retained for a finite
            // window; capture migration part witnesses while they
            // are available.
            self.wallet().write().await.refresh_part_witnesses()?;
        }
        result
    }

    /// Calls [`crate::lightclient::LightClient::sync`] and then [`crate::lightclient::LightClient::await_sync`].
    pub async fn sync_and_await(&mut self) -> Result<SyncResult, LightClientError> {
        self.sync().await?;
        self.await_sync().await
    }

    /// Syncs to the chain tip and awaits completion, regardless of the wallet's stored
    /// `shutdown_on_completion` setting.
    ///
    /// For callers that need sync to return, such as the migration flows, when the wallet may
    /// be configured for continuous sync. `shutdown_on_completion` is overridden for this sync
    /// session only; the stored sync config is not modified.
    ///
    /// A running or paused sync is stopped and awaited first, and its result is discarded.
    /// The stopped sync is not relaunched: a consumer that keeps sync running relaunches it
    /// with [`Self::sync`] when this returns.
    pub async fn sync_to_tip_and_await(&mut self) -> Result<SyncResult, LightClientError> {
        if self.stop_sync().is_ok() {
            let _stopped_session_result = self.await_sync().await;
        }
        let mut sync_config = self
            .wallet()
            .read()
            .await
            .wallet_settings
            .sync_config
            .clone();
        sync_config.shutdown_on_completion = true;
        self.sync_with_config(sync_config).await?;
        self.await_sync().await
    }

    /// Calls [`crate::lightclient::LightClient::rescan`] and then [`crate::lightclient::LightClient::await_sync`].
    pub async fn rescan_and_await(&mut self) -> Result<SyncResult, LightClientError> {
        self.rescan().await?;
        self.await_sync().await
    }

    /// Pauses the sync engine and returns the guard that proves it.
    ///
    /// A running engine is paused and resumes when the guard drops. A
    /// paused or not-running engine needs no pause, so the guard
    /// changes nothing. In particular, dropping it never resumes a pause
    /// somebody else established. A shutting-down engine still scans its
    /// final batch, so it is *not* paused. The call fails with
    /// [`SyncModeError::SyncAlreadyRunning`] and the caller should await
    /// shutdown first.
    pub fn pause_sync_scoped(&self) -> Result<SyncPauseGuard, SyncModeError> {
        loop {
            let resume_on_drop = match self.sync_mode() {
                SyncMode::Running => {
                    if self
                        .sync_mode
                        .transition(SyncMode::Running, SyncMode::Paused)
                        != SyncMode::Running
                    {
                        // The engine changed state between the read and the
                        // exchange; reclassify from the fresh mode.
                        continue;
                    }
                    true
                }
                SyncMode::Paused | SyncMode::NotRunning => false,
                SyncMode::Shutdown => return Err(SyncModeError::SyncAlreadyRunning),
            };
            return Ok(SyncPauseGuard {
                sync_mode: self.sync_mode.clone(),
                resume_on_drop,
            });
        }
    }

    /// Pauses the engine for the lifetime of a stored proposal, keeping
    /// the guard in the client until the proposal is consumed (sent or
    /// calculated), cleared, or fails to come into existence. Returns
    /// whether this call minted the guard, so a proposing call's error
    /// path can release exactly what it took while an already-held guard
    /// keeps guarding the proposal it was minted for. A shutting-down
    /// engine cannot be paused. The proposal then proceeds unguarded,
    /// exactly as the imperative pause discipline did.
    pub(crate) fn hold_proposal_pause(&mut self) -> bool {
        if self.proposal_pause_guard.is_none()
            && let Ok(guard) = self.pause_sync_scoped()
        {
            self.proposal_pause_guard = Some(guard);
            return true;
        }
        false
    }

    /// Releases the stored proposal's pause guard, if one is held.
    /// `restore: true` drops the guard, returning the engine to the mode
    /// it held before the proposal was created. `restore: false` disarms
    /// it, leaving the engine paused for the caller to resume, the
    /// shipped `resume_sync: false` semantics.
    pub(crate) fn release_proposal_pause(&mut self, restore: bool) {
        if let Some(guard) = self.proposal_pause_guard.take()
            && !restore
        {
            guard.disarm();
        }
    }

    /// Polls the sync task and, if it failed, returns the recommended
    /// recovery action alongside the error description.
    ///
    /// This is the primary entry point for consumers (CLI, mobile, PC)
    /// that need to decide whether to retry, switch servers, or give up
    /// after a sync failure.
    ///
    /// Returns `None` if sync has not been launched, is still running,
    /// or completed successfully.
    pub fn poll_sync_recovery(&mut self) -> Option<(SyncRecoveryObservables, String)> {
        match self.poll_sync() {
            PollReport::Ready(Err(e)) => {
                let action = e.recovery_recommendation();
                let description =
                    zl_netutils::diag::chain_texts(&e).join(super::migrate::CAUSE_CHAIN_SEPARATOR);
                Some((action, description))
            }
            _ => None,
        }
    }
}

/// A guard proving the sync engine is paused (actively paused or not running)
/// for as long as this value lives.
///
/// [`LightClient::pause_sync_scoped`] is the only constructor: it performs the
/// one side effect (pausing a running engine) up front and undoes it on drop. A
/// function that takes `&SyncPauseGuard` performs no sync-mode transitions of
/// its own. The parameter is pure proof that the caller already paused
/// sync, so wallet state cannot shift under the callee between its reads and
/// its writes. That turns the requirement into a compile-time contract: the
/// racy call shape (planning against a wallet a running sync is still
/// mutating) has no well-typed spelling.
pub struct SyncPauseGuard {
    sync_mode: SyncModeHandle,
    resume_on_drop: bool,
}

impl SyncPauseGuard {
    /// Cancels the restore-on-drop: the engine stays exactly as the guard
    /// held it, so a pause taken by [`LightClient::pause_sync_scoped`] persists
    /// past the guard. Crate-internal on purpose, since the public contract
    /// remains "drop restores the prior mode". Only the shipped
    /// `resume_sync: false` protocol needs to keep an engine paused for the
    /// caller to resume later.
    pub(crate) fn disarm(mut self) {
        self.resume_on_drop = false;
    }
}

impl Drop for SyncPauseGuard {
    fn drop(&mut self) {
        if self.resume_on_drop {
            // Resume only if the engine is still paused: a stop_sync issued
            // while the guard was held must win over the resume.
            let _ignore_raced_transition = self
                .sync_mode
                .transition(SyncMode::Paused, SyncMode::Running);
        }
    }
}

#[cfg(test)]
mod tests {
    use futures::FutureExt as _;
    use pepper_sync::wallet::SyncMode;
    use zcash_protocol::consensus::H0;

    use crate::data::PollReport;
    use crate::lightclient::error::LightClientError;
    use crate::lightclient::{LightClient, SyncResult};
    use crate::testutils::synthetic_wallet::SyntheticWalletBuilder;

    /// An offline client whose sync mode the tests drive directly.
    /// No engine runs, so every observed transition is the guard's own.
    async fn offline_client(mode: SyncMode) -> LightClient {
        let wallet = SyntheticWalletBuilder::new(
            crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
        )
        .build();
        let client = LightClient::new_for_test(wallet).await;
        client.sync_mode.set(mode);
        client
    }

    #[tokio::test]
    async fn running_pauses_and_drop_resumes() {
        let client = offline_client(SyncMode::Running).await;
        let guard = client.pause_sync_scoped().expect("a running engine pauses");
        assert_eq!(client.sync_mode(), SyncMode::Paused);
        drop(guard);
        assert_eq!(client.sync_mode(), SyncMode::Running);
    }

    #[tokio::test]
    async fn awaiting_a_session_whose_handle_is_gone_reports_no_session_and_resets_the_mode() {
        let mut client = offline_client(SyncMode::Shutdown).await;
        assert!(matches!(
            client.await_sync().await,
            Err(LightClientError::SyncNotRunning)
        ));
        assert_eq!(client.sync_mode(), SyncMode::NotRunning);
    }

    #[tokio::test]
    async fn not_running_is_a_no_op_guard() {
        let client = offline_client(SyncMode::NotRunning).await;
        let guard = client.pause_sync_scoped().expect("no engine needs a pause");
        assert_eq!(client.sync_mode(), SyncMode::NotRunning);
        drop(guard);
        assert_eq!(client.sync_mode(), SyncMode::NotRunning);
    }

    #[tokio::test]
    async fn paused_guard_does_not_steal_the_resume() {
        let client = offline_client(SyncMode::Paused).await;
        let guard = client
            .pause_sync_scoped()
            .expect("a paused engine needs no pause");
        drop(guard);
        assert_eq!(
            client.sync_mode(),
            SyncMode::Paused,
            "whoever paused the engine owns its resume"
        );
    }

    #[tokio::test]
    async fn shutdown_cannot_be_paused() {
        let client = offline_client(SyncMode::Shutdown).await;
        assert!(
            client.pause_sync_scoped().is_err(),
            "a shutting-down engine still scans its final batch"
        );
    }

    #[tokio::test]
    async fn stop_while_held_wins_over_the_resume() {
        let client = offline_client(SyncMode::Running).await;
        let guard = client.pause_sync_scoped().expect("a running engine pauses");
        client.stop_sync().expect("a paused engine can be stopped");
        drop(guard);
        assert_eq!(
            client.sync_mode(),
            SyncMode::Shutdown,
            "the drop must not overwrite a shutdown request"
        );
    }

    #[tokio::test]
    async fn wait_for_sync_resolves_at_once_without_an_engine() {
        let client = offline_client(SyncMode::NotRunning).await;
        assert!(
            client.wait_for_sync().now_or_never().is_some(),
            "no engine holds the status channel open"
        );
    }

    #[tokio::test]
    async fn the_wait_and_the_subscription_end_with_the_engine() {
        let mut client = offline_client(SyncMode::Running).await;
        let (engine, status) = tokio::sync::watch::channel(None);
        client.sync_progress = status;
        let mut subscriber = client.subscribe_sync_status();

        engine.send_replace(None);
        assert!(
            client.wait_for_sync().now_or_never().is_none(),
            "a running engine holds the wait open"
        );
        assert!(
            subscriber.changed().await.is_ok(),
            "the push reaches the subscriber"
        );

        drop(engine);
        assert!(
            client.wait_for_sync().now_or_never().is_some(),
            "the engine returning releases the wait"
        );
        assert!(
            subscriber.changed().await.is_err(),
            "the subscription closes with the session"
        );
    }

    /// HYPOTHESIS: going offline asks the engine to shut down and waits
    /// for it to return, so the engine ends its session between batches.
    /// Falsified if the engine is cancelled before it acts on the request.
    #[tokio::test]
    async fn going_offline_waits_for_the_engine_to_shut_down() {
        let mut client = offline_client(SyncMode::Running).await;
        let sync_mode = client.sync_mode.clone();
        let (shut_down, engine_shut_down) = tokio::sync::oneshot::channel();
        client.sync_handle = Some(tokio::spawn(async move {
            sync_mode
                .subscribe()
                .wait_for(|mode| *mode == SyncMode::Shutdown)
                .await
                .expect("the client holds the handle");
            let _receiver_outlives_the_engine = shut_down.send(());
            Ok(session_without_scanning())
        }));

        client.go_offline().await;

        assert!(
            engine_shut_down.await.is_ok(),
            "the engine saw the shutdown request and returned"
        );
        assert_eq!(
            client.sync_mode(),
            SyncMode::NotRunning,
            "the next session can launch"
        );
        assert!(
            matches!(client.poll_sync(), PollReport::NoHandle),
            "going offline collected the session"
        );
    }

    /// The result of a session that was stopped before it scanned a block.
    fn session_without_scanning() -> SyncResult {
        const NOTHING_SCANNED: u32 = 0;
        SyncResult {
            sync_start_height: H0,
            sync_end_height: H0,
            blocks_scanned: NOTHING_SCANNED,
            sapling_outputs_scanned: NOTHING_SCANNED,
            orchard_outputs_scanned: NOTHING_SCANNED,
            ironwood_outputs_scanned: NOTHING_SCANNED,
            total_outputs_scanned: 0,
            total_outputs: 0,
            nullifier_retrieval_pending: false,
        }
    }
}

#[cfg(test)]
pub mod test {
    use crate::{lightclient::LightClient, wallet::disk::testing::examples};

    /// loads a wallet from example data
    /// turns on the internet tube
    /// and syncs to the present blockchain moment
    pub(crate) async fn sync_example_wallet(
        wallet_case: examples::NetworkSeedVersion,
    ) -> LightClient {
        zl_netutils::ensure_default_crypto_provider();

        let mut lc = wallet_case.load_example_wallet_online().await;

        let sync_result = lc.sync_and_await().await.unwrap();
        tracing::info!(
            "{}",
            crate::perspective::sync_progress::SessionReport::from(sync_result)
        );
        tracing::info!("{:?}", lc.account_balance(zip32::AccountId::ZERO).await);
        lc
    }

    mod testnet {
        use super::{examples, sync_example_wallet};
        /// this is a live sync test. its execution time scales linearly since last updated
        #[ignore = "live chain experiment"]
        #[tokio::test]
        async fn testnet_sync_mskmgdbhotbpetcjwcspgopp() {
            sync_example_wallet(examples::NetworkSeedVersion::Testnet(
                examples::TestnetSeedVersion::MobileShuffle(examples::MobileShuffleVersion::Latest),
            ))
            .await;
        }
        /// this is a live sync test. its execution time scales linearly since last updated
        #[ignore = "live chain experiment"]
        #[tokio::test]
        async fn testnet_sync_cbbhrwiilgbrababsshsmtpr() {
            sync_example_wallet(examples::NetworkSeedVersion::Testnet(
                examples::TestnetSeedVersion::ChimneyBetter(examples::ChimneyBetterVersion::Latest),
            ))
            .await;
        }
    }
    /// this is a live sync test. its execution time scales linearly since last updated
    #[tokio::test]
    #[ignore = "testnet and mainnet tests should be ignored due to increasingly large execution times"]
    async fn mainnet_sync() {
        sync_example_wallet(examples::NetworkSeedVersion::Mainnet(
            examples::MainnetSeedVersion::HotelHumor(examples::HotelHumorVersion::Gf0aaf9347),
        ))
        .await;
    }
}
