//! Gateway socket's send buffer, held short: a link slower than the constant-rate stream refuses
//! writes within [`SEND_BUFFER`] → nym's own send-delay controller slows the stream
//!
//! - OS default = megabytes (tens of seconds of the stream queued before nym sees a refused write)
//! - nym-sdk hands the socket over on Unix only (Windows: OS default kept)

use std::os::fd::{BorrowedFd, RawFd};

use socket2::SockRef;

/// Unsent + unacknowledged bytes the gateway socket holds (≈ 0.5 s of nym's 20 ms stream at
/// 2.7 kB a packet; Linux books it at twice the size)
const SEND_BUFFER: usize = 64 * 1024;

/// nym-sdk's connection callback: `fd` = a gateway TCP socket, before its connect
pub(super) fn shorten_send_buffer(fd: RawFd) {
    // SAFETY: nym-gateway-client passes `as_raw_fd()` of a socket it holds open across the call
    let socket = unsafe { BorrowedFd::borrow_raw(fd) };
    if let Err(error) = SockRef::from(&socket).set_send_buffer_size(SEND_BUFFER) {
        tracing::warn!(%error, "gateway socket keeps the OS send buffer (slow links back up)");
    }
}

#[cfg(test)]
mod tests {
    use std::net::{TcpListener, TcpStream};
    use std::os::fd::AsRawFd;

    use socket2::SockRef;

    #[test]
    fn a_gateway_socket_holds_at_most_its_short_send_buffer() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let client = TcpStream::connect(listener.local_addr().expect("bound")).expect("connect");

        super::shorten_send_buffer(client.as_raw_fd());

        let held = SockRef::from(&client)
            .send_buffer_size()
            .expect("SO_SNDBUF");
        #[cfg(any(target_os = "linux", target_os = "android"))]
        assert_eq!(held, 131_072, "Linux reports twice the 64 KiB set");
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        assert_eq!(held, 65_536);
    }
}
