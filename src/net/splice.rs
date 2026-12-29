//! Moving bytes from one stream to another without the program touching
//! them: [`TcpStream::splice_to`](super::TcpStream::splice_to) and
//! [`UnixStream::splice_to`](super::UnixStream::splice_to).
//!
//! On Linux each step is a non-blocking `splice(2)` through a pipe, made by
//! the worker when the socket is ready, as `send_file` does with
//! `sendfile(2)`. io_uring's `IORING_OP_SPLICE` is not used: the kernel runs
//! it on a blocking io-wq thread for as long as it waits, one thread per idle
//! connection, while waiting for readiness costs no thread. Both Linux
//! drivers take this path. On macOS and Windows, which have no `splice`, the
//! same call is a copy loop through one buffer, with the same result.

use std::io;

use super::StreamSocket;
#[cfg(target_os = "linux")]
use super::{os_err, unexpected, Refused, Stopped};
#[cfg(target_os = "linux")]
use crate::driver::Io;
#[cfg(target_os = "linux")]
use crate::op::Op;
#[cfg(target_os = "linux")]
use crate::runtime;
#[cfg(target_os = "linux")]
use std::cell::RefCell;
#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicUsize, Ordering};
#[cfg(target_os = "linux")]
use std::sync::OnceLock;

/// Bytes moved before the task lets the worker's other tasks run.
const SPLICE_YIELD: u64 = 512 * 1024;
/// The capacity of a default pipe (16 pages), and the most one `splice(2)`
/// into such a pipe is asked for.
#[cfg(target_os = "linux")]
const PIPE_SMALL: u64 = 64 * 1024;
/// The capacity asked for a pipe that carries a stream (a call whose limit
/// is above [`PIPE_SMALL`]): `fs.pipe-max-size`'s default, the most an
/// unprivileged process may ask. One pass then moves what a fast socket
/// holds: a one-worker proxy of 8 streams spent 35% less CPU per GiB than
/// with 64 KiB pipes (`bench/results/pipelines`).
#[cfg(target_os = "linux")]
const PIPE_LARGE: u64 = 1024 * 1024;
/// Pipes a worker keeps for later calls, so that forwarding many bodies
/// does not create and close a pipe for each.
#[cfg(target_os = "linux")]
const PIPES_KEPT: usize = 4;
/// Up to this many bytes, a call copies through a buffer of its own instead
/// of splicing: with so little to move, the readiness wait and the two
/// `splice(2)` calls cost more than the copy saves.
#[cfg(target_os = "linux")]
const COPY_BELOW: u64 = 4096;
/// The buffer of the copy loop.
const COPY_CHUNK: u64 = 64 * 1024;

/// A stream that [`TcpStream::splice_to`](super::TcpStream::splice_to) and
/// [`UnixStream::splice_to`](super::UnixStream::splice_to) can move bytes
/// to: a [`TcpStream`](super::TcpStream) or a
/// [`UnixStream`](super::UnixStream). Sealed: it cannot be implemented
/// outside giong.
pub trait SpliceStream: sealed::Sealed {}

pub(crate) mod sealed {
    pub trait Sealed {
        #[allow(private_interfaces)]
        fn stream(&self) -> &super::StreamSocket;
    }
}

impl SpliceStream for super::TcpStream {}
impl sealed::Sealed for super::TcpStream {
    #[allow(private_interfaces)]
    fn stream(&self) -> &StreamSocket {
        &self.inner
    }
}

impl SpliceStream for super::UnixStream {}
impl sealed::Sealed for super::UnixStream {
    #[allow(private_interfaces)]
    fn stream(&self) -> &StreamSocket {
        self.stream_socket()
    }
}

impl StreamSocket {
    /// See [`TcpStream::splice_to`](super::TcpStream::splice_to).
    pub(crate) async fn splice_to(&self, to: &StreamSocket, limit: u64) -> io::Result<u64> {
        #[cfg(target_os = "linux")]
        return match self.splice_drain(to, limit).await? {
            Drained::End(n) => Ok(n),
            Drained::Some(n) if limit - n <= COPY_BELOW => self.copy_rest(to, limit, n).await,
            Drained::Some(n) => self.splice_rest(to, limit, n).await,
        };
        #[cfg(not(target_os = "linux"))]
        return self.copy_rest(to, limit, 0).await;
    }

