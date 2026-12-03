//! Mixnet Mode toggle (ADR 0011, consumption model A). Enabling spawns the
//! bundled `nym-proxy` child process. Disabling shuts it down. The mode
//! reflects the transport slot's state, and nakednet is reachable only by a
//! deliberate disable, never as a silent fallback: a session that never
//! enabled the mixnet, or whose enable failed, is `Unattached` and refuses.

#![forbid(unsafe_code)]

use super::error::LightClientError;
use super::{LightClient, MixnetPriceFetch};
use crate::mixnet::roles;

/// Sends one request to each price source and completes on the first quote.
#[cfg(feature = "nym")]
pub(crate) struct PriceRun {
    /// The pools this run takes its transport from and returns it to.
    pools: std::sync::Arc<crate::mixnet::pools::Pools>,
}

#[cfg(feature = "nym")]
impl crate::mixnet::speed::SpeedPrioritized for PriceRun {
    type Target = crate::price::PriceSource;
    type Response = (
        crate::price::PriceSource,
        Result<zl_common::price::Price, crate::price::PriceError>,
    );

    fn log_label(&self) -> &'static str {
        "price run"
    }

    fn targets(&self) -> Vec<Self::Target> {
        crate::price::RACED_SOURCES.to_vec()
    }

    async fn request(
        &self,
        dial: zl_netutils::conduit::ConduitDial,
        target: Self::Target,
    ) -> Self::Response {
        let response = crate::price::get_source_price(
            target,
            &dial,
            target.url(),
            crate::price::REQUEST_TIMEOUT,
            crate::price::CONNECT_TIMEOUT,
        )
        .await;
        (target, response)
    }

    fn is_complete(&self, responses: &[Self::Response]) -> bool {
        crate::mixnet::speed::SpeedPrioritized::has_response(self, responses)
    }

    fn has_response(&self, responses: &[Self::Response]) -> bool {
        responses.iter().any(|(_, response)| response.is_ok())
    }

    fn acquire(
        &self,
    ) -> impl std::future::Future<
        Output = Result<
            (crate::mixnet::speed::Member, std::net::SocketAddr),
            crate::mixnet::acquire::TransportError,
        >,
    > + Send {
        crate::mixnet::fetch::acquire_fetch_client(self.pools.clone())
    }

    fn release(&self, used: crate::mixnet::speed::Member) {
        crate::mixnet::fetch::close_with_health(
            &self.pools,
            used,
            crate::mixnet::pools::exit_pool::ExitNodeHealthVerdict::EpochProven,
        );
    }

    fn mark_exit_failed(&self, failed: crate::mixnet::speed::Member) {
        tracing::warn!(
            "price run: no price source responded through exit {}, marking it failed",
            failed.node()
        );
        crate::mixnet::fetch::close_with_health(
            &self.pools,
            failed,
            crate::mixnet::pools::exit_pool::ExitNodeHealthVerdict::Failed,
        );
    }
}

/// Replaces the slot's contents under its lock, yielding what it held.
fn swap_slot(
    slot: &std::sync::Arc<std::sync::Mutex<crate::mixnet::MixnetSlot>>,
    next: crate::mixnet::MixnetSlot,
) -> crate::mixnet::MixnetSlot {
    std::mem::replace(&mut *slot.lock().expect("mixnet slot mutex"), next)
}

/// Publishes the slot's settled state into `status`, read under one lock.
fn publish_slot(
    slot: &std::sync::Arc<std::sync::Mutex<crate::mixnet::MixnetSlot>>,
    status: &crate::mixnet::driver::StatusPublisher,
) {
    let guarded = slot.lock().expect("mixnet slot mutex");
    // The evidenced constructor keeps only what the mode offers, so the
    // condemned dip publishes no stale address and a latched death crosses
    // whole for subscribers to render its typed story.
    status.send_replace(crate::mixnet::MixnetStatus::evidenced(
        guarded.mode(),
        guarded.socks5_addr(),
        guarded.exits(),
        guarded.death_report(),
    ));
}

/// Forwards a settled birth's later transitions from its birth channel into
/// the session channel, ending when the client's driver drops its publisher.
fn forward_client_transitions(
    birth_channel: &crate::mixnet::driver::StatusPublisher,
    session: &crate::mixnet::driver::StatusPublisher,
) {
    let mut future_transitions = birth_channel.subscribe();
    let session = std::sync::Arc::clone(session);
    tokio::spawn(async move {
        while future_transitions.changed().await.is_ok() {
            let status = future_transitions.borrow_and_update().clone();
            session.send_replace(status);
        }
    });
}

/// Installs the failover's replacement only while the slot still holds the
/// condemned client whose enable it continues, refusing when consent
/// changed shape mid-birth.
// The Err carries the refused client back to its caller for teardown, one
// move that never rides an error chain, so its size costs nothing.
#[allow(clippy::result_large_err)]
fn install_failover_client(
    slot: &std::sync::Arc<std::sync::Mutex<crate::mixnet::MixnetSlot>>,
    client: crate::mixnet::StandingClient,
) -> Result<crate::mixnet::MixnetSlot, crate::mixnet::StandingClient> {
    let mut guarded = slot.lock().expect("mixnet slot mutex");
    match &*guarded {
        crate::mixnet::MixnetSlot::Attached(current) if current.is_condemned() => Ok(
            std::mem::replace(&mut *guarded, crate::mixnet::MixnetSlot::Attached(client)),
        ),
        _ => Err(client),
    }
}

/// Installs a rotation's replacement only while the slot still holds the
/// healthy client the rotation set out to replace, refusing when a failover
/// or a teardown reached the slot first.
// The exact complement of `install_failover_client`: that path requires a
// condemned incumbent and this one requires an uncondemned one, so a
// rotation and a failover racing the same slot cannot both install.
#[allow(clippy::result_large_err)]
fn install_rotated_client(
    slot: &std::sync::Arc<std::sync::Mutex<crate::mixnet::MixnetSlot>>,
    client: crate::mixnet::StandingClient,
) -> Result<crate::mixnet::MixnetSlot, crate::mixnet::StandingClient> {
    let mut guarded = slot.lock().expect("mixnet slot mutex");
    match &*guarded {
        crate::mixnet::MixnetSlot::Attached(current) if !current.is_condemned() => Ok(
            std::mem::replace(&mut *guarded, crate::mixnet::MixnetSlot::Attached(client)),
        ),
        _ => Err(client),
    }
}

/// Builds the Standing Client a birth installs, its proof deadline set to
/// the earliest feasible ProofAcquisition moment: one epoch from a probed
/// birth's own answer, or the stale observation's original expiry for a
/// trusting birth.
fn standing_client_from_birth(
    birth: crate::mixnet::pools::ProvenBirth,
) -> crate::mixnet::StandingClient {
    use crate::mixnet::pools::Proof;

    let proof = birth.proof;
    let client = crate::mixnet::StandingClient::new(
        birth.transport,
        Some(birth.lease),
        matches!(proof, Proof::Earned { .. }),
    );
    // An inherited proof carries its own deadline, so the watchdog fires
    // when the observation the birth trusted ages out rather than an epoch
    // from now.
    if let Proof::Inherited { proven_until } = proof {
        client.set_proof_deadline(proven_until);
    }
    client
}

/// One ProofAcquisition over the Standing Client: adjudicate `evidence`
/// about its exit, promoting on an answer and, on silence, convicting the
/// exit and running the two-layer failover — Bootstrapping while a
/// replacement births, Died latched when every birth exhausts.
async fn adjudicate_standing_proof(
    slot: std::sync::Arc<std::sync::Mutex<crate::mixnet::MixnetSlot>>,
    pools: std::sync::Arc<crate::mixnet::pools::Pools>,
    status: crate::mixnet::driver::StatusPublisher,
    evidence: zl_netutils::sentinel::ExitEvidence,
) {
    // Read the client's facts under a brief lock; never hold it across an
    // await.
    let (node, convicted) = {
        let guarded = slot.lock().expect("mixnet slot mutex");
        let crate::mixnet::MixnetSlot::Attached(client) = &*guarded else {
            return;
        };
        if evidence.proves_the_exit() {
            client.note_round_trip();
            let refreshed = client.exit_node().cloned();
            drop(guarded);
            if let Some(node) = refreshed {
                pools.remember(
                    node,
                    crate::mixnet::pools::exit_pool::ExitNodeHealthVerdict::EpochProven,
                );
            }
            publish_slot(&slot, &status);
            return;
        }
        (client.exit_node().cloned(), client.condemn())
    };
    if !convicted {
        // Another adjudication already owns the failover.
        return;
    }
    if let Some(node) = node {
        pools.remember(
            node,
            crate::mixnet::pools::exit_pool::ExitNodeHealthVerdict::Failed,
        );
    }
    // The ruled Bootstrapping dip: the session cannot truthfully claim
    // readiness while the replacement births.
    publish_slot(&slot, &status);
    let Some(acquirer) = pools.acquirer() else {
        // An attached session cannot rebirth locally; the loss surfaces to
        // the host as Died, per the two-layer ruling's exhaustion arm.
        if let crate::mixnet::MixnetSlot::Attached(client) =
            &*slot.lock().expect("mixnet slot mutex")
        {
            client.forsake(zl_netutils::diag::NetOpFailure::message(
                zl_netutils::diag::NetOpStage::RouteResolution,
                "the attached transport",
                "the exit failed under an attached session, which cannot \
                 rebirth its transport locally",
            ));
        }
        publish_slot(&slot, &status);
        return;
    };
    match pools.acquire_replacement(acquirer.as_ref()).await {
        Ok(birth) => {
            let birth_channel = std::sync::Arc::clone(&birth.lifecycle);
            let client = standing_client_from_birth(birth);
            match install_failover_client(&slot, client) {
                Ok(replaced) => {
                    // The replacement's candidate churn stayed on its birth
                    // channel; its settled transitions reach the session's
                    // subscribers from here on.
                    forward_client_transitions(&birth_channel, &status);
                    publish_slot(&slot, &status);
                    if let crate::mixnet::MixnetSlot::Attached(old) = replaced {
                        // The replacement is installed, so the session is
                        // whole; the outgoing client keeps its transport
                        // open only for work already dialed through it.
                        old.retire().await;
                    }
                }
                Err(refused) => {
                    // Consent changed shape mid-birth: the enable this
                    // failover continues is gone, so the replacement dies
                    // unused and its lease recycles.
                    refused.stop().await;
                }
            }
        }
        Err(exhausted) => {
            log::warn!("the standing client's failover exhausted: {exhausted}");
            if let crate::mixnet::MixnetSlot::Attached(client) =
                &*slot.lock().expect("mixnet slot mutex")
            {
                client.forsake(zl_netutils::diag::NetOpFailure::from_error(
                    zl_netutils::diag::NetOpStage::RouteResolution,
                    "the session's exit census",
                    &exhausted,
                ));
            }
            publish_slot(&slot, &status);
        }
    }
}

/// Runs one ProofAcquisition end to end: the arbiter Sentinel exchange
/// dialed into the Standing Client's tunnel, then the adjudication.
async fn run_proof_acquisition(
    slot: std::sync::Arc<std::sync::Mutex<crate::mixnet::MixnetSlot>>,
    pools: std::sync::Arc<crate::mixnet::pools::Pools>,
    status: crate::mixnet::driver::StatusPublisher,
) {
    let socks5 = {
        let guarded = slot.lock().expect("mixnet slot mutex");
        match &*guarded {
            crate::mixnet::MixnetSlot::Attached(client) if !client.is_condemned() => {
                match client.proxy().socks5_addr() {
                    Some(addr) => addr,
                    None => return,
                }
            }
            _ => return,
        }
    };
    let evidence =
        zl_netutils::sentinel::probe_sentinel(socks5, zl_netutils::time::SENTINEL_BUDGET).await;
    adjudicate_standing_proof(slot, pools, status, evidence).await;
}

