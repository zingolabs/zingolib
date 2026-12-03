//! Exit identity, health, Exit Pool.
#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::sync::{Arc, Mutex, Weak};

use rand::seq::IndexedRandom as _;

/// Exit Node identity, as announced.
#[derive(
    Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(into = "String", try_from = "String")]
pub struct ExitNodeId(String);

impl ExitNodeId {
    /// Wire string.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Trims; refuses blank.
    pub fn parse(candidate: &str) -> Result<Self, BlankExitNodeId> {
        let identity = candidate.trim();
        if identity.is_empty() {
            return Err(BlankExitNodeId);
        }
        Ok(ExitNodeId(identity.to_string()))
    }
}

/// Blank candidate.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("an Exit Node identity cannot be blank")]
pub struct BlankExitNodeId;

impl TryFrom<String> for ExitNodeId {
    type Error = BlankExitNodeId;

    fn try_from(candidate: String) -> Result<Self, Self::Error> {
        ExitNodeId::parse(&candidate)
    }
}

impl From<ExitNodeId> for String {
    fn from(identity: ExitNodeId) -> Self {
        identity.0
    }
}

impl std::fmt::Display for ExitNodeId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(any(test, feature = "testutils"))]
impl From<&str> for ExitNodeId {
    fn from(identity: &str) -> Self {
        ExitNodeId::parse(identity).expect("test exit identities are non-blank")
    }
}

#[cfg(test)]
mod identity_tests {
    use super::{BlankExitNodeId, ExitNodeId};

    /// HYPOTHESIS: minting trims the candidate and refuses a blank, so the
    /// spawned and hosted paths cannot mint unequal spellings of one exit or
    /// an empty identity. Falsified if whitespace survives or a blank mints.
    #[test]
    fn minting_trims_and_refuses_a_blank() {
        assert_eq!(
            ExitNodeId::parse(" exit-alpha ").expect("non-blank mints"),
            ExitNodeId::parse("exit-alpha").expect("non-blank mints"),
        );
        assert_eq!(ExitNodeId::parse(""), Err(BlankExitNodeId));
        assert_eq!(ExitNodeId::parse("   "), Err(BlankExitNodeId));
        assert_eq!(
            ExitNodeId::try_from(String::from("  ")),
            Err(BlankExitNodeId)
        );
    }
}

/// Draw refusal.
#[derive(Debug, thiserror::Error)]
pub enum ExitPoolError {
    /// Population unknown.
    #[error("the exit pool has no population yet")]
    NotSeeded,
    /// Every exit is held or convicted.
    #[error("no exit is drawable: {held} held, {convicted} convicted, {population} known")]
    Exhausted {
        /// Reservations issued.
        held: usize,
        /// Unissued exits convicted within the epoch.
        convicted: usize,
        /// Population size.
        population: usize,
    },
}

/// Issued reservation; recycles on drop.
pub struct Reservation {
    node: ExitNodeId,
    ledger: Weak<Mutex<ExitPool>>,
}

impl Reservation {
    /// Reserved identity.
    pub fn node(&self) -> &ExitNodeId {
        &self.node
    }

    /// Ledgerless reservation, for tests.
    #[cfg(any(test, feature = "testutils"))]
    pub fn dangling_for_test(node: &str) -> Self {
        Reservation {
            node: ExitNodeId::from(node),
            ledger: Weak::new(),
        }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if let Some(ledger) = self.ledger.upgrade() {
            ledger
                .lock()
                .expect("exit pool mutex")
                .issued
                .remove(&self.node);
        }
    }
}

impl std::fmt::Debug for Reservation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reservation")
            .field("node", &self.node)
            .finish_non_exhaustive()
    }
}

impl PartialEq for Reservation {
    fn eq(&self, other: &Self) -> bool {
        self.node == other.node
    }
}

impl Eq for Reservation {}

impl std::hash::Hash for Reservation {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.node.hash(state);
    }
}

impl std::borrow::Borrow<ExitNodeId> for Reservation {
    fn borrow(&self) -> &ExitNodeId {
        &self.node
    }
}

// TODO: implement sensitivity to, and policy around, Nym epochs: the
// network's epoch boundaries are queryable, and the sliding one-hour
// window from the conviction instant is a stand-in for the real
// rotation edge.
#[derive(Default)]
pub struct NodeHealthIndex(std::collections::HashMap<ExitNodeId, std::time::Instant>);

impl NodeHealthIndex {
    /// - Supersedes any earlier conviction of `exit`.
    pub fn convict(&mut self, exit: ExitNodeId, at: std::time::Instant) {
        self.0.insert(exit, at);
    }

    pub fn convicted(&self, exit: &ExitNodeId, now: std::time::Instant) -> bool {
        self.0.get(exit).is_some_and(|convicted_at| {
            now.saturating_duration_since(*convicted_at) < crate::time::NYM_EPOCH
        })
    }
}

