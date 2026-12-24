//! Linux + Android: `TCP_INFO` → `tcpi_bytes_acked`

use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, BorrowedFd};

/// Head of the kernel's `struct tcp_info` (linux/tcp.h, append-only), through `tcpi_bytes_acked`
/// (Linux 4.1); own definition: `libc` has none for Android
#[repr(C)]
pub(super) struct TcpInfo {
    through_total_retrans: [u32; 26],
    pacing_rate: u64,
    max_pacing_rate: u64,
    pub(super) bytes_acked: u64,
}

#[derive(Default)]
pub(super) struct Counter {}

impl Counter {
    /// Bytes the peer has acknowledged on `socket` since its connect (+ 1: the SYN)
    pub(super) fn delivered(&mut self, socket: BorrowedFd<'_>) -> Option<u64> {
        let mut info = MaybeUninit::<TcpInfo>::zeroed();
        let mut len = libc::socklen_t::try_from(size_of::<TcpInfo>()).ok()?;
        // SAFETY: `socket` = an open descriptor; the kernel writes at most `len` bytes (= the size
        // of `info`) through the pointer and the count back into `len`
        let read = unsafe {
            libc::getsockopt(
                socket.as_raw_fd(),
                libc::IPPROTO_TCP,
                libc::TCP_INFO,
                info.as_mut_ptr().cast(),
                &raw mut len,
            )
        };
        // SAFETY: zeroed at creation, every bit pattern a valid `TcpInfo`
        let info = unsafe { info.assume_init() };
        let whole = usize::try_from(len).ok()? == size_of::<TcpInfo>();
        (read == 0 && whole).then_some(info.bytes_acked)
    }
}