/// The expiry watchdog: sleeps until the Standing Client's proof deadline,
/// fires a new ProofAcquisition at that earliest feasible moment, follows
/// replacement clients in the slot until the slot empties, and parks on the
/// status channel whenever an acquisition leaves a lapsed deadline
/// unadvanced.
async fn standing_proof_watchdog(
    slot: std::sync::Arc<std::sync::Mutex<crate::mixnet::MixnetSlot>>,
    pools: std::sync::Arc<crate::mixnet::pools::Pools>,
    status: crate::mixnet::driver::StatusPublisher,
) {
    let mut wake = status.subscribe();
    loop {
        let deadline = {
            let guarded = slot.lock().expect("mixnet slot mutex");
            match &*guarded {
                crate::mixnet::MixnetSlot::Attached(client) => client.proof_deadline(),
                _ => return,
            }
        };
        tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
        let due = {
            let guarded = slot.lock().expect("mixnet slot mutex");
            match &*guarded {
                crate::mixnet::MixnetSlot::Attached(client) => {
                    // A round trip may have moved the deadline while we
                    // slept; only a still-lapsed proof is due.
                    client.proof_deadline() <= std::time::Instant::now()
                }
                _ => return,
            }
        };
        if due {
            run_proof_acquisition(slot.clone(), pools.clone(), status.clone()).await;
            // Mark the channel seen before the progress read, so an install
            // landing after the read still wakes the park below.
            wake.borrow_and_update();
            let advanced = {
                let guarded = slot.lock().expect("mixnet slot mutex");
                match &*guarded {
                    crate::mixnet::MixnetSlot::Attached(client) => {
                        client.proof_deadline() > deadline
                    }
                    _ => return,
                }
            };
            // An acquisition that could not act — a condemned client
            // mid-failover, a forsaken exhaustion, an address-less proxy —
            // left the lapsed deadline in place, and re-arming on it would
            // spin a core until vacate: park until the slot's next
            // published transition instead.
            if !advanced && wake.changed().await.is_err() {
                return;
            }
        }
    }
}

/// One rotation, make-before-break: prove a replacement while the incumbent
/// still serves, install it, then retire the incumbent once the work already
/// dialed through it drains (ADR 0048).
async fn hand_off_standing_client<A>(
    slot: &std::sync::Arc<std::sync::Mutex<crate::mixnet::MixnetSlot>>,
    pools: &std::sync::Arc<crate::mixnet::pools::Pools>,
    status: &crate::mixnet::driver::StatusPublisher,
    acquirer: &A,
) where
    A: crate::mixnet::acquire::TransportAcquirable + ?Sized,
{
    // The replacement births on its own channel and nothing publishes until
    // it is installed, so a rotation is never visible as a bootstrap: the
    // incumbent is serving throughout.
    let birth = match pools.acquire_proven(acquirer).await {
        Ok(birth) => birth,
        Err(exhausted) => {
            // A rotation that cannot prove a replacement is a no-op. The
            // incumbent is healthy, so keeping it costs only the bounded
            // exposure this rotation meant to end.
            log::warn!(
                "a rotation found no proven replacement, so the session keeps its client: {exhausted}"
            );
            return;
        }
    };
    let birth_channel = std::sync::Arc::clone(&birth.lifecycle);
    let client = standing_client_from_birth(birth);
    match install_rotated_client(slot, client) {
        Ok(replaced) => {
            forward_client_transitions(&birth_channel, status);
            publish_slot(slot, status);
            if let crate::mixnet::MixnetSlot::Attached(old) = replaced {
                old.retire().await;
            }
        }
        Err(refused) => {
            // A failover or a teardown reached the slot while the
            // replacement was proving, so the client it would have replaced
            // is already gone; the replacement dies unused and its lease
            // recycles.
            refused.stop().await;
        }
    }
}

/// The rotation watchdog: draws a cadence, waits out the platform's verdict
/// on affording a bootstrap, hands the session to a replacement, and repeats
/// until the slot empties.
async fn standing_rotation_watchdog(
    slot: std::sync::Arc<std::sync::Mutex<crate::mixnet::MixnetSlot>>,
    pools: std::sync::Arc<crate::mixnet::pools::Pools>,
    status: crate::mixnet::driver::StatusPublisher,
) {
    // Asked once before any waiting, so a platform that will never rotate
    // holds no sleeping task for the session's life.
    if let Some(acquirer) = pools.acquirer()
        && matches!(
            crate::mixnet::acquire::TransportAcquirable::rotation_verdict(acquirer.as_ref()),
            crate::mixnet::acquire::RotationVerdict::Never
        )
    {
        return;
    }
    loop {
        // The generator is scoped so no non-Send handle crosses the await.
        let cadence = {
            let mut entropy = rand::rng();
            crate::mixnet::acquire::rotation_interval(&mut entropy)
        };
        tokio::time::sleep(cadence).await;

        let acquirer = loop {
            if !matches!(
                &*slot.lock().expect("mixnet slot mutex"),
                crate::mixnet::MixnetSlot::Attached(_)
            ) {
                return;
            }
            let Some(acquirer) = pools.acquirer() else {
                // An attached session births nothing locally, so it also
                // rotates nothing.
                return;
            };
            // Asked at the moment of acting rather than when the cadence was
            // drawn, because the battery and the foreground state the host
            // weighs are the ones it has now.
            match crate::mixnet::acquire::TransportAcquirable::rotation_verdict(acquirer.as_ref()) {
                crate::mixnet::acquire::RotationVerdict::Now => break acquirer,
                crate::mixnet::acquire::RotationVerdict::Defer(after) => {
                    tokio::time::sleep(after).await
                }
                // A platform can rule rotation out mid-session, and the
                // ruling holds for the rest of it.
                crate::mixnet::acquire::RotationVerdict::Never => return,
            }
        };
        hand_off_standing_client(&slot, &pools, &status, acquirer.as_ref()).await;
    }
}

impl LightClient {
    /// Take whatever transport the slot holds and shut it down, leaving the
    /// `Unattached` that a failed enable also deliberately leaves behind: a
    /// failure must not silently reinstate a prior `SwitchedOff`. The
    /// transmit policy is not this method's to touch.
    pub(super) async fn vacate_mixnet_slot(&mut self) {
        self.exit_pools.clear_acquirer();
        // Boot's unspent conduits go with the session: a teardown before
        // their jobs took them must leave no proxy behind.
        for conduit in self.exit_pools.drain_conduits() {
            conduit.transport.stop().await;
        }
        for watchdog in [&mut self.standing_watchdog, &mut self.rotation_watchdog] {
            if let Some(watchdog) = watchdog.take() {
                watchdog.abort();
            }
        }
        if let Some(acquisition) = self
            .proof_acquisition
            .lock()
            .expect("the proof-acquisition slot is never poisoned")
            .take()
        {
            acquisition.abort();
        }
        if let crate::mixnet::MixnetSlot::Attached(client) =
            swap_slot(&self.mixnet_slot, crate::mixnet::MixnetSlot::Unattached)
        {
            // Stopping the Standing Client recycles its exit's lease by
            // drop after the transport is gone.
            client.stop().await;
        }
    }

    /// Starts the expiry and rotation watchdogs for a freshly installed
    /// Standing Client, replacing any predecessors.
    fn arm_standing_watchdog(&mut self) {
        for watchdog in [&mut self.standing_watchdog, &mut self.rotation_watchdog] {
            if let Some(watchdog) = watchdog.take() {
                watchdog.abort();
            }
        }
        self.standing_watchdog = Some(tokio::spawn(standing_proof_watchdog(
            self.mixnet_slot.clone(),
            self.exit_pools.clone(),
            std::sync::Arc::clone(&self.mixnet_status),
        )));
        // Both watchdogs follow the slot rather than a client, so a rotation
        // or a failover installing a replacement re-arms neither.
        self.rotation_watchdog = Some(tokio::spawn(standing_rotation_watchdog(
            self.mixnet_slot.clone(),
            self.exit_pools.clone(),
            std::sync::Arc::clone(&self.mixnet_status),
        )));
    }

    /// Raises the suspicion that the Standing Client's exit is dead,
    /// spawning a ProofAcquisition whose arbiter probe adjudicates it.
    pub(crate) fn note_standing_exit_suspicion(&self) {
        let mut held = self
            .proof_acquisition
            .lock()
            .expect("the proof-acquisition slot is never poisoned");
        // Single flight: a running acquisition already owns the adjudication,
        // and tracking the handle lets a vacate abort it, so a consent
        // revoked mid-birth is never raced by an untracked task.
        if held.as_ref().is_some_and(|task| !task.is_finished()) {
            return;
        }
        *held = Some(tokio::spawn(run_proof_acquisition(
            self.mixnet_slot.clone(),
            self.exit_pools.clone(),
            std::sync::Arc::clone(&self.mixnet_status),
        )));
    }

    /// ```
    /// use zingolib::config::{ClientConfig, WalletConfig};
    /// use zingolib::lightclient::LightClient;
    /// use zingolib::mixnet::{Indicator, TransportError};
    ///
    /// tokio::runtime::Runtime::new().unwrap().block_on(async {
    ///     let wallet_dir = tempfile::tempdir().unwrap();
    ///     let config = ClientConfig::builder()
    ///         .set_wallet_dir(wallet_dir.path().to_path_buf())
    ///         .set_wallet_config(WalletConfig::MnemonicPhrase {
    ///             mnemonic_phrase: "abandon abandon abandon abandon abandon \
    ///                 abandon abandon abandon abandon abandon abandon abandon \
    ///                 abandon abandon abandon abandon abandon abandon abandon \
    ///                 abandon abandon abandon abandon art"
    ///                 .to_string(),
    ///             no_of_accounts: std::num::NonZeroU32::new(1).unwrap(),
    ///             birthday: 2_000_000,
    ///             wallet_settings: Default::default(),
    ///         })
    ///         .build()
    ///         .unwrap();
    ///     let mut client = LightClient::new(config, true).await.unwrap();
    ///
    ///     // Enabling births the standing client from the binary at the
    ///     // given path; a binary that cannot run refuses typed at the
    ///     // first step (the exit-directory discovery), and the failed
    ///     // enable leaves Unattached — a refusal, never nakednet.
    ///     let missing = std::path::Path::new("/nonexistent/nym-proxy");
    ///     let refused = client.enable_mixnet(missing).await;
    ///     assert!(matches!(
    ///         refused,
    ///         Err(TransportError::DiscoverySpawn(_))
    ///     ));
    ///     assert_eq!(client.read_mixnet_indicator(), Indicator::Unattached);
    /// });
    /// ```
    pub async fn enable_mixnet(
        &mut self,
        binary_path: &std::path::Path,
    ) -> Result<(), crate::mixnet::acquire::TransportError> {
        self.enable_mixnet_from(std::sync::Arc::new(
            crate::mixnet::acquire::Acquirer::Spawned(crate::mixnet::acquire::SpawnedBinary::at(
                binary_path.to_path_buf(),
            )),
        ))
        .await
    }