/// One reservation per node, one holder at a time.
#[derive(Default)]
pub struct ExitPool {
    population: HashSet<ExitNodeId>,
    issued: HashSet<ExitNodeId>,
    health: NodeHealthIndex,
}

impl ExitPool {
    /// Records the population, once.
    pub fn seed(&mut self, discovered: impl IntoIterator<Item = ExitNodeId>) {
        self.population = discovered.into_iter().collect();
    }

    /// Population known.
    pub fn is_seeded(&self) -> bool {
        !self.population.is_empty()
    }

    /// - Supersedes any earlier conviction of `exit`.
    pub fn convict(&mut self, exit: ExitNodeId, at: std::time::Instant) {
        self.health.convict(exit, at);
    }

    pub fn convicted(&self, exit: &ExitNodeId, now: std::time::Instant) -> bool {
        self.health.convicted(exit, now)
    }

    /// - Takes the pool's lock.
    /// - Issues one reservation, which no other draw returns until it drops.
    pub fn draw_exit(pool: &Arc<Mutex<ExitPool>>) -> Result<Reservation, ExitPoolError> {
        let now = std::time::Instant::now();
        let mut guarded = pool.lock().expect("exit pool mutex");
        if guarded.population.is_empty() {
            return Err(ExitPoolError::NotSeeded);
        }
        let unissued: Vec<&ExitNodeId> = guarded
            .population
            .iter()
            .filter(|node| !guarded.issued.contains(*node))
            .collect();
        let drawable: Vec<&ExitNodeId> = unissued
            .iter()
            .copied()
            .filter(|node| !guarded.health.convicted(node, now))
            .collect();
        let Some(node) = drawable.choose(&mut rand::rng()).copied().cloned() else {
            return Err(ExitPoolError::Exhausted {
                held: guarded.issued.len(),
                convicted: unissued.len(),
                population: guarded.population.len(),
            });
        };
        guarded.issued.insert(node.clone());
        Ok(Reservation {
            node,
            ledger: Arc::downgrade(pool),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A population wide enough that repeated draws reaching only a few
    /// exits would be unmistakable.
    const TIER_SPREAD_POPULATION: usize = 12;

    /// Draws enough to make an unshuffled tier's repetition unmistakable.
    const TIER_SPREAD_DRAWS: usize = 10;

    /// The smallest population that can be exhausted by one draw.
    const SOLE_EXIT: usize = 1;

    fn seeded(count: usize) -> Arc<Mutex<ExitPool>> {
        let pool = Arc::new(Mutex::new(ExitPool::default()));
        pool.lock()
            .unwrap()
            .seed((0..count).map(|index| ExitNodeId::from(format!("exit-{index}").as_str())));
        pool
    }

    /// HYPOTHESIS: the draw spreads load inside a tier by chance, so
    /// repeated draws over one wide tier reach beyond any fixed subset.
    /// Falsified if every draw binds the same exit.
    #[test]
    fn repeated_draws_spread_across_the_tier() {
        let pool = seeded(TIER_SPREAD_POPULATION);
        let mut seen = std::collections::HashSet::new();
        for _ in 0..TIER_SPREAD_DRAWS {
            let lease = ExitPool::draw_exit(&pool).expect("the tier draws");
            seen.insert(lease.node().clone());
            drop(lease);
        }
        assert!(
            seen.len() > SOLE_EXIT,
            "every draw bound the same exit of {TIER_SPREAD_POPULATION}: \
             the tier is unshuffled"
        );
    }

    /// HYPOTHESIS: a draw transfers its reservation, so a second draw can
    /// never repeat it. Falsified if one identity reaches two holders.
    #[test]
    fn a_reservation_is_never_issued_twice() {
        let pool = seeded(TIER_SPREAD_POPULATION);
        let first = ExitPool::draw_exit(&pool).expect("the first draw");
        let second = ExitPool::draw_exit(&pool).expect("the second draw");
        assert_ne!(
            first.node(),
            second.node(),
            "{} was issued to two holders at once",
            first.node()
        );
    }

    /// HYPOTHESIS: a discovery naming one exit twice seeds a single
    /// reservation, so the pool can never double-issue that identity and
    /// counts it once. Falsified if the refusal reports a population larger
    /// than the identities the pool can issue.
    #[test]
    fn a_duplicated_discovery_seeds_one_reservation() {
        let pool = Arc::new(Mutex::new(ExitPool::default()));
        let repeated = ExitNodeId::from("exit-repeated");
        pool.lock()
            .unwrap()
            .seed(vec![repeated.clone(), repeated.clone()]);
        let lease = ExitPool::draw_exit(&pool).expect("the only draw");
        assert_eq!(
            lease.node(),
            &repeated,
            "the repeated identity reserves once"
        );
        match ExitPool::draw_exit(&pool).expect_err("nothing is left to issue") {
            ExitPoolError::Exhausted {
                held, population, ..
            } => {
                assert_eq!(held, SOLE_EXIT, "the sole identity is held");
                assert_eq!(
                    population, SOLE_EXIT,
                    "the population counts identities rather than repeats"
                );
            }
            other => panic!("an exhausted pool refuses as Exhausted, got {other:?}"),
        }
    }

    /// HYPOTHESIS: the draw is uniform over the exits that are neither
    /// issued nor convicted, so a convicted exit is never drawn while its
    /// conviction stands. Falsified if any draw binds the convicted exit.
    #[test]
    fn a_convicted_exit_is_never_drawn() {
        let pool = seeded(TIER_SPREAD_POPULATION);
        let convicted = ExitNodeId::from("exit-0");
        pool.lock()
            .expect("no test thread panicked while holding the pool")
            .convict(convicted.clone(), std::time::Instant::now());
        for _ in 0..TIER_SPREAD_DRAWS {
            let lease = ExitPool::draw_exit(&pool).expect("eleven exits stay drawable");
            assert_ne!(lease.node(), &convicted);
        }
    }

    /// HYPOTHESIS: a pool whose every unissued exit is convicted refuses
    /// typed and counts the convictions, so the refusal tells a pool that
    /// is held from a pool that is condemned. Falsified if the draw issues
    /// the convicted exit or reports no conviction.
    #[test]
    fn a_wholly_convicted_pool_refuses_and_counts_its_convictions() {
        let pool = seeded(SOLE_EXIT);
        pool.lock()
            .expect("no test thread panicked while holding the pool")
            .convict(ExitNodeId::from("exit-0"), std::time::Instant::now());
        let refusal = ExitPool::draw_exit(&pool).expect_err("the sole exit is convicted");
        assert!(matches!(
            refusal,
            ExitPoolError::Exhausted {
                held: 0,
                convicted: SOLE_EXIT,
                population: SOLE_EXIT,
            }
        ));
    }

    /// HYPOTHESIS: a conviction lasts one Nym epoch from the instant it was
    /// earned, so an exit convicted an epoch ago is drawable again.
    /// Falsified if the lapsed conviction still reads as standing.
    #[test]
    fn a_conviction_lapses_after_one_epoch() {
        let mut index = NodeHealthIndex::default();
        let exit = ExitNodeId::from("exit-0");
        let convicted_at = std::time::Instant::now();
        index.convict(exit.clone(), convicted_at);
        assert!(index.convicted(&exit, convicted_at));
        assert!(!index.convicted(&exit, convicted_at + crate::time::NYM_EPOCH));
    }

    /// HYPOTHESIS: dropping a reservation recycles it, so an exhausted pool
    /// issues again only after its holder releases.
    #[test]
    fn dropping_replenishes_an_exhausted_pool() {
        let pool = seeded(SOLE_EXIT);
        let lease = ExitPool::draw_exit(&pool).expect("the only draw");
        let exhausted = ExitPool::draw_exit(&pool).expect_err("nothing is left to issue");
        assert!(matches!(exhausted, ExitPoolError::Exhausted { .. }));
        drop(lease);
        ExitPool::draw_exit(&pool).expect("a dropped reservation reissues");
    }

    /// HYPOTHESIS: cancelling a future that owns a reservation recycles it,
    /// the leak shape of an abandoned birth.
    #[test]
    fn a_cancelled_owner_recycles_by_drop() {
        let pool = seeded(SOLE_EXIT);
        let lease = ExitPool::draw_exit(&pool).expect("the only draw");
        let owner = async move {
            let _held = lease;
            std::future::pending::<()>().await;
        };
        drop(owner);
        ExitPool::draw_exit(&pool).expect("the cancelled owner's reservation reissues");
    }

    /// HYPOTHESIS: a reservation outliving its pool recycles into nothing
    /// rather than panicking.
    #[test]
    fn an_orphaned_reservation_drops_quietly() {
        let pool = seeded(SOLE_EXIT);
        let lease = ExitPool::draw_exit(&pool).expect("the only draw");
        drop(pool);
        drop(lease);
    }

    /// HYPOTHESIS: an unseeded pool refuses rather than drawing nothing
    /// silently.
    #[test]
    fn an_unseeded_pool_refuses() {
        let pool = Arc::new(Mutex::new(ExitPool::default()));
        assert!(matches!(
            ExitPool::draw_exit(&pool).expect_err("no population"),
            ExitPoolError::NotSeeded
        ));
        assert!(!pool.lock().unwrap().is_seeded());
    }
}
