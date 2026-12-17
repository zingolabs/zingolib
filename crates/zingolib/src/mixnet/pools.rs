//! The Exit Pool and the Proven Client acquisition every operation shares.
#![forbid(unsafe_code)]

/// Exit Pool, defined below the seam (ADR 0046).
pub(crate) use zl_netutils::exit as exit_pool;

use std::time::Instant;

use tokio::sync::watch;

use crate::mixnet::acquire;
use crate::mixnet::first_task;

/// - Opens one health round trip to `indexer` through `socks5` over the
///   network.
/// - Probes the Sentinel through `socks5` once that round trip fails or has
///   run for `EXIT_ANNOUNCEMENT_GRACE`.
async fn try_first_task(socks5: std::net::SocketAddr, indexer: &http::Uri) -> first_task::Step {
    use futures::FutureExt as _;

    let task = crate::mixnet::supervisor::health_round_trip(socks5, indexer).fuse();
    let grace = tokio::time::sleep(zl_netutils::time::EXIT_ANNOUNCEMENT_GRACE).fuse();
    let probe = futures::future::Fuse::terminated();
    futures::pin_mut!(task, grace, probe);

    let mut trial = first_task::Trial::AwaitingTask;
    loop {
        let observation = futures::select! {
            outcome = task => match outcome {
                Ok(()) => first_task::Observation::TaskCompleted,
                Err(_) => first_task::Observation::TaskFailed,
            },
            () = grace => first_task::Observation::GraceElapsed,
            evidence = probe => first_task::Observation::of_sentinel(evidence),
        };
        let (next, step) = trial.observe(observation);
        trial = next;
        match step {
            first_task::Step::KeepWaiting => {}
            first_task::Step::ProbeSentinel => probe.set(
                zl_netutils::sentinel::probe_sentinel(socks5, zl_netutils::time::SENTINEL_BUDGET)
                    .fuse(),
            ),
            first_task::Step::Stand
            | first_task::Step::ChargeDestination
            | first_task::Step::Convict => return step,
        }
    }
}

/// How many proving births one acquisition may attempt before it refuses,
/// bounded so a mixnet failing everywhere refuses in a stated time rather
/// than birthing forever.
pub(crate) const MAX_PROVING_BIRTHS: usize = 6;

/// The transport surface a member needs; production implements it on the
/// spawned `MixnetProxy`.
pub(crate) trait PoolTransport: Send + 'static {
    /// The transport's local SOCKS5 address, while it lives.
    fn socks5_addr(&self) -> Option<std::net::SocketAddr>;
    /// Tears the transport down.
    fn stop(self) -> impl std::future::Future<Output = ()> + Send;
}

/// One ready client: a transport with a bound exit and the owning lease of
/// the Exit Node it bound.
pub(crate) struct Member<T> {
    transport: T,
    lease: exit_pool::Reservation,
}

impl<T: PoolTransport> Member<T> {
    /// A member over `transport`, holding `lease` for its life.
    pub(crate) fn new(transport: T, lease: exit_pool::Reservation) -> Self {
        Member { transport, lease }
    }

    /// The bound Exit Node's identity.
    pub(crate) fn node(&self) -> &crate::mixnet::ExitNodeId {
        self.lease.node()
    }

    /// Stops the transport and recycles the lease.
    pub(crate) async fn retire(self) {
        self.transport.stop().await;
    }

    /// The tunnel address for one more contact, while the transport lives.
    pub(crate) fn addr(&self) -> Option<std::net::SocketAddr> {
        self.transport.socks5_addr()
    }
}

/// The session's exit authority: the Exit Pool of Reservations, the
/// NodeHealthIndex behind its draws, and the acquirer Proven Clients are
/// born from.
pub(crate) struct Pools {
    /// The session's sole issuer of Exit Node Reservations; reservations
    /// hold a weak ledger handle and recycle themselves on drop.
    pub(crate) exits: std::sync::Arc<std::sync::Mutex<exit_pool::ExitPool>>,
    /// What births acquire transports from; `None` until a session sets
    /// one, and always `None` for attached sessions.
    acquirer: std::sync::Mutex<Option<std::sync::Arc<crate::mixnet::acquire::Acquirer>>>,
    first_task: std::sync::Mutex<first_task::BirthTask>,
    /// Which exit holds which role, recorded when boot proves its role exits.
    /// The binding outlives every client, so the next client doing a job
    /// binds the exit that already carries that job's role (ADR 0045).
    roles: std::sync::Mutex<
        std::collections::HashMap<crate::mixnet::roles::Role, crate::mixnet::ExitNodeId>,
    >,
    /// The conduit boot proved for each role it has not yet spent, so the
    /// job a role names runs over a proven exit without paying for a birth.
    conduits: std::sync::Mutex<std::collections::HashMap<crate::mixnet::roles::Role, ProvenBirth>>,
    arbitrations_ended: watch::Sender<u64>,
}