    /// Hands what the pooled receive already took from the socket (io_uring
    /// only, after a `recv`) to `to`, in order, and stops that receive, so
    /// that `splice` continues exactly where `recv` left off. A piece that
    /// crosses `limit` is cut there and its rest put back for the next
    /// `recv`.
    #[cfg(target_os = "linux")]
    async fn splice_drain(&self, to: &StreamSocket, limit: u64) -> io::Result<Drained> {
        let mut moved = 0u64;
        while moved < limit && runtime::with_worker(|w| self.recv.is_active(w)) {
            let chunk = match std::future::poll_fn(|cx| self.poll_stop_recv(cx)).await {
                Stopped::Data(chunk) => chunk,
                Stopped::Item(0) => return Ok(Drained::End(moved)),
                Stopped::Item(res) if res < 0 => return Err(os_err(res)),
                Stopped::Item(_) => {
                    return Err(unexpected("io_uring returned data without a buffer"))
                }
                Stopped::Empty => break,
            };
            let left = limit - moved;
            if (chunk.len() as u64) > left {
                let cut = left as usize;
                let rest = chunk[cut..].to_vec();
                runtime::with_worker(|w| {
                    let key = self.recv.key(w);
                    w.driver.borrow_mut().unread_multi(key, rest);
                });
                let (res, _) = to.write_all(chunk[..cut].to_vec()).await;
                res?;
                return Ok(Drained::End(limit));
            }
            // A rare path (data `recv` took in ahead): a copy is fine.
            let (res, _) = to.write_all(chunk.to_vec()).await;
            res?;
            moved += chunk.len() as u64;
        }
        if moved >= limit {
            return Ok(Drained::End(moved));
        }
        Ok(Drained::Some(moved))
    }

    /// The `splice(2)` loop, from `moved` bytes already moved.
    #[cfg(target_os = "linux")]
    async fn splice_rest(&self, to: &StreamSocket, limit: u64, mut moved: u64) -> io::Result<u64> {
        if moved >= limit {
            return Ok(moved);
        }
        self.set_nonblocking()?;
        to.set_nonblocking()?;
        let (from, dest) = (self.sock.as_raw_fd(), to.sock.as_raw_fd());
        let pipe = Pipe::take(limit - moved > PIPE_SMALL)?;
        let chunk = pipe.capacity;
        let (pipe_read, pipe_write) = (pipe.read.as_raw_fd(), pipe.write.as_raw_fd());
        let mut since_yield = 0u64;
        let mut refused = Refused::default();
        while moved < limit {
            let want = (limit - moved).min(chunk) as usize;
            let n = match splice(from, pipe_write, want)? {
                Some(0) => break,
                Some(n) => n,
                None => {
                    ready(Io::Readable {
                        fd: from,
                        alone: false,
                    })
                    .await?;
                    continue;
                }
            };
            // Out of the pipe before more goes in: what it holds has left
            // `self` and must reach `to`.
            let mut left = n;
            while left > 0 {
                match splice(pipe_read, dest, left)? {
                    Some(0) => return Err(unexpected("splice moved nothing out of a full pipe")),
                    Some(m) => {
                        left -= m;
                        moved += m as u64;
                        refused = Refused::default();
                    }
                    None => refused.wait(dest).await?,
                }
            }
            since_yield += n as u64;
            if since_yield >= SPLICE_YIELD && moved < limit {
                // A fast pair of sockets never makes this wait: let the
                // worker's other tasks run in between.
                since_yield = 0;
                crate::yield_now().await;
            }
        }
        // Empty again: another call may use it.
        pipe.keep();
        Ok(moved)
    }

    /// The copy loop: of the systems without `splice`, and of small calls on
    /// Linux. From `moved` bytes already moved.
    async fn copy_rest(&self, to: &StreamSocket, limit: u64, mut moved: u64) -> io::Result<u64> {
        let mut buf = Vec::with_capacity((limit - moved).min(COPY_CHUNK) as usize);
        let mut since_yield = 0u64;
        while moved < limit {
            let left = limit - moved;
            if (buf.capacity() as u64) > left {
                // The last piece: ask for no more than `limit`.
                buf = Vec::with_capacity(left as usize);
            }
            buf.clear();
            let (res, b) = self.recv_into(buf).await;
            buf = b;
            let n = res?;
            if n == 0 {
                break;
            }
            let (res, b) = to.write_all(buf).await;
            buf = b;
            res?;
            moved += n as u64;
            since_yield += n as u64;
            if since_yield >= SPLICE_YIELD && moved < limit {
                since_yield = 0;
                crate::yield_now().await;
            }
        }
        Ok(moved)
    }
}

/// A pipe of the kernel's, both ends non-blocking, between two
/// `splice(2)` calls. Dropped, it is closed, unless [`keep`](Self::keep)
/// handed it back to the worker's cache (only when it is empty).
#[cfg(target_os = "linux")]
struct Pipe {
    read: OwnedFd,
    write: OwnedFd,
    /// What one splice into it is asked for: [`PIPE_LARGE`] once enlarged.
    capacity: u64,
}