    /// ```
    /// use zingolib::config::{ClientConfig, WalletConfig};
    /// use zingolib::lightclient::LightClient;
    /// use zingolib::mixnet::acquire::{HostRefusal, HostedTransport, ProxyHosting, RotationVerdict};
    /// use zingolib::mixnet::{ExitNodeId, Indicator, MixnetProxyError, TransportError};
    ///
    /// // A host that declines every request, standing in for the platform
    /// // that owns the proxy where subprocesses are forbidden.
    /// struct DecliningHost;
    ///
    /// impl ProxyHosting for DecliningHost {
    ///     fn discover_exit_nodes(&self) -> Result<Vec<ExitNodeId>, HostRefusal> {
    ///         Err(HostRefusal::Declined {
    ///             detail: "the platform is in low-power mode".to_string(),
    ///         })
    ///     }
    ///
    ///     fn start_transport(
    ///         &self,
    ///         _exit_node: &ExitNodeId,
    ///     ) -> Result<HostedTransport, HostRefusal> {
    ///         Err(HostRefusal::Declined {
    ///             detail: "the platform is in low-power mode".to_string(),
    ///         })
    ///     }
    ///
    ///     // Low power is exactly when a platform declines to spend a
    ///     // bootstrap, so this host holds whatever it has.
    ///     fn rotation_verdict(&self) -> RotationVerdict {
    ///         RotationVerdict::Defer(zingolib::mixnet::mixnet_timing().client_rotation_max)
    ///     }
    /// }
    ///
    /// tokio::runtime::Runtime::new().unwrap().block_on(async {
    ///     let wallet_dir = tempfile::tempdir().unwrap();
    ///     let config = ClientConfig::builder()
    ///         .set_wallet_dir(wallet_dir.path().to_path_buf())
    ///         .set_wallet_config(WalletConfig::MnemonicPhrase {
    ///             mnemonic_phrase: "abandon abandon abandon abandon abandon \
    ///                 abandon abandon abandon abandon abandon abandon abandon \
    ///                 abandon abandon abandon abandon abandon abandon abandon \
    ///                 abandon abandon abandon abandon art"
    ///                 .to_string(),
    ///             no_of_accounts: std::num::NonZeroU32::new(1).unwrap(),
    ///             birthday: 2_000_000,
    ///             wallet_settings: Default::default(),
    ///         })
    ///         .build()
    ///         .unwrap();
    ///     let mut client = LightClient::new(config, true).await.unwrap();
    ///
    ///     // An Indexerless session has nothing for the attach readiness
    ///     // round trip to reach, so the enable refuses before it asks the
    ///     // host for anything (zingo-adrs zingolib/0063).
    ///     let indexerless = client.enable_mixnet_via_host(DecliningHost).await;
    ///     assert!(matches!(
    ///         indexerless,
    ///         Err(TransportError::Proxy(MixnetProxyError::NoSessionIndexer))
    ///     ));
    ///     client
    ///         .set_indexer_uri_lazy("https://indexer.test:443".parse().unwrap())
    ///         .unwrap();
    ///
    ///     // The standing client births from the host instead of a spawned
    ///     // binary; the host's refusal surfaces typed and the failed
    ///     // enable leaves Unattached — a refusal, never nakednet.
    ///     let refused = client
    ///         .enable_mixnet_via_host(DecliningHost)
    ///         .await;
    ///     assert!(matches!(
    ///         refused,
    ///         Err(TransportError::HostRefused(HostRefusal::Declined { .. }))
    ///     ));
    ///     assert_eq!(client.read_mixnet_indicator(), Indicator::Unattached);
    /// });
    /// ```
    pub async fn enable_mixnet_via_host(
        &mut self,
        host: impl crate::mixnet::acquire::ProxyHosting,
    ) -> Result<(), crate::mixnet::acquire::TransportError> {
        let indexer = self
            .connected_indexer_uri()
            .ok_or(crate::mixnet::MixnetProxyError::NoSessionIndexer)?;
        self.enable_mixnet_from(std::sync::Arc::new(
            crate::mixnet::acquire::Acquirer::Hosted(crate::mixnet::acquire::HostedAcquirer {
                provider: crate::mixnet::acquire::HostedProvider::owned_by(host),
                indexer,
            }),
        ))
        .await
    }

    /// Enables Mixnet Mode over `acquirer` by birthing the session's
    /// standing Proven Client — the same trust-or-probe birth every client
    /// gets — narrating on the session channel as the slot owner while the
    /// birth runs on its own channel, holding only the bound exit's lease,
    /// and leaving any failure `Unattached`.
    ///
    /// The enable is the user's consent to the mixnet from the moment it
    /// is asked for, so the transmit policy moves to
    /// [`TransmitPolicy::Mixnet`](crate::mixnet::TransmitPolicy) before the
    /// birth starts: a send during the bootstrap refuses as `Bootstrapping`
    /// rather than travelling a nakednet route the user has just turned
    /// away from. A failed enable restores the policy the user had before,
    /// so a session that chose nakednet keeps sending there after an
    /// attempt that did not take, and a session that never chose it keeps
    /// refusing.
    async fn enable_mixnet_from(
        &mut self,
        acquirer: std::sync::Arc<crate::mixnet::acquire::Acquirer>,
    ) -> Result<(), crate::mixnet::acquire::TransportError> {
        let policy_before = self.transmit_policy();
        self.set_transmit_policy(crate::mixnet::TransmitPolicy::Mixnet);
        self.vacate_mixnet_slot().await;
        // The slot owner alone speaks on the session channel: one
        // Bootstrapping for the whole enable, the settled state after it,
        // and never a candidate's churn.
        self.mixnet_status
            .send_replace(crate::mixnet::MixnetStatus {
                mode: crate::mixnet::Indicator::Bootstrapping,
                socks5_addr: None,
                exits: Vec::new(),
                bootstrap_detail: None,
                death: None,
            });
        match crate::mixnet::roles::prove_role_exits(&self.exit_pools, acquirer.as_ref()).await {
            Ok(role_exits) => {
                let birth = role_exits.indexer;
                self.exit_pools
                    .hold_conduit(roles::Role::PriceFetch, role_exits.price);
                // The Standing Client's later transitions — above all
                // Died — must still reach the session's subscribers.
                forward_client_transitions(&birth.lifecycle, &self.mixnet_status);
                let client = standing_client_from_birth(birth);
                let superseded = swap_slot(
                    &self.mixnet_slot,
                    crate::mixnet::MixnetSlot::Attached(client),
                );
                debug_assert!(matches!(superseded, crate::mixnet::MixnetSlot::Unattached));
                self.exit_pools.set_acquirer(acquirer);
                self.arm_standing_watchdog();
                // The settled slot publishes last so subscribers read the
                // attached state whole.
                self.publish_mixnet_slot_state();
                Ok(())
            }
            Err(error) => {
                // A failed enable leaves Unattached rather than a prior
                // SwitchedOff, and hands the policy back to the user's
                // earlier choice; subscribers must see the settled state.
                self.set_transmit_policy(policy_before);
                self.publish_mixnet_slot_state();
                Err(error)
            }
        }
    }

    /// Records a completed round trip carried by the Standing Client,
    /// promoting stale proof to earned Ready and refreshing the exit's
    /// EpochProven observation.
    pub(crate) fn note_standing_round_trip(&self) {
        let promoted_node = {
            let guarded = self.mixnet_slot.lock().expect("mixnet slot mutex");
            match &*guarded {
                crate::mixnet::MixnetSlot::Attached(client) if client.note_round_trip() => {
                    Some(client.exit_node().cloned())
                }
                _ => None,
            }
        };
        if let Some(node) = promoted_node {
            if let Some(node) = node {
                self.exit_pools.remember(
                    node,
                    crate::mixnet::pools::exit_pool::ExitNodeHealthVerdict::EpochProven,
                );
            }
            // Subscribers watching the session channel see the promotion.
            self.publish_mixnet_slot_state();
        }
    }

    /// ```
    /// use zingolib::config::{ClientConfig, WalletConfig};
    /// use zingolib::lightclient::LightClient;
    /// use zingolib::mixnet::{ExitNodeId, Indicator, MixnetProxyError};
    ///
    /// tokio::runtime::Runtime::new().unwrap().block_on(async {
    ///     let wallet_dir = tempfile::tempdir().unwrap();
    ///     let config = ClientConfig::builder()
    ///         .set_wallet_dir(wallet_dir.path().to_path_buf())
    ///         .set_wallet_config(WalletConfig::MnemonicPhrase {
    ///             mnemonic_phrase: "abandon abandon abandon abandon abandon \
    ///                 abandon abandon abandon abandon abandon abandon abandon \
    ///                 abandon abandon abandon abandon abandon abandon abandon \
    ///                 abandon abandon abandon abandon art"
    ///                 .to_string(),
    ///             no_of_accounts: std::num::NonZeroU32::new(1).unwrap(),
    ///             birthday: 2_000_000,
    ///             wallet_settings: Default::default(),
    ///         })
    ///         .build()
    ///         .unwrap();
    ///     let mut client = LightClient::new(config, true).await.unwrap();
    ///
    ///     // An Indexerless session has nothing for the readiness round
    ///     // trip to reach, so the attach refuses before it parses anything
    ///     // (zingo-adrs zingolib/0063).
    ///     let indexerless = client.attach_mixnet("127.0.0.1:9", &[]).await;
    ///     assert!(matches!(indexerless, Err(MixnetProxyError::NoSessionIndexer)));
    ///     client
    ///         .set_indexer_uri_lazy("https://indexer.test:443".parse().unwrap())
    ///         .unwrap();
    ///
    ///     // An unparseable address refuses typed, leaving Unattached.
    ///     let refused = client.attach_mixnet("not-an-address", &[]).await;
    ///     assert!(matches!(
    ///         refused,
    ///         Err(MixnetProxyError::InvalidAddress { .. })
    ///     ));
    ///     assert_eq!(client.read_mixnet_indicator(), Indicator::Unattached);
    ///
    ///     // Empty `exits` refuses typed before anything is dialed.
    ///     let exitless = client.attach_mixnet("127.0.0.1:9", &[]).await;
    ///     assert!(matches!(exitless, Err(MixnetProxyError::NoExits)));
    ///
    ///     // A well-formed endpoint installs as the Standing Client, and
    ///     // readiness is validated asynchronously: the call returns before
    ///     // any probe, so the mode is not yet Ready.
    ///     let host_drawn = ExitNodeId::parse("host-drawn-exit").unwrap();
    ///     client
    ///         .attach_mixnet("127.0.0.1:9", std::slice::from_ref(&host_drawn))
    ///         .await
    ///         .unwrap();
    ///     assert_ne!(client.read_mixnet_indicator(), Indicator::Ready);
    ///
    ///     // A later attach vacates the standing transport first, so its
    ///     // failure leaves Unattached rather than the prior client.
    ///     client.attach_mixnet("not-an-address", &[]).await.unwrap_err();
    ///     assert_eq!(client.read_mixnet_indicator(), Indicator::Unattached);
    /// });
    /// ```
    ///
    /// Like every enable, the attach is the user's consent to the mixnet
    /// from the moment it is asked for: the transmit policy moves to
    /// [`TransmitPolicy::Mixnet`](crate::mixnet::TransmitPolicy) before the
    /// attach, so a send while the readiness gate runs refuses as
    /// `Bootstrapping` rather than leaking. A refused attach restores the
    /// policy the user had before.
    pub async fn attach_mixnet(
        &mut self,
        socks5_addr: &str,
        exits: &[crate::mixnet::ExitNodeId],
    ) -> Result<(), crate::mixnet::MixnetProxyError> {
        let indexer = self
            .connected_indexer_uri()
            .ok_or(crate::mixnet::MixnetProxyError::NoSessionIndexer)?;
        let policy_before = self.transmit_policy();
        self.set_transmit_policy(crate::mixnet::TransmitPolicy::Mixnet);
        self.vacate_mixnet_slot().await;
        let attached = socks5_addr
            .parse()
            .map_err(|_| crate::mixnet::MixnetProxyError::InvalidAddress {
                addr: socks5_addr.to_string(),
            })
            .and_then(|socks5_addr| {
                crate::mixnet::MixnetProxy::attach(
                    socks5_addr,
                    exits,
                    indexer,
                    std::sync::Arc::clone(&self.mixnet_status),
                )
            });
        match attached {
            Ok(proxy) => {
                // The mobile host drew the attached endpoint's exit outside
                // this session's Exit Pool, so the Standing Client holds no
                // exit_reservation.
                // The attach readiness gate earns the proof end to end, so
                // the hosted Standing Client is born probed.
                let superseded = swap_slot(
                    &self.mixnet_slot,
                    crate::mixnet::MixnetSlot::Attached(crate::mixnet::StandingClient::new(
                        proxy, None, true,
                    )),
                );
                debug_assert!(matches!(superseded, crate::mixnet::MixnetSlot::Unattached));
                self.arm_standing_watchdog();
                Ok(())
            }
            Err(error) => {
                // A refused attach leaves Unattached rather than a prior
                // SwitchedOff, and hands the policy back to the user's
                // earlier choice; subscribers must see the settled state.
                self.set_transmit_policy(policy_before);
                self.publish_mixnet_slot_state();
                Err(error)
            }
        }
    }

    /// Disable Mixnet Mode — the deliberate, per-session choice that alone
    /// reaches [`Indicator::SwitchedOff`](crate::mixnet::Indicator) — shutting
    /// down any running transport. A transport act only: the transmit
    /// policy is untouched, so where a send travels afterwards is the
    /// policy's answer, and the mixnet-only surfaces refuse.
    pub async fn disable_mixnet(&mut self) {
        self.vacate_mixnet_slot().await;
        swap_slot(&self.mixnet_slot, crate::mixnet::MixnetSlot::SwitchedOff);
        self.publish_mixnet_slot_state();
    }