impl Pools {
    /// An empty exit authority for a fresh session.
    pub(crate) fn new() -> std::sync::Arc<Self> {
        std::sync::Arc::new(Pools {
            exits: std::sync::Arc::new(std::sync::Mutex::new(exit_pool::ExitPool::default())),
            acquirer: std::sync::Mutex::new(None),
            first_task: std::sync::Mutex::new(first_task::BirthTask::RunByCaller),
            roles: std::sync::Mutex::new(std::collections::HashMap::new()),
            conduits: std::sync::Mutex::new(std::collections::HashMap::new()),
            arbitrations_ended: watch::Sender::new(0),
        })
    }

    pub(crate) fn arbitration_end(&self) -> watch::Receiver<u64> {
        self.arbitrations_ended.subscribe()
    }

    /// - Ends the Sentinel exchange of every arbitration in flight, which
    ///   then convicts nothing.
    pub(crate) fn end_arbitrations(&self) {
        self.arbitrations_ended
            .send_modify(|ended| *ended = ended.wrapping_add(1));
    }

    /// Holds the conduit boot proved for `role` until that role's job takes
    /// it.
    pub(crate) fn hold_conduit(&self, role: crate::mixnet::roles::Role, conduit: ProvenBirth) {
        self.conduits
            .lock()
            .expect("pool conduit mutex")
            .insert(role, conduit);
    }

    /// Takes the conduit boot proved for `role`, leaving none behind,
    /// because the job a role names runs once per boot.
    pub(crate) fn take_conduit(&self, role: crate::mixnet::roles::Role) -> Option<ProvenBirth> {
        self.conduits
            .lock()
            .expect("pool conduit mutex")
            .remove(&role)
    }

    /// The conduit for `role`: the one boot proved while it stands unspent,
    /// and a proving birth once it is taken.
    pub(crate) async fn conduit_for<A>(
        &self,
        role: crate::mixnet::roles::Role,
        acquirer: &A,
    ) -> Result<ProvenBirth, acquire::TransportError>
    where
        A: crate::mixnet::acquire::TransportAcquirable + ?Sized,
    {
        match self.take_conduit(role) {
            Some(held) => Ok(held),
            None => self.acquire_for(role, acquirer).await,
        }
    }

    /// Takes every conduit still held, for a teardown that must leave no
    /// proxy behind.
    pub(crate) fn drain_conduits(&self) -> Vec<ProvenBirth> {
        self.conduits
            .lock()
            .expect("pool conduit mutex")
            .drain()
            .map(|(_role, conduit)| conduit)
            .collect()
    }

    /// Draws one exit reservation, seeding the Exit Pool from the directory
    /// first when this session has not yet learned the population.
    pub(crate) async fn draw_exit<A>(
        &self,
        acquirer: &A,
    ) -> Result<exit_pool::Reservation, acquire::TransportError>
    where
        A: crate::mixnet::acquire::TransportAcquirable + ?Sized,
    {
        let seeded = self.exits.lock().expect("exit pool mutex").is_seeded();
        if !seeded {
            let discovered = acquirer.discover().await?;
            self.exits.lock().expect("exit pool mutex").seed(discovered);
        }
        Ok(exit_pool::ExitPool::draw_exit(&self.exits)?)
    }

    /// Records what this session acquires transports from.
    pub(crate) fn set_acquirer(&self, acquirer: std::sync::Arc<crate::mixnet::acquire::Acquirer>) {
        *self.acquirer.lock().expect("pool acquirer mutex") = Some(acquirer);
    }

    /// - Takes the acquirer's lock and the first task's lock.
    /// - Forgets the acquirer and the first task.
    pub(crate) fn clear_acquirer(&self) {
        *self.acquirer.lock().expect("pool acquirer mutex") = None;
        self.set_first_task(first_task::BirthTask::RunByCaller);
    }

