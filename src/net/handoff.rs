//! Taking a connection out of the driver, so that its descriptor can go to
//! another process (giong-http's connection hand-over on deploy).
//!
//! On io_uring an idle stream keeps a multishot receive armed in the
//! kernel, which takes data into this process's buffer pool the moment it
//! arrives. Handing the descriptor over with that receive still armed would
//! let this process take bytes meant for the new one. So the receive is
//! cancelled first; what it completed before the cancellation took effect
//! stays queued in order, and is taken here and handed over with the
//! descriptor. Once the cancellation has completed the kernel holds no
//! reference to the socket for this process, and every byte that arrives
//! later waits in the socket for whoever reads it next.
//!
//! The epoll driver reads only when asked, so it holds no data; but its
//! epoll set keeps the socket's open file registered for as long as any
//! descriptor of that file stays open, in any process. The descriptor is
//! therefore taken out of the set (`EPOLL_CTL_DEL`) before it leaves, or the
//! old process would go on being told about a socket it no longer has.

use std::future::poll_fn;
use std::io;
use std::mem::ManuallyDrop;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::ptr;

use super::{os_err, unexpected, Stopped, StreamSocket};
use crate::runtime;

/// A connection taken out of the driver ([`TcpStream::detach`](super::TcpStream::detach)):
/// its descriptor, and the bytes the driver had received for it and nobody
/// had read yet, to be read before anything else the socket holds.
///
/// Hidden from the documentation and outside the semver promise.
#[doc(hidden)]
#[derive(Debug)]
pub struct Detached {
    pub fd: OwnedFd,
    pub received: Vec<u8>,
}

impl StreamSocket {
    pub(crate) async fn detach(self) -> Result<Detached, (Self, io::Error)> {
        if self.sends_in_flight.get() > 0 || self.send_abandoned.get() {
            let e = io::Error::new(
                io::ErrorKind::WouldBlock,
                "a send of this connection is still in flight",
            );
            return Err((self, e));
        }
        let mut received = Vec::new();
        let mut ended = None;
        if runtime::with_worker(|w| self.recv.is_active(w)) {
            loop {
                match poll_fn(|cx| self.poll_stop_recv(cx)).await {
                    Stopped::Data(chunk) => received.extend_from_slice(&chunk),
                    Stopped::Item(0) => {
                        ended = Some(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "the peer has ended its side of the connection",
                        ));
                        break;
                    }
                    Stopped::Item(res) if res < 0 => {
                        ended = Some(os_err(res));
                        break;
                    }
                    Stopped::Item(_) => {
                        ended = Some(unexpected("io_uring returned data without a buffer"));
                        break;
                    }
                    Stopped::Empty => break,
                }
            }
        }
        if let Some(e) = ended {
            // Back as it was: what was taken goes back to the front of the
            // queue, and the end of the stream (or the error) is reported
            // again by the next receive, since the socket still holds it.
            if !received.is_empty() {
                runtime::with_worker(|w| {
                    if let Some((key, _)) = self.recv.key.get() {
                        w.driver.borrow_mut().unread_multi(key, received);
                    }
                });
            }
            return Err((self, e));
        }
        let mut this = ManuallyDrop::new(self);
        let fd = this.sock.as_raw_fd();
        runtime::with_worker(|w| {
            // The receive is stopped and empty: its entry goes now.
            this.recv.release(w);
            w.driver.borrow_mut().release_fd(fd);
        });
        // SAFETY: `this` is never dropped, so the socket is taken out of it
        // exactly once, and the only other field that owns anything is
        // dropped in place here, once.
        let sock = unsafe {
            ptr::drop_in_place(&mut this.zero_copy_copied);
            ManuallyDrop::take(&mut this.sock)
        };
        // SAFETY: the descriptor `sock` owned, taken over.
        let fd = unsafe { OwnedFd::from_raw_fd(sock.into_raw_fd()) };
        Ok(Detached { fd, received })
    }
}
