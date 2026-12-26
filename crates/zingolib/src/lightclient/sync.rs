//! Sync implementations for [`crate::lightclient::LightClient`] and related types.

use std::pin::Pin;

use futures::FutureExt as _;
use futures::future::{self, MaybeDone};
use pepper_sync::config::SyncConfig;
use pepper_sync::error::{SyncError, SyncModeError, SyncRecoveryObservables};
use pepper_sync::wallet::{SyncMode, SyncModeHandle};
use tokio::task;
use zl_common::blockchain;

use crate::data::PollOutcome;
use crate::netutils;
use crate::wallet::error::WalletError;

use super::LightClient;
use super::SyncReport;
use super::error::LightClientError;

/// A change of mode a consumer requests of the sync engine through [`LightClient::request_sync_mode`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncModeRequest {
    /// Pause a running engine, releasing the wallet lock until it is resumed.
    Pause,
    /// Resume a paused engine.
    Resume,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncSession {
    Idle,
    Running,
    Paused,
    Stopping,
    Finished,
}

type SyncJoinHandle = task::JoinHandle<Result<SyncReport, SyncError<WalletError>>>;

pub(crate) struct SyncTask {
    pub(crate) task: MaybeDone<SyncJoinHandle>,
    pub(crate) requests: SyncModeHandle,
    pub(crate) outcome_discarded: bool,
}

impl SyncTask {
    pub(crate) fn new(task: SyncJoinHandle, requests: SyncModeHandle) -> Self {
        Self {
            task: future::maybe_done(task),
            requests,
            outcome_discarded: false,
        }
    }

    fn has_ended(&self) -> bool {
        match &self.task {
            MaybeDone::Future(task) => task.is_finished(),
            MaybeDone::Done(_) | MaybeDone::Gone => true,
        }
    }

    fn session(&self) -> SyncSession {
        if self.has_ended() {
            return if self.outcome_discarded {
                SyncSession::Idle
            } else {
                SyncSession::Finished
            };
        }
        match self.requests.get() {
            SyncMode::Running => SyncSession::Running,
            SyncMode::Paused => SyncSession::Paused,
            SyncMode::Shutdown | SyncMode::NotRunning => SyncSession::Stopping,
        }
    }

