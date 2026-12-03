//! The two proven exits a boot establishes, and the roles they carry.
#![forbid(unsafe_code)]

use futures::StreamExt as _;

use crate::mixnet::acquire::{TransportAcquirable, TransportError};
use crate::mixnet::pools::{Pools, ProvenBirth};

pub(crate) const ROLE_EXIT_COUNT: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Role {
    /// Fetches the price.
    PriceFetch,
    /// Carries Transmissions, and the only role whose client persists.
    IndexerClient,
}

pub(crate) struct RoleExits {
    /// The first exit to prove itself, whose client fetches the price.
    pub(crate) price: ProvenBirth,
    /// The second, whose client persists to carry Transmissions.
    pub(crate) indexer: ProvenBirth,
}

/// - Births `ROLE_EXIT_COUNT` Proven Clients concurrently over the network.
/// - Records each role's Exit Node in `pools`.
/// - Stops every client already proven when one birth refuses.
pub(crate) async fn prove_role_exits<A>(
    pools: &Pools,
    acquirer: &A,
) -> Result<RoleExits, TransportError>
where
    A: TransportAcquirable + ?Sized,
{
    let mut acquisitions = (0..ROLE_EXIT_COUNT)
        .map(|_| pools.acquire_proven(acquirer))
        .collect::<futures::stream::FuturesUnordered<_>>();

    let mut proven: Vec<ProvenBirth> = Vec::with_capacity(ROLE_EXIT_COUNT);
    while let Some(outcome) = acquisitions.next().await {
        match outcome {
            Ok(birth) => proven.push(birth),
            Err(refusal) => {
                // One acquisition exhausting its births means the mixnet
                // refused this session everything it asked for. Retire what
                // already proved rather than leaving clients behind a refusal.
                drop(acquisitions);
                for birth in proven {
                    birth.transport.stop().await;
                }
                return Err(refusal);
            }
        }
    }

    let mut assigned = proven.into_iter();
    let mut take = |role: Role| {
        let birth = assigned
            .next()
            .expect("the race yielded ROLE_EXIT_COUNT births, one per role taken here");
        pools.assign_role(role, birth.lease.node().clone());
        birth
    };
    Ok(RoleExits {
        price: take(Role::PriceFetch),
        indexer: take(Role::IndexerClient),
    })
}
