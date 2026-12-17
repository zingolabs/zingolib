//! Runs only after a server contact went unanswered: dead server or dead path?

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use tokio::net::TcpStream;
use tokio::task::JoinSet;

use crate::time::INDEXER_CONNECT_TIMEOUT;

/// Cloudflare + Google anycast, both families: TCP connect only, no bytes sent, no name to resolve
///
/// - IPv6-only network (NAT64): a socket to an IPv4 literal never connects, the IPv6 pair answers
#[rustfmt::skip]
pub(super) const REFERENCES: [SocketAddr; 4] = [
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), 443), // Cloudflare v4
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), 443), // Google v4
    SocketAddr::new(IpAddr::V6(Ipv6Addr::new(0x2606, 0x4700, 0x4700, 0, 0, 0, 0, 0x1111)), 443), // Cloudflare v6
    SocketAddr::new(IpAddr::V6(Ipv6Addr::new(0x2001, 0x4860, 0x4860, 0, 0, 0, 0, 0x8888)), 443), // Google v6
];

/// One round of dials, all at once: the first to connect = path up
pub(super) async fn any_answers(references: &[SocketAddr]) -> bool {
    let mut dials: JoinSet<bool> = references
        .iter()
        .map(|&reference| async move {
            let dial = TcpStream::connect(reference);
            matches!(
                tokio::time::timeout(INDEXER_CONNECT_TIMEOUT, dial).await,
                Ok(Ok(_))
            )
        })
        .collect();
    while let Some(dialled) = dials.join_next().await {
        if dialled.unwrap_or(false) {
            return true;
        }
    }
    false
}