    /// - Takes the first task's lock.
    /// - Records the task that a birth for `Role::IndexerClient` runs.
    pub(crate) fn set_first_task(&self, task: first_task::BirthTask) {
        *self
            .first_task
            .lock()
            .expect("no holder of the first task panics") = task;
    }

    /// - Takes the first task's lock.
    pub(crate) fn first_task(&self) -> first_task::BirthTask {
        self.first_task
            .lock()
            .expect("no holder of the first task panics")
            .clone()
    }

    /// - Takes the first task's lock.
    /// - Points the first task at `indexer`, unless the caller of a birth
    ///   runs that task.
    pub(crate) fn follow_session_indexer(&self, indexer: Option<http::Uri>) {
        let mut task = self
            .first_task
            .lock()
            .expect("no holder of the first task panics");
        *task = std::mem::take(&mut *task).following(indexer);
    }

    /// - Probes the Sentinel through `member` over the network, until
    ///   `ended` changes.
    /// - Convicts the exit of `member` when the Sentinel is silent.
    /// - Stops the transport of `member`.
    pub(crate) async fn retire_arbitrated<T: PoolTransport>(
        &self,
        member: Member<T>,
        mut ended: watch::Receiver<u64>,
    ) {
        match member.addr() {
            Some(socks5) => {
                tokio::select! {
                    biased;
                    _ = ended.changed() => {}
                    _ = self.arbitrate(socks5, member.node()) => {}
                }
            }
            None => log::warn!(
                "the client on exit {} has no address to probe through, so its exit stays unconvicted",
                member.node()
            ),
        }
        member.retire().await;
    }

    /// This session's acquirer, when one is set.
    pub(crate) fn acquirer(&self) -> Option<std::sync::Arc<crate::mixnet::acquire::Acquirer>> {
        self.acquirer.lock().expect("pool acquirer mutex").clone()
    }

    /// Records that `exit` holds `role` for as long as its proof stands.
    pub(crate) fn assign_role(
        &self,
        role: crate::mixnet::roles::Role,
        exit: crate::mixnet::ExitNodeId,
    ) {
        self.roles
            .lock()
            .expect("role binding mutex")
            .insert(role, exit);
    }

    /// - Takes the exit pool's lock.
    /// - Convicts `exit` for one Nym epoch from now.
    pub(crate) fn convict(&self, exit: crate::mixnet::ExitNodeId) {
        self.exits
            .lock()
            .expect("no holder of the exit pool lock panics")
            .convict(exit, Instant::now());
    }

    /// Acquires one ready transport over a freshly drawn exit, publishing
    /// its lifecycle into `publisher`; a bind failure names the exit it drew,
    /// so the birth loop can convict it.
    async fn acquire_bound<A>(
        &self,
        acquirer: &A,
        publisher: &crate::mixnet::driver::StatusPublisher,
    ) -> Result<
        (
            crate::mixnet::MixnetProxy,
            std::net::SocketAddr,
            exit_pool::Reservation,
        ),
        BindFailure,
    >
    where
        A: crate::mixnet::acquire::TransportAcquirable + ?Sized,
    {
        let lease = self
            .draw_exit(acquirer)
            .await
            .map_err(BindFailure::undrawn)?;
        let drawn = vec![lease.node().clone()];
        let (transport, socks5, exits) = match crate::mixnet::supervisor::acquire_ready_transport(
            acquirer,
            lease.node(),
            std::sync::Arc::clone(publisher),
        )
        .await
        {
            Ok(bound) => bound,
            Err(cause) => return Err(BindFailure { cause, drawn }),
        };
        // The birth drew one exit, so a report naming any other is a
        // defective host or child: refuse typed, stop the transport, and let
        // the reservation recycle on drop.
        if !exits.contains(lease.node()) {
            transport.stop().await;
            return Err(BindFailure {
                cause: acquire::TransportError::ExitOutsideClutch { reported: exits },
                drawn,
            });
        }
        Ok((transport, socks5, lease))
    }

    /// - Probes the Sentinel through `socks5` over the network.
    /// - Convicts `exit` when the Sentinel is silent.
    pub(crate) async fn arbitrate(
        &self,
        socks5: std::net::SocketAddr,
        exit: &crate::mixnet::ExitNodeId,
    ) -> zl_netutils::sentinel::ExitEvidence {
        let evidence =
            zl_netutils::sentinel::probe_sentinel(socks5, zl_netutils::time::SENTINEL_BUDGET).await;
        if !evidence.proves_the_exit() {
            self.convict(exit.clone());
        }
        evidence
    }

