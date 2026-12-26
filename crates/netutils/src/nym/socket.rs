//! Bytes delivered to the gateway on the client's socket, counted by the OS
//!
//! - Linux + Android: bytes acknowledged; iOS + macOS: bytes first sent (≈ acknowledged, see `apple`)
//! - nym-sdk's connection callback hands over each gateway socket before its connect: a duplicate
//!   descriptor kept here (same socket; valid whatever nym does with its own)
//! - duplicate closed at the next connection, or with the last [`GatewaySocket`] clone

#[cfg(target_vendor = "apple")]
#[path = "socket/apple.rs"]
mod os;
#[cfg(any(target_os = "linux", target_os = "android"))]
#[path = "socket/linux.rs"]
mod os;

use std::os::fd::{AsFd, BorrowedFd, OwnedFd, RawFd};
use std::sync::{Arc, Mutex, PoisonError};

use tokio::sync::watch;
use tokio::time::MissedTickBehavior;

use crate::time::MIXNET_DELIVERY_SAMPLE;

struct Tracked {
    socket: OwnedFd,
    counter: os::Counter,
}

/// Latest gateway socket of one nym client
#[derive(Clone, Default)]
pub(super) struct GatewaySocket(Arc<Mutex<Option<Tracked>>>);

impl GatewaySocket {
    /// nym-sdk's connection callback: `fd` = a gateway TCP socket, before its connect
    pub(super) fn track(&self, fd: RawFd) {
        // SAFETY: nym-gateway-client passes `as_raw_fd()` of a socket it holds open across the call
        let socket = unsafe { BorrowedFd::borrow_raw(fd) };
        let tracked = match socket.try_clone_to_owned() {
            Ok(socket) => Some(Tracked {
                socket,
                counter: os::Counter::default(),
            }),
            Err(error) => {
                tracing::warn!(%error, "gateway socket not tracked (send rate never adapts)");
                None
            }
        };
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = tracked;
    }

    /// Bytes delivered on the tracked socket since its connect
    fn delivered(&self) -> Option<u64> {
        let mut tracked = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let tracked = tracked.as_mut()?;
        tracked.counter.delivered(tracked.socket.as_fd())
    }
}

/// `socket`'s delivered bytes → `delivered` every [`MIXNET_DELIVERY_SAMPLE`], until every receiver
/// is gone
pub(super) async fn sample(socket: GatewaySocket, delivered: watch::Sender<Option<u64>>) {
    let mut samples = tokio::time::interval(MIXNET_DELIVERY_SAMPLE);
    samples.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = delivered.closed() => return,
            _ = samples.tick() => {}
        }
        delivered.send_replace(socket.delivered());
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};
    use std::net::{TcpListener, TcpStream};
    use std::os::fd::AsRawFd;

    use super::GatewaySocket;

    /// Untracked = no reading; tracked = exactly the bytes its peer has received, also once nym's
    /// own descriptor is closed
    #[test]
    fn a_tracked_socket_reports_the_bytes_delivered_to_its_peer() {
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        assert_eq!(
            std::mem::offset_of!(super::os::TcpInfo, bytes_acked),
            std::mem::offset_of!(libc::tcp_info, tcpi_bytes_acked),
            "own tcp_info head = libc's"
        );
        // Linux counts the SYN as one acknowledged byte, XNU counts payload only
        let syn = u64::from(cfg!(not(target_vendor = "apple")));

        let tracked = GatewaySocket::default();
        assert_eq!(tracked.delivered(), None, "no socket yet");

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let mut client =
            TcpStream::connect(listener.local_addr().expect("bound")).expect("connect");
        let (mut peer, _) = listener.accept().expect("accept");
        tracked.track(client.as_raw_fd());
        assert_eq!(tracked.delivered(), Some(syn), "nothing written");

        client.write_all(&[7; 5000]).expect("write");
        let mut received = [0; 5000];
        peer.read_exact(&mut received).expect("read");
        assert_eq!(tracked.delivered(), Some(syn + 5000), "read by the peer");

        // Linux: FIN acknowledged or not yet (+ 1 or + 0)
        drop(client);
        assert!(
            tracked.delivered() >= Some(syn + 5000),
            "own descriptor outlives nym's"
        );
    }
}