    /// Publish the slot's current state into the session status channel,
    /// called only after a slot transition settles — never mid-replacement —
    /// so subscribers see deliberate states and not the transient unattached
    /// between a vacate and its successor.
    pub(super) fn publish_mixnet_slot_state(&self) {
        publish_slot(&self.mixnet_slot, &self.mixnet_status);
    }

    /// - Under `OptedOutThisSession`, vacates the transport slot and sets
    ///   the session's transmit policy to nakednet.
    /// - Under `ForcedOn` with `Spawn`, resolves the `nym-proxy` path from
    ///   the hints, spawns the child, and blocks until the standing client
    ///   is born proven.
    /// - Under `ForcedOn` with `Attach`, attaches to the host's SOCKS5
    ///   endpoint.
    /// - Publishes the settled slot state to the session status channel.
    pub async fn start_mixnet_session(
        &mut self,
        strategy: crate::mixnet::ProvisionStrategy<'_>,
        policy: crate::mixnet::MixnetStartPolicy,
    ) -> Result<crate::mixnet::SessionStarted, crate::mixnet::SessionStartError> {
        use crate::mixnet;
        match policy {
            mixnet::MixnetStartPolicy::OptedOutThisSession => {
                self.disable_mixnet().await;
                // The opt-out is the user's explicit nakednet consent for
                // this session, so it is the one production act that sets
                // the policy. The price fetch stays mixnet-only regardless.
                self.set_transmit_policy(mixnet::TransmitPolicy::Nakednet);
                Ok(mixnet::SessionStarted::OptedOut)
            }
            mixnet::MixnetStartPolicy::ForcedOn => match strategy {
                mixnet::ProvisionStrategy::Spawn(hints) => {
                    let resolution = mixnet::provision::resolve_proxy_path(&hints);
                    log::info!("mixnet session start: spawning nym-proxy at {resolution}");
                    // The go-online moment is a user act: someone is waiting.
                    match self
                        .enable_mixnet(std::path::Path::new(&resolution.path))
                        .await
                    {
                        Ok(()) => Ok(mixnet::SessionStarted::Spawned { resolution }),
                        Err(source) => Err(mixnet::SessionStartError::Spawn { resolution, source }),
                    }
                }
                mixnet::ProvisionStrategy::Attach { socks5_addr, exits } => self
                    .attach_mixnet(socks5_addr, exits)
                    .await
                    .map(|()| mixnet::SessionStarted::Attached {
                        socks5_addr: socks5_addr.to_string(),
                    })
                    .map_err(|source| mixnet::SessionStartError::Attach {
                        socks5_addr: socks5_addr.to_string(),
                        source,
                    }),
            },
        }
    }

    /// Subscribe to Mixnet Mode — the receiving half of the session's one
    /// status channel — whose keep-only-latest push delivers a typed
    /// [`MixnetStatus`](crate::mixnet::MixnetStatus) snapshot on every
    /// transition, in a receiver independent of this client borrow that
    /// survives enable/disable cycles.
    pub fn subscribe_mixnet_status(
        &self,
    ) -> tokio::sync::watch::Receiver<crate::mixnet::MixnetStatus> {
        self.mixnet_status.subscribe()
    }

    pub fn read_mixnet_indicator(&self) -> crate::mixnet::Indicator {
        self.mixnet_slot.lock().expect("mixnet slot mutex").mode()
    }

    /// The local SOCKS5 address while Mixnet Mode is ready.
    pub fn mixnet_socks5_addr(&self) -> Option<std::net::SocketAddr> {
        self.mixnet_slot
            .lock()
            .expect("mixnet slot mutex")
            .socks5_addr()
    }

    /// The session's conduit while a transport is attached.
    pub fn mixnet_conduit(&self) -> Option<crate::mixnet::MixnetConduit> {
        self.mixnet_slot
            .lock()
            .expect("mixnet slot mutex")
            .conduit()
    }

    /// Switch Mixnet Mode on for a chain-mock test, with the slot reporting
    /// [`Indicator::Ready`](crate::mixnet::Indicator) at `socks5_addr` while
    /// no child, watcher, or probe stands behind it, so the test walks the
    /// same fail-closed route resolver and retry policy a live
    /// Ready session does and the transmit path submits over the mock
    /// indexer's channel without ever dialing the address.
    #[cfg(any(test, feature = "testutils"))]
    pub async fn switch_on_mixnet_for_tests(&mut self, socks5_addr: std::net::SocketAddr) {
        self.attach_mixnet_for_tests(socks5_addr, true).await;
    }

    /// Switch Mixnet Mode on over the SOCKS5 relay at `socks5_addr`, with real mixnet arms.
    #[cfg(any(test, feature = "testutils"))]
    pub async fn switch_on_mixnet_through_for_tests(&mut self, socks5_addr: std::net::SocketAddr) {
        self.attach_mixnet_for_tests(socks5_addr, false).await;
    }

    #[cfg(any(test, feature = "testutils"))]
    async fn attach_mixnet_for_tests(
        &mut self,
        socks5_addr: std::net::SocketAddr,
        mock_arms: bool,
    ) {
        self.vacate_mixnet_slot().await;
        swap_slot(
            &self.mixnet_slot,
            crate::mixnet::MixnetSlot::AttachedForTests {
                socks5_addr,
                conduit: crate::mixnet::MixnetConduit::over(socks5_addr),
                mock_arms,
            },
        );
        // Every slot transition publishes (the one-shared-watch invariant),
        // the stand-in included.
        self.publish_mixnet_slot_state();
        // The stand-in carries the enable's consent act.
        self.set_transmit_policy(crate::mixnet::TransmitPolicy::Mixnet);
    }

    /// The proxy's latest bootstrap progress line while Mixnet Mode is
    /// bootstrapping, so a user interface can narrate the connect race.
    pub fn mixnet_bootstrap_detail(&self) -> Option<String> {
        self.mixnet_slot
            .lock()
            .expect("mixnet slot mutex")
            .proxy()
            .and_then(|proxy| proxy.bootstrap_detail())
    }

    /// Why the transport died, while Mixnet Mode is
    /// [`Indicator::Died`](crate::mixnet::Indicator) and the watcher held a
    /// typed cause: the [`zl_netutils::diag::NetOpFailure`] record naming the
    /// stage, the target, and the cause chain as a vector, so a `died`
    /// verdict carries *why* without anyone parsing prose.
    pub fn mixnet_death_detail(&self) -> Option<zl_netutils::diag::NetOpFailure> {
        self.mixnet_slot
            .lock()
            .expect("mixnet slot mutex")
            .proxy()
            .and_then(|proxy| proxy.death_detail())
    }

    /// The latched death read whole — its moment and, when the watcher held
    /// one, its typed cause — while Mixnet Mode is
    /// [`Indicator::Died`](crate::mixnet::Indicator) and `None` in every
    /// other mode, the moment distinguishing a stale latch from a fresh one
    /// through [`crate::mixnet::DeathReport::age`].
    pub fn mixnet_death_report(&self) -> Option<crate::mixnet::DeathReport> {
        self.mixnet_slot
            .lock()
            .expect("mixnet slot mutex")
            .proxy()
            .and_then(|proxy| proxy.death_report())
    }

    /// Resolve the route of a mixnet-only surface (price-fetch, the liveness
    /// probe): the session's conduit while Mixnet Mode is
    /// [`Indicator::Ready`](crate::mixnet::Indicator::Ready), a typed
    /// refusal in every other state. The transmit policy has no say here.
    pub fn mixnet_only_route(
        &self,
    ) -> Result<crate::mixnet::MixnetConduit, crate::mixnet::MixnetNotReady> {
        crate::mixnet::resolve_mixnet_only_route(
            self.read_mixnet_indicator(),
            self.mixnet_conduit(),
        )
    }

    /// Resolve the route of a transmission under the session's
    /// [`TransmitPolicy`](crate::mixnet::TransmitPolicy): nakednet at once
    /// under the nakednet policy, and under the mixnet policy the conduit
    /// or the refusal [`Self::mixnet_only_route`] would give.
    pub fn send_route(&self) -> Result<crate::mixnet::MixnetRoute, crate::mixnet::MixnetNotReady> {
        crate::mixnet::resolve_send_route(
            self.transmit_policy(),
            self.read_mixnet_indicator(),
            self.mixnet_conduit(),
        )
    }

    /// The session's transmit policy, readable so a consumer can show the
    /// current mode.
    pub fn transmit_policy(&self) -> crate::mixnet::TransmitPolicy {
        if self
            .transmit_over_mixnet
            .load(std::sync::atomic::Ordering::Acquire)
        {
            crate::mixnet::TransmitPolicy::Mixnet
        } else {
            crate::mixnet::TransmitPolicy::Nakednet
        }
    }

    /// Set the session's transmit policy. Takes effect on the next route
    /// resolution, so a transmission already in flight keeps the route it
    /// resolved. Never persisted: every session starts under
    /// [`TransmitPolicy::Mixnet`](crate::mixnet::TransmitPolicy).
    pub fn set_transmit_policy(&self, policy: crate::mixnet::TransmitPolicy) {
        self.transmit_over_mixnet.store(
            policy == crate::mixnet::TransmitPolicy::Mixnet,
            std::sync::atomic::Ordering::Release,
        );
    }

    /// Runs the mixnet liveness probe — concurrent `GetLightdInfo` calls
    /// through the session's SOCKS5 proxy, each appending its outcome to the
    /// cross-session indexer history — against `target`, or against the
    /// Session Indexer when `target` is `None`, with no nakednet leg and a
    /// refusal while the mixnet transport is not ready.
    pub async fn probe_destinations(
        &self,
        target: Option<http::Uri>,
        timeout: std::time::Duration,
    ) -> Result<Vec<crate::mixnet::probe::MixnetProbe>, crate::lightclient::error::LightClientError>
    {
        // The guard lives for the whole probe, so the conduit counts this
        // work as outstanding until every leg has finished.
        let dial = self.mixnet_only_route()?.dial();
        let socks5_addr = dial.socks5();
        // An Indexerless session has nothing to probe, and an indexer outside
        // the exit policy's endpoint shape is refused whether the caller
        // named it or the session holds it, never answered with silence.
        let indexer = target
            .or_else(|| self.connected_indexer_uri())
            .ok_or(crate::lightclient::error::LightClientError::Offline)?;
        if !crate::mixnet::probe::probe_eligible(&indexer) {
            return Err(
                crate::lightclient::error::LightClientError::IneligibleProbeTarget(indexer),
            );
        }
        let probe = crate::mixnet::probe::probe_indexer(
            &indexer,
            socks5_addr,
            timeout,
            &self.indexer_history,
        )
        .await;
        // An answered probe is a completed round trip through the Standing
        // Client, promoting stale proof to earned; an unanswered one raises
        // the suspicion the standing exit is dead, and the arbiter probe
        // adjudicates.
        if probe.leg.outcome.is_ok() {
            self.note_standing_round_trip();
        } else {
            self.note_standing_exit_suspicion();
        }
        Ok(vec![probe])
    }

    /// Fetches the current ZEC price in USD from the first price source that
    /// responds. Runs only over the mixnet (ADR 0011, amendment 2026-09-11).
    pub async fn update_current_price(&self) -> Result<MixnetPriceFetch, LightClientError> {
        let dispatched = std::time::Instant::now();
        let conduit = self.mixnet_only_route()?;
        let dial = conduit.dial();
        let socks5_addr = dial.socks5();

        let run = PriceRun {
            pools: self.exit_pools.clone(),
        };

        let (responses, via_socks5) = if self.exit_pools.acquirer().is_some() {
            let (responses, used) = crate::mixnet::speed::run_speed_prioritized(&run)
                .await
                .map_err(crate::wallet::error::PriceError::Speed)?;
            let dial = used.addr().map(|addr| addr.to_string()).unwrap_or_default();
            crate::mixnet::speed::SpeedPrioritized::release(&run, used);
            (responses, dial)
        } else {
            let conduit = zl_netutils::conduit::MixnetConduit::over(socks5_addr);
            match crate::mixnet::speed::run_batch(&run, &conduit).await {
                crate::mixnet::speed::BatchEnd::Completed(responses)
                | crate::mixnet::speed::BatchEnd::Exhausted(responses) => {
                    (responses, socks5_addr.to_string())
                }
            }
        };
        let raced =
            crate::price::first_quote(responses).map_err(crate::wallet::error::PriceError::from)?;
        Ok(MixnetPriceFetch {
            usd: raced.price.price_usd,
            source: raced.source,
            round_trip: dispatched.elapsed(),
            route: crate::lightclient::PriceFetchRoute::Mixnet { via_socks5 },
        })
    }

