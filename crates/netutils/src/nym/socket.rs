//! Gateway socket options, set by nym-sdk's connection callback before the socket connects
//!
//! - `SO_SNDBUF`: every Unix (socket2)
//! - `TCP_USER_TIMEOUT`: Linux + Android only (elsewhere a dead socket is found by the self-ping alone)

use std::os::fd::{BorrowedFd, RawFd};

#[cfg(any(target_os = "linux", target_os = "android"))]
use crate::time::MIXNET_GATEWAY_UNACKED;

/// Unsent + unacknowledged bytes before the socket stops taking writes = README floor's
/// bandwidth-delay product (500 kbit/s × 2 s)
///
/// - kernel default = autotuned multi-MB: slow uplink held 1.4–2.5 MB in flight (run 9), writes
///   never blocked, nym-sdk's `SendingDelayController` never slowed the main stream
/// - bounded: full buffer blocks nym's gateway writes → its queue fills → multiplier up (≤ 6×)
/// - fast link: never full (its BDP ≪ this) → nym's full rate
/// - Linux doubles the value set (skb overhead) and stops autotuning it
const SEND_BUFFER: usize = 500_000 / 8 * 2;

/// nym-sdk's connection callback: `fd` = the gateway's TCP socket, before its connect
pub(super) fn gateway_socket(fd: RawFd) {
    // SAFETY: nym-gateway-client passes `as_raw_fd()` of a socket it holds open across the call
    let socket = unsafe { BorrowedFd::borrow_raw(fd) };
    let socket = socket2::SockRef::from(&socket);
    if let Err(error) = socket.set_send_buffer_size(SEND_BUFFER) {
        tracing::warn!(%error, "gateway send buffer autotuned (slow uplink → nym never slows)");
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    if let Err(error) = socket.set_tcp_user_timeout(Some(MIXNET_GATEWAY_UNACKED)) {
        tracing::debug!(%error, "gateway socket left on the kernel's retransmission timeout");
    }
}

#[cfg(test)]
mod tests {
    use std::os::fd::AsRawFd;

    use socket2::{Domain, Protocol, Socket, Type};

    #[test]
    fn a_gateway_socket_is_bounded_in_queued_bytes_and_unacknowledged_time() {
        let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)).expect("socket");
        let autotuned = socket.send_buffer_size().expect("readable");
        super::gateway_socket(socket.as_raw_fd());
        let bounded = socket.send_buffer_size().expect("readable");
        // Linux reads back 2× the value set
        assert!(
            (super::SEND_BUFFER..=2 * super::SEND_BUFFER).contains(&bounded),
            "send buffer {bounded} (autotuned {autotuned}), set {}",
            super::SEND_BUFFER
        );
        #[cfg(any(target_os = "linux", target_os = "android"))]
        assert_eq!(
            socket.tcp_user_timeout().expect("readable"),
            Some(crate::time::MIXNET_GATEWAY_UNACKED)
        );
    }
}