    /// - Starts up to `MAX_PROVING_BIRTHS` transports, one drawn exit each.
    /// - For `Role::IndexerClient`, runs the recorded first task through each
    ///   ready transport: a health round trip to the Session Indexer, or a
    ///   Sentinel probe when the session has no indexer.
    /// - Probes the Sentinel once a health round trip fails or has run for
    ///   `EXIT_ANNOUNCEMENT_GRACE`.
    /// - Logs a warning when the Sentinel answers for a round trip that did
    ///   not complete.
    /// - Convicts each exit that fails to bind or that the Sentinel finds
    ///   silent, and stops its transport.
    pub(crate) async fn acquire_for<A>(
        &self,
        role: crate::mixnet::roles::Role,
        acquirer: &A,
    ) -> Result<ProvenBirth, acquire::TransportError>
    where
        A: crate::mixnet::acquire::TransportAcquirable + ?Sized,
    {
        let first_task = match role {
            crate::mixnet::roles::Role::IndexerClient => self.first_task(),
            crate::mixnet::roles::Role::PriceFetch => first_task::BirthTask::RunByCaller,
        };
        // The birth channel is minted here, never taken from the caller, so
        // no candidate lifecycle can reach the session's subscribers: the
        // returned birth carries the channel, and the slot owner alone
        // decides what the session hears.
        let lifecycle = crate::mixnet::status_publisher();
        for _birth in 0..MAX_PROVING_BIRTHS {
            let (transport, socks5, lease) = match self.acquire_bound(acquirer, &lifecycle).await {
                Ok(bound) => bound,
                Err(failure) if failure.retryable() => {
                    // The whole drawn Clutch produced no ready bound
                    // transport within budget: convict its exits so the
                    // next draw learns — unless the child's own report was
                    // defective — and spend a birth on it.
                    log::warn!("a birth failed at the bind stage: {}", failure.cause);
                    if failure.condemns_drawn() {
                        for node in failure.drawn {
                            self.convict(node);
                        }
                    }
                    continue;
                }
                Err(failure) => return Err(failure.cause),
            };
            let step = match &first_task {
                first_task::BirthTask::HealthRoundTrip(indexer) => {
                    try_first_task(socks5, indexer).await
                }
                first_task::BirthTask::SentinelProbe => {
                    let evidence = zl_netutils::sentinel::probe_sentinel(
                        socks5,
                        zl_netutils::time::SENTINEL_BUDGET,
                    )
                    .await;
                    match evidence.proves_the_exit() {
                        true => first_task::Step::Stand,
                        false => first_task::Step::Convict,
                    }
                }
                first_task::BirthTask::RunByCaller => first_task::Step::Stand,
            };
            match step {
                first_task::Step::Convict => self.convict(lease.node().clone()),
                stood => {
                    if stood == first_task::Step::ChargeDestination {
                        log::warn!(
                            "the first task of the client on exit {} did not complete, and the Sentinel answered: the Session Indexer is charged and the birth stands",
                            lease.node()
                        );
                    }
                    return Ok(ProvenBirth {
                        transport,
                        lease,
                        lifecycle,
                    });
                }
            }
            transport.stop().await;
        }
        Err(acquire::TransportError::NoProvenExit {
            probed: MAX_PROVING_BIRTHS,
            budget: zl_netutils::time::SENTINEL_BUDGET,
        })
    }
}

/// One failed bind: its typed cause, and the exits the failed Clutch drew.
struct BindFailure {
    /// The typed failure the bind stage produced.
    cause: acquire::TransportError,
    /// The drawn exits, none of which produced a ready bound transport.
    drawn: Vec<crate::mixnet::ExitNodeId>,
}

impl BindFailure {
    /// A failure from before any Clutch was drawn, which no retry helps.
    fn undrawn(cause: acquire::TransportError) -> Self {
        BindFailure {
            cause,
            drawn: Vec::new(),
        }
    }

    /// Whether spending another birth can help: true for the failures of a
    /// drawn Clutch that would not repeat on fresh exits, false for the
    /// environment's own refusals — a missing binary, an unreachable host,
    /// an unseeded or exhausted pool.
    fn retryable(&self) -> bool {
        match &self.cause {
            acquire::TransportError::NotReady { .. }
            | acquire::TransportError::DiedDuringBootstrap { .. }
            | acquire::TransportError::StatusChannelClosed
            | acquire::TransportError::ExitOutsideClutch { .. } => !self.drawn.is_empty(),
            _ => false,
        }
    }