    /// Sends an HTTPS GET request to `url` over the mixnet and returns the
    /// status code and the body.
    ///
    /// `url` must be `https` on port 443. `timeout` is the deadline of the
    /// whole call. It includes client creation, which takes about ten seconds.
    /// The call makes one attempt. The caller must check the status, because
    /// an error status is also returned. A session attached to a single host
    /// proxy shares that proxy with wallet traffic.
    ///
    /// # Errors
    ///
    /// Returns [`LightClientError::MixnetNotReady`] if the mixnet is not
    /// ready, and [`LightClientError::MixnetFetch`] for every other failure.
    pub async fn fetch_over_mixnet(
        &self,
        url: http::Uri,
        timeout: std::time::Duration,
    ) -> Result<crate::mixnet::fetch::MixnetFetch, LightClientError> {
        use crate::mixnet::fetch::MixnetFetchError;
        if !crate::mixnet::probe::probe_eligible(&url) {
            return Err(MixnetFetchError::Ineligible(url).into());
        }
        if timeout.is_zero() {
            return Err(MixnetFetchError::ZeroTimeout.into());
        }
        let session_dial = self.mixnet_only_route()?.dial();
        crate::mixnet::fetch::fetch_url(&self.exit_pools, session_dial, &url, timeout)
            .await
            .map_err(LightClientError::from)
    }
}

#[cfg(test)]
mod tests {

    mod price_fetch_contract {
        //! The price-fetch error contract: every failure reaches the API
        //! as a typed [`LightClientError`], and a nakednet leg runs only
        //! with consent. Route refusals pair with `mixnet::route`'s tests;
        //! transport-leg failures are pinned in the `price` module.
        use crate::lightclient::LightClient;
        use crate::lightclient::error::LightClientError;
        use crate::testutils::synthetic_wallet::SyntheticWalletBuilder;

        fn wallet() -> crate::wallet::LightWallet {
            SyntheticWalletBuilder::new(zingo_test_vectors::seeds::HOSPITAL_MUSEUM_SEED).build()
        }

        /// A never-enabled mixnet is a typed refusal, never a nakednet
        /// fallback: the fresh client is `Unattached` (absence is not
        /// consent, ADR 0011 amendment 2026-07-28), and the route pre-flight
        /// runs before any network object is built, so no packet leaves the
        /// process.
        #[tokio::test]
        async fn an_unattached_mixnet_is_a_typed_refusal() {
            let client = LightClient::new_for_test(wallet()).await;

            let error = client
                .update_current_price()
                .await
                .expect_err("no transport was ever enabled, so the mixnet fetch must refuse");
            assert!(
                matches!(
                    error,
                    LightClientError::MixnetNotReady(crate::mixnet::MixnetNotReady::Unattached)
                ),
                "the refusal must be typed, not prose: {error}"
            );
        }

        /// The price fetch is mixnet-only (ADR 0011, amendment 2026-09-11):
        /// a switched-off transport refuses it as the unattached one does,
        /// with no nakednet leg.
        #[tokio::test]
        async fn switched_off_mode_refuses_the_price_fetch() {
            let mut client = LightClient::new_for_test(wallet()).await;
            client.disable_mixnet().await;

            let error = client
                .update_current_price()
                .await
                .expect_err("a switched-off transport must refuse the price fetch");
            assert!(
                matches!(
                    error,
                    LightClientError::MixnetNotReady(crate::mixnet::MixnetNotReady::Unattached)
                ),
                "the refusal must be typed, not prose: {error}"
            );
        }

        /// The transmit policy is a send-only input, so the
        /// nakednet policy never opens a nakednet leg for the price fetch.
        /// Falsified if the fetch under the nakednet policy does anything
        /// but refuse on an unattached transport.
        #[tokio::test]
        async fn the_nakednet_policy_never_reaches_the_price_fetch() {
            let client = LightClient::new_for_test(wallet()).await;
            client.set_transmit_policy(crate::mixnet::TransmitPolicy::Nakednet);

            let error = client
                .update_current_price()
                .await
                .expect_err("the transmit policy must not consent to a nakednet price fetch");
            assert!(
                matches!(
                    error,
                    LightClientError::MixnetNotReady(crate::mixnet::MixnetNotReady::Unattached)
                ),
                "the refusal must be typed, not prose: {error}"
            );
        }

        fn rates_url() -> http::Uri {
            "https://rates.test/latest?base=USD"
                .parse()
                .expect("static uri")
        }

        async fn fetch_refusal(client: &LightClient, url: http::Uri) -> LightClientError {
            client
                .fetch_over_mixnet(url, std::time::Duration::from_secs(5))
                .await
                .expect_err("no transport was ever enabled, so the fetch must refuse")
        }

        /// The consumer fetch runs only over the mixnet.
        #[tokio::test]
        async fn the_consumer_fetch_is_mixnet_only() {
            let unattached = LightClient::new_for_test(wallet()).await;
            unattached.set_transmit_policy(crate::mixnet::TransmitPolicy::Nakednet);
            let mut switched_off = LightClient::new_for_test(wallet()).await;
            switched_off.disable_mixnet().await;

            for client in [&unattached, &switched_off] {
                let error = fetch_refusal(client, rates_url()).await;
                assert!(
                    matches!(
                        error,
                        LightClientError::MixnetNotReady(crate::mixnet::MixnetNotReady::Unattached)
                    ),
                    "the refusal must be typed, not prose: {error}"
                );
            }
        }

        /// A zero timeout is refused before the route is resolved.
        #[tokio::test]
        async fn a_zero_timeout_refuses_before_the_route() {
            let client = LightClient::new_for_test(wallet()).await;

            let error = client
                .fetch_over_mixnet(rates_url(), std::time::Duration::ZERO)
                .await
                .expect_err("a zero timeout must refuse");
            assert!(
                matches!(
                    error,
                    LightClientError::MixnetFetch(
                        crate::mixnet::fetch::MixnetFetchError::ZeroTimeout
                    )
                ),
                "the refusal must report the timeout: {error}"
            );
            assert_eq!(
                error.to_string(),
                crate::mixnet::fetch::MixnetFetchError::ZeroTimeout.to_string(),
                "the wrapper adds no text of its own"
            );
        }

        /// A URL that the exit policy does not allow is refused before the route
        /// is resolved.
        #[tokio::test]
        async fn a_url_the_exit_policy_rejects_refuses_before_the_route() {
            let client = LightClient::new_for_test(wallet()).await;
            let url: http::Uri = "http://rates.test/latest".parse().expect("static uri");

            let error = fetch_refusal(&client, url).await;
            assert!(
                matches!(
                    error,
                    LightClientError::MixnetFetch(
                        crate::mixnet::fetch::MixnetFetchError::Ineligible(_)
                    )
                ),
                "the refusal must report the url: {error}"
            );
        }

        /// A deliberate disable on a fresh, never-enabled client lands
        /// SwitchedOff rather than Unattached, and both resolvers read it
        /// as a missing transport.
        #[tokio::test]
        async fn disable_before_any_enable_lands_switched_off() {
            let mut client = LightClient::new_for_test(wallet()).await;
            assert_eq!(
                client.read_mixnet_indicator(),
                crate::mixnet::Indicator::Unattached
            );

            client.disable_mixnet().await;

            assert_eq!(
                client.read_mixnet_indicator(),
                crate::mixnet::Indicator::SwitchedOff
            );
            assert_eq!(
                client.mixnet_only_route().err(),
                Some(crate::mixnet::MixnetNotReady::Unattached)
            );
            assert_eq!(
                client.send_route().err(),
                Some(crate::mixnet::MixnetNotReady::Unattached)
            );
        }
    }

    mod transmit_policy {
        //! The session's transmit policy (ADR 0011, amendment 2026-09-11):
        //! the consumer's per-session choice of where a transaction
        //! travels, readable, flippable through `&self`, and reaching the
        //! send route alone. The state by policy matrix is pinned in
        //! `mixnet::route`; these pin the client's wiring of it.
        use crate::lightclient::LightClient;
        use crate::mixnet::{MixnetNotReady, MixnetRoute, TransmitPolicy};
        use crate::testutils::synthetic_wallet::SyntheticWalletBuilder;

        fn wallet() -> crate::wallet::LightWallet {
            SyntheticWalletBuilder::new(zingo_test_vectors::seeds::HOSPITAL_MUSEUM_SEED).build()
        }

        #[tokio::test]
        async fn every_session_starts_under_the_mixnet_policy() {
            let client = LightClient::new_for_test(wallet()).await;
            assert_eq!(client.transmit_policy(), TransmitPolicy::Mixnet);
        }

        #[tokio::test]
        async fn the_policy_flips_while_the_client_runs_and_reads_back() {
            let client = LightClient::new_for_test(wallet()).await;
            client.set_transmit_policy(TransmitPolicy::Nakednet);
            assert_eq!(client.transmit_policy(), TransmitPolicy::Nakednet);
            client.set_transmit_policy(TransmitPolicy::Mixnet);
            assert_eq!(client.transmit_policy(), TransmitPolicy::Mixnet);
        }

        /// The nakednet policy routes a send at once, on a client whose
        /// transport was never enabled.
        #[tokio::test]
        async fn the_nakednet_policy_routes_a_send_over_an_unattached_transport() {
            let client = LightClient::new_for_test(wallet()).await;
            assert_eq!(client.send_route(), Err(MixnetNotReady::Unattached));

            client.set_transmit_policy(TransmitPolicy::Nakednet);

            assert_eq!(client.send_route(), Ok(MixnetRoute::Nakednet));
        }

        /// A flip back to the mixnet policy restores the refusal, so the
        /// policy is read at resolution time and never latched.
        #[tokio::test]
        async fn flipping_back_to_the_mixnet_policy_restores_the_refusal() {
            let client = LightClient::new_for_test(wallet()).await;
            client.set_transmit_policy(TransmitPolicy::Nakednet);
            assert_eq!(client.send_route(), Ok(MixnetRoute::Nakednet));

            client.set_transmit_policy(TransmitPolicy::Mixnet);

            assert_eq!(client.send_route(), Err(MixnetNotReady::Unattached));
        }
    }

    mod consent_holds {
        //! Revoked consent stops every networking act the session started
        //! (findings 2 and 9 of the 2026-08-14 PR #2695 review).
        use crate::mixnet::ExitNodeId;

        /// A Standing Client over an attach to `addr`, for slot tests.
        fn attached_client(addr: std::net::SocketAddr) -> crate::mixnet::StandingClient {
            let proxy = crate::mixnet::MixnetProxy::attach(
                addr,
                &[ExitNodeId::from("exit-alpha")],
                crate::mixnet::test_indexer(),
                crate::mixnet::status_publisher(),
            )
            .expect("the attach accepts a bound exit");
            crate::mixnet::StandingClient::new(proxy, None, true)
        }

        /// HYPOTHESIS: a failover's replacement installs only while the slot
        /// still holds the condemned client whose enable it continues, so a
        /// consent revoked mid-birth is never reversed. Falsified if the
        /// install overwrites a SwitchedOff slot.
        #[tokio::test]
        async fn a_switched_off_slot_refuses_the_failover_client() {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind an ephemeral port");
            let addr = listener.local_addr().expect("local addr");
            let slot = std::sync::Arc::new(std::sync::Mutex::new(
                crate::mixnet::MixnetSlot::SwitchedOff,
            ));

            let Err(refused) = super::super::install_failover_client(&slot, attached_client(addr))
            else {
                panic!("a switched-off slot must refuse the continuation");
            };
            refused.stop().await;

            assert!(
                matches!(
                    &*slot.lock().expect("mixnet slot mutex"),
                    crate::mixnet::MixnetSlot::SwitchedOff
                ),
                "the revoked consent stands"
            );
        }

