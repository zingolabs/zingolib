//! iOS + macOS: `TCP_CONNECTION_INFO` → bytes first sent (`tcpi_txbytes` − `tcpi_txretransmitbytes`)
//!
//! - no acknowledged-bytes count in the public SDK (XNU keeps one, exports it only through the
//!   private `TCP_INFO`)
//! - first sent = acknowledged + in flight: equal growth once the send window stops opening, so a
//!   slow link's verdict comes later than on Linux (by the time the window takes to fill)

use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, BorrowedFd};

/// Head of XNU's `struct tcp_connection_info` (netinet/tcp.h, macOS 10.11 / iOS 9), through
/// `tcpi_txretransmitbytes`; own definition: `libc`'s puts both counters 64 bytes late
/// (rust-lang/libc#5689)
#[repr(C)]
struct TcpConnectionInfo {
    through_tfo_flags: [u32; 14],
    txpackets: u64,
    txbytes: u64,
    txretransmitbytes: u64,
}

const _: () = assert!(std::mem::offset_of!(TcpConnectionInfo, txbytes) == 64);
const _: () = assert!(size_of::<TcpConnectionInfo>() == 80);

/// `retransmitted`: `tcpi_txretransmitbytes` widened (kernel counter = `u32`, wraps at 4 GiB)
#[derive(Default)]
pub(super) struct Counter {
    retransmitted: u64,
}

impl Counter {
    /// Bytes first sent on `socket` since its connect (SYN + FIN not counted)
    pub(super) fn delivered(&mut self, socket: BorrowedFd<'_>) -> Option<u64> {
        let mut info = MaybeUninit::<TcpConnectionInfo>::zeroed();
        let mut len = libc::socklen_t::try_from(size_of::<TcpConnectionInfo>()).ok()?;
        // SAFETY: `socket` = an open descriptor; the kernel writes at most `len` bytes (= the size
        // of `info`) through the pointer and the count back into `len`
        let read = unsafe {
            libc::getsockopt(
                socket.as_raw_fd(),
                libc::IPPROTO_TCP,
                libc::TCP_CONNECTION_INFO,
                info.as_mut_ptr().cast(),
                &raw mut len,
            )
        };
        // SAFETY: zeroed at creation, every bit pattern a valid `TcpConnectionInfo`
        let info = unsafe { info.assume_init() };
        let whole = usize::try_from(len).ok()? == size_of::<TcpConnectionInfo>();
        if read != 0 || !whole {
            return None;
        }
        let low_32 = u64::from(u32::MAX);
        let now = info.txretransmitbytes & low_32;
        let before = self.retransmitted & low_32;
        let since = now.wrapping_sub(before) & low_32;
        self.retransmitted += since;
        info.txbytes.checked_sub(self.retransmitted)
    }
}