    /// Whether the failure indicts the drawn exits themselves: a Clutch
    /// that never became ready condemns its exits, while a defective exit
    /// report indicts the child, not the exits it failed to name.
    fn condemns_drawn(&self) -> bool {
        match &self.cause {
            acquire::TransportError::ExitOutsideClutch { .. } => false,
            acquire::TransportError::DiedDuringBootstrap {
                detail: Some(death),
            } => death.stage != zl_netutils::diag::NetOpStage::LocalProxyConnect,
            _ => true,
        }
    }
}

pub(crate) struct ProvenBirth {
    /// The ready transport.
    pub(crate) transport: crate::mixnet::MixnetProxy,
    /// The bound exit's lease.
    pub(crate) lease: exit_pool::Reservation,
    /// The birth's own status channel, carrying the condemned candidates'
    /// churn and the settled client's later transitions.
    pub(crate) lifecycle: crate::mixnet::driver::StatusPublisher,
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeTransport {
        ready: bool,
    }

    impl PoolTransport for FakeTransport {
        fn socks5_addr(&self) -> Option<std::net::SocketAddr> {
            self.ready
                .then(|| "127.0.0.1:7".parse().expect("the fake address parses"))
        }

        fn stop(self) -> impl std::future::Future<Output = ()> + Send {
            std::future::ready(())
        }
    }

    /// HYPOTHESIS: a member serves repeated dials for its one holder, then
    /// retires once.
    #[tokio::test]
    async fn a_member_serves_repeated_dials() {
        let member: Member<FakeTransport> = Member::new(
            FakeTransport { ready: true },
            exit_pool::Reservation::dangling_for_test("exit-shared"),
        );
        let first = member.addr().expect("a live shared member has an address");
        let second = member.addr().expect("a second dial is permitted");
        assert_eq!(first, second, "one tunnel serves the whole fan-out");
        member.retire().await;
    }

    /// HYPOTHESIS: clearing the acquirer forbids later births, the teardown
    /// property vacating a session relies on.
    #[test]
    fn clearing_the_acquirer_forbids_later_births() {
        let pools = Pools::new();
        assert!(
            pools.acquirer().is_none(),
            "a fresh session has no acquirer"
        );
        pools.clear_acquirer();
        assert!(pools.acquirer().is_none(), "clearing is idempotent");
    }
}

#[cfg(test)]
mod bind_failure_absorption {
    //! Finding F2's contract: a bind-stage failure spends a birth and
    //! convicts the drawn exits instead of escaping the six-birth loop.

    use std::sync::atomic::{AtomicUsize, Ordering};

    use zl_netutils::diag::{NetOpFailure, NetOpStage};

    use super::*;

    fn died_at(stage: NetOpStage) -> acquire::TransportError {
        acquire::TransportError::DiedDuringBootstrap {
            detail: Some(NetOpFailure::message(
                stage,
                "127.0.0.1:9",
                "a scripted death",
            )),
        }
    }

    fn condemns(cause: acquire::TransportError) -> bool {
        BindFailure {
            cause,
            drawn: vec![crate::mixnet::ExitNodeId::from("exit-0")],
        }
        .condemns_drawn()
    }

    #[test]
    fn a_death_at_the_local_listener_condemns_no_exit() {
        assert!(!condemns(died_at(NetOpStage::LocalProxyConnect)));
    }

    #[test]
    fn a_death_past_the_local_listener_condemns_the_drawn_exit() {
        assert!(condemns(died_at(NetOpStage::SocksHandshake)));
        assert!(condemns(died_at(NetOpStage::TunnelTransport)));
        assert!(condemns(acquire::TransportError::DiedDuringBootstrap {
            detail: None
        }));
        assert!(condemns(acquire::TransportError::NotReady {
            budget: zl_netutils::time::NYM_LIFECYCLE_TIMEOUT,
        }));
    }

    /// An acquirer whose every acquisition fails at the bind stage, with a
    /// census of exactly one exit per birth, so every drawn exit is
    /// distinct and every one of them is convicted.
    struct BindRefusingAcquirer {
        census: usize,
        acquisitions: AtomicUsize,
    }