        /// HYPOTHESIS: the install succeeds exactly when the slot holds the
        /// condemned client the failover replaces, yielding the superseded
        /// slot for teardown. Falsified if a condemned slot refuses.
        #[tokio::test]
        async fn a_condemned_slot_accepts_the_failover_client() {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind an ephemeral port");
            let addr = listener.local_addr().expect("local addr");
            let old = attached_client(addr);
            old.condemn();
            let slot = std::sync::Arc::new(std::sync::Mutex::new(
                crate::mixnet::MixnetSlot::Attached(old),
            ));

            let Ok(superseded) =
                super::super::install_failover_client(&slot, attached_client(addr))
            else {
                panic!("the condemned slot must accept its continuation");
            };
            if let crate::mixnet::MixnetSlot::Attached(old) = superseded {
                old.stop().await;
            }

            assert!(
                matches!(
                    &*slot.lock().expect("mixnet slot mutex"),
                    crate::mixnet::MixnetSlot::Attached(client) if !client.is_condemned()
                ),
                "the replacement stands in the slot"
            );
        }

        /// HYPOTHESIS: a rotation installs over the healthy incumbent it set
        /// out to replace, which is the one client no other path can
        /// replace, and yields it for retirement. Falsified if a healthy
        /// slot refuses the hand-off.
        #[tokio::test]
        async fn a_healthy_slot_accepts_the_rotated_client() {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind an ephemeral port");
            let addr = listener.local_addr().expect("local addr");
            let slot = std::sync::Arc::new(std::sync::Mutex::new(
                crate::mixnet::MixnetSlot::Attached(attached_client(addr)),
            ));

            let Ok(superseded) = super::super::install_rotated_client(&slot, attached_client(addr))
            else {
                panic!("a healthy slot must accept its rotation");
            };
            let crate::mixnet::MixnetSlot::Attached(outgoing) = superseded else {
                panic!("the rotation yields the incumbent it replaced");
            };
            outgoing.retire().await;

            assert!(
                matches!(
                    &*slot.lock().expect("mixnet slot mutex"),
                    crate::mixnet::MixnetSlot::Attached(client) if !client.is_condemned()
                ),
                "the replacement stands in the slot"
            );
        }

        /// HYPOTHESIS: rotation and failover are exact complements over the
        /// slot, so a client is replaceable by one path and never by both.
        /// Falsified if a condemned client accepts a rotation or a healthy
        /// one accepts a failover, either of which lets a rotation and a
        /// failover both install over the same incumbent.
        #[tokio::test]
        async fn rotation_and_failover_never_claim_the_same_incumbent() {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind an ephemeral port");
            let addr = listener.local_addr().expect("local addr");

            let healthy = std::sync::Arc::new(std::sync::Mutex::new(
                crate::mixnet::MixnetSlot::Attached(attached_client(addr)),
            ));
            let Err(refused) =
                super::super::install_failover_client(&healthy, attached_client(addr))
            else {
                panic!("a healthy incumbent has no failover to continue");
            };
            refused.stop().await;

            let condemned_client = attached_client(addr);
            condemned_client.condemn();
            let condemned = std::sync::Arc::new(std::sync::Mutex::new(
                crate::mixnet::MixnetSlot::Attached(condemned_client),
            ));
            let Err(refused) =
                super::super::install_rotated_client(&condemned, attached_client(addr))
            else {
                panic!("a condemned incumbent is the failover's to replace, not a rotation's");
            };
            refused.stop().await;
        }

        /// HYPOTHESIS: a rotation refuses a slot whose consent was revoked
        /// mid-birth, exactly as a failover does, so neither reinstates a
        /// transport the user switched off. Falsified if the install
        /// overwrites a SwitchedOff slot.
        #[tokio::test]
        async fn a_switched_off_slot_refuses_the_rotated_client() {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind an ephemeral port");
            let addr = listener.local_addr().expect("local addr");
            let slot = std::sync::Arc::new(std::sync::Mutex::new(
                crate::mixnet::MixnetSlot::SwitchedOff,
            ));

            let Err(refused) = super::super::install_rotated_client(&slot, attached_client(addr))
            else {
                panic!("a switched-off slot must refuse the rotation");
            };
            refused.stop().await;

            assert!(
                matches!(
                    &*slot.lock().expect("mixnet slot mutex"),
                    crate::mixnet::MixnetSlot::SwitchedOff
                ),
                "the revoked consent stands"
            );
        }

        /// How long a watchdog that must not wait is given to retire.
        const IMMEDIATE_RETIREMENT: std::time::Duration = std::time::Duration::from_millis(50);

        /// HYPOTHESIS: a platform that rules rotation out retires the
        /// watchdog rather than parking it on a cadence whose answer cannot
        /// change, so a desktop session holds no sleeping task for its
        /// whole life. Falsified if the watchdog waits out a rotation
        /// interval before reading a verdict it could have read at once.
        #[tokio::test]
        async fn a_platform_that_never_rotates_retires_the_watchdog() {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind an ephemeral port");
            let addr = listener.local_addr().expect("local addr");
            let slot = std::sync::Arc::new(std::sync::Mutex::new(
                crate::mixnet::MixnetSlot::Attached(attached_client(addr)),
            ));
            let pools = crate::mixnet::pools::Pools::new();
            // The desktop acquirer is the production Never, and its verdict
            // is answered without the binary ever being spawned.
            pools.set_acquirer(std::sync::Arc::new(
                crate::mixnet::acquire::Acquirer::Spawned(
                    crate::mixnet::acquire::SpawnedBinary::at("nym-proxy".into()),
                ),
            ));

            let watchdog = tokio::spawn(super::super::standing_rotation_watchdog(
                slot,
                pools,
                crate::mixnet::status_publisher(),
            ));
            tokio::time::timeout(IMMEDIATE_RETIREMENT, watchdog)
                .await
                .expect("a Never verdict retires the watchdog before any cadence elapses")
                .expect("the watchdog runs to completion");
        }

        /// An acquirer whose every birth refuses, so a rotation exhausts.
        struct BirthlessAcquirer;

        impl crate::mixnet::acquire::TransportAcquirable for BirthlessAcquirer {
            async fn discover(
                &self,
            ) -> Result<std::collections::HashSet<ExitNodeId>, crate::mixnet::acquire::TransportError>
            {
                Ok(std::collections::HashSet::new())
            }

            async fn acquire(
                &self,
                _exit_node: &ExitNodeId,
                _publisher: crate::mixnet::driver::StatusPublisher,
            ) -> Result<crate::mixnet::MixnetProxy, crate::mixnet::acquire::TransportError>
            {
                Err(crate::mixnet::acquire::TransportError::NotReady {
                    budget: zl_netutils::time::NYM_LIFECYCLE_TIMEOUT,
                })
            }

            fn rotation_verdict(&self) -> crate::mixnet::acquire::RotationVerdict {
                crate::mixnet::acquire::RotationVerdict::Now
            }
        }

        /// HYPOTHESIS: make-before-break means a rotation that cannot prove
        /// a replacement is a no-op, so the session keeps its service and
        /// publishes no transition at all. Falsified if a failed rotation
        /// leaves the slot empty or dips the mode, either of which turns a
        /// privacy measure into an outage.
        #[tokio::test]
        async fn a_rotation_without_a_replacement_keeps_the_incumbent() {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind an ephemeral port");
            let addr = listener.local_addr().expect("local addr");
            let slot = std::sync::Arc::new(std::sync::Mutex::new(
                crate::mixnet::MixnetSlot::Attached(attached_client(addr)),
            ));
            let pools = crate::mixnet::pools::Pools::new();
            let status = crate::mixnet::status_publisher();
            let mut watching = status.subscribe();
            watching.borrow_and_update();

            super::super::hand_off_standing_client(&slot, &pools, &status, &BirthlessAcquirer)
                .await;

            assert!(
                matches!(
                    &*slot.lock().expect("mixnet slot mutex"),
                    crate::mixnet::MixnetSlot::Attached(client) if !client.is_condemned()
                ),
                "a rotation that cannot prove a replacement must keep the client it has"
            );
            assert!(
                !watching
                    .has_changed()
                    .expect("the channel outlives the test"),
                "a failed rotation is invisible: the incumbent never stopped serving"
            );
        }
    }

    mod expiry_watchdog_parks {
        //! The watchdog's progress discipline (finding 3 of the 2026-08-14
        //! PR #2695 review): an acquisition that cannot advance a lapsed
        //! proof deadline parks the watchdog on the status channel instead
        //! of spinning it against a deadline nothing will move.
        use crate::mixnet::ExitNodeId;

        /// How long the test observes the armed watchdog for starvation.
        const PARK_OBSERVATION: std::time::Duration = std::time::Duration::from_millis(50);

        /// A Standing Client over an attach to `addr`, for slot tests.
        fn attached_client(addr: std::net::SocketAddr) -> crate::mixnet::StandingClient {
            let proxy = crate::mixnet::MixnetProxy::attach(
                addr,
                &[ExitNodeId::from("exit-alpha")],
                crate::mixnet::test_indexer(),
                crate::mixnet::status_publisher(),
            )
            .expect("the attach accepts a bound exit");
            crate::mixnet::StandingClient::new(proxy, None, true)
        }

        /// HYPOTHESIS: a lapsed deadline the acquisition cannot advance — a
        /// condemned client mid-failover — parks the watchdog awaiting the
        /// slot's next published transition. Falsified if the watchdog's
        /// hot loop starves this current-thread runtime, so the sleep below
        /// never completes and the test dies by timeout.
        #[tokio::test]
        async fn a_stalled_acquisition_parks_the_watchdog() {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind an ephemeral port");
            let addr = listener.local_addr().expect("local addr");
            let client = attached_client(addr);
            client.condemn();
            client.set_proof_deadline(std::time::Instant::now());
            let slot = std::sync::Arc::new(std::sync::Mutex::new(
                crate::mixnet::MixnetSlot::Attached(client),
            ));
            let pools = crate::mixnet::pools::Pools::new();
            let status = crate::mixnet::status_publisher();

            let watchdog = tokio::spawn(super::super::standing_proof_watchdog(
                slot.clone(),
                pools,
                status,
            ));

            tokio::time::sleep(PARK_OBSERVATION).await;
            assert!(
                !watchdog.is_finished(),
                "the parked watchdog still guards the slot"
            );
            watchdog.abort();
        }
    }

    mod birth_channel_isolation {
        //! The birth-channel rule (finding 3 of the PR #2705 review): a
        //! birth's candidate lifecycle belongs to the birth's own channel,
        //! and the session channel speaks only for the slot.
        use std::sync::{Arc, Mutex};

        use crate::lightclient::LightClient;
        use crate::mixnet::{ExitNodeId, Indicator, MixnetStatus};
        use crate::testutils::synthetic_wallet::SyntheticWalletBuilder;

        fn wallet() -> crate::wallet::LightWallet {
            SyntheticWalletBuilder::new(zingo_test_vectors::seeds::HOSPITAL_MUSEUM_SEED).build()
        }

        /// The exit this harness announces as bound, and the first the
        /// boot assigns a role.
        const HARNESS_EXIT: &str = "exit-alpha";

        /// Every exit this harness discovers. Boot proves one exit per
        /// role, so a population smaller than
        /// [`roles::ROLE_EXIT_COUNT`](crate::mixnet::roles::ROLE_EXIT_COUNT)
        /// cannot fill the roles and the enable refuses.
        const HARNESS_CENSUS: [&str; crate::mixnet::roles::ROLE_EXIT_COUNT] =
            [HARNESS_EXIT, "exit-beta"];

        /// Yields granted after a publication so a subscriber on another
        /// worker observes it before the watch channel coalesces.
        const ANNOUNCEMENT_YIELDS: usize = 8;

