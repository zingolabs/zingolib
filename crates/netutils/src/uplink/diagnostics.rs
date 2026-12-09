//! Runs only after a failed indexer contact: dead server or dead path?

use std::net::{Ipv4Addr, SocketAddr};

use tokio::net::TcpStream;
use tokio::task::JoinSet;

use super::{Dial, Recorder};
use crate::time::INDEXER_CONNECT_TIMEOUT;

/// Cloudflare + Google anycast: TCP connect only, no bytes sent, no name to resolve
pub(super) const REFERENCES: [SocketAddr; 2] = [
    SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), 443),
    SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), 443),
];

/// One round of reference dials per failed server contact: any answer = path up
pub(super) async fn refer(recorder: Recorder, references: Vec<SocketAddr>) {
    loop {
        recorder.server_failed().await;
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
        let mut reached = false;
        while let (false, Some(dialled)) = (reached, dials.join_next().await) {
            reached = dialled.unwrap_or(false);
        }
        recorder.reference_dialled(match reached {
            true => Dial::Connected,
            false => Dial::Failed,
        });
    }
}
