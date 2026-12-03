//! The two proven exits a boot establishes, and the roles they carry.
#![forbid(unsafe_code)]

use crate::mixnet::acquire::{TransportAcquirable, TransportError};
use crate::mixnet::pools::{Pools, ProvenBirth};

pub const ROLE_EXIT_COUNT: usize = 2;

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

/// - Births one client for each role concurrently over the network.
/// - Records each role's Exit Node in `pools`.
/// - Stops the client that was born when the other birth refuses.
pub(crate) async fn prove_role_exits<A>(
    pools: &Pools,
    acquirer: &A,
) -> Result<RoleExits, TransportError>
where
    A: TransportAcquirable + ?Sized,
{
    let births = tokio::join!(
        pools.acquire_for(Role::PriceFetch, acquirer),
        pools.acquire_for(Role::IndexerClient, acquirer),
    );
    match births {
        (Ok(price), Ok(indexer)) => {
            pools.assign_role(Role::PriceFetch, price.lease.node().clone());
            pools.assign_role(Role::IndexerClient, indexer.lease.node().clone());
            Ok(RoleExits { price, indexer })
        }
        (Ok(born), Err(refusal)) | (Err(refusal), Ok(born)) => {
            born.transport.stop().await;
            Err(refusal)
        }
        (Err(refusal), Err(_)) => Err(refusal),
    }
}
