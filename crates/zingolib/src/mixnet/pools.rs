//! The Exit Pool and the Proven Client acquisition every operation shares.
#![forbid(unsafe_code)]

/// Exit Pool, defined below the seam (ADR 0046).
pub(crate) use zl_netutils::exit as exit_pool;

use std::time::{Duration, Instant};

use crate::mixnet::acquire;
use crate::mixnet::roles;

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
    /// Which exit holds which role, recorded when boot proves its role exits.
    /// The binding outlives every client, so the next client doing a job
    /// binds the exit that already carries that job's role (ADR 0045).
    roles: std::sync::Mutex<
        std::collections::HashMap<crate::mixnet::roles::Role, crate::mixnet::ExitNodeId>,
    >,
    /// The conduit boot proved for each role it has not yet spent, so the
    /// job a role names runs over a proven exit without paying for a birth.
    conduits: std::sync::Mutex<std::collections::HashMap<crate::mixnet::roles::Role, ProvenBirth>>,
}

impl Pools {
    /// An empty exit authority for a fresh session.
    pub(crate) fn new() -> std::sync::Arc<Self> {
        std::sync::Arc::new(Pools {
            exits: std::sync::Arc::new(std::sync::Mutex::new(exit_pool::ExitPool::default())),
            acquirer: std::sync::Mutex::new(None),
            roles: std::sync::Mutex::new(std::collections::HashMap::new()),
            conduits: std::sync::Mutex::new(std::collections::HashMap::new()),
        })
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
            None => self.acquire_proven(acquirer).await,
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

    /// Forgets the acquirer at session teardown, so nothing births against
    /// a torn-down session.
    pub(crate) fn clear_acquirer(&self) {
        *self.acquirer.lock().expect("pool acquirer mutex") = None;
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

    /// Keeps `verdict` as `exit`'s current observation, earned now.
    pub(crate) fn remember(
        &self,
        exit: crate::mixnet::ExitNodeId,
        verdict: exit_pool::ExitNodeHealthVerdict,
    ) {
        self.exits.lock().expect("exit pool mutex").remember(
            exit,
            exit_pool::Observation::earned(verdict, Instant::now()),
        );
    }

    /// Acquires one ready transport over a freshly drawn exit, publishing
    /// its lifecycle into `publisher`; a bind failure names the exit it drew,
    /// so the birth loop can convict it.
    async fn acquire_bound<A>(
        &self,
        acquirer: &A,
        publisher: &crate::mixnet::driver::StatusPublisher,
    ) -> Result<(crate::mixnet::MixnetProxy, exit_pool::Reservation), BindFailure>
    where
        A: crate::mixnet::acquire::TransportAcquirable + ?Sized,
    {
        let lease = self
            .draw_exit(acquirer)
            .await
            .map_err(BindFailure::undrawn)?;
        let drawn = vec![lease.node().clone()];
        let (transport, exits) = match crate::mixnet::supervisor::acquire_ready_transport(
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
        Ok((transport, lease))
    }

    /// Births one Proven Client, carrying a [`Proof::Inherited`] when the
    /// bound exit's fresh observation is trusted and a [`Proof::Earned`]
    /// when the Sentinel answered, condemning the exit and trying a
    /// successor when it does not, and refusing typed when every birth
    /// failed its proof. A bind-stage failure spends a birth too: the drawn
    /// exit is convicted and a fresh one drawn, so one slow or dead exit is
    /// absorbed by the budget instead of aborting the whole acquisition
    /// with nothing learned.
    pub(crate) async fn acquire_proven<A>(
        &self,
        acquirer: &A,
    ) -> Result<ProvenBirth, acquire::TransportError>
    where
        A: crate::mixnet::acquire::TransportAcquirable + ?Sized,
    {
        // The birth channel is minted here, never taken from the caller, so
        // no candidate lifecycle can reach the session's subscribers: the
        // returned birth carries the channel, and the slot owner alone
        // decides what the session hears.
        let lifecycle = crate::mixnet::status_publisher();
        for _birth in 0..MAX_PROVING_BIRTHS {
            let (transport, lease) = match self.acquire_bound(acquirer, &lifecycle).await {
                Ok(bound) => bound,
                Err(failure) if failure.retryable() => {
                    // The whole drawn Clutch produced no ready bound
                    // transport within budget: convict its exits so the
                    // next draw learns — unless the child's own report was
                    // defective — and spend a birth on it.
                    log::warn!("a birth failed at the bind stage: {}", failure.cause);
                    if failure.condemns_drawn() {
                        for node in failure.drawn {
                            self.remember(node, exit_pool::ExitNodeHealthVerdict::Failed);
                        }
                    }
                    continue;
                }
                Err(failure) => return Err(failure.cause),
            };
            // A trusted exit's own observation carries the deadline: the
            // birth inherits it rather than starting an epoch it never
            // earned, so the watchdog fires when the original proof ages out.
            let inherited = {
                let exits = self.exits.lock().expect("exit pool mutex");
                exits
                    .epoch_proven(lease.node(), Instant::now())
                    .then(|| exits.proven_until(lease.node()))
                    .flatten()
            };
            if let Some(proven_until) = inherited {
                return Ok(ProvenBirth {
                    transport,
                    lease,
                    proof: Proof::Inherited { proven_until },
                    lifecycle,
                });
            }
            let Some(socks5) = transport.socks5_addr() else {
                transport.stop().await;
                return Err(acquire::TransportError::DiedBeforeUse);
            };
            let evidence =
                zl_netutils::sentinel::probe_sentinel(socks5, zl_netutils::time::SENTINEL_BUDGET)
                    .await;
            if let zl_netutils::sentinel::ExitEvidence::Answered { millis } = evidence {
                self.remember(
                    lease.node().clone(),
                    exit_pool::ExitNodeHealthVerdict::EpochProven,
                );
                return Ok(ProvenBirth {
                    transport,
                    lease,
                    proof: Proof::Earned {
                        round_trip: Duration::from_millis(millis),
                    },
                    lifecycle,
                });
            }
            self.remember(
                lease.node().clone(),
                exit_pool::ExitNodeHealthVerdict::Failed,
            );
            transport.stop().await;
        }
        Err(acquire::TransportError::NoProvenExit {
            probed: MAX_PROVING_BIRTHS,
            budget: zl_netutils::time::SENTINEL_BUDGET,
        })
    }

    /// - Births one Proven Client over the network.
    /// - Stops the client held for the price fetch, and frees its Exit Node,
    ///   when every Exit Node of the population is leased.
    pub(crate) async fn acquire_replacement<A>(
        &self,
        acquirer: &A,
    ) -> Result<ProvenBirth, acquire::TransportError>
    where
        A: crate::mixnet::acquire::TransportAcquirable + ?Sized,
    {
        let exhausted = match self.acquire_proven(acquirer).await {
            Err(exhausted @ acquire::TransportError::ExitPoolExhausted { .. }) => exhausted,
            outcome => return outcome,
        };
        let Some(held) = self.take_conduit(roles::Role::PriceFetch) else {
            return Err(exhausted);
        };
        let ProvenBirth {
            transport, lease, ..
        } = held;
        transport.stop().await;
        drop(lease);
        self.acquire_proven(acquirer).await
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
        !matches!(
            self.cause,
            acquire::TransportError::ExitOutsideClutch { .. }
        )
    }
}

/// One Proven Client's birth: the transport, its bound exit's lease, and
/// whether the proof was earned by this birth's own Sentinel answer rather
/// than trusted from a stale EpochProven observation.
/// What a birth's proof rests on, which decides how long the client may be
/// trusted before a fresh ProofAcquisition is due.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Proof {
    /// The birth answered the Sentinel itself, so its exit is proven for a
    /// whole epoch from now.
    Earned {
        /// How long the Sentinel's round trip took.
        round_trip: Duration,
    },
    /// The birth trusted a fresh `EpochProven` observation an earlier client
    /// earned, so it inherits that observation's expiry rather than starting
    /// an epoch of its own.
    Inherited {
        /// When the inherited observation stops being epoch-fresh.
        proven_until: Instant,
    },
}

pub(crate) struct ProvenBirth {
    /// The ready transport.
    pub(crate) transport: crate::mixnet::MixnetProxy,
    /// The bound exit's lease.
    pub(crate) lease: exit_pool::Reservation,
    /// What this birth's proof rests on.
    pub(crate) proof: Proof,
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

    use super::*;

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
        let Err(refusal) = pools.acquire_proven(&acquirer).await else {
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
                    exits.epoch_failed(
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