        /// HYPOTHESIS: during an enable the session channel narrates the
        /// slot owner's Bootstrapping and never a candidate's Ready, so a
        /// subscriber cannot observe a client the slot does not hold.
        /// Falsified if any Ready reaches the session channel mid-enable.
        #[tokio::test(flavor = "multi_thread")]
        async fn the_enable_narrates_without_relaying_candidates() {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind an ephemeral port");
            let addr = listener.local_addr().expect("local addr");
            let mut client = LightClient::new_for_test(wallet()).await;
            for exit in HARNESS_CENSUS {
                client.exit_pools.remember(
                    ExitNodeId::from(exit),
                    crate::mixnet::pools::exit_pool::ExitNodeHealthVerdict::EpochProven,
                );
            }
            let mut feed = client.subscribe_mixnet_status();
            let seen: Arc<Mutex<Vec<MixnetStatus>>> = Arc::default();
            let sink = Arc::clone(&seen);
            // The collector must be parked on the channel before the enable
            // begins, or coalescing hides the transients it exists to catch.
            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            let collector = tokio::spawn(async move {
                started_tx.send(()).expect("the test task is waiting");
                while feed.changed().await.is_ok() {
                    let status = feed.borrow_and_update().clone();
                    sink.lock().expect("collector mutex").push(status);
                }
            });
            started_rx.await.expect("the collector starts");

            client
                .enable_mixnet_from(std::sync::Arc::new(
                    crate::mixnet::acquire::Acquirer::Announcing(
                        crate::mixnet::acquire::AnnouncingAcquirer {
                            socks5_addr: addr,
                            census: HARNESS_CENSUS
                                .iter()
                                .map(|id| ExitNodeId::from(*id))
                                .collect(),
                            yields: ANNOUNCEMENT_YIELDS,
                            // The harness pins the client it scripts, so a
                            // rotation must never replace it mid-test.
                            rotation: crate::mixnet::acquire::RotationVerdict::Never,
                        },
                    ),
                ))
                .await
                .expect("the trusted birth settles the enable");

            for _ in 0..ANNOUNCEMENT_YIELDS {
                tokio::task::yield_now().await;
            }
            collector.abort();
            let seen = seen.lock().expect("collector mutex");
            assert!(
                seen.iter().all(|status| status.mode != Indicator::Ready),
                "no candidate Ready reaches the session channel: {seen:?}"
            );
            // A watch channel promises the latest state, not every event, so
            // the narration clause asserts only what any subscriber is
            // guaranteed: whatever it observes first is the slot owner's
            // plain Bootstrapping, never a candidate's detailed one.
            if let Some(first) = seen.first() {
                assert_eq!(
                    first.mode,
                    Indicator::Bootstrapping,
                    "the channel's first mid-enable state is the slot owner's"
                );
                assert_eq!(
                    first.bootstrap_detail, None,
                    "the narration is the slot owner's, never a candidate's"
                );
            }
        }
    }

    mod death_story {
        //! A latched death reaches subscribers with its typed cause (finding
        //! F6 of the PR #2705 review, item 2 of the 2026-08-14 split).
        use crate::mixnet::{ExitNodeId, Indicator};

        /// HYPOTHESIS: a forsaken Standing Client's Died reaches the status
        /// channel carrying the exhaustion's typed story, so a consumer
        /// renders the cause and never a bare "died". Falsified if the
        /// published death is None.
        #[tokio::test]
        async fn a_forsaken_client_publishes_its_death_story() {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind an ephemeral port");
            let addr = listener.local_addr().expect("local addr");
            let birth_channel = crate::mixnet::status_publisher();
            let proxy = crate::mixnet::MixnetProxy::attach(
                addr,
                &[ExitNodeId::from("exit-alpha")],
                crate::mixnet::test_indexer(),
                birth_channel,
            )
            .expect("the attach accepts a bound exit");
            let client = crate::mixnet::StandingClient::new(proxy, None, true);
            let exhausted = crate::mixnet::acquire::TransportError::NoProvenExit {
                probed: crate::mixnet::pools::MAX_PROVING_BIRTHS,
                budget: zl_netutils::time::SENTINEL_BUDGET,
            };
            client.forsake(zl_netutils::diag::NetOpFailure::from_error(
                zl_netutils::diag::NetOpStage::RouteResolution,
                "the session's exit census",
                &exhausted,
            ));
            let slot = std::sync::Arc::new(std::sync::Mutex::new(
                crate::mixnet::MixnetSlot::Attached(client),
            ));

            let session = crate::mixnet::status_publisher();
            super::super::publish_slot(&slot, &session);

            let published = session.subscribe().borrow().clone();
            assert_eq!(published.mode, Indicator::Died, "forsaken latches Died");
            let death = published
                .death
                .expect("the published death carries its report");
            let detail = death.detail.expect("the report holds the typed cause");
            assert!(
                detail
                    .cause_chain
                    .iter()
                    .any(|layer| layer.contains("no proven exit")),
                "the exhaustion's own words reach the subscriber: {detail:?}"
            );
        }
    }

    mod session_driver_contract {
        //! The session driver's contract (ADR 0024, decision 2).
        //!
        //! The driver entry is the one call a session makes at its go-online
        //! moment; these tests pin its consent-at-start semantics, its typed
        //! refusal on a failed provisioning, the push delivery of every
        //! transition through the session's one status channel, and the
        //! Died-only recovery predicate.
        use crate::lightclient::LightClient;
        use crate::testutils::synthetic_wallet::SyntheticWalletBuilder;

        fn wallet() -> crate::wallet::LightWallet {
            SyntheticWalletBuilder::new(zingo_test_vectors::seeds::HOSPITAL_MUSEUM_SEED).build()
        }

        /// - Binds a lazy Session Indexer on the client without dialing it.
        async fn client_with_session_indexer() -> LightClient {
            let mut client = LightClient::new_for_test(wallet()).await;
            client
                .set_indexer_uri_lazy(
                    "https://indexer.test:443"
                        .parse()
                        .expect("the literal is an absolute https URI with a port"),
                )
                .expect("a lazy indexer binds an absolute https URI without dialing it");
            client
        }

        /// HYPOTHESIS: a failed enable hands the session back as the user
        /// had it: from `SwitchedOff` under the nakednet policy, a failed
        /// `attach_mixnet` lands `Unattached` and publishes it, and the
        /// policy is `Nakednet` again, so the user who chose nakednet keeps
        /// sending there after an enable that did not take. Falsified if
        /// the mode remains `SwitchedOff` or the policy ends elsewhere.
        #[tokio::test]
        async fn a_failed_attach_restores_the_policy_the_user_had() {
            let mut client = client_with_session_indexer().await;
            client.disable_mixnet().await;
            client.set_transmit_policy(crate::mixnet::TransmitPolicy::Nakednet);
            let subscriber = client.subscribe_mixnet_status();

            client
                .attach_mixnet("not-an-address", &[])
                .await
                .expect_err("an unparseable mobile platform address must fail the attach");

            assert_eq!(
                client.read_mixnet_indicator(),
                crate::mixnet::Indicator::Unattached
            );
            assert_eq!(
                subscriber.borrow().mode,
                crate::mixnet::Indicator::Unattached,
                "subscribers must see the settled state"
            );
            assert_eq!(
                client.transmit_policy(),
                crate::mixnet::TransmitPolicy::Nakednet,
                "a failed enable must hand the policy back"
            );
            assert_eq!(
                client.send_route(),
                Ok(crate::mixnet::MixnetRoute::Nakednet),
                "the user who chose nakednet keeps sending there"
            );
        }

        /// HYPOTHESIS: the enable is the mixnet consent from the moment it
        /// is asked for, so a send during the bootstrap refuses rather than
        /// travelling the nakednet route the user just turned away from.
        /// Attaches to a refusing localhost port from a nakednet session:
        /// the attach is accepted, the readiness gate runs, and the send
        /// route reads `Bootstrapping` while it does. Falsified if the send
        /// route yields nakednet at any point after the attach.
        #[tokio::test]
        async fn a_send_during_the_bootstrap_refuses_rather_than_leak() {
            let mut client = client_with_session_indexer().await;
            client.set_transmit_policy(crate::mixnet::TransmitPolicy::Nakednet);
            assert_eq!(
                client.send_route(),
                Ok(crate::mixnet::MixnetRoute::Nakednet)
            );

            client
                .attach_mixnet(
                    "127.0.0.1:9",
                    &[crate::mixnet::ExitNodeId::from("exit-alpha")],
                )
                .await
                .expect("a well-formed address and a named exit attach");

            assert_eq!(
                client.transmit_policy(),
                crate::mixnet::TransmitPolicy::Mixnet,
                "the attach itself is the consent, before readiness"
            );
            assert!(
                matches!(
                    client.send_route(),
                    Err(crate::mixnet::MixnetNotReady::Bootstrapping
                        | crate::mixnet::MixnetNotReady::Died)
                ),
                "a send after the attach must refuse until the gate settles, got {:?}",
                client.send_route()
            );
            client.go_offline().await;
        }

        /// HYPOTHESIS: a failed enable on a session that never chose
        /// nakednet keeps refusing sends: the default `Mixnet` policy
        /// stands and the slot is `Unattached`. Falsified if the failure
        /// opens a nakednet send.
        #[tokio::test]
        async fn a_failed_attach_without_a_nakednet_choice_still_refuses() {
            let mut client = LightClient::new_for_test(wallet()).await;

            client
                .attach_mixnet("not-an-address", &[])
                .await
                .expect_err("an unparseable mobile platform address must fail the attach");

            assert_eq!(
                client.send_route(),
                Err(crate::mixnet::MixnetNotReady::Unattached)
            );
        }

        /// HYPOTHESIS: a runtime enable after the startup opt-out brings
        /// sends back to the mixnet: the policy the opt-out set to
        /// `Nakednet` is `Mixnet` again once the enable settles. Falsified
        /// if a ready transport is paired with a nakednet send route.
        #[tokio::test]
        async fn enabling_after_the_opt_out_routes_sends_over_the_mixnet() {
            let mut client = LightClient::new_for_test(wallet()).await;
            client
                .start_mixnet_session(
                    crate::mixnet::ProvisionStrategy::Spawn(
                        crate::mixnet::provision::SpawnHints::default(),
                    ),
                    crate::mixnet::MixnetStartPolicy::OptedOutThisSession,
                )
                .await
                .expect("the opt-out provisions nothing and cannot fail");
            assert_eq!(
                client.transmit_policy(),
                crate::mixnet::TransmitPolicy::Nakednet
            );

            let socks5_addr = crate::mocks::transmission::MOCK_SOCKS5_ADDR;
            client.attach_mixnet_for_tests(socks5_addr, true).await;

            assert!(client.read_mixnet_indicator().is_ready());
            assert_eq!(
                client.transmit_policy(),
                crate::mixnet::TransmitPolicy::Mixnet
            );
            assert!(
                matches!(
                    client.send_route(),
                    Ok(crate::mixnet::MixnetRoute::Mixnet(_))
                ),
                "a ready transport after an enable must carry the sends"
            );
        }

        /// The driver entry honors the startup opt-out (ADR 0024, consent
        /// at start): OptedOutThisSession lands SwitchedOff without
        /// provisioning anything — the strategy is never exercised — sets
        /// the transmit policy to nakednet so sends still travel, and the
        /// transition reaches subscribers through the session channel.
        #[tokio::test]
        async fn the_driver_records_the_startup_opt_out_and_publishes_it() {
            let mut client = LightClient::new_for_test(wallet()).await;
            let subscriber = client.subscribe_mixnet_status();
            assert_eq!(
                subscriber.borrow().mode,
                crate::mixnet::Indicator::Unattached,
                "the channel opens in the ground state"
            );
            assert_eq!(
                client.transmit_policy(),
                crate::mixnet::TransmitPolicy::Mixnet,
                "the session starts under the mixnet policy"
            );

            client
                .start_mixnet_session(
                    // A hint set that resolves to no real binary: the
                    // opt-out branch must never try to spawn it.
                    crate::mixnet::ProvisionStrategy::Spawn(
                        crate::mixnet::provision::SpawnHints::default(),
                    ),
                    crate::mixnet::MixnetStartPolicy::OptedOutThisSession,
                )
                .await
                .expect("the opt-out provisions nothing and cannot fail");

            assert_eq!(
                client.read_mixnet_indicator(),
                crate::mixnet::Indicator::SwitchedOff
            );
            assert_eq!(
                subscriber.borrow().mode,
                crate::mixnet::Indicator::SwitchedOff,
                "the slot transition must reach subscribers"
            );
            assert_eq!(
                client.transmit_policy(),
                crate::mixnet::TransmitPolicy::Nakednet,
                "the opt-out is the session's nakednet consent"
            );
            assert_eq!(
                client.send_route(),
                Ok(crate::mixnet::MixnetRoute::Nakednet),
                "an opted-out session must still transmit"
            );
            assert_eq!(
                client.mixnet_only_route().err(),
                Some(crate::mixnet::MixnetNotReady::Unattached),
                "the opt-out never opens a nakednet price fetch"
            );
        }