    async fn join(&mut self) -> PollOutcome<SyncReport, SyncError<WalletError>> {
        (&mut self.task).await;
        match Pin::new(&mut self.task).take_output() {
            Some(joined) if !self.outcome_discarded => PollOutcome::from_join(joined),
            Some(_) | None => PollOutcome::NoHandle,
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
        let sync_config = self.stored_sync_config().await;
        self.sync_with_config(sync_config).await
    }

    /// - Takes the wallet's read lock to read the stored sync config.
    /// - Spawns the sync engine as the client's one sync task. The engine reads the chain through `indexer`.
    /// - Replaces the receiver of the sync status.
    pub async fn sync_with_indexer<C>(&mut self, indexer: C) -> Result<(), LightClientError>
    where
        C: Clone
            + netutils::Indexer<TreeState = blockchain::TreeStateReply>
            + netutils::TransparentIndexer
            + Sync
            + Send
            + 'static,
    {
        self.require_no_sync_session()?;
        let sync_config = self.stored_sync_config().await;
        self.launch_sync(indexer, sync_config);
        Ok(())
    }

    /// - Takes the wallet's read lock.
    async fn stored_sync_config(&self) -> SyncConfig {
        self.wallet()
            .read()
            .await
            .wallet_settings
            .sync_config
            .clone()
    }

    fn require_no_sync_session(&self) -> Result<(), LightClientError> {
        match self.sync_session() {
            SyncSession::Idle => Ok(()),
            SyncSession::Finished => Err(LightClientError::SyncResultUncollected),
            SyncSession::Running | SyncSession::Paused => {
                Err(SyncModeError::SyncAlreadyRunning.into())
            }
            SyncSession::Stopping => Err(SyncModeError::SyncStopping.into()),
        }
    }

    /// Launches sync as [`Self::sync`] does, with `sync_config` in place of the wallet's
    /// stored sync config. The stored config is not modified.
    async fn sync_with_config(&mut self, sync_config: SyncConfig) -> Result<(), LightClientError> {
        self.require_no_sync_session()?;
        let client = self
            .require_indexer()?
            .clone()
            .with_vocabulary::<pepper_sync::vocabulary::Zcash>();
        self.launch_sync(client, sync_config);
        Ok(())
    }

    /// - Spawns the sync engine and stores its task as the client's one sync task.
    /// - Replaces the receiver of the sync status.
    fn launch_sync<C>(&mut self, client: C, sync_config: SyncConfig)
    where
        C: Clone
            + netutils::Indexer<TreeState = blockchain::TreeStateReply>
            + netutils::TransparentIndexer
            + Sync
            + Send
            + 'static,
    {
        let (requests, session) = SyncModeHandle::session();
        let chain_type = self.chain_type();
        let wallet = self.wallet().clone();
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
                session,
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
        self.sync_task = Some(SyncTask::new(sync_handle, requests));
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
        if let Some(sync_task) = self.sync_task.as_mut() {
            sync_task.outcome_discarded = true;
            let _mode_before_the_stop = sync_task.requests.stop();
            let _discarded_outcome = sync_task.join().await;
        }
        self.sync_task = None;
    }

    fn sync_requests(&self) -> Option<&SyncModeHandle> {
        self.sync_task
            .as_ref()
            .filter(|sync_task| !sync_task.has_ended())
            .map(|sync_task| &sync_task.requests)
    }

    fn session_mode(&self, ask: fn(&SyncModeHandle) -> SyncMode) -> SyncMode {
        self.sync_requests().map_or(SyncMode::NotRunning, ask)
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
        self.session_mode(SyncModeHandle::get)
    }

    /// Pauses or resumes the sync engine as `request` specifies.
    ///
    /// Fails with [`SyncModeError::SyncNotRunning`] for a pause of an engine that is not running. Fails with
    /// [`SyncModeError::SyncNotPaused`] for a resume of an engine that is not paused.
    pub fn request_sync_mode(&self, request: SyncModeRequest) -> Result<(), SyncModeError> {
        match request {
            SyncModeRequest::Pause => match self.session_mode(SyncModeHandle::pause) {
                SyncMode::Running => Ok(()),
                SyncMode::NotRunning | SyncMode::Paused | SyncMode::Shutdown => {
                    Err(SyncModeError::SyncNotRunning)
                }
            },
            SyncModeRequest::Resume => match self.session_mode(SyncModeHandle::resume) {
                SyncMode::Paused => Ok(()),
                SyncMode::NotRunning | SyncMode::Running | SyncMode::Shutdown => {
                    Err(SyncModeError::SyncNotPaused)
                }
            },
        }
    }

    /// Stop the sync engine after the next batch is scanned.
    ///
    /// Returns an error if sync is not running.
    pub fn stop_sync(&self) -> Result<(), SyncModeError> {
        match self.session_mode(SyncModeHandle::stop) {
            SyncMode::NotRunning => Err(SyncModeError::SyncNotRunning),
            SyncMode::Running | SyncMode::Paused | SyncMode::Shutdown => Ok(()),
        }
    }

    pub fn sync_session(&self) -> SyncSession {
        self.sync_task
            .as_ref()
            .map_or(SyncSession::Idle, SyncTask::session)
    }

    /// - Removes the sync task from the client when the task has ended.
    pub fn poll_sync(&mut self) -> PollOutcome<SyncReport, SyncError<WalletError>> {
        let Some(sync_task) = self.sync_task.as_mut() else {
            return PollOutcome::NoHandle;
        };
        let Some(outcome) = sync_task.join().now_or_never() else {
            return if sync_task.outcome_discarded {
                PollOutcome::NoHandle
            } else {
                PollOutcome::NotReady
            };
        };
        self.sync_task = None;
        outcome
    }

    pub async fn wait_for_sync(&self) {
        let Some(sync_task) = self.sync_task.as_ref() else {
            return;
        };
        let _handle_dropped = sync_task
            .requests
            .subscribe()
            .wait_for(|mode| *mode == SyncMode::NotRunning)
            .await
            .is_err();
        while !sync_task.has_ended() {
            task::yield_now().await;
        }
    }

    /// Awaits until sync has successfully completed or failed.
    /// Returns [`pepper_sync::sync::SyncReport`] if successful.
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
    pub async fn await_sync(&mut self) -> Result<SyncReport, LightClientError> {
        let Some(sync_task) = self.sync_task.as_mut() else {
            return Err(LightClientError::SyncNotRunning);
        };
        let outcome = sync_task.join().await;
        self.sync_task = None;
        let result = match outcome {
            PollOutcome::Ready(result) => result.map_err(LightClientError::SyncError),
            PollOutcome::Panicked(text) => return Err(LightClientError::SyncPanicked(text)),
            PollOutcome::NoHandle => return Err(LightClientError::SyncNotRunning),
            PollOutcome::NotReady => {
                unreachable!("SyncTask::join returns only after the task has ended")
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
    pub async fn sync_and_await(&mut self) -> Result<SyncReport, LightClientError> {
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
    pub async fn sync_to_tip_and_await(&mut self) -> Result<SyncReport, LightClientError> {
        self.shutdown_sync().await;
        let mut sync_config = self.stored_sync_config().await;
        sync_config.shutdown_on_completion = true;
        self.sync_with_config(sync_config).await?;
        self.await_sync().await
    }

    /// Calls [`crate::lightclient::LightClient::rescan`] and then [`crate::lightclient::LightClient::await_sync`].
    pub async fn rescan_and_await(&mut self) -> Result<SyncReport, LightClientError> {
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
    /// [`SyncModeError::SyncStopping`] and the caller should await
    /// shutdown first.
    pub(crate) fn pause_sync_scoped(&self) -> Result<SyncPauseGuard, SyncModeError> {
        let Some(requests) = self.sync_requests() else {
            return Ok(SyncPauseGuard { resume: None });
        };
        loop {
            let resume = match requests.get() {
                SyncMode::Running => {
                    if requests.pause() != SyncMode::Running {
                        // The engine changed state between the read and the
                        // exchange; reclassify from the fresh mode.
                        continue;
                    }
                    Some(requests.clone())
                }
                SyncMode::Paused | SyncMode::NotRunning => None,
                SyncMode::Shutdown => return Err(SyncModeError::SyncStopping),
            };
            return Ok(SyncPauseGuard { resume });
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
            PollOutcome::Ready(Err(e)) => {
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
pub(crate) struct SyncPauseGuard {
    resume: Option<SyncModeHandle>,
}

impl SyncPauseGuard {
    /// Cancels the restore-on-drop: the engine stays exactly as the guard
    /// held it, so a pause taken by [`LightClient::pause_sync_scoped`] persists
    /// past the guard. Crate-internal on purpose, since the public contract
    /// remains "drop restores the prior mode". Only the shipped
    /// `resume_sync: false` protocol needs to keep an engine paused for the
    /// caller to resume later.
    pub(crate) fn disarm(mut self) {
        self.resume = None;
    }
}

impl Drop for SyncPauseGuard {
    fn drop(&mut self) {
        if let Some(requests) = self.resume.as_ref() {
            // Resume only if the engine is still paused: a stop_sync issued
            // while the guard was held must win over the resume.
            let _ignore_raced_transition = requests.resume();
        }
    }
}

#[cfg(test)]
mod tests {
    use futures::FutureExt as _;
    use pepper_sync::error::SyncModeError;
    use pepper_sync::wallet::{SyncMode, SyncModeHandle};
    use zcash_protocol::consensus::H0;

    use super::{SyncJoinHandle, SyncSession, SyncTask};
    use crate::data::PollOutcome;
    use crate::lightclient::error::LightClientError;
    use crate::lightclient::{LightClient, SyncReport};
    use crate::testutils::synthetic_wallet::SyntheticWalletBuilder;

    /// An offline client whose sync mode the tests drive directly.
    /// No engine runs, so every observed transition is the guard's own.
    async fn offline_client(mode: SyncMode) -> LightClient {
        let wallet = SyntheticWalletBuilder::new(
            crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
        )
        .build();
        let mut client = LightClient::new_for_test(wallet).await;
        if mode != SyncMode::NotRunning {
            client.sync_task = Some(sync_task(mode, tokio::spawn(std::future::pending())));
        }
        client
    }

    fn sync_task(mode: SyncMode, task: SyncJoinHandle) -> SyncTask {
        SyncTask::new(task, SyncModeHandle::without_an_engine_for_test(mode))
    }

    async fn returned_task() -> SyncJoinHandle {
        let returned = tokio::spawn(async { Ok(session_without_scanning()) });
        while !returned.is_finished() {
            tokio::task::yield_now().await;
        }
        returned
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
    async fn a_client_reads_its_session_from_its_sync_task() {
        let mut client = offline_client(SyncMode::NotRunning).await;
        assert_eq!(client.sync_session(), SyncSession::Idle);

        for (mode, session) in [
            (SyncMode::Running, SyncSession::Running),
            (SyncMode::Paused, SyncSession::Paused),
            (SyncMode::Shutdown, SyncSession::Stopping),
            (SyncMode::NotRunning, SyncSession::Stopping),
        ] {
            client.sync_task = Some(sync_task(mode, tokio::spawn(std::future::pending())));
            assert_eq!(client.sync_session(), session, "{mode:?} over a live task");
        }

        let mut returned = sync_task(SyncMode::NotRunning, returned_task().await);
        assert_eq!(returned.session(), SyncSession::Finished);
        returned.outcome_discarded = true;
        assert_eq!(returned.session(), SyncSession::Idle);
    }

    #[tokio::test]
    async fn a_launch_over_a_held_session_is_refused_with_the_state_of_that_session() {
        let mut returned = offline_client(SyncMode::NotRunning).await;
        returned.sync_task = Some(sync_task(SyncMode::NotRunning, returned_task().await));
        let mut returning = offline_client(SyncMode::NotRunning).await;
        returning.sync_task = Some(sync_task(
            SyncMode::NotRunning,
            tokio::spawn(std::future::pending()),
        ));
        let running = offline_client(SyncMode::Running).await;
        let paused = offline_client(SyncMode::Paused).await;
        let stopping = offline_client(SyncMode::Shutdown).await;
        for mut client in [returned, returning, running, paused, stopping] {
            let session = client.sync_session();

            let launched = client.sync().await;

            let refused_with_the_state = match session {
                SyncSession::Finished => {
                    matches!(launched, Err(LightClientError::SyncResultUncollected))
                }
                SyncSession::Running | SyncSession::Paused => matches!(
                    launched,
                    Err(LightClientError::SyncModeError(
                        SyncModeError::SyncAlreadyRunning
                    ))
                ),
                SyncSession::Stopping => matches!(
                    launched,
                    Err(LightClientError::SyncModeError(SyncModeError::SyncStopping))
                ),
                SyncSession::Idle => false,
            };
            assert!(
                refused_with_the_state,
                "session {session:?} answered {launched:?}"
            );
            assert_eq!(
                client.sync_session(),
                session,
                "the refused launch leaves the session as it found it"
            );
        }
    }

    #[tokio::test]
    async fn shutdown_sync_returns_when_the_engine_has_already_returned() {
        let mut client = offline_client(SyncMode::NotRunning).await;
        client.sync_task = Some(sync_task(SyncMode::NotRunning, returned_task().await));

        client.shutdown_sync().await;

        assert!(client.sync_task.is_none());
        assert_eq!(client.sync_mode(), SyncMode::NotRunning);
    }

    #[tokio::test]
    async fn a_dropped_shutdown_keeps_the_task_and_discards_its_outcome() {
        let mut client = offline_client(SyncMode::Running).await;

        let dropped = tokio::time::timeout(std::time::Duration::ZERO, client.shutdown_sync()).await;

        assert!(dropped.is_err(), "the stand-in task never returns");
        assert_eq!(client.sync_session(), SyncSession::Stopping);
        assert!(matches!(client.poll_sync(), PollOutcome::NoHandle));
        assert!(
            client.sync_task.is_some(),
            "the client still holds the task of the engine that shuts down"
        );
    }

    #[tokio::test]
    async fn await_sync_reports_no_session_for_a_discarded_outcome() {
        let mut client = offline_client(SyncMode::NotRunning).await;
        let mut returned = sync_task(SyncMode::NotRunning, returned_task().await);
        returned.outcome_discarded = true;
        client.sync_task = Some(returned);

        let awaited = client.await_sync().await;

        assert!(matches!(awaited, Err(LightClientError::SyncNotRunning)));
        assert!(client.sync_task.is_none());
    }

    #[tokio::test]
    async fn a_dropped_sync_to_tip_discards_the_outcome_of_the_session_it_stops() {
        let mut client = offline_client(SyncMode::Running).await;

        let dropped =
            tokio::time::timeout(std::time::Duration::ZERO, client.sync_to_tip_and_await()).await;

        assert!(dropped.is_err(), "the stand-in task never returns");
        assert!(matches!(client.poll_sync(), PollOutcome::NoHandle));
        assert!(
            client
                .sync_task
                .as_ref()
                .is_some_and(|sync_task| sync_task.outcome_discarded)
        );
    }

    #[tokio::test]
    async fn wait_for_sync_returns_only_when_the_outcome_is_collectable() {
        let mut client = offline_client(SyncMode::NotRunning).await;
        let (end_the_task, task_may_end) = tokio::sync::oneshot::channel::<()>();
        let (requests, session) = SyncModeHandle::session();
        client.sync_task = Some(SyncTask::new(
            tokio::spawn(async move {
                let _sender_dropped = task_may_end.await;
                drop(session);
                Ok(session_without_scanning())
            }),
            requests,
        ));
        assert!(
            client.wait_for_sync().now_or_never().is_none(),
            "the task has not ended"
        );

        drop(end_the_task);
        client.wait_for_sync().await;

        assert_eq!(client.sync_session(), SyncSession::Finished);
        assert_eq!(client.sync_mode(), SyncMode::NotRunning);
        assert!(matches!(client.poll_sync(), PollOutcome::Ready(Ok(_))));
        assert!(client.sync_task.is_none());
    }

    #[tokio::test]
    async fn a_request_to_a_task_that_has_ended_is_refused_as_not_running() {
        let mut client = offline_client(SyncMode::NotRunning).await;
        client.sync_task = Some(sync_task(SyncMode::Running, returned_task().await));

        assert_eq!(client.sync_mode(), SyncMode::NotRunning);
        assert!(matches!(
            client.stop_sync(),
            Err(SyncModeError::SyncNotRunning)
        ));
        assert!(matches!(
            client.request_sync_mode(super::SyncModeRequest::Pause),
            Err(SyncModeError::SyncNotRunning)
        ));
    }

    #[tokio::test]
    async fn a_stop_reaches_the_session_while_a_wait_borrows_the_client() {
        let mut client = offline_client(SyncMode::NotRunning).await;
        let (requests, session) = SyncModeHandle::session();
        let sync_mode = requests.clone();
        client.sync_task = Some(SyncTask::new(
            tokio::spawn(async move {
                let _handle_dropped = sync_mode
                    .subscribe()
                    .wait_for(|mode| *mode == SyncMode::Shutdown)
                    .await
                    .is_err();
                drop(session);
                Ok(session_without_scanning())
            }),
            requests,
        ));

        let ((), stopped) = tokio::join!(client.wait_for_sync(), async { client.stop_sync() });

        assert!(matches!(stopped, Ok(())));
        assert_eq!(client.sync_session(), SyncSession::Finished);
        assert!(matches!(client.poll_sync(), PollOutcome::Ready(Ok(_))));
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
        let mut client = offline_client(SyncMode::NotRunning).await;
        let (engine, status) = tokio::sync::watch::channel(None);
        client.sync_progress = status;
        let mut subscriber = client.subscribe_sync_status();
        let (stop_the_engine, engine_stopped) = tokio::sync::oneshot::channel::<()>();
        let (requests, session) = SyncModeHandle::session();
        client.sync_task = Some(SyncTask::new(
            tokio::spawn(async move {
                let _sender_dropped = engine_stopped.await;
                drop(session);
                Ok(session_without_scanning())
            }),
            requests,
        ));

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
        drop(stop_the_engine);
        client.wait_for_sync().await;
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
        let mut client = offline_client(SyncMode::NotRunning).await;
        let (requests, session) = SyncModeHandle::session();
        let sync_mode = requests.clone();
        let (shut_down, engine_shut_down) = tokio::sync::oneshot::channel();
        client.sync_task = Some(SyncTask::new(
            tokio::spawn(async move {
                sync_mode
                    .subscribe()
                    .wait_for(|mode| *mode == SyncMode::Shutdown)
                    .await
                    .expect("the client holds the handle");
                let _receiver_outlives_the_engine = shut_down.send(());
                drop(session);
                Ok(session_without_scanning())
            }),
            requests,
        ));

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
            matches!(client.poll_sync(), PollOutcome::NoHandle),
            "going offline collected the session"
        );
    }

    /// The result of a session that was stopped before it scanned a block.
    fn session_without_scanning() -> SyncReport {
        const NOTHING_SCANNED: u32 = 0;
        SyncReport {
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