#[cfg(target_os = "linux")]
thread_local! {
    /// Empty pipes kept for later calls on this thread, at most
    /// [`PIPES_KEPT`].
    static PIPES: RefCell<Vec<Pipe>> = const { RefCell::new(Vec::new()) };
}

/// Pipes enlarged to [`PIPE_LARGE`] that are open in this process. The
/// kernel counts every pipe page against the user, and once a user holds
/// `fs.pipe-user-pages-soft` pages (16,384 by default) it gives every new
/// pipe of that user, in any process, 2 pages. Enlarged pipes stay within a
/// quarter of that count (16 by default); calls past it get default pipes.
#[cfg(target_os = "linux")]
static LARGE_PIPES: AtomicUsize = AtomicUsize::new(0);

#[cfg(target_os = "linux")]
fn large_pipes_max() -> usize {
    static MAX: OnceLock<usize> = OnceLock::new();
    *MAX.get_or_init(|| {
        let pages_per_pipe = PIPE_LARGE / 4096;
        match crate::sys::pipe_user_pages_soft() {
            Some(0) => 256,
            Some(soft) => (soft / 4 / pages_per_pipe) as usize,
            None => 0,
        }
    })
}

#[cfg(target_os = "linux")]
impl Pipe {
    /// A pipe from the worker's cache, or a new one; enlarged if `large` and
    /// the process's budget allows it.
    fn take(large: bool) -> io::Result<Self> {
        let kept = PIPES.with(|p| {
            let mut p = p.borrow_mut();
            let at = p
                .iter()
                .position(|pipe| (pipe.capacity == PIPE_LARGE) == large)
                .or(if p.is_empty() {
                    None
                } else {
                    Some(p.len() - 1)
                })?;
            Some(p.swap_remove(at))
        });
        let mut pipe = match kept {
            Some(pipe) => pipe,
            None => {
                let (read, write) = crate::sys::splice_pipe()?;
                Self {
                    read,
                    write,
                    capacity: PIPE_SMALL,
                }
            }
        };
        if large && pipe.capacity != PIPE_LARGE {
            pipe.enlarge();
        }
        Ok(pipe)
    }

    /// Asks the kernel for [`PIPE_LARGE`] if the budget has room.
    fn enlarge(&mut self) {
        let max = large_pipes_max();
        let mut n = LARGE_PIPES.load(Ordering::Relaxed);
        loop {
            if n >= max {
                return;
            }
            match LARGE_PIPES.compare_exchange_weak(n, n + 1, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => break,
                Err(now) => n = now,
            }
        }
        if crate::sys::set_pipe_size(self.write.as_raw_fd(), PIPE_LARGE as i32) {
            self.capacity = PIPE_LARGE;
        } else {
            LARGE_PIPES.fetch_sub(1, Ordering::Relaxed);
        }
    }

    /// Hands the pipe, empty, back to the worker's cache, or closes it if the
    /// cache is full.
    fn keep(self) {
        let _ = PIPES.try_with(|p| {
            let mut p = p.borrow_mut();
            if p.len() < PIPES_KEPT {
                p.push(self);
            }
        });
    }
}

#[cfg(target_os = "linux")]
impl Drop for Pipe {
    fn drop(&mut self) {
        if self.capacity == PIPE_LARGE {
            LARGE_PIPES.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

/// What [`StreamSocket::splice_drain`] left to do.
#[cfg(target_os = "linux")]
enum Drained {
    /// Done: the stream ended or `limit` was reached, after this many bytes.
    End(u64),
    /// This many bytes moved; splice the rest.
    Some(u64),
}

/// One non-blocking `splice(2)` of up to `len` bytes: `Ok(None)` if either
/// side would have to wait.
#[cfg(target_os = "linux")]
fn splice(from: RawFd, to: RawFd, len: usize) -> io::Result<Option<usize>> {
    loop {
        let n = crate::sys::splice_nowait(from, to, len);
        if n >= 0 {
            return Ok(Some(n as usize));
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(crate::sys::errno::EINTR) => {}
            Some(crate::sys::errno::EAGAIN) => return Ok(None),
            _ => return Err(err),
        }
    }
}

/// Waits for `Io::Readable`. (For room, see [`Refused::wait`].)
#[cfg(target_os = "linux")]
async fn ready(io: Io) -> io::Result<()> {
    // SAFETY: the operation has no pointers.
    let (res, _, ()) = unsafe { Op::new(io, ()) }.await;
    if res < 0 {
        return Err(os_err(res));
    }
    Ok(())
}