    impl crate::mixnet::acquire::TransportAcquirable for BindRefusingAcquirer {
        async fn discover(
            &self,
        ) -> Result<std::collections::HashSet<crate::mixnet::ExitNodeId>, acquire::TransportError>
        {
            Ok((0..self.census)
                .map(|index| crate::mixnet::ExitNodeId::from(format!("exit-{index}").as_str()))
                .collect())
        }

        async fn acquire(
            &self,
            _exit_node: &crate::mixnet::ExitNodeId,
            _publisher: crate::mixnet::driver::StatusPublisher,
        ) -> Result<crate::mixnet::MixnetProxy, acquire::TransportError> {
            self.acquisitions.fetch_add(1, Ordering::AcqRel);
            Err(acquire::TransportError::NotReady {
                budget: zl_netutils::time::NYM_LIFECYCLE_TIMEOUT,
            })
        }

        fn rotation_verdict(&self) -> zl_netutils::provider::RotationVerdict {
            zl_netutils::provider::RotationVerdict::Never
        }
    }

    /// HYPOTHESIS: a bind-stage failure spends one of the six births and
    /// convicts every drawn exit, so the loop absorbs it and the final
    /// refusal is the typed NoProvenExit — never the first bind error
    /// escaping with nothing learned. Falsified if the loop exits early or
    /// the drawn-and-dead exits stay eligible.
    #[tokio::test]
    async fn a_bind_failure_spends_a_birth_and_convicts_the_drawn() {
        let pools = Pools::new();
        let acquirer = BindRefusingAcquirer {
            census: MAX_PROVING_BIRTHS,
            acquisitions: AtomicUsize::new(0),
        };
        let Err(refusal) = pools
            .acquire_for(crate::mixnet::roles::Role::IndexerClient, &acquirer)
            .await
        else {
            panic!("every bind fails, so no birth can succeed");
        };

        assert!(
            matches!(
                refusal,
                acquire::TransportError::NoProvenExit { probed, .. }
                    if probed == MAX_PROVING_BIRTHS
            ),
            "the loop absorbs bind failures into its budget, got: {refusal}"
        );
        assert_eq!(
            acquirer.acquisitions.load(Ordering::Acquire),
            MAX_PROVING_BIRTHS,
            "every birth was spent on an acquisition"
        );
        let convicted = {
            let exits = pools.exits.lock().expect("exit pool mutex");
            let now = Instant::now();
            (0..acquirer.census)
                .filter(|index| {
                    exits.convicted(
                        &crate::mixnet::ExitNodeId::from(format!("exit-{index}").as_str()),
                        now,
                    )
                })
                .count()
        };
        assert_eq!(
            convicted, acquirer.census,
            "every drawn-and-dead exit is convicted rather than staying eligible"
        );
    }
}

#[cfg(test)]
mod first_task_births {
    use super::*;
    use crate::mixnet::ExitNodeId;
    use crate::mixnet::acquire::{AnnouncingAcquirer, RotationVerdict};
    use crate::mixnet::roles::Role;
    use crate::testutils::socks5_relay::{Destination, Socks5Relay};

    const SENTINEL_ANSWER: &[u8] = b"!";

    fn sentinel_destination() -> Destination {
        (
            zl_netutils::sentinel::SENTINEL_HOST.to_string(),
            zl_netutils::sentinel::SENTINEL_PORT,
        )
    }

    fn census() -> Vec<ExitNodeId> {
        (0..MAX_PROVING_BIRTHS)
            .map(|index| ExitNodeId::from(format!("exit-{index}").as_str()))
            .collect()
    }

    fn acquirer_over(relay: &Socks5Relay) -> AnnouncingAcquirer {
        AnnouncingAcquirer {
            socks5_addr: relay.addr(),
            census: census(),
            yields: 0,
            rotation: RotationVerdict::Never,
        }
    }

    fn pools_with_a_first_task() -> std::sync::Arc<Pools> {
        let pools = Pools::new();
        pools.set_first_task(first_task::BirthTask::HealthRoundTrip(
            crate::mixnet::test_indexer(),
        ));
        pools
    }

    fn destination_of(indexer: &http::Uri) -> Destination {
        (
            indexer
                .host()
                .expect("a test indexer names a host")
                .to_string(),
            indexer.port_u16().expect("a test indexer names a port"),
        )
    }

    #[tokio::test]
    async fn an_answering_sentinel_after_a_failed_task_charges_the_destination() {
        let relay = Socks5Relay::launch().await;
        let answers = answer_the_sentinel(&relay).await;

        let step = try_first_task(relay.addr(), &crate::mixnet::test_indexer()).await;

        assert_eq!(step, first_task::Step::ChargeDestination);
        answers.abort();
    }

