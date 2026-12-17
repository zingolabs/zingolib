//! Gateway socket options
//!
//! - `TCP_USER_TIMEOUT` = Linux + Android only (elsewhere a dead socket is found by the self-ping alone)

use std::os::fd::{BorrowedFd, RawFd};

use crate::time::MIXNET_GATEWAY_UNACKED;

/// nym-sdk's connection callback: `fd` = the gateway's TCP socket, before its connect
pub(super) fn bound_unacknowledged(fd: RawFd) {
    // SAFETY: nym-gateway-client passes `as_raw_fd()` of a socket it holds open across the call
    let socket = unsafe { BorrowedFd::borrow_raw(fd) };
    let bounded =
        socket2::SockRef::from(&socket).set_tcp_user_timeout(Some(MIXNET_GATEWAY_UNACKED));
    if let Err(error) = bounded {
        tracing::debug!(%error, "gateway socket left on the kernel's retransmission timeout");
    }
}
