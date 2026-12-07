//! Accepting by readiness on io_uring, for a listening socket that other
//! workers or processes accept from too.
//!
//! io_uring's accept (`IORING_OP_ACCEPT`) waits on the socket as an
//! exclusive waiter, and a new connection wakes only the first exclusive
//! waiter in the socket's queue, whichever worker or process it belongs to.
//! The woken ring runs the accept only when its thread enters the ring again
//! (`DEFER_TASKRUN`), so while that thread is blocked (a handler that calls
//! `std::thread::sleep`) every wake-up goes to it and does nothing:
//! connections wait in the shared queue while an idle worker, or another
//! process, waits behind it and is never woken. A socket that only one ring
//! accepts from (each worker's own `SO_REUSEPORT` socket, as `bind` makes)
//! does not have this problem.
//!
//! [`ReadyAccept`] instead waits until the socket is readable (a poll, which
//! wakes every waiter) and accepts without blocking itself: a blocked worker
//! takes no connection and keeps nobody else from taking one. It is used for
//! the sockets `giong dev` hands down (see `inherit`) and, while
//! `GIONG_SHARED_ACCEPT=poll` is set (a prototype hook, off by default), for
//! listeners made with `from_std`, which may be shared (systemd socket
//! activation, a supervisor that passes the socket to the next deploy).

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::pin::Pin;
use std::sync::OnceLock;
use std::task::{Context, Poll};

use crate::driver::Io;
use crate::op::Op;
use crate::sys::socket::Socket;

/// A listener's accepts by readiness (see the module).
#[derive(Default)]
pub(crate) struct ReadyAccept {
    /// The poll for readability, while one is armed.
    readable: RefCell<Option<Op<()>>>,
    /// `O_NONBLOCK` is set on the socket (shared by every descriptor of it,
    /// as the readiness drivers set it too).
    nonblocking: Cell<bool>,
}

// A listener stays `UnwindSafe`, as it was before it held a poll: a panic
// while one is polled leaves at worst a poll armed, which the next accept
// polls again or the listener's drop cancels.
impl std::panic::UnwindSafe for ReadyAccept {}

impl ReadyAccept {
    /// The next connection, as a close-on-exec, blocking descriptor (as
    /// io_uring's accept gives it).
    pub(crate) fn poll_accept(
        &self,
        sock: &Socket,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<Socket>> {
        let fd = sock.as_raw_fd();
        loop {
            if !self.nonblocking.get() {
                if let Err(e) = sock.set_nonblocking(true) {
                    return Poll::Ready(Err(e));
                }
                self.nonblocking.set(true);
            }
            // SAFETY: null address pointers ask for no peer address.
            let res = unsafe {
                libc::accept4(
                    fd,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    libc::SOCK_CLOEXEC,
                )
            };
            if res >= 0 {
                // SAFETY: a fresh descriptor returned by accept.
                return Poll::Ready(Ok(unsafe { Socket::from_raw_fd(res) }));
            }
            let err = io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::EAGAIN) => {}
                Some(libc::EINTR) => continue,
                _ => return Poll::Ready(Err(err)),
            }
            let mut readable = self.readable.borrow_mut();
            // SAFETY: the operation points at no memory.
            let op = readable.get_or_insert_with(|| unsafe { Op::new(Io::Readable { fd }, ()) });
            match Pin::new(op).poll(cx) {
                Poll::Ready((res, _, ())) => {
                    *readable = None;
                    if res < 0 && res != -libc::EINTR {
                        return Poll::Ready(Err(io::Error::from_raw_os_error(-res)));
                    }
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }

    /// Cancels the poll, if one is armed.
    #[cfg_attr(not(any(debug_assertions, feature = "dev")), allow(dead_code))]
    pub(crate) fn cancel(&self) {
        drop(self.readable.borrow_mut().take());
    }
}

/// Whether listeners made with `from_std` accept by readiness on io_uring:
/// `GIONG_SHARED_ACCEPT=poll`, read once. A prototype hook, off by default.
pub(crate) fn for_shared() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("GIONG_SHARED_ACCEPT").is_ok_and(|v| v.trim() == "poll"))
}