    #[tokio::test]
    async fn a_birth_without_a_session_indexer_convicts_on_a_silent_sentinel() {
        let relay = Socks5Relay::launch().await;
        let pools = Pools::new();
        pools.set_first_task(first_task::BirthTask::SentinelProbe);

        let refusal = pools
            .acquire_for(Role::IndexerClient, &acquirer_over(&relay))
            .await
            .map(|birth| birth.lease.node().clone());

        assert!(matches!(
            refusal,
            Err(acquire::TransportError::NoProvenExit {
                probed: MAX_PROVING_BIRTHS,
                ..
            })
        ));
        assert_eq!(convictions(&pools), MAX_PROVING_BIRTHS);
    }

    #[tokio::test]
    async fn a_birth_without_a_session_indexer_stands_on_a_sentinel_answer() {
        let relay = Socks5Relay::launch().await;
        let answers = answer_the_sentinel(&relay).await;
        let pools = Pools::new();
        pools.set_first_task(first_task::BirthTask::SentinelProbe);

        let birth = pools
            .acquire_for(Role::IndexerClient, &acquirer_over(&relay))
            .await
            .expect("the Sentinel answered, so the exit carries traffic");

        assert!(relay.requested().contains(&sentinel_destination()));
        assert_eq!(convictions(&pools), 0);
        birth.transport.stop().await;
        answers.abort();
    }

    #[tokio::test]
    async fn a_birth_after_an_indexer_switch_opens_its_round_trip_to_the_new_indexer() {
        let relay = Socks5Relay::launch().await;
        let answers = answer_the_sentinel(&relay).await;
        let abandoned: http::Uri = "https://abandoned.test:443"
            .parse()
            .expect("the literal is a well-formed https URI");
        let switched: http::Uri = "https://switched.test:443"
            .parse()
            .expect("the literal is a well-formed https URI");
        let pools = Pools::new();
        pools.set_first_task(first_task::BirthTask::HealthRoundTrip(abandoned.clone()));
        pools.follow_session_indexer(Some(switched.clone()));

        let birth = pools
            .acquire_for(Role::IndexerClient, &acquirer_over(&relay))
            .await
            .expect("the Sentinel answered, so the exit carries traffic");

        let requested = relay.requested();
        assert!(requested.contains(&destination_of(&switched)));
        assert!(!requested.contains(&destination_of(&abandoned)));
        birth.transport.stop().await;
        answers.abort();
    }

    struct RelayHost {
        socks5_addr: std::net::SocketAddr,
    }

    impl crate::mixnet::acquire::ProxyHosting for RelayHost {
        fn discover_exit_nodes(
            &self,
        ) -> Result<Vec<ExitNodeId>, crate::mixnet::acquire::HostRefusal> {
            Ok(census())
        }

        fn start_transport(
            &self,
            exit_node: &ExitNodeId,
        ) -> Result<crate::mixnet::acquire::HostedTransport, crate::mixnet::acquire::HostRefusal>
        {
            Ok(crate::mixnet::acquire::HostedTransport {
                socks5_addr: self.socks5_addr,
                exit_node: exit_node.clone(),
            })
        }

        fn rotation_verdict(&self) -> RotationVerdict {
            RotationVerdict::Never
        }
    }

    #[tokio::test]
    async fn a_hosted_birth_with_a_dead_indexer_stands_on_the_sentinel_and_convicts_nothing() {
        let relay = Socks5Relay::launch().await;
        let answers = answer_the_sentinel(&relay).await;
        let pools = pools_with_a_first_task();
        let acquirer = crate::mixnet::acquire::HostedAcquirer {
            provider: crate::mixnet::acquire::HostedProvider::owned_by(RelayHost {
                socks5_addr: relay.addr(),
            }),
        };

        let birth = pools
            .acquire_for(Role::IndexerClient, &acquirer)
            .await
            .expect("the Sentinel answered, so the exit carries traffic");

        assert!(relay.requested().contains(&sentinel_destination()));
        assert_eq!(convictions(&pools), 0);
        birth.transport.stop().await;
        answers.abort();
    }

    struct AddresslessTransport;

    impl PoolTransport for AddresslessTransport {
        fn socks5_addr(&self) -> Option<std::net::SocketAddr> {
            None
        }