        /// A forced-on attach to a malformed address fails typed and leaves
        /// Unattached — refusal, never nakednet — and publishes the settled
        /// state so a subscriber cannot be left staring at a stale mode.
        #[tokio::test]
        async fn a_failed_forced_on_start_publishes_unattached() {
            let mut client = client_with_session_indexer().await;
            let subscriber = client.subscribe_mixnet_status();

            let error = client
                .start_mixnet_session(
                    crate::mixnet::ProvisionStrategy::Attach {
                        socks5_addr: "not-a-socket-address",
                        exits: &[],
                    },
                    crate::mixnet::MixnetStartPolicy::ForcedOn,
                )
                .await
                .expect_err("a malformed attach address must refuse");
            assert!(matches!(
                error,
                crate::mixnet::SessionStartError::Attach {
                    source: crate::mixnet::MixnetProxyError::InvalidAddress { .. },
                    ..
                }
            ));

            assert_eq!(
                client.read_mixnet_indicator(),
                crate::mixnet::Indicator::Unattached
            );
            assert_eq!(
                subscriber.borrow().mode,
                crate::mixnet::Indicator::Unattached,
                "the failed start's settled state must reach subscribers"
            );
        }

        /// The attached transport's lifecycle reaches subscribers end to
        /// end: a forced-on attach to a refusing localhost port publishes
        /// bootstrapping, then died with the typed readiness failure — all
        /// pushed, never polled. A deliberate disable afterwards publishes
        /// SwitchedOff and, because stop() awaits the aborted watcher, no
        /// stale death can be published over it.
        #[tokio::test]
        async fn attach_lifecycle_and_disable_reach_subscribers_in_order() {
            let mut client = client_with_session_indexer().await;
            let mut subscriber = client.subscribe_mixnet_status();

            client
                .start_mixnet_session(
                    // Port 9 (discard) refuses: readiness fails fast and
                    // the driver lands Died.
                    crate::mixnet::ProvisionStrategy::Attach {
                        socks5_addr: "127.0.0.1:9",
                        exits: &[crate::mixnet::ExitNodeId::from("host-bound-exit")],
                    },
                    crate::mixnet::MixnetStartPolicy::ForcedOn,
                )
                .await
                .expect("a well-formed address attaches");

            let died = subscriber
                .wait_for(|status| status.mode == crate::mixnet::Indicator::Died)
                .await
                .expect("the publisher outlives the wait")
                .clone();
            assert!(
                died.death.and_then(|report| report.detail).is_some(),
                "an attach readiness failure must publish its typed cause"
            );

            client.disable_mixnet().await;
            assert_eq!(
                subscriber.borrow_and_update().mode,
                crate::mixnet::Indicator::SwitchedOff
            );
            tokio::task::yield_now().await;
            assert!(
                !subscriber.has_changed().expect("the publisher is alive"),
                "no stale transport publication may follow the deliberate disable"
            );
        }

        /// HYPOTHESIS: the test-only mixnet switch takes an already parsed
        /// socket address, so the contract is checked by the compiler and no
        /// external harness can abort inside it on a placeholder string.
        /// Falsified if the helper still takes text and parses within.
        #[tokio::test]
        async fn the_test_switch_takes_a_typed_socket_address() {
            let mut client = LightClient::new_for_test(wallet()).await;
            let socks5_addr = crate::mocks::transmission::MOCK_SOCKS5_ADDR;

            client.switch_on_mixnet_for_tests(socks5_addr).await;

            assert_eq!(
                client.mixnet_socks5_addr(),
                Some(socks5_addr),
                "the slot reports the very address the caller handed it"
            );
        }

        /// The recovery predicate is Died only: the ground state carries no
        /// online intent (a wallet may never have consented to
        /// connectivity), switched off is consent revocation's territory,
        /// and the live states need no repair. Exhaustive over ALL so a new
        /// state must take a position.
        #[test]
        fn the_recovery_predicate_is_died_only() {
            for mode in crate::mixnet::Indicator::ALL {
                assert_eq!(
                    mode.needs_recovery(),
                    matches!(mode, crate::mixnet::Indicator::Died),
                    "{mode} must {}need recovery",
                    if matches!(mode, crate::mixnet::Indicator::Died) {
                        ""
                    } else {
                        "not "
                    }
                );
            }
        }
    }
}

#[cfg(test)]
mod proof_acquisition {
    //! The ProofAcquisition contract: the arbiter's evidence promotes or
    //! convicts the Standing Client's exit, the conviction runs the
    //! two-layer failover, and the expiry watchdog fires a new
    //! ProofAcquisition the moment the proof stops being epoch-fresh.

    use super::{adjudicate_standing_proof, standing_proof_watchdog};
    use crate::mixnet::pools::exit_pool;
    use crate::mixnet::pools::exit_pool::Reservation;
    use crate::mixnet::{
        ExitNodeId, Indicator, MixnetProxy, MixnetSlot, StandingClient, acquire, pools, roles,
    };

    fn slot_with(born_probed: bool, exit: &str) -> std::sync::Arc<std::sync::Mutex<MixnetSlot>> {
        let proxy = crate::mixnet::MixnetProxy::ready_for_slot_tests(
            "127.0.0.1:9".parse().expect("the test address parses"),
            vec![crate::mixnet::ExitNodeId::from(exit)],
        );
        std::sync::Arc::new(std::sync::Mutex::new(MixnetSlot::Attached(
            StandingClient::new(
                proxy,
                Some(Reservation::dangling_for_test(exit)),
                born_probed,
            ),
        )))
    }

    /// HYPOTHESIS: an answered arbiter probe promotes stale proof to
    /// earned Ready and refreshes the exit's EpochProven observation.
    /// Falsified if an answer convicts, demotes, or writes nothing.
    #[tokio::test]
    async fn an_answer_promotes_and_refreshes_the_observation() {
        let slot = slot_with(false, "exit-answers");
        let pools = crate::mixnet::pools::Pools::new();
        let status = crate::mixnet::status_publisher();

        adjudicate_standing_proof(
            slot.clone(),
            pools.clone(),
            std::sync::Arc::clone(&status),
            zl_netutils::sentinel::evidence_of(Some(64), 900),
        )
        .await;

        assert_eq!(slot.lock().unwrap().mode(), Indicator::Ready);
        assert!(
            pools.exits.lock().unwrap().epoch_proven(
                &crate::mixnet::ExitNodeId::from("exit-answers"),
                std::time::Instant::now()
            ),
            "the answer refreshes the exit's EpochProven observation"
        );
        assert_eq!(status.borrow().mode, Indicator::Ready);
    }

    /// HYPOTHESIS: a silent arbiter probe convicts the exit, and with no
    /// acquirer to rebirth from the failover exhausts into a latched Died,
    /// published to subscribers, with the conviction remembered. Falsified
    /// if silence leaves readiness standing or the conviction unwritten.
    #[tokio::test]
    async fn silence_convicts_and_a_rebirthless_failover_latches_died() {
        let slot = slot_with(true, "exit-silent");
        let pools = crate::mixnet::pools::Pools::new();
        let status = crate::mixnet::status_publisher();

        adjudicate_standing_proof(
            slot.clone(),
            pools.clone(),
            std::sync::Arc::clone(&status),
            zl_netutils::sentinel::ExitEvidence::Silent,
        )
        .await;

        assert_eq!(slot.lock().unwrap().mode(), Indicator::Died);
        assert!(
            pools.exits.lock().unwrap().epoch_failed(
                &crate::mixnet::ExitNodeId::from("exit-silent"),
                std::time::Instant::now()
            ),
            "the conviction reaches the NodeHealthIndex"
        );
        assert_eq!(status.borrow().mode, Indicator::Died);
    }

    /// HYPOTHESIS: when the proof deadline lapses, the expiry watchdog
    /// fires a new ProofAcquisition at that earliest feasible moment: the
    /// arbiter probe runs against the tunnel (refused here, so silent),
    /// the exit is convicted, and the rebirthless failover latches Died —
    /// all without any operation touching the client. Falsified if expiry
    /// passes unnoticed.
    #[tokio::test(start_paused = true)]
    async fn expiry_fires_a_proof_acquisition_unprompted() {
        let slot = slot_with(true, "exit-expired");
        if let MixnetSlot::Attached(client) = &*slot.lock().unwrap() {
            client.set_proof_deadline(std::time::Instant::now());
        }
        let pools = crate::mixnet::pools::Pools::new();
        let status = crate::mixnet::status_publisher();
        let mut watcher = status.subscribe();

        let watchdog = tokio::spawn(standing_proof_watchdog(
            slot.clone(),
            pools.clone(),
            std::sync::Arc::clone(&status),
        ));
        watcher
            .wait_for(|published| published.mode == Indicator::Died)
            .await
            .expect("the watchdog publishes the exhausted failover");
        watchdog.abort();

        assert!(
            pools.exits.lock().unwrap().epoch_failed(
                &crate::mixnet::ExitNodeId::from("exit-expired"),
                std::time::Instant::now()
            ),
            "the unprompted ProofAcquisition convicted the lapsed exit"
        );
    }

    const TWO_EXIT_CENSUS: [&str; roles::ROLE_EXIT_COUNT] = ["exit-one", "exit-two"];

    const NO_YIELDS: usize = 0;

    #[tokio::test]
    async fn a_failover_in_a_fully_leased_census_binds_the_exit_of_the_held_conduit() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("the loopback interface grants an ephemeral port");
        let addr = listener
            .local_addr()
            .expect("a bound listener has a local address");
        let census: Vec<ExitNodeId> = TWO_EXIT_CENSUS
            .iter()
            .map(|identity| ExitNodeId::from(*identity))
            .collect();
        let exit_authority = pools::Pools::new();
        exit_authority
            .exits
            .lock()
            .expect("no thread panicked while it held the exit pool")
            .seed(census.clone());
        let standing_lease = exit_pool::ExitPool::draw_exit(&exit_authority.exits)
            .expect("a seeded pool with no lease out issues one");
        let held_lease = exit_pool::ExitPool::draw_exit(&exit_authority.exits)
            .expect("a two-exit pool with one lease out issues the other");
        let held_exit = held_lease.node().clone();
        exit_authority.remember(
            held_exit.clone(),
            exit_pool::ExitNodeHealthVerdict::EpochProven,
        );
        let slot = std::sync::Arc::new(std::sync::Mutex::new(MixnetSlot::Attached(
            StandingClient::new(
                MixnetProxy::ready_for_slot_tests(addr, vec![standing_lease.node().clone()]),
                Some(standing_lease),
                true,
            ),
        )));
        exit_authority.hold_conduit(
            roles::Role::PriceFetch,
            pools::ProvenBirth {
                transport: MixnetProxy::ready_for_slot_tests(addr, vec![held_exit.clone()]),
                lease: held_lease,
                proof: pools::Proof::Inherited {
                    proven_until: std::time::Instant::now(),
                },
                lifecycle: crate::mixnet::status_publisher(),
            },
        );
        exit_authority.set_acquirer(std::sync::Arc::new(acquire::Acquirer::Announcing(
            acquire::AnnouncingAcquirer {
                socks5_addr: addr,
                census,
                yields: NO_YIELDS,
                rotation: acquire::RotationVerdict::Never,
            },
        )));

        adjudicate_standing_proof(
            slot.clone(),
            exit_authority.clone(),
            crate::mixnet::status_publisher(),
            zl_netutils::sentinel::ExitEvidence::Silent,
        )
        .await;

        let installed_exit = match &*slot
            .lock()
            .expect("no thread panicked while it held the mixnet slot")
        {
            MixnetSlot::Attached(client) => client.exit_node().cloned(),
            _ => None,
        };
        assert_eq!(installed_exit, Some(held_exit));
    }
}