        fn stop(self) -> impl std::future::Future<Output = ()> + Send {
            std::future::ready(())
        }
    }

    #[tokio::test]
    async fn a_member_without_an_address_retires_unconvicted() {
        let pools = Pools::new();
        let member = Member::new(
            AddresslessTransport,
            exit_pool::Reservation::dangling_for_test("exit-0"),
        );

        pools
            .retire_arbitrated(member, pools.arbitration_end())
            .await;

        assert_eq!(convictions(&pools), 0);
    }

    struct RelayedTransport(std::net::SocketAddr);

    impl PoolTransport for RelayedTransport {
        fn socks5_addr(&self) -> Option<std::net::SocketAddr> {
            Some(self.0)
        }

        fn stop(self) -> impl std::future::Future<Output = ()> + Send {
            std::future::ready(())
        }
    }

    fn member_over(relay: &Socks5Relay) -> Member<RelayedTransport> {
        Member::new(
            RelayedTransport(relay.addr()),
            exit_pool::Reservation::dangling_for_test("exit-0"),
        )
    }

    #[tokio::test]
    async fn an_arbitration_convicts_on_a_silent_sentinel() {
        let relay = Socks5Relay::launch().await;
        let pools = Pools::new();

        pools
            .retire_arbitrated(member_over(&relay), pools.arbitration_end())
            .await;

        assert_eq!(convictions(&pools), 1);
    }

    #[tokio::test]
    async fn an_ended_arbitration_convicts_nothing() {
        let relay = Socks5Relay::launch().await;
        let pools = Pools::new();
        let ended = pools.arbitration_end();

        pools.end_arbitrations();
        pools.retire_arbitrated(member_over(&relay), ended).await;

        assert_eq!(convictions(&pools), 0);
    }

    fn convictions(pools: &Pools) -> usize {
        let exits = pools
            .exits
            .lock()
            .expect("no test thread panicked while holding the exit pool");
        let now = Instant::now();
        census()
            .iter()
            .filter(|exit| exits.convicted(exit, now))
            .count()
    }

    /// - Spawns a task that answers every Sentinel dial the relay forwards.
    async fn answer_the_sentinel(relay: &Socks5Relay) -> tokio::task::JoinHandle<()> {
        let sentinel = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("an ephemeral loopback port binds");
        let (host, port) = sentinel_destination();
        relay.route(
            &format!("http://{host}:{port}/")
                .parse()
                .expect("the Sentinel's host and port form a URI"),
            sentinel
                .local_addr()
                .expect("a bound listener has an address"),
        );
        tokio::spawn(async move {
            while let Ok((mut probe, _)) = sentinel.accept().await {
                let _ = tokio::io::AsyncWriteExt::write_all(&mut probe, SENTINEL_ANSWER).await;
            }
        })
    }

    #[tokio::test]
    async fn a_lookup_birth_never_probes_the_sentinel() {
        let relay = Socks5Relay::launch().await;
        let pools = Pools::new();

        let birth = pools
            .acquire_for(Role::PriceFetch, &acquirer_over(&relay))
            .await
            .expect("a ready transport is a birth when the lookup is the first task");

        assert!(!relay.requested().contains(&sentinel_destination()));
        assert_eq!(convictions(&pools), 0);
        birth.transport.stop().await;
    }

    #[tokio::test]
    async fn an_answering_sentinel_charges_the_session_indexer() {
        let relay = Socks5Relay::launch().await;
        let answers = answer_the_sentinel(&relay).await;
        let pools = pools_with_a_first_task();

        let birth = pools
            .acquire_for(Role::IndexerClient, &acquirer_over(&relay))
            .await
            .expect("the Sentinel answered, so the exit carries traffic");

        assert!(relay.requested().contains(&sentinel_destination()));
        assert_eq!(convictions(&pools), 0);
        birth.transport.stop().await;
        answers.abort();
    }

    #[tokio::test]
    async fn a_silent_sentinel_convicts_the_exit() {
        let relay = Socks5Relay::launch().await;
        let pools = pools_with_a_first_task();

        let refusal = pools
            .acquire_for(Role::IndexerClient, &acquirer_over(&relay))
            .await
            .map(|birth| birth.lease.node().clone());

        assert!(matches!(
            refusal,
            Err(acquire::TransportError::NoProvenExit {
                probed: MAX_PROVING_BIRTHS,
                ..
            })
        ));
        assert_eq!(convictions(&pools), MAX_PROVING_BIRTHS);
    }
}
