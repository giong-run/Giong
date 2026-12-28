//! TCP, UDP and Unix sockets.
//!
//! * [`TcpListener::accept`] and [`UnixListener::accept`] use a **multishot
//!   accept**: one submission keeps producing connections.
//! * [`TcpStream::recv`], [`UnixStream::recv`] and [`UdpSocket::recv_from`]
//!   use a **multishot receive with provided buffers**: one submission per
//!   socket, and the kernel picks a buffer from the worker's shared pool only
//!   when data actually arrives — idle sockets pin no memory. A large
//!   message whose size is known, such as a body after its head, can go
//!   straight into a buffer of your own with [`TcpStream::recv_into`] and
//!   [`UnixStream::recv_into`], without a copy out of the pool.
//! * Writes take ownership of the buffer and return it with the result. Large
//!   writes on TCP from bytes that cannot change (`&'static [u8]`,
//!   `Rc<[u8]>`, `Arc<[u8]>`) go out **without a copy** where the kernel
//!   allows it ([`IoUringFeature::ZeroCopySend`](crate::IoUringFeature::ZeroCopySend)).
//! * [`TcpStream::splice_to`] and [`UnixStream::splice_to`] forward one
//!   stream's bytes to another **inside the kernel** (`splice(2)` through a
//!   pipe): what a proxy does with a body or a tunnel.
//! * Descriptors are closed through the ring, batched with everything else.
//!
//! That is how it works on io_uring. On the epoll driver the same calls
//! behave the same way, with a non-blocking system call made when the socket
//! is ready (see [`DriverKind`](crate::DriverKind)).

#[cfg(target_os = "linux")]
mod activation;
pub(crate) mod addr;
mod balance;
pub(crate) mod dns;
#[cfg(target_os = "linux")]
pub(crate) mod fds;
#[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
mod handoff;
#[cfg(feature = "unstable-udp-offload")]
mod heard;
// giong dev's socket hand-off: in debug builds, or with the `dev` feature.
// Elsewhere a stub that refuses to run under giong dev.
#[cfg(all(unix, any(debug_assertions, feature = "dev")))]
mod inherit;
#[cfg(all(unix, not(any(debug_assertions, feature = "dev"))))]
#[path = "net/inherit_off.rs"]
mod inherit;
#[cfg(target_os = "linux")]
mod room;
mod seats;
mod sendq;
mod share;
mod splice;
#[cfg(windows)]
mod spread;
pub(crate) mod udp;
mod unix;
#[cfg(windows)]
mod unix_windows;

#[cfg(target_os = "linux")]
pub use activation::{activated_sockets, ActivatedSocket};
pub use addr::{lookup_host, ToSocketAddrs};
pub use dns::{Resolver, ResolverConfig};
#[cfg(target_os = "linux")]
pub use fds::{PeerCred, MAX_FDS};
#[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
pub use handoff::Detached;
#[cfg(feature = "unstable-udp-offload")]
#[doc(hidden)]
pub use heard::{Heard, HeardFrom};
pub(crate) use sendq::SendQueue;
pub use splice::SpliceStream;
pub use udp::{Datagram, UdpSocket};
#[cfg(feature = "unstable-udp-offload")]
pub use udp::{SendOptions, GRO_RECV_BUFFER};
#[cfg(target_os = "linux")]
pub use unix::UnixDatagram;
pub use unix::{UnixListener, UnixSocketAddr, UnixStream};

use std::cell::{Cell, OnceCell};
use std::future::{poll_fn, Future};
use std::io;
use std::marker::PhantomData;
use std::mem::ManuallyDrop;
use std::net::{Shutdown, SocketAddr};
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, RawFd};
#[cfg(unix)]
use std::pin::pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use crate::sys::socket::{Domain, Protocol, SockAddr, Socket, Type};

use crate::buf::{is_shared, sharing, IoBuf, IoBufMut, RecvBuf, Sharing};
use crate::driver::{Driver, Io, MultiIo, MultiKind, MultiPoll, RecvKind, ZeroCopyHold};
use crate::error::{raise, Code};
use crate::executor::KeptWaker;
use crate::kbox::KernelBox;
#[cfg(unix)]
use crate::op::writable;
use crate::op::Op;
use crate::runtime::{self, Worker};
#[cfg(windows)]
use crate::sys::fd::{AsRawFd, FromRawFd, IntoRawFd};
pub(crate) use seats::{Owed, Seat, Seats};

/// The most buffers one `sendmsg` takes (`IOV_MAX` on Linux); a vectored
/// write with more sends them in several calls.
const IOV_MAX: usize = 1024;
/// The most one `sendfile` call is asked for (Linux sends at most this much
/// in one call anyway).
const SENDFILE_MAX: u64 = 0x7fff_f000;
/// The most one send on a stream hands to the kernel. Windows takes an
/// overlapped send whole while the socket's buffer has any room, whatever
/// its size and however long the peer has stopped reading: a 512 MiB write
/// to a peer that reads nothing completed at once, and the kernel then held
/// all of it, out of reach of a write timeout that counts from the last
/// progress. A megabyte at a time keeps what a stalled peer pins near the
/// socket's buffer, and costs one completion per megabyte.
#[cfg(windows)]
const STREAM_SEND_MAX: usize = 1 << 20;
/// macOS can queue part of a longer send and still fail it with `ENOBUFS`,
/// so a send there takes one of its chains at most (`nobufs::ONE_CHAIN`).
#[cfg(all(not(windows), any(target_os = "macos", giong_inject_enobufs)))]
const STREAM_SEND_MAX: usize = nobufs::ONE_CHAIN;
/// Elsewhere a send takes what the buffer holds, so only the 32-bit counts
/// limit it.
#[cfg(not(any(windows, target_os = "macos", giong_inject_enobufs)))]
const STREAM_SEND_MAX: usize = i32::MAX as usize;
/// Bytes `send_file` sends before it lets the worker's other tasks run.
#[cfg(unix)]
const SENDFILE_YIELD: u64 = 512 * 1024;

/// Waits until `fd`, a stream's, has something to read (`POLLIN`, the end
/// of the stream or an error), without reading it. A wake-up can be
/// spurious. One task at a time (`Io::Readable::alone`).
#[cfg(target_os = "linux")]
pub(crate) async fn fd_readable(fd: RawFd) -> io::Result<()> {
    // SAFETY: the operation points at no memory.
    let (res, _, ()) = unsafe { Op::new(Io::Readable { fd, alone: true }, ()) }.await;
    if res < 0 {
        Err(os_err(res))
    } else {
        Ok(())
    }
}

/// The wait of [`TcpStream::readable_unbound`]: a future with a name, for
/// a holder that keeps it in a field.
///
/// Hidden from the documentation and outside the semver promise: it
/// exists for `giong-http`.
#[doc(hidden)]
#[cfg(target_os = "linux")]
pub struct Readable(Op<()>);

#[cfg(target_os = "linux")]
impl Future for Readable {
    type Output = io::Result<()>;

    fn poll(mut self: std::pin::Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        std::pin::Pin::new(&mut self.0)
            .poll(cx)
            .map(
                |(res, _, ())| {
                    if res < 0 {
                        Err(os_err(res))
                    } else {
                        Ok(())
                    }
                },
            )
    }
}

#[cfg(target_os = "linux")]
impl std::fmt::Debug for Readable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Readable").finish_non_exhaustive()
    }
}

/// Whether, on the worker the caller runs on, [`TcpStream::readable`] and
/// `PipeReader::readable` can be waited on for a descriptor that other
/// threads read from too. Not with the io_uring driver on Linux 6.0, or on
/// 6.1 before 6.1.7: those kernels can lose the driver's wait when another
/// thread takes what the descriptor was ready with (a kernel bug, fixed in
/// 6.1.7 and 6.2). The wait then never ends, not even when it is dropped:
/// the driver keeps it for good, and what arrives later wakes nobody. A
/// descriptor with one reader is not concerned, on any kernel.
///
/// Whoever gives a descriptor a second reader asks this first, and does
/// not where it is `false`. `giong-http` reaches `readable` only through
/// its rescue of unstarted requests, which shares its connections between
/// workers and asks once per worker, before it shares anything: where this
/// is `false` it stays off, and the server receives through the driver as
/// it does without it.
///
/// Hidden from the documentation and outside the semver promise: it
/// exists for `giong-http`.
///
/// # Panics
///
/// Panics when called outside of a giong runtime (`GIONG-E0011`).
#[doc(hidden)]
#[cfg(target_os = "linux")]
pub fn readable_when_shared() -> bool {
    runtime::with_worker(|w| {
        w.driver.borrow().kind() != crate::DriverKind::IoUring || crate::driver::tracks_every_poll()
    })
}

pub(crate) fn os_err(res: i32) -> io::Error {
    io::Error::from_raw_os_error(-res)
}

/// [`os_err`] for the result of a stream send or connect. On macOS,
/// `ENOBUFS` there comes after the driver waited for network buffers (see
/// `driver/readiness/nobufs.rs`), and gets its code.
#[inline]
pub(crate) fn send_err(res: i32) -> io::Error {
    #[cfg(any(target_os = "macos", giong_inject_enobufs))]
    if res == -libc::ENOBUFS {
        return nobufs::exhausted(os_err(res));
    }
    os_err(res)
}

/// The waits for room of a loop that sends with system calls of its own
/// (`sendfile`, `splice`), since it last sent something.
#[cfg(unix)]
#[derive(Default)]
struct Refused {
    /// How often the socket was writable, yet refused the next byte.
    misled: u32,
}

#[cfg(unix)]
impl Refused {
    /// Waits after `EAGAIN` until it is worth another try.
    ///
    /// A socket can be writable and refuse all the same: Linux judges the
    /// first by the socket's own buffer, but at its limit for the memory of
    /// all TCP sockets it takes nothing more for one whose buffer has a fixed
    /// size (`SO_SNDBUF`). From the third time in a row on, a pause of 1 ms
    /// goes by first, doubling up to 32 ms, as the kernel itself pauses in a
    /// send that blocks.
    async fn wait(&mut self, fd: RawFd) -> io::Result<()> {
        let mut room = pin!(writable(fd));
        let mut polls = 0;
        let res = poll_fn(|cx| {
            polls += 1;
            room.as_mut().poll(cx)
        })
        .await;
        if res < 0 {
            return Err(os_err(res));
        }
        // On kqueue (0) the wait also ends when it is polled for another
        // reason, which says nothing about the socket.
        if polls == 1 || res > 0 {
            self.misled += 1;
            if self.misled > 2 {
                let pause = Duration::from_millis(1 << (self.misled - 3).min(5));
                crate::time::sleep(pause).await;
            }
        }
        Ok(())
    }
}

/// The net layer's part in waiting out a shortage of network buffers on
/// macOS: the connects the shortage broke after they began, and
/// `sendfile(2)`. The driver retries the rest (see
/// `driver/readiness/nobufs.rs`, whose steps these are). Datagram sends are
/// left alone: their `ENOBUFS` is returned as the kernel's error, as on
/// Linux, since a datagram may be dropped.
#[cfg(any(target_os = "macos", giong_inject_enobufs))]
pub(crate) mod nobufs {
    use std::io;
    use std::time::{Duration, Instant};

    use crate::sys::socket::Socket;

    use crate::error::{Code, Error};

    const GIVE_UP: Duration = Duration::from_secs(2);
    const FIRST: Duration = Duration::from_millis(1);
    const MOST: Duration = Duration::from_millis(32);

    /// What macOS hands a stream socket's protocol in one piece. `sosend`
    /// copies a write into chains of mbufs that end once they hold 64 KiB
    /// (`sosendmaxchain`), and passes each chain on before it builds the
    /// next. When the next one gets no buffer, the call fails with
    /// `ENOBUFS`, and the bytes of the chains passed on stay queued without
    /// being counted (`sendit` turns a partial write into a count only for
    /// `EINTR`, `ERESTART` and `EWOULDBLOCK`). A send of one chain or less
    /// is queued whole or not at all, so only such a send can be tried
    /// again after `ENOBUFS`: the stream sends of `net` take this much at
    /// most (`STREAM_SEND_MAX`), and the driver does not try a longer one
    /// again (`driver/readiness/nobufs.rs`). Seen as data sent twice (#945).
    pub(crate) const ONE_CHAIN: usize = 64 * 1024;

    /// `ENOBUFS` with its code, after giong waited for buffers.
    #[cold]
    pub(crate) fn exhausted(err: io::Error) -> io::Error {
        Error::new(
            Code::NetworkBuffersExhausted,
            "the system ran out of network buffers (ENOBUFS), and still had none after 2 s",
            "read from every connection promptly, cap how many connections can hold unread \
             data at once, and lower SO_RCVBUF if the program raised it; netstat -m shows how \
             many requests for network buffers macOS denied. If it keeps happening with \
             little in use, treat the error as transient and try again later.",
        )
        .with_source(err)
        .into()
    }

    pub(crate) fn is_exhausted(err: &io::Error) -> bool {
        crate::error::code(err) == Some(Code::NetworkBuffersExhausted)
    }

    /// Waits between tries, as the driver does, within [`GIVE_UP`] from when
    /// it was made.
    pub(crate) struct Backoff {
        since: Instant,
        step: Duration,
    }

    impl Backoff {
        pub(crate) fn new() -> Self {
            Self {
                since: crate::record::now(),
                step: Duration::ZERO,
            }
        }

        /// Waits for the next try; `false`, at once, if it would end past
        /// [`GIVE_UP`].
        pub(crate) async fn wait(&mut self) -> bool {
            self.step = if self.step.is_zero() {
                FIRST
            } else {
                (self.step * 2).min(MOST)
            };
            if self.since.elapsed() + self.step > GIVE_UP {
                return false;
            }
            crate::time::sleep(self.step).await;
            true
        }

        /// What is left of [`GIVE_UP`].
        pub(crate) fn left(&self) -> Duration {
            GIVE_UP.saturating_sub(self.since.elapsed())
        }
    }

    /// A socket from `make`. `socket(2)` fails with `ENOBUFS` when macOS
    /// has no buffer for the new socket; that error comes back with its
    /// code, for the caller to wait and try again.
    pub(crate) fn socket(make: impl Fn() -> io::Result<Socket>) -> io::Result<Socket> {
        #[cfg(giong_inject_enobufs)]
        if crate::inject_enobufs::socket() {
            return Err(exhausted(io::Error::from_raw_os_error(libc::ENOBUFS)));
        }
        make().map_err(|e| {
            if e.raw_os_error() == Some(libc::ENOBUFS) {
                exhausted(e)
            } else {
                e
            }
        })
    }
}

/// A multishot operation slot owned by a socket: the driver key plus the uid
/// of the worker whose driver it belongs to.
pub(crate) struct MultiSlot {
    kind: MultiKind,
    /// Its place among the tasks that wait for a pool buffer, once it has
    /// waited (see `BufPool::wait`).
    waits_at: Cell<u32>,
    key: Cell<Option<(usize, usize)>>,
}

impl MultiSlot {
    pub(crate) fn new(kind: MultiKind) -> Self {
        Self {
            kind,
            waits_at: Cell::new(0),
            key: Cell::new(None),
        }
    }

    /// The driver key on the current worker, creating the slot on first use.
    pub(crate) fn key(&self, w: &Worker) -> usize {
        match self.key.get() {
            Some((key, uid)) if uid == w.shared.uid => key,
            // First use — or the runtime that owned the old key is gone, in
            // which case its teardown already cancelled the operation.
            _ => {
                let key = w.driver.borrow_mut().new_multi(self.kind);
                self.key.set(Some((key, w.shared.uid)));
                key
            }
        }
    }

    /// `true` if a multishot operation has been set up on the current worker.
    pub(crate) fn is_active(&self, w: &Worker) -> bool {
        matches!(self.key.get(), Some((_, uid)) if uid == w.shared.uid)
    }

    /// Releases the slot: drops its multishot operation now, or at the next
    /// turn if the driver is borrowed.
    fn release(&self, w: &Worker) {
        if let Some((key, uid)) = self.key.take() {
            if uid == w.shared.uid {
                match w.driver.try_borrow_mut() {
                    Ok(mut driver) => {
                        driver.drop_multi(key);
                        driver.pool().stop_waiting(key, self.waits_at.get());
                    }
                    Err(_) => w.defer_drop_multi(key),
                }
            }
        }
    }
}

/// A pooled receive of less than this is a small message.
const SMALL_RECV: usize = 2048;

/// After this many small messages in a row, a stream in `bulk` mode goes
/// back to the multishot receive: its traffic is small messages again. (One
/// small receive alone proves nothing: the rest of a buffer the kernel has
/// partly filled can be small.)
const SMALL_RECVS_TO_LEAVE_BULK: u8 = 8;

/// What [`StreamSocket::recv_into`] found when it stopped the pooled receive.
enum Stopped {
    Data(RecvBuf),
    Item(i32),
    Empty,
}

/// One future's wait on a socket that several tasks may wait on at once (a
/// listener's `accept`, a datagram socket's `recv_from`), from its first
/// poll to its end.
///
/// While it is the only one that waits, which is nearly always, the socket
/// is polled with its task's waker. From the second one on, the socket is
/// polled with the waker of its [`Seats`], and each future has a seat
/// there while it waits. So the driver holds one waker for the socket
/// whatever number of tasks wait, the task that has waited longest is woken
/// first, and a future dropped while it waits (under a timeout, in a
/// `select`) leaves nothing behind: its seat is freed without a search, and
/// a wake-up it got and did not look at goes to the next task. So does the
/// wake-up of a future that is kept and not polled, when its task's turn
/// has ended (`Worker::wake_owed`).
///
/// A poll of the socket goes between [`before`](Self::before) and
/// [`polled`](Self::polled):
///
/// ```ignore
/// let with = waiting.before(cx);
/// let poll = self.poll_something(&mut Context::from_waker(with));
/// waiting.polled(poll.is_ready(), cx);
/// poll
/// ```
///
/// (Two calls around the poll, not one that takes it as a closure: the
/// poll then stays where its own code is, and is compiled as one piece
/// with it.)
pub(crate) struct Waiting<'a> {
    slot: &'a MultiSlot,
    seats: &'a Seats,
    seat: Seat,
}

impl<'a> Waiting<'a> {
    pub(crate) fn new(slot: &'a MultiSlot, seats: &'a Seats) -> Self {
        Self {
            slot,
            seats,
            seat: Seat::none(),
        }
    }

    /// Before a poll of the socket for the task of `cx`: the waker to poll
    /// the driver (and whatever else may wake the socket's waiters) with.
    /// The task's own while nobody else waits.
    #[inline(always)]
    pub(crate) fn before<'w>(&'w mut self, cx: &'w Context<'_>) -> &'w Waker {
        if self.seats.may_wait_alone(&self.seat) {
            cx.waker()
        } else {
            self.take_a_seat(cx)
        }
    }

    /// After that poll: `served` if it was ready.
    #[inline(always)]
    pub(crate) fn polled(&mut self, served: bool, cx: &Context<'_>) {
        // As before the poll: nothing else came or went during it, and
        // `take_a_seat` leaves no future that may wait alone.
        if !self.seats.may_wait_alone(&self.seat) {
            self.polled_seated(served, cx.waker());
        } else if served {
            self.seats.served_alone(&mut self.seat);
        } else {
            self.seats.wait_alone(&mut self.seat);
        }
    }

    /// [`before`](Self::before) when other futures wait on the socket too.
    /// The one that waited alone, if there is one, gets the first seat,
    /// with the waker the driver has for it.
    #[cold]
    #[inline(never)]
    fn take_a_seat<'w>(&'w mut self, cx: &'w Context<'_>) -> &'w Waker {
        if self.seats.one_waits_alone() {
            let from_driver = self.driver_leaves();
            self.seats.seat_the_one_alone(from_driver);
        }
        if self.seats.find(&mut self.seat) && self.seats.may_wait_alone(&self.seat) {
            // It waited alone, was woken, and those who came since have
            // all left: alone again.
            return cx.waker();
        }
        self.seats.look();
        self.seats.waker()
    }

    /// [`polled`](Self::polled) after a poll with the list's waker.
    #[cold]
    #[inline(never)]
    fn polled_seated(&mut self, served: bool, waker: &Waker) {
        if !served {
            self.seats.sit(&mut self.seat, waker);
        } else if self.seats.served(&mut self.seat) {
            // The last one: the driver need not keep the list's waker.
            drop(self.driver_leaves());
        }
    }

    /// Nothing waits on the socket any more with the waker the driver has
    /// for it: the driver gives it back.
    fn driver_leaves(&self) -> Option<KeptWaker> {
        runtime::try_with_worker(|w| {
            let (key, uid) = self.slot.key.get()?;
            if uid != w.shared.uid {
                return None;
            }
            // Borrowed only while the driver itself drops futures, which
            // it does not do for these.
            let mut driver = w.driver.try_borrow_mut().ok()?;
            driver.leave_multi(key)
        })
        .flatten()
    }

    /// The future is dropped while it waits.
    #[cold]
    #[inline(never)]
    fn give_up(&mut self) {
        if self.seats.may_wait_alone(&self.seat) {
            self.seats.served_alone(&mut self.seat);
            drop(self.driver_leaves());
            return;
        }
        let unseated = self.seats.find(&mut self.seat);
        if self.seats.given_up(&mut self.seat, unseated) {
            drop(self.driver_leaves());
        }
    }
}

impl Drop for Waiting<'_> {
    #[inline(always)]
    fn drop(&mut self) {
        // Nearly always it was served.
        if self.seat.is_taken() {
            self.give_up();
        }
    }
}

/// Closes `sock` through the current worker's ring, or directly if there is none.
pub(crate) fn close_socket(sock: &mut ManuallyDrop<Socket>, slot: &MultiSlot) {
    let fd = sock.as_raw_fd();
    let closed = runtime::try_with_worker(|w| {
        // Cancel the multishot operation first: it holds a reference to the
        // socket, which would otherwise stay open after the close. (If the
        // driver is borrowed, both are deferred, in this order.)
        slot.release(w);
        match w.driver.try_borrow_mut() {
            Ok(mut driver) => driver.close_sock(fd),
            Err(_) => w.defer_close_sock(fd),
        }
    })
    .is_some();
    if !closed {
        // SAFETY: `sock` is dropped exactly once, here.
        unsafe { ManuallyDrop::drop(sock) };
    }
}

/// A connection just accepted, not yet tied to a worker.
pub(crate) struct Accepted {
    pub(crate) sock: Socket,
    /// The accept made it non-blocking (`accept4` with `SOCK_NONBLOCK`, the
    /// epoll driver's, or `sys::accept` on macOS), so the worker that takes it need not (see
    /// `Driver::nonblocking_known`). It travels with the socket: a balanced
    /// listener may hand the socket to another worker.
    pub(crate) nonblocking: bool,
}

impl Accepted {
    /// A socket that may be blocking.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn unknown(sock: Socket) -> Self {
        Self {
            sock,
            nonblocking: false,
        }
    }
}

/// Whether the sockets giong makes for the current worker are made
/// non-blocking where they are made (see `Driver::nonblocking_sockets`).
/// Never on Windows, where the old paths stay.
#[inline]
pub(crate) fn nonblocking_sockets() -> bool {
    #[cfg(unix)]
    return runtime::nonblocking_sockets();
    #[cfg(windows)]
    false
}

/// A new socket, non-blocking from the start if `nonblocking` (see
/// [`nonblocking_sockets`]; ignored on Windows).
pub(crate) fn new_socket(
    domain: Domain,
    ty: Type,
    protocol: Option<Protocol>,
    nonblocking: bool,
) -> io::Result<Socket> {
    #[cfg(unix)]
    if nonblocking {
        return Socket::new_nonblocking(domain, ty, protocol);
    }
    let _ = nonblocking;
    Socket::new(domain, ty, protocol)
}

/// Tells the current worker's driver that `sock`, which a stream or
/// datagram socket of this worker now owns, is non-blocking already (see
/// `Driver::nonblocking_known`).
#[cfg(unix)]
pub(crate) fn nonblocking_known(sock: &Socket) {
    let fd = sock.as_raw_fd();
    runtime::try_with_worker(|w| {
        if let Ok(mut driver) = w.driver.try_borrow_mut() {
            driver.nonblocking_known(fd);
        }
    });
}

// ---------------------------------------------------------------- shared core

/// A listening stream socket: what [`TcpListener`] and [`UnixListener`] share.
pub(crate) struct ListenSocket {
    sock: ManuallyDrop<Socket>,
    accept: MultiSlot,
    /// The `accept` futures that wait at the moment.
    acceptors: Seats,
    /// A socket handed down by `giong dev`: it stops accepting when told to
    /// (see `inherit`).
    #[cfg(unix)]
    inherited: Option<Box<inherit::Accepting>>,
    _not_send: PhantomData<*const ()>,
}

impl ListenSocket {
    pub(crate) fn new(sock: Socket) -> Self {
        // macOS has no per-send flag against `SIGPIPE`: the socket carries
        // the option, and the connections it accepts inherit it. `sys::socket`
        // sets it on the sockets it creates; this covers a listener that
        // came from somewhere else (`from_std`).
        #[cfg(target_os = "macos")]
        drop(sock.set_nosigpipe(true));
        Self {
            sock: ManuallyDrop::new(sock),
            accept: MultiSlot::new(MultiKind::Accept),
            acceptors: Seats::of_a_socket(),
            #[cfg(unix)]
            inherited: None,
            _not_send: PhantomData,
        }
    }

    /// A socket `giong dev` handed down (see `inherit`).
    #[cfg(unix)]
    pub(crate) fn inherited(sock: Socket) -> Self {
        let mut listener = Self::new(sock);
        listener.inherited = Some(Box::default());
        // Under io_uring it waits with an operation of its own, which
        // gives no waker back.
        listener.acceptors = Seats::listed();
        listener
    }

    pub(crate) fn socket(&self) -> &Socket {
        &self.sock
    }

    pub(crate) async fn accept(&self) -> io::Result<StreamSocket> {
        let mut waiting = self.waiting();
        poll_fn(|cx| {
            let with = waiting.before(cx);
            let poll = self.poll_accept(&mut Context::from_waker(with));
            waiting.polled(poll.is_ready(), cx);
            poll.map_ok(StreamSocket::accepted)
        })
        .await
    }

    /// The place of one `accept` future among the tasks that wait on the
    /// listener (see [`Waiting`]).
    pub(crate) fn waiting(&self) -> Waiting<'_> {
        Waiting::new(&self.accept, &self.acceptors)
    }

    /// The next accepted socket, not yet tied to this worker.
    pub(crate) fn poll_accept(&self, cx: &mut Context<'_>) -> Poll<io::Result<Accepted>> {
        runtime::with_worker(|w| {
            #[cfg(unix)]
            if let Some(accepting) = &self.inherited {
                #[cfg(target_os = "linux")]
                if w.driver.borrow().kind() == crate::DriverKind::IoUring {
                    return inherit::poll_accept_uring(&self.sock, accepting, cx);
                }
                #[cfg(not(target_os = "linux"))]
                let _ = accepting;
                let key = self.accept.key(w);
                return inherit::poll_accept(&self.sock, key, &mut w.driver.borrow_mut(), cx);
            }
            let key = self.accept.key(w);
            let mut driver = w.driver.borrow_mut();
            loop {
                match driver.poll_multi(key, cx.waker()) {
                    MultiPoll::Item(res) if res >= 0 => {
                        return Poll::Ready(Ok(Accepted {
                            // SAFETY: a fresh descriptor returned by accept.
                            sock: unsafe { Socket::from_raw_fd(res as crate::sys::RawSock) },
                            #[cfg(unix)]
                            nonblocking: driver.nonblocking_sockets(),
                            #[cfg(windows)]
                            nonblocking: false,
                        }));
                    }
                    MultiPoll::Item(res) => return Poll::Ready(Err(os_err(res))),
                    MultiPoll::Data(_) => unreachable!("accept never receives data"),
                    MultiPoll::NeedArm => {
                        let fd = self.sock.as_raw_fd();
                        driver.arm_multi(key, MultiIo::Accept { fd });
                    }
                    MultiPoll::Pending => return Poll::Pending,
                }
            }
        })
    }
}

#[cfg(windows)]
impl ListenSocket {
    /// The connection the accept this listener has in the driver still
    /// takes, if it has one there; no further accept is started.
    pub(crate) fn poll_last_accept(&self, cx: &mut Context<'_>) -> Poll<io::Result<Accepted>> {
        let accepting = runtime::with_worker(|w| {
            let active = self.accept.is_active(w);
            if active {
                let key = self.accept.key(w);
                w.driver.borrow_mut().finish_multi(key);
            }
            active
        });
        if accepting {
            self.poll_accept(cx)
        } else {
            Poll::Pending
        }
    }

    /// The connection an accept of this listener completed with and nobody
    /// collected, for a listener that goes away while others share its
    /// address: closed with the listener, it would be lost to them.
    pub(crate) fn take_accepted(&self) -> Option<Socket> {
        runtime::try_with_worker(|w| {
            if !self.accept.is_active(w) {
                return None;
            }
            let key = self.accept.key(w);
            let socket = w.driver.try_borrow_mut().ok()?.take_accepted(key)?;
            // SAFETY: a socket the driver accepted and hands over.
            Some(unsafe { Socket::from_raw_fd(socket as crate::sys::RawSock) })
        })
        .flatten()
    }
}

impl Drop for ListenSocket {
    fn drop(&mut self) {
        // An inherited listener's poll, if armed, is cancelled first.
        #[cfg(unix)]
        drop(self.inherited.take());
        close_socket(&mut self.sock, &self.accept);
    }
}

/// A zero-copy send may carry this many bytes from buffers that can change
/// (the head of an HTTP response, say) by copying them aside; with more, it
/// is sent with a copy.
const ZERO_COPY_SCRATCH_MAX: usize = 4096;

/// What a stream socket connects to: on Linux an address with what has to
/// stay as it is until the kernel is done with that. One type for every
/// socket: with a connect that is generic over it, every TCP connect cost 65
/// instructions more, also without `unstable-grants` (its future was copied
/// into its box as a whole; `bench/grants.sh`, feature off).
#[cfg(target_os = "linux")]
use fds::Peer as ConnectTo;
#[cfg(not(target_os = "linux"))]
use SockAddr as ConnectTo;

/// A connected stream socket: what [`TcpStream`] and [`UnixStream`] share.
pub(crate) struct StreamSocket {
    sock: ManuallyDrop<Socket>,
    recv: MultiSlot,
    /// `O_NONBLOCK` is known to be set: always under epoll, and under
    /// io_uring once `send_file` has set it.
    nonblocking: Cell<bool>,
    /// Whether large sends from bytes that cannot change may go out without
    /// a copy: not on a Unix socket, nor once the kernel refused (kernel
    /// TLS) or copied anyway (loopback).
    zero_copy: Cell<bool>,
    /// Set by the driver when the kernel copied a zero-copy send after all;
    /// made at the first zero-copy send.
    zero_copy_copied: OnceCell<Rc<Cell<bool>>>,
    /// Sends of this socket waiting in the driver (see [`SendInFlight`]).
    sends_in_flight: Cell<u32>,
    /// A send was dropped before its result: it may still go out later, so
    /// a send made directly could overtake it. Never cleared.
    send_abandoned: Cell<bool>,
    /// A Unix socket (see [`end_was_missed`](Self::end_was_missed)).
    unix: Cell<bool>,
    /// A receive can come back short with more data queued (see
    /// [`recv_stops_short`](Self::recv_stops_short)).
    stops_short: Cell<bool>,
    /// Data was taken from the multishot receive since the socket was last
    /// checked for an end of stream the kernel did not report.
    check_end: Cell<bool>,
    /// `recv_into` has been used, and small messages have not come in a row
    /// since: the pooled receive takes one buffer at a time instead of all
    /// the data there is (io_uring).
    /// 0, or 1 plus the number of small messages received in a row since.
    bulk: Cell<u8>,
    /// The last receive of `recv_into` brought [`RECV_AT_ONCE_MIN`] bytes or
    /// more, and none is out: the next asks the socket at once.
    #[cfg(target_os = "linux")]
    flowing: Cell<bool>,
    _not_send: PhantomData<*const ()>,
}

/// A stream send of at least this many bytes that are the task's own (a
/// `Vec`, a `String`, an owned `Cow`: bytes it has usually just written)
/// goes to the kernel at once on io_uring, also while other tasks are
/// runnable (see [`StreamSocket::send_now`]).
///
/// A send through the driver waits in the submission queue until the
/// worker's turn ends. For a small one that is the point: the sends of the
/// whole turn share one system call. A large one gains little from that (a
/// system call is small beside its copy) and loses more: by the end of a
/// turn that answers several such requests the bytes have left the cache
/// they were written through, so the kernel's copy is slower, and the
/// answer has waited for the others to be built.
///
/// Measured with 16 connections on one core (`bench/results/large-sends`):
/// with the answer built for each request, at-once sends of 64 KiB serve 6%
/// more requests a second with a 99th percentile a third lower, of 32 KiB
/// 4% fewer. Shared bytes (`'static`, `Rc<[u8]>`, `Arc<[u8]>`) keep waiting
/// for the turn's end: nothing wrote them just now, 64 KiB of them served
/// from one buffer lose 4 to 7% sent at once, and on a real network
/// interface they go out without a copy, which only the driver can do.
const SEND_AT_ONCE_MIN: usize = 64 * 1024;

/// After a receive of `recv_into` this large, the next one on io_uring asks
/// the socket at once: a client sending a large body has usually sent more
/// by then, and taken in the same turn, the pieces of one body stay in the
/// CPU's cache, where one piece of each connection per turn pushes the
/// others' out. Request bodies of 200 and 900 KB over HTTP/1.1: about 30%
/// more a second on one core. A smaller receive says the socket is about
/// empty, and asking again would be a system call for nothing.
#[cfg(target_os = "linux")]
const RECV_AT_ONCE_MIN: usize = 32 * 1024;

/// Counts a send that waits in the driver, so that [`StreamSocket::send_now`]
/// never sends ahead of it. Dropped before the send's result (a cancelled
/// write), it marks the socket for good: the kernel may still send those
/// bytes, and only sends through the driver stay behind them.
struct SendInFlight<'a> {
    sock: &'a StreamSocket,
    done: bool,
}

impl<'a> SendInFlight<'a> {
    fn new(sock: &'a StreamSocket) -> Self {
        sock.sends_in_flight.set(sock.sends_in_flight.get() + 1);
        Self { sock, done: false }
    }

    fn finish(mut self) {
        self.done = true;
    }
}

impl Drop for SendInFlight<'_> {
    fn drop(&mut self) {
        self.sock
            .sends_in_flight
            .set(self.sock.sends_in_flight.get() - 1);
        if !self.done {
            self.sock.send_abandoned.set(true);
        }
    }
}

impl StreamSocket {
    pub(crate) fn new(sock: Socket) -> Self {
        Self::with_mode(sock, false)
    }

    /// A stream for `sock`, which is non-blocking already if `known`.
    fn with_mode(sock: Socket, known: bool) -> Self {
        // macOS waits in a send to a full socket even with `MSG_DONTWAIT`
        // (the flag only keeps a receive from waiting there), so a stream is
        // non-blocking from the start: a send made outside the driver, as
        // giong-compat's direct sends are, must never hold the worker. The
        // driver would set the mode at the first operation anyway.
        // Windows has no per-call flag at all: a send made outside the
        // driver (giong-compat, giong-tls) waits unless the socket is
        // non-blocking, and an accepted socket meets the driver only at its
        // first operation, which may come after such a send.
        #[cfg(any(target_os = "macos", windows))]
        let nonblocking = known || sock.set_nonblocking(true).is_ok();
        #[cfg(target_os = "linux")]
        let nonblocking = known;
        Self {
            sock: ManuallyDrop::new(sock),
            recv: MultiSlot::new(MultiKind::Recv),
            nonblocking: Cell::new(nonblocking),
            zero_copy: Cell::new(true),
            zero_copy_copied: OnceCell::new(),
            sends_in_flight: Cell::new(0),
            send_abandoned: Cell::new(false),
            unix: Cell::new(false),
            check_end: Cell::new(false),
            stops_short: Cell::new(false),
            bulk: Cell::new(0),
            #[cfg(target_os = "linux")]
            flowing: Cell::new(false),
            _not_send: PhantomData,
        }
    }

    /// A stream for a connection just accepted (see [`Accepted`]).
    pub(crate) fn accepted(accepted: Accepted) -> Self {
        if accepted.nonblocking {
            Self::nonblocking(accepted.sock)
        } else {
            Self::new(accepted.sock)
        }
    }

    /// A stream for `sock`, which was made non-blocking where it was made
    /// (see [`nonblocking_sockets`]): the driver is told, and sets no mode.
    fn nonblocking(sock: Socket) -> Self {
        #[cfg(unix)]
        nonblocking_known(&sock);
        Self::with_mode(sock, true)
    }

    /// A Unix socket: the kernel cannot send from it without a copy, and its
    /// multishot receive can miss the end of the stream (see
    /// [`end_was_missed`](Self::end_was_missed)).
    pub(crate) fn unix(self) -> Self {
        self.zero_copy.set(false);
        self.unix.set(true);
        self
    }

    /// Whether the peer of a Unix socket has stopped sending and the kernel's
    /// multishot receive may have left that unreported. Asked once each time
    /// the reader has taken everything that was received.
    ///
    /// On newer kernels (seen on 6.18.44 and 6.18.63, not on 6.12.117) a
    /// multishot receive that has emptied a Unix socket goes back to waiting
    /// without trying once more. When the data arrived together with the
    /// peer's `shutdown(Write)` and was taken in a pass of its own (more than
    /// 32 buffers were waiting, or the receive was being set up), nothing
    /// wakes the receive again: the end of the stream is never reported, and
    /// a reader that waits for it hangs until the peer closes. A bare ring
    /// without giong shows the same; TCP sockets do not.
    ///
    /// A shutdown that the kernel missed came before the last data was
    /// taken, so it shows here; one that comes later wakes the receive as
    /// usual. Starting the receive again makes the kernel read once more,
    /// which finds the end.
    fn end_was_missed(&self) -> bool {
        if !self.unix.get() || !self.check_end.replace(false) {
            return false;
        }
        #[cfg(windows)]
        return false;
        #[cfg(unix)]
        {
            let mut fd = libc::pollfd {
                fd: self.sock.as_raw_fd(),
                events: crate::sys::POLL_PEER_CLOSED,
                revents: 0,
            };
            // SAFETY: one valid `pollfd`, and a timeout of zero: this only reads
            // the socket's state.
            let ready = unsafe { libc::poll(&mut fd, 1, 0) };
            let missed = ready > 0
                && fd.revents & (crate::sys::POLL_PEER_CLOSED | libc::POLLHUP | libc::POLLERR) != 0;
            #[cfg(feature = "unstable-record")]
            let missed = crate::record::flag(crate::record::FLAG_END_MISSED, missed);
            missed
        }
    }

    /// Where a send of `len` bytes from buffers that cannot change should go
    /// out without a copy: the flag the driver sets if the kernel copied it
    /// after all. `None` sends with a copy.
    ///
    /// A zero-copy send has its result before the kernel stops reading the
    /// buffers (once the peer has acknowledged the data), so only buffers
    /// that nobody can change while the driver keeps them ([`sharing`])
    /// qualify: the write then returns at once, and a writer that sends piece
    /// after piece is not held to one piece per round trip.
    fn zero_copy_report(&self, len: usize) -> Option<Rc<Cell<bool>>> {
        if !self.zero_copy.get()
            || !runtime::with_worker(|w| w.driver.borrow().zero_copy_min())
                .is_some_and(|min| len >= min)
        {
            return None;
        }
        let copied = self.zero_copy_copied.get_or_init(Rc::default);
        if copied.get() {
            self.zero_copy.set(false);
            return None;
        }
        Some(copied.clone())
    }

    /// Connects a socket made by `make` to `addr`. On macOS, a socket that
    /// could not be made for want of network buffers is made again, and a
    /// connect that the shortage broke after it began is made again on a new
    /// socket. All of it stays within the 2 s the driver waits for buffers:
    /// a connect on a new socket gets what is left of them, not 2 s of its
    /// own.
    ///
    /// `make` is told whether to make the socket non-blocking (see
    /// [`nonblocking_sockets`]; [`new_socket`] does as it says).
    pub(crate) async fn connect_new(
        make: impl Fn(bool) -> io::Result<Socket>,
        addr: ConnectTo,
    ) -> io::Result<Self> {
        let nonblocking = nonblocking_sockets();
        #[cfg(any(target_os = "macos", giong_inject_enobufs))]
        {
            let make = || make(nonblocking);
            let mut backoff = nobufs::Backoff::new();
            let mut res = match nobufs::socket(make) {
                Ok(sock) => Self::connect(sock, nonblocking, addr.clone()).await,
                Err(e) => Err(e),
            };
            loop {
                match res {
                    Err(e) if nobufs::is_exhausted(&e) && backoff.wait().await => {
                        res = match nobufs::socket(make) {
                            Ok(sock) => {
                                let connect = Self::connect(sock, nonblocking, addr.clone());
                                match crate::time::timeout(backoff.left(), connect).await {
                                    Ok(res) => res,
                                    // Out of time while the driver waited for
                                    // buffers (dropping the connect closed its
                                    // socket).
                                    Err(_) => Err(e),
                                }
                            }
                            Err(again) => Err(again),
                        };
                    }
                    res => return res,
                }
            }
        }
        #[cfg(not(any(target_os = "macos", giong_inject_enobufs)))]
        Self::connect(make(nonblocking)?, nonblocking, addr).await
    }

    /// Connects `sock` to `addr` through the driver. `nonblocking`: `sock`
    /// was made non-blocking (see [`nonblocking_sockets`]).
    pub(crate) async fn connect(
        sock: Socket,
        nonblocking: bool,
        addr: ConnectTo,
    ) -> io::Result<Self> {
        // On the heap so the address the operation points at does not move
        // with the future.
        let addr = KernelBox::new(addr);
        let to = addr.get();
        #[cfg(target_os = "linux")]
        let to = to.addr();
        let io = Io::Connect {
            fd: sock.as_raw_fd(),
            addr: to.as_ptr() as *const crate::sys::SockAddr,
            len: to.len(),
            // The driver takes it from here, at the connect's first step.
            nonblocking,
        };
        // Owned as a stream from here on, so that a connect that fails, or
        // whose future is dropped, still closes the socket through the
        // driver. The epoll driver registered the descriptor for the
        // attempt; closed behind its back, the number would stay marked as
        // registered, and the next socket to get it would never be woken.
        let stream = Self::with_mode(sock, nonblocking);
        // SAFETY: the operation's only pointer is to the address in its
        // `KernelBox`.
        let (res, _, _addr) = unsafe { Op::new(io, addr) }.await;
        if res < 0 {
            let err = send_err(res);
            #[cfg(target_os = "linux")]
            let err = _addr.get().explain(err);
            return Err(err);
        }
        Ok(stream)
    }

    pub(crate) fn socket(&self) -> &Socket {
        &self.sock
    }

    /// Shuts down the read half, the write half, or both. A reader waiting
    /// then sees the end of the stream, as on Unix: Windows ends no
    /// receive that waits in the kernel when the reading side is shut, so
    /// the driver ends it.
    pub(crate) fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        self.sock.shutdown(how)?;
        #[cfg(windows)]
        if how != Shutdown::Write {
            runtime::try_with_worker(|w| {
                if let Ok(mut driver) = w.driver.try_borrow_mut() {
                    driver.end_reads(self.sock.as_raw_fd());
                }
            });
        }
        Ok(())
    }

    pub(crate) async fn recv(&self) -> io::Result<RecvBuf> {
        poll_fn(|cx| self.poll_recv(cx)).await
    }

    /// See [`TcpStream::recv_idle`].
    /// Says that a receive can come back short with more data queued, as on
    /// a socket with kernel TLS (each receive stops at the end of a record),
    /// so that the epoll driver never takes a short receive to mean the
    /// socket is empty and waits for an event that will not come.
    pub(crate) fn recv_stops_short(&self) {
        self.stops_short.set(true);
        runtime::try_with_worker(|w| {
            if self.recv.is_active(w) {
                if let Some((key, _)) = self.recv.key.get() {
                    if let Ok(mut driver) = w.driver.try_borrow_mut() {
                        driver.recv_stops_short(key);
                    }
                }
            }
        });
    }

    pub(crate) fn recv_idle(&self) {
        runtime::try_with_worker(|w| {
            if self.recv.is_active(w) {
                if let Some((key, _)) = self.recv.key.get() {
                    if let Ok(mut driver) = w.driver.try_borrow_mut() {
                        driver.rest_multi(key, self.sock.as_raw_fd());
                    }
                }
            }
        });
    }

    /// See [`TcpStream::readable`].
    #[cfg(target_os = "linux")]
    pub(crate) async fn readable(&self) -> io::Result<()> {
        fd_readable(self.sock.as_raw_fd()).await
    }

    /// See [`TcpStream::readable_unbound`].
    ///
    /// # Safety
    ///
    /// As there: the wait is dropped before the stream.
    #[cfg(target_os = "linux")]
    pub(crate) unsafe fn readable_unbound(&self) -> Readable {
        let fd = self.sock.as_raw_fd();
        // SAFETY: the operation points at no memory, and the caller keeps
        // the descriptor open for as long as the operation lives.
        Readable(unsafe { Op::new(Io::Readable { fd, alone: true }, ()) })
    }

    /// See [`TcpStream::recv_now`].
    #[cfg(target_os = "linux")]
    pub(crate) fn recv_now(&self, buf: &mut Vec<u8>) -> io::Result<usize> {
        let fd = self.sock.as_raw_fd();
        let room = buf.capacity() - buf.len();
        let res = self.recv_dontwait(buf);
        // Nothing, or less than asked for: the socket is empty, which the
        // epoll driver remembers so that `readable` need not ask. Not at
        // the end of the stream (`Ok(0)`), which no event follows.
        let short = match &res {
            Ok(n) => *n != 0 && *n < room,
            Err(e) => e.kind() == io::ErrorKind::WouldBlock,
        };
        if short && !self.unix.get() && !self.stops_short.get() {
            runtime::try_with_worker(|w| {
                if let Ok(mut driver) = w.driver.try_borrow_mut() {
                    driver.recv_came_short(fd);
                }
            });
        }
        res
    }

    /// `recv(2)` that does not wait, into the free capacity of `buf`, whose
    /// length grows by the count returned.
    #[cfg(target_os = "linux")]
    fn recv_dontwait(&self, buf: &mut Vec<u8>) -> io::Result<usize> {
        let fd = self.sock.as_raw_fd();
        let free = buf.spare_capacity_mut();
        let room = free.len();
        loop {
            // SAFETY: `free` is writable for its length, and `fd` is this
            // stream's open socket.
            let n = unsafe { libc::recv(fd, free.as_mut_ptr().cast(), room, libc::MSG_DONTWAIT) };
            if n >= 0 {
                // SAFETY: the kernel wrote `n` bytes into the free capacity.
                unsafe { buf.set_len(buf.len() + n as usize) };
                return Ok(n as usize);
            }
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(crate::sys::errno::EINTR) {
                return Err(err);
            }
        }
    }

    pub(crate) fn poll_recv(&self, cx: &mut Context<'_>) -> Poll<io::Result<RecvBuf>> {
        runtime::with_worker(|w| {
            let key = self.recv.key(w);
            let mut driver = w.driver.borrow_mut();
            loop {
                match driver.poll_multi(key, cx.waker()) {
                    MultiPoll::Item(res) => {
                        return Poll::Ready(match res {
                            0 => Ok(RecvBuf::eof()),
                            n if n < 0 => Err(os_err(n)),
                            _ => Err(unexpected("io_uring returned data without a buffer")),
                        });
                    }
                    MultiPoll::Data(buf) => {
                        self.check_end.set(true);
                        let bulk = self.bulk.get();
                        if bulk > 0 {
                            self.bulk.set(match buf.len() < SMALL_RECV {
                                // Small messages again: back to the multishot
                                // receive, which costs less for them.
                                true if bulk > SMALL_RECVS_TO_LEAVE_BULK => 0,
                                true => bulk + 1,
                                false => 1,
                            });
                        }
                        return Poll::Ready(Ok(buf));
                    }
                    MultiPoll::NeedArm => {
                        let once = self.bulk.get() > 0 || driver.recv_once();
                        let kind = match once {
                            true => RecvKind::StreamOnce,
                            false => RecvKind::Stream,
                        };
                        if !wait_for_pool(&mut driver, cx, kind, key, &self.recv) {
                            return Poll::Pending;
                        }
                        let fd = self.sock.as_raw_fd();
                        let tcp = self.short_is_empty();
                        driver.arm_multi(key, MultiIo::Recv { fd, once, tcp });
                    }
                    MultiPoll::Pending => {
                        if driver.kind() == crate::DriverKind::IoUring && self.end_was_missed() {
                            driver.restart_multi(key);
                        }
                        return Poll::Pending;
                    }
                }
            }
        })
    }

    /// A receive that comes back short found the socket empty: a TCP
    /// stream's, unless told otherwise (`recv_stops_short`). A Unix stream
    /// stops short of a message that carries descriptors.
    #[inline]
    fn short_is_empty(&self) -> bool {
        !self.unix.get() && !self.stops_short.get()
    }

    pub(crate) async fn read<B: IoBufMut>(&self, mut buf: B) -> (io::Result<usize>, B) {
        if runtime::with_worker(|w| self.recv.is_active(w)) {
            let err = raise(
                Code::MixedReads,
                "read cannot be used after recv on the same stream",
                "use either recv (buffers from the runtime's pool) or read (your own buffer) on \
                 one stream, not both.",
            );
            return (Err(err), buf);
        }
        let len = buf.capacity().min(i32::MAX as usize) as u32;
        let io = Io::Recv {
            fd: self.sock.as_raw_fd(),
            buf: buf.as_mut_ptr(),
            len,
            short_is_empty: self.short_is_empty(),
        };
        // SAFETY: an `IoBufMut`'s bytes stay put when it moves.
        let (res, _, mut buf) = unsafe { Op::new(io, buf) }.await;
        if res < 0 {
            return (Err(os_err(res)), buf);
        }
        // SAFETY: the kernel wrote `res` bytes at the start of the buffer.
        unsafe { buf.set_init(res as usize) };
        (Ok(res as usize), buf)
    }

    /// Receives into the free capacity at the end of `buf` (8 KiB is made
    /// free if there is none), after whatever [`recv`](Self::recv) has taken
    /// from the socket already. Unlike `read`, it may follow `recv` on the
    /// same stream, and `recv` may follow it: the kernel's receive into the
    /// pool is stopped first, and the next `recv` starts it again. For a
    /// large body whose size is known, this saves copying it out of pool
    /// buffers. `Ok(0)` is the end of the stream. Until the pooled receive
    /// brings several small messages in a row, the stream's pooled receives
    /// take one buffer at a time.
    ///
    /// Not cancel safe, like `read`: if the future is dropped, bytes the
    /// receive had already taken from the socket are lost.
    pub(crate) async fn recv_into(&self, mut buf: Vec<u8>) -> (io::Result<usize>, Vec<u8>) {
        // From now on the pooled receive takes one buffer at a time, so the
        // next large body is still in the socket when its head is parsed.
        self.bulk.set(1);
        if runtime::with_worker(|w| self.recv.is_active(w)) {
            match poll_fn(|cx| self.poll_stop_recv(cx)).await {
                Stopped::Data(chunk) => {
                    buf.extend_from_slice(&chunk);
                    return (Ok(chunk.len()), buf);
                }
                Stopped::Item(0) => return (Ok(0), buf),
                Stopped::Item(res) if res < 0 => return (Err(os_err(res)), buf),
                Stopped::Item(_) => {
                    return (
                        Err(unexpected("io_uring returned data without a buffer")),
                        buf,
                    )
                }
                Stopped::Empty => {}
            }
        }
        if buf.capacity() == buf.len() {
            buf.reserve(8192);
        }
        let start = buf.len();
        let len = (buf.capacity() - start).min(u32::MAX as usize) as u32;
        // Clear while an operation is out: one that is dropped before its
        // result may still take bytes, which nothing must overtake.
        #[cfg(target_os = "linux")]
        if self.flowing.take() {
            if let Some(res) = self.recv_large_now(&mut buf) {
                return (res, buf);
            }
        }
        let io = Io::Recv {
            fd: self.sock.as_raw_fd(),
            // SAFETY: `start` is within the allocation (at most its capacity).
            buf: unsafe { buf.as_mut_ptr().add(start) },
            len,
            short_is_empty: self.short_is_empty(),
        };
        // SAFETY: a `Vec`'s bytes stay put when it moves, and nothing else
        // touches them until the operation hands the vector back.
        let (res, _, mut buf) = unsafe { Op::new(io, buf) }.await;
        if res < 0 {
            return (Err(os_err(res)), buf);
        }
        // SAFETY: the kernel wrote `res` bytes after the first `start`.
        unsafe { buf.set_len(start + res as usize) };
        #[cfg(target_os = "linux")]
        self.flowing.set(res as usize >= RECV_AT_ONCE_MIN);
        (Ok(res as usize), buf)
    }

    /// For [`recv_into`](Self::recv_into) after a large receive: takes what
    /// the socket holds with a system call of its own on io_uring, where an
    /// operation would bring it in the worker's next turn, after the other
    /// connections' bodies went through the CPU's cache (see
    /// [`RECV_AT_ONCE_MIN`]). `None` when the driver must take it: another
    /// driver (epoll already receives within the operation's first poll), an
    /// empty socket, the end of the stream, or the budget spent. Not used
    /// while recording or replaying, which know receives as operations.
    #[cfg(target_os = "linux")]
    fn recv_large_now(&self, buf: &mut Vec<u8>) -> Option<io::Result<usize>> {
        #[cfg(feature = "unstable-record")]
        if crate::record::on() {
            return None;
        }
        let uring = runtime::with_worker(
            |w| matches!(w.driver.try_borrow(), Ok(d) if d.kind() == crate::DriverKind::IoUring),
        );
        if !uring || !crate::driver::spend_budget() {
            return None;
        }
        match self.recv_dontwait(buf) {
            Ok(0) => None,
            Ok(n) => {
                self.flowing.set(n >= RECV_AT_ONCE_MIN);
                Some(Ok(n))
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                // The operation takes its own unit.
                crate::driver::give_back_budget();
                None
            }
            // Told once: the operation would find the end of the stream.
            Err(e) => Some(Err(e)),
        }
    }

    /// For [`recv_into`](Self::recv_into): what the pooled receive holds, in
    /// order, then `Empty` once it is stopped and holds nothing. The readiness
    /// drivers (epoll, kqueue) receive only when asked, so they never hold
    /// anything; on Windows a receive may wait with a pool buffer.
    fn poll_stop_recv(&self, cx: &mut Context<'_>) -> Poll<Stopped> {
        runtime::with_worker(|w| {
            let key = self.recv.key(w);
            let mut driver = w.driver.borrow_mut();
            if driver.kind() != crate::DriverKind::IoUring {
                return driver
                    .stop_recv(key, cx.waker())
                    .map(|data| data.map_or(Stopped::Empty, Stopped::Data));
            }
            driver.stop_bundle(key);
            match driver.poll_multi(key, cx.waker()) {
                MultiPoll::Item(res) => Poll::Ready(Stopped::Item(res)),
                MultiPoll::Data(buf) => Poll::Ready(Stopped::Data(buf)),
                MultiPoll::NeedArm => Poll::Ready(Stopped::Empty),
                MultiPoll::Pending => {
                    // Its last completion wakes this task.
                    driver.restart_multi(key);
                    Poll::Pending
                }
            }
        })
    }

    // The writes below are not `async fn`s: one keeps its arguments twice
    // (as received, and moved into its body), and a write's future is kept
    // in every future that waits for it, often for as long as a connection
    // lives (an HTTP connection's, beside its idle state).

    pub(crate) fn write<B: IoBuf>(
        &self,
        buf: B,
    ) -> impl Future<Output = (io::Result<usize>, B)> + '_ {
        self.send_from(buf, 0)
    }

    #[allow(clippy::manual_async_fn)]
    pub(crate) fn write_all<B: IoBuf>(
        &self,
        mut buf: B,
    ) -> impl Future<Output = (io::Result<()>, B)> + '_ {
        async move {
            let mut written = 0;
            while written < buf.len() {
                let (res, b) = self.send_from(buf, written).await;
                buf = b;
                match res {
                    Ok(0) => return (Err(io::ErrorKind::WriteZero.into()), buf),
                    Ok(n) => written += n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => return (Err(e), buf),
                }
            }
            (Ok(()), buf)
        }
    }

    pub(crate) fn write_vectored<B: IoBuf>(
        &self,
        bufs: Vec<B>,
    ) -> impl Future<Output = (io::Result<usize>, Vec<B>)> + '_ {
        self.send_vectored_from(bufs, 0)
    }

    #[allow(clippy::manual_async_fn)]
    pub(crate) fn write_all_vectored<B: IoBuf>(
        &self,
        mut bufs: Vec<B>,
    ) -> impl Future<Output = (io::Result<()>, Vec<B>)> + '_ {
        async move {
            let total: usize = bufs.iter().map(IoBuf::len).sum();
            let mut written = 0;
            while written < total {
                let (res, b) = self.send_vectored_from(bufs, written).await;
                bufs = b;
                match res {
                    Ok(0) => return (Err(io::ErrorKind::WriteZero.into()), bufs),
                    Ok(n) => written += n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => return (Err(e), bufs),
                }
            }
            (Ok(()), bufs)
        }
    }

    /// One `sendmsg` of the bytes of `bufs`, taken as one sequence, from
    /// `offset` on.
    #[allow(clippy::manual_async_fn)]
    fn send_vectored_from<B: IoBuf>(
        &self,
        bufs: Vec<B>,
        offset: usize,
    ) -> impl Future<Output = (io::Result<usize>, Vec<B>)> + '_ {
        async move {
            let mut iov: Vec<crate::sys::IoVec> = pieces_from(&bufs, offset)
                .map(|(buf, skip)| {
                    // SAFETY: `skip < len`, so the pointer stays within the
                    // buffer.
                    crate::sys::io_vec(unsafe { buf.as_ptr().add(skip) }, buf.len() - skip)
                })
                .collect();
            // A send on Windows or macOS takes at most `STREAM_SEND_MAX`
            // bytes: a longer one is cut there, a short write.
            #[cfg(any(windows, target_os = "macos", giong_inject_enobufs))]
            {
                let mut room = STREAM_SEND_MAX;
                let mut keep = 0;
                for v in iov.iter_mut() {
                    if room == 0 {
                        break;
                    }
                    let (base, len) = crate::sys::io_vec_parts(v);
                    let len = len.min(room);
                    *v = crate::sys::io_vec(base, len);
                    room -= len;
                    keep += 1;
                }
                iov.truncate(keep);
            }
            if iov.is_empty() {
                return (Ok(0), bufs);
            }
            let hold = self.vectored_hold(&bufs, offset, &mut iov);
            // SAFETY: all-zero is a valid `msghdr` (null pointers, zero
            // lengths).
            let msg: KernelBox<crate::sys::MsgHdr> = KernelBox::new(unsafe { std::mem::zeroed() });
            // SAFETY: `msg` owns a live `msghdr` nothing else uses yet. The
            // iovec array is a `Vec`'s heap buffer, which moving the `Vec` does
            // not move or reborrow.
            unsafe {
                crate::sys::msg_set_iov(msg.as_ptr(), iov.as_mut_ptr(), iov.len());
            }
            #[cfg(target_os = "linux")]
            if hold.is_none() {
                let own = pieces_from(&bufs, offset)
                    .filter(|(buf, _)| !is_shared(*buf))
                    .map(|(buf, skip)| buf.len() - skip)
                    .sum();
                if let Some(res) = self.sendmsg_now(msg.as_ptr(), own) {
                    return if res < 0 {
                        (Err(send_err(res)), bufs)
                    } else {
                        (Ok(res as usize), bufs)
                    };
                }
            }
            let io = Io::SendMsg {
                fd: self.sock.as_raw_fd(),
                msg: msg.as_ptr(),
                flags: crate::sys::MSG_NOSIGNAL as u32,
                zero_copy: hold.is_some(),
            };
            let in_flight = SendInFlight::new(self);
            // The header, the iovec array (on the heap) and the buffers all stay
            // where they are while the kernel reads them, even if this future is
            // dropped: `Op` keeps them until the operation completes, and the
            // driver keeps the hold of a zero-copy send until the kernel lets go
            // of its bytes. A zero-copy send the socket refuses is sent again
            // with a copy by `Op` itself, so that this future, which every
            // vectored write awaits, keeps nothing else across the send.
            //
            // SAFETY: the header is in a `KernelBox`, the iovec array is a
            // `Vec`'s heap buffer, and the bytes are `IoBuf`s: none of them
            // moves with the tuple. The hold owns what a zero-copy send reads
            // after its result.
            let (res, _, (bufs, _, _)) = unsafe { Op::with_hold(io, (bufs, iov, msg), hold) }.await;
            in_flight.finish();
            if res < 0 {
                (Err(send_err(res)), bufs)
            } else {
                (Ok(res as usize), bufs)
            }
        }
    }

    /// For a send of `iov`, the pieces of `bufs` from `offset` on: what a
    /// zero-copy send of it leaves with the driver, with the pieces from
    /// buffers that can change copied aside and `iov` pointed at the copy.
    /// `None` sends with a copy.
    fn vectored_hold<B: IoBuf>(
        &self,
        bufs: &[B],
        offset: usize,
        iov: &mut [crate::sys::IoVec],
    ) -> Option<Box<ZeroCopyHold>> {
        let (mut shared, mut changing) = (0, 0);
        for ((buf, _), v) in pieces_from(bufs, offset).zip(iov.iter()) {
            let (_, len) = crate::sys::io_vec_parts(v);
            if is_shared(buf) {
                shared += len;
            } else {
                changing += len;
            }
        }
        if changing > ZERO_COPY_SCRATCH_MAX {
            return None;
        }
        let copied = self.zero_copy_report(shared)?;
        let mut owners = Vec::new();
        let mut scratch = Vec::with_capacity(changing);
        for ((buf, _), v) in pieces_from(bufs, offset).zip(iov.iter()) {
            match sharing(buf) {
                Sharing::Owner(owner) => owners.push(owner),
                Sharing::Static => {}
                Sharing::No => {
                    let (base, len) = crate::sys::io_vec_parts(v);
                    // SAFETY: the iovec covers initialised bytes of `buf`.
                    let bytes = unsafe { std::slice::from_raw_parts(base, len) };
                    scratch.extend_from_slice(bytes);
                }
            }
        }
        // `scratch` is complete: its bytes stay where they are from here on,
        // also when the `Vec` moves into the hold.
        let mut at = 0;
        for ((buf, _), v) in pieces_from(bufs, offset).zip(iov.iter_mut()) {
            if !is_shared(buf) {
                crate::sys::io_vec_set_base(v, scratch[at..].as_ptr());
                at += crate::sys::io_vec_parts(v).1;
            }
        }
        Some(Box::new(ZeroCopyHold {
            owners,
            scratch,
            copied,
        }))
    }

    /// One `sendmsg` of `buf` with the ancillary data in `control`.
    pub(crate) async fn send_with_control<B: IoBuf, C: IoBuf>(
        &self,
        buf: B,
        control: C,
    ) -> (io::Result<usize>, B, C) {
        // At most one chain on macOS, as every stream send there: a short
        // write (see `STREAM_SEND_MAX`).
        #[cfg(any(target_os = "macos", giong_inject_enobufs))]
        let len = buf.len().min(STREAM_SEND_MAX);
        #[cfg(not(any(target_os = "macos", giong_inject_enobufs)))]
        let len = buf.len();
        let iov = KernelBox::new(crate::sys::io_vec(buf.as_ptr(), len));
        // SAFETY: all-zero is a valid `msghdr` (null pointers, zero lengths).
        let msg: KernelBox<crate::sys::MsgHdr> = KernelBox::new(unsafe { std::mem::zeroed() });
        // SAFETY: `msg` owns a live `msghdr` nothing else uses yet.
        unsafe {
            let m = msg.as_ptr();
            crate::sys::msg_set_iov(m, iov.as_ptr(), 1);
            if !control.is_empty() {
                crate::sys::msg_set_control(m, control.as_ptr().cast_mut(), control.len());
            }
        }
        // Control messages go to kernel TLS, which cannot send without a
        // copy.
        let io = Io::SendMsg {
            fd: self.sock.as_raw_fd(),
            msg: msg.as_ptr(),
            flags: crate::sys::MSG_NOSIGNAL as u32,
            zero_copy: false,
        };
        let in_flight = SendInFlight::new(self);
        // The header, the iovec and both buffers stay where they are until the
        // kernel is done with them, even if this future is dropped: `Op`
        // keeps them until the operation completes.
        // SAFETY: the iovec and the header are in `KernelBox`es, and both
        // buffers are `IoBuf`s, whose bytes stay put when they move.
        let (res, _, (buf, control, _iov, _msg)) =
            unsafe { Op::new(io, (buf, control, iov, msg)) }.await;
        in_flight.finish();
        if res < 0 {
            (Err(send_err(res)), buf, control)
        } else {
            (Ok(res as usize), buf, control)
        }
    }

    /// Sends `len` bytes of the file `file` from `offset` with
    /// `sendfile(2)`. See [`TcpStream::send_file`].
    #[cfg(unix)]
    pub(crate) async fn send_file(&self, file: RawFd, offset: u64, len: u64) -> io::Result<()> {
        if offset
            .checked_add(len)
            .map_or(true, |end| end > i64::MAX as u64)
        {
            // No file reaches that far.
            return Err(raise(
                Code::FileTooShort,
                format!(
                    "send_file was asked for {len} bytes from offset {offset}, past any file's end"
                ),
                "pass an offset and a length within the file: offset + len must not exceed \
                 File::len.",
            ));
        }
        self.set_nonblocking()?;
        let fd = self.sock.as_raw_fd();
        let (mut offset, mut left) = (offset, len);
        let mut since_yield = 0;
        let mut waited = false;
        let mut refused = Refused::default();
        #[cfg(any(target_os = "macos", giong_inject_enobufs))]
        let mut backoff: Option<nobufs::Backoff> = None;
        while left > 0 {
            let count = left.min(SENDFILE_MAX) as usize;
            // The socket is non-blocking, so the call never waits; `offset`
            // moves past what was sent.
            let mut moved = offset;
            let n = crate::sys::sendfile(fd, file, &mut moved, count);
            match n {
                n if n > 0 => {
                    #[cfg(any(target_os = "macos", giong_inject_enobufs))]
                    {
                        backoff = None;
                    }
                    refused = Refused::default();
                    if std::mem::take(&mut waited) {
                        runtime::with_worker(|w| w.driver.borrow_mut().count_sent_late(fd));
                    }
                    let n = n as u64;
                    offset += n;
                    left -= n;
                    since_yield += n;
                    if left > 0 && since_yield >= SENDFILE_YIELD {
                        // A fast peer never makes this wait: let the other
                        // tasks of the worker run in between.
                        since_yield = 0;
                        crate::yield_now().await;
                    }
                }
                0 => {
                    return Err(raise(
                        Code::FileTooShort,
                        format!(
                            "the file ended at byte {offset}, {left} bytes short of the {len} \
                             send_file was asked to send"
                        ),
                        "take the length from the open file (File::len), and replace a file \
                         that is being served by renaming a new one over it, not by \
                         rewriting it; the peer has fewer bytes than announced, so close the \
                         connection.",
                    ));
                }
                _ => {
                    let err = io::Error::last_os_error();
                    match err.raw_os_error() {
                        Some(crate::sys::errno::EINTR) => {}
                        // The pool of network buffers is empty: wait for it
                        // as stream sends do.
                        #[cfg(any(target_os = "macos", giong_inject_enobufs))]
                        Some(libc::ENOBUFS) => {
                            if !backoff
                                .get_or_insert_with(nobufs::Backoff::new)
                                .wait()
                                .await
                            {
                                return Err(nobufs::exhausted(err));
                            }
                        }
                        Some(crate::sys::errno::EAGAIN) => {
                            refused.wait(fd).await?;
                            waited = true;
                        }
                        _ => return Err(err),
                    }
                }
            }
        }
        Ok(())
    }

    /// Sends `len` bytes of `file` from `offset` with `TransmitFile`. See
    /// [`TcpStream::send_file`].
    #[cfg(windows)]
    pub(crate) async fn send_file(
        &self,
        file: &crate::fs::File,
        offset: u64,
        len: u64,
    ) -> io::Result<()> {
        use std::os::windows::io::{AsRawHandle, AsRawSocket};

        if offset
            .checked_add(len)
            .map_or(true, |end| end > i64::MAX as u64)
        {
            // No file reaches that far.
            return Err(raise(
                Code::FileTooShort,
                format!(
                    "send_file was asked for {len} bytes from offset {offset}, past any file's end"
                ),
                "pass an offset and a length within the file: offset + len must not exceed \
                 File::len.",
            ));
        }
        let fd = self.sock.as_raw_socket() as crate::sys::RawSock;
        let (mut offset, mut left) = (offset, len);
        while left > 0 {
            // `TransmitFile` is asked only for bytes the file has, so that
            // a file that is too short sends what it has and then says so,
            // as on Unix.
            let there = file.len()?.saturating_sub(offset);
            let count = left.min(there).min(SENDFILE_MAX) as u32;
            let sent = if count == 0 {
                0
            } else {
                // A dropped send is left to finish (a cancelled one would
                // abort the connection), and closing the last handle to a
                // file aborts the sends that read it: the caller's `File`
                // usually goes with the future. So the send reads through a
                // handle of its own, which the driver keeps until the
                // completion arrives.
                let own = file.second_handle()?;
                let io = Io::SendFile {
                    fd,
                    file: own.as_raw_handle(),
                    len: count,
                    offset,
                };
                // SAFETY: the operation has no pointers; the handle it reads
                // through lives in the operation until its completion.
                let (res, _, own) = unsafe { Op::new(io, own) }.await;
                drop(own);
                if res < 0 {
                    return Err(os_err(res));
                }
                res as u64
            };
            if sent == 0 {
                return Err(raise(
                    Code::FileTooShort,
                    format!(
                        "the file ended at byte {offset}, {left} bytes short of the {len} \
                         send_file was asked to send"
                    ),
                    "take the length from the open file (File::len), and replace a file \
                     that is being served by renaming a new one over it, not by \
                     rewriting it; the peer has fewer bytes than announced, so close the \
                     connection.",
                ));
            }
            offset += sent;
            left -= sent;
        }
        Ok(())
    }

    /// Sets `O_NONBLOCK`, once. io_uring does not need it for its own
    /// operations: a send never waits there with or without it, and [`Op`]
    /// submits a receive again that gave up.
    fn set_nonblocking(&self) -> io::Result<()> {
        if !self.nonblocking.get() {
            self.sock.set_nonblocking(true)?;
            self.nonblocking.set(true);
        }
        Ok(())
    }

    #[allow(clippy::manual_async_fn)]
    fn send_from<B: IoBuf>(
        &self,
        buf: B,
        offset: usize,
    ) -> impl Future<Output = (io::Result<usize>, B)> + '_ {
        async move {
            debug_assert!(offset <= buf.len());
            let len = (buf.len() - offset).min(STREAM_SEND_MAX) as u32;
            let hold = self.send_hold(&buf, len as usize);
            // SAFETY: `offset <= len`, so the pointer stays within the buffer.
            let ptr = unsafe { buf.as_ptr().add(offset) };
            if hold.is_none() {
                // SAFETY: `ptr` points at `len` initialised bytes of `buf`.
                let bytes = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
                let own = !is_shared(&buf);
                if let Some(res) = self.send_now(bytes, own) {
                    return if res < 0 {
                        (Err(send_err(res)), buf)
                    } else {
                        (Ok(res as usize), buf)
                    };
                }
            }
            let io = Io::Send {
                fd: self.sock.as_raw_fd(),
                buf: ptr,
                len,
                flags: crate::sys::MSG_NOSIGNAL,
                zero_copy: hold.is_some(),
            };
            let in_flight = SendInFlight::new(self);
            // The hold moves into the send, and a zero-copy send the socket
            // refuses is sent again with a copy by `Op` itself, so that this
            // future, which every write awaits, is the size of a plain send's.
            //
            // SAFETY: `ptr` points into `buf`, an `IoBuf`, whose bytes stay put
            // when it moves. The hold owns what a zero-copy send reads after its
            // result.
            let (res, _, buf) = unsafe { Op::with_hold(io, buf, hold) }.await;
            in_flight.finish();
            if res < 0 {
                (Err(send_err(res)), buf)
            } else {
                (Ok(res as usize), buf)
            }
        }
    }

    /// Sends at once, without a turn of the event loop, when this task is the
    /// only one that can run: the socket's buffer usually has room, and the
    /// task would otherwise wait for the send's result alone (a request and
    /// its response then cost one turn each way instead of two). While other
    /// tasks are runnable, sends go through the driver instead, where those
    /// of the whole turn reach the kernel together, unless the send is a
    /// large one of the task's `own` bytes ([`SEND_AT_ONCE_MIN`]). `None`
    /// when the driver must take it: other tasks to run and a send that is
    /// small or of shared bytes, a send of this socket still in the driver,
    /// operations queued for the kernel that it would overtake, a full
    /// socket, or the budget spent (see `Driver::try_send`).
    fn send_now(&self, bytes: &[u8], own: bool) -> Option<i32> {
        if bytes.is_empty() || self.sends_in_flight.get() != 0 || self.send_abandoned.get() {
            return None;
        }
        runtime::with_worker(|w| {
            // Tasks left for the end of the batch (`spawn_at_turn_end`)
            // count as runnable: their sends go to the kernel together.
            let others =
                !w.queue.borrow().is_empty() || w.turn_end.get() & runtime::LATE_WAITING != 0;
            // Which tasks are runnable is the schedule's, which a replay
            // follows from the recording.
            #[cfg(feature = "unstable-record")]
            let others = crate::record::flag(crate::record::FLAG_OTHERS_RUNNABLE, others);
            if others && !(own && bytes.len() >= SEND_AT_ONCE_MIN) {
                return None;
            }
            let mut driver = w.driver.try_borrow_mut().ok()?;
            // The epoll driver already sends within the operation's first poll.
            // `try_send` declines while operations wait for the kernel: a send
            // made directly would overtake them, cancellations included.
            if driver.kind() != crate::DriverKind::IoUring {
                return None;
            }
            driver.try_send(self.sock.as_raw_fd(), bytes)
        })
    }

    /// [`send_now`](Self::send_now) for a vectored send with `own` bytes of
    /// the task's own among its pieces: at once only when those make a
    /// large send ([`SEND_AT_ONCE_MIN`]), whether other tasks are runnable
    /// or not. Any other goes through the driver, as vectored sends always
    /// have.
    #[cfg(target_os = "linux")]
    fn sendmsg_now(&self, msg: *const crate::sys::MsgHdr, own: usize) -> Option<i32> {
        if own < SEND_AT_ONCE_MIN || self.sends_in_flight.get() != 0 || self.send_abandoned.get() {
            return None;
        }
        runtime::with_worker(|w| {
            let mut driver = w.driver.try_borrow_mut().ok()?;
            if driver.kind() != crate::DriverKind::IoUring {
                return None;
            }
            driver.try_sendmsg(self.sock.as_raw_fd(), msg)
        })
    }

    /// What a zero-copy send of `len` bytes of `buf` leaves with the driver,
    /// or `None` for a copying send: bytes that can change, a send too small,
    /// or a socket that cannot send without a copy.
    fn send_hold<B: IoBuf>(&self, buf: &B, len: usize) -> Option<Box<ZeroCopyHold>> {
        if !is_shared(buf) {
            return None;
        }
        let copied = self.zero_copy_report(len)?;
        let owners = match sharing(buf) {
            Sharing::Owner(owner) => vec![owner],
            _ => Vec::new(),
        };
        Some(Box::new(ZeroCopyHold {
            owners,
            scratch: Vec::new(),
            copied,
        }))
    }
}

/// The buffers of `bufs` from byte `offset` on, each with how many of its
/// first bytes to skip; empty ones left out, at most [`IOV_MAX`].
fn pieces_from<B: IoBuf>(bufs: &[B], offset: usize) -> impl Iterator<Item = (&B, usize)> {
    let mut skip = offset;
    bufs.iter()
        .filter_map(move |buf| {
            let len = buf.len();
            if skip >= len {
                skip -= len;
                return None;
            }
            let first = skip;
            skip = 0;
            Some((buf, first))
        })
        .take(IOV_MAX)
}

impl Drop for StreamSocket {
    fn drop(&mut self) {
        close_socket(&mut self.sock, &self.recv);
    }
}

/// Makes sure the kernel has a pool buffer to receive into before a receive
/// of `kind` is armed. Returns `false` if the caller has to wait for one: its
/// waker is then registered with the pool, for operation `key` of `slot`. On
/// io_uring a stream receive of one buffer never waits here: the driver arms
/// it without a buffer and submits it when one is free (`Uring::defer_recv`).
pub(crate) fn wait_for_pool(
    driver: &mut Driver,
    cx: &mut Context<'_>,
    kind: RecvKind,
    key: usize,
    slot: &MultiSlot,
) -> bool {
    if driver.ensure_recv_buffer(kind) {
        return true;
    }
    // The pool is exhausted. Reclaim buffers that hold unread data of
    // other sockets ...
    let unread = driver.evacuate();
    if driver.ensure_recv_buffer(kind) {
        return true;
    }
    // ... and if user code holds all the rest, wait for one to come back
    // instead of spinning on ENOBUFS.
    driver.pool().wait(key, &slot.waits_at, cx.waker());
    if unread {
        // Data that came in this turn is left alone until the next one, and
        // if its readers never take it, no buffer comes back and no
        // completion need come either: ask again then. A turn that brings
        // no new data leaves none behind, so this ends.
        cx.waker().wake_by_ref();
    }
    false
}

// -------------------------------------------------------------------- listener

/// A TCP socket listening for connections.
pub struct TcpListener {
    inner: ListenSocket,
    /// Set by [`bind_balanced`](Self::bind_balanced).
    balance: Option<balance::Member>,
    /// The listener's hold on its port, for one that [`bind`](Self::bind)
    /// made (see `share`).
    held: Option<share::Held>,
    /// Set once the descriptor has been lent out ([`AsFd`](std::os::fd::AsFd),
    /// [`AsRawFd`]): it may have been duplicated or passed to another
    /// process, so dropping the listener must only close this descriptor,
    /// never shut the socket down for every copy.
    lent: Cell<bool>,
    /// The listener's share of an address that several workers listen on
    /// (see `spread`). After `inner`: the socket is closed first.
    #[cfg(windows)]
    spread: Option<spread::Member>,
}

impl TcpListener {
    /// Listens on `addr`, an IP address and a port.
    ///
    /// Every worker of a process can bind its own listener to the same
    /// address, and connections are then spread across the workers (see
    /// [`bind_balanced`](Self::bind_balanced) for spreading them by load).
    /// No other process can: an address that a socket of another process
    /// holds is refused with [`AddrInUse`](io::ErrorKind::AddrInUse), so a
    /// service started twice fails the second time instead of taking a
    /// share of the first one's connections.
    ///
    /// On Linux the workers share the port through `SO_REUSEPORT`, which by
    /// itself would let any process of the same user bind it too; giong
    /// checks the port before the first listener of a process binds it. To
    /// share a port between processes on purpose (a new version started
    /// before the old one has stopped), create the sockets yourself with
    /// `SO_REUSEPORT` set and pass them to [`from_std`](Self::from_std).
    ///
    /// On macOS the workers share one listening socket instead (each
    /// listener is a duplicate of the first one bound to the address), and
    /// take connections from its one queue as they come: whichever worker
    /// accepts first gets the next connection. Every worker waiting in
    /// `accept` is woken for each connection, and all but one find nothing.
    /// The socket is bound without `SO_REUSEPORT`, so no other user's
    /// process can bind the address while a listener lives. A process of
    /// the same user still can bind one specific IP address of a port that
    /// giong listens on with the wildcard address, by setting
    /// `SO_REUSEADDR` (the BSD rule); listen on the specific address to
    /// refuse that too.
    ///
    /// On Windows a port has one listening socket. The workers' listeners
    /// share it: from the second listener on, one thread accepts the
    /// connections and hands them to the listeners in turn.
    ///
    /// Under `giong dev` (the giong command's development loop), an address
    /// `giong dev` listens on for the service is not bound again: every
    /// listener for it is a duplicate of `giong dev`'s socket
    /// (`GIONG_DEV_LISTEN`), which stays open while the service is rebuilt
    /// and restarted, so no connection is refused in between. Elsewhere the
    /// variable is unset and nothing changes.
    ///
    /// `addr` is an IP address with a port (see
    /// [`ToSocketAddrs`]): a host name such as
    /// `"localhost:8080"` is refused with `GIONG-E0100`, which says what to
    /// write instead. Port 0 asks the kernel for a free port;
    /// [`local_addr`](Self::local_addr) tells which one it gave.
    ///
    /// ```no_run
    /// # giong::block_on(async {
    /// let listener = giong::net::TcpListener::bind("127.0.0.1:8080")?;
    /// let stream = listener.accept().await?;
    /// # drop(stream);
    /// # Ok::<_, std::io::Error>(())
    /// # }).unwrap();
    /// ```
    pub fn bind<A: ToSocketAddrs>(addr: A) -> io::Result<Self> {
        let mut last_err = None;
        for addr in addr::resolved(&addr, "TcpListener::bind")? {
            #[cfg(feature = "unstable-grants")]
            crate::grant::check(crate::grant::Effect::listen(addr))?;
            match Self::bind_addr(addr) {
                Ok(listener) => return Ok(listener),
                Err(e) => last_err = Some(e),
            }
        }
        Err(last_err.unwrap_or_else(no_addresses))
    }

    fn bind_addr(addr: SocketAddr) -> io::Result<Self> {
        // Under `giong dev`, the address may be one of the listening sockets
        // it keeps open across restarts: share that socket (see `inherit`).
        #[cfg(unix)]
        if let Some(sock) = inherit::take(addr)? {
            return Ok(Self {
                inner: ListenSocket::inherited(sock),
                balance: None,
                // Not counted as this process's hold on the port: dropping a
                // duplicate must not stop the shared socket listening.
                held: None,
                lent: Cell::new(false),
            });
        }
        let bind = || -> io::Result<Self> {
            // Linux 6.0.16 to 6.0.19 report success for a bind to an
            // address in use and leave the socket unbound: `share::bind`
            // checks the port.
            let (sock, held) = share::bind(share::Proto::Tcp, addr, true, || {
                Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))
            })?;
            Ok(Self {
                inner: ListenSocket::new(sock),
                balance: None,
                held,
                lent: Cell::new(false),
                #[cfg(windows)]
                spread: None,
            })
        };
        #[cfg(unix)]
        return bind();
        // A port has one socket on Windows: a listener for an address that
        // listeners of this process hold already joins them.
        #[cfg(windows)]
        {
            let mut bound = None;
            let (sock, _, member) = spread::bind(addr, || {
                let listener: Self = bind()?;
                let handle = listener.inner.socket().try_clone()?;
                bound = Some(listener);
                Ok((handle, ()))
            })?;
            let mut listener = bound.unwrap_or_else(|| Self {
                inner: ListenSocket::new(sock),
                balance: None,
                held: None,
                lent: Cell::new(false),
                spread: None,
            });
            listener.spread = member;
            Ok(listener)
        }
    }

    /// Like [`bind`](Self::bind), and the listener shares new connections
    /// with the listeners that other workers of this runtime bound to the
    /// same address with `bind_balanced`.
    ///
    /// The kernel picks a listener for each connection
    /// from a hash of its addresses, without regard to how busy each worker
    /// is: with few connections, or a few heavy ones, one worker can end up
    /// with several while another has none. A balanced listener checks, for
    /// each connection it accepts, whether another worker in its group looks
    /// clearly less busy (by the hints described at
    /// [`Handle::least_loaded_worker`](crate::Handle::least_loaded_worker)),
    /// and if so hands the connection over; that worker's `accept` returns
    /// it. Connections that are already being served never move.
    ///
    /// With [`Builder::balance_by_cpu_time`](crate::Builder::balance_by_cpu_time)
    /// (off by default), "less busy" is judged first by how busy each worker
    /// has been in the last few milliseconds: the CPU time its thread used, less the time it
    /// spent spinning for work (see
    /// [`Builder::spin_before_park`](crate::Builder::spin_before_park)), as
    /// a share of the time that passed, plus the average cost of a task for
    /// each connection it took on since.
    /// Workers within 5% of a core of the least busy one count as equally
    /// busy, and among those the counts of tasks described at
    /// [`Handle::least_loaded_worker`](crate::Handle::least_loaded_worker)
    /// decide. So a worker kept busy by a few hot connections gets no new
    /// ones while another worker has room, however many idle connections
    /// that one holds; when the workers are about as busy, the connection
    /// counts even out. When every worker is at least 80% busy, a
    /// connection moves to a worker with at least three fewer runnable
    /// tasks; failing that, counts decide again, but never in favour of a
    /// worker whose task polls take over 25% longer on average. Nothing is
    /// added to the workers' loops: the listener that accepts a connection
    /// reads each worker's CPU time from the kernel at most every 5 ms, and
    /// never waits for another thread. On macOS, which has no clock of a
    /// thread's CPU time to read from another thread, and on Windows, where
    /// it is not read yet, counts of tasks alone decide.
    ///
    /// Call it on every worker, inside [`Runtime::run`](crate::Runtime::run).
    /// A handed-over connection waits for the next `accept` on its new
    /// worker, so keep accepting on every worker; when a balanced listener
    /// is dropped, connections still waiting for it go to another member of
    /// the group, or are closed if it was the last one.
    ///
    /// What it cannot fix: a connection the kernel queued for a worker that
    /// is stuck in a long task waits until that worker accepts again.
    ///
    /// ```no_run
    /// giong::Builder::new().workers(4).build()?.run(|_| async {
    ///     let listener = giong::net::TcpListener::bind_balanced("0.0.0.0:8080").unwrap();
    ///     while let Ok(stream) = listener.accept().await {
    ///         giong::spawn(async move {
    ///             // serve `stream`
    ///             drop(stream);
    ///         });
    ///     }
    /// })?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    ///
    /// # Panics
    ///
    /// Panics when called outside of a giong runtime.
    pub fn bind_balanced<A: ToSocketAddrs>(addr: A) -> io::Result<Self> {
        let mut listener = Self::bind(addr)?;
        listener.balance = Some(balance::Member::join(listener.local_addr()?));
        Ok(listener)
    }

    /// Wraps a listener created by the standard library, with the options
    /// it was given, and does not check who else holds its port. giong adds
    /// one option on macOS, `SO_NOSIGPIPE`, and the readiness drivers (epoll
    /// and kqueue) make the socket non-blocking when they first use it:
    /// `O_NONBLOCK`, which every descriptor of the socket shares, such as
    /// one from `try_clone`.
    pub fn from_std(listener: std::net::TcpListener) -> Self {
        // SAFETY: we take over the descriptor that `listener` owned.
        let sock = unsafe { Socket::from_raw_fd(listener.into_raw_fd()) };
        Self {
            inner: ListenSocket::new(sock),
            balance: None,
            held: None,
            lent: Cell::new(false),
            #[cfg(windows)]
            spread: None,
        }
    }

    /// The address this listener is bound to.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        inet_addr(self.inner.socket().local_addr()?)
    }

    /// Waits for the next incoming connection.
    ///
    /// Cancel safe: dropping the future loses no connection — already accepted
    /// sockets stay queued for the next call.
    ///
    /// Several tasks may wait in `accept` on one listener: a connection wakes
    /// the one that has waited longest, and no other. A task that keeps its
    /// `accept` without polling it (it is busy in the other arm of a
    /// `select`, say) holds up nobody: when it was woken and its turn has
    /// ended without a poll, the next one is woken instead, and its `accept`
    /// waits behind the others once it polls again.
    ///
    /// Use [`TcpStream::peer_addr`] if you need the remote address. On a
    /// persistent error such as `EMFILE` this returns the error on every call,
    /// so back off (e.g. [`sleep`](crate::time::sleep)) before retrying.
    pub async fn accept(&self) -> io::Result<TcpStream> {
        let inner = {
            let mut waiting = self.inner.waiting();
            poll_fn(|cx| {
                let with = &mut Context::from_waker(waiting.before(cx));
                let poll = match &self.balance {
                    None => self.poll_next(with),
                    Some(member) => member.poll_accept(with, |cx| self.poll_next(cx)),
                };
                waiting.polled(poll.is_ready(), cx);
                poll
            })
            .await?
        };
        Ok(TcpStream {
            inner: StreamSocket::accepted(inner),
            #[cfg(feature = "unstable-grants")]
            peer: None,
        })
    }

    /// The next connection of this listener's socket, or of its share of
    /// one where the workers share a socket.
    fn poll_next(&self, cx: &mut Context<'_>) -> Poll<io::Result<Accepted>> {
        #[cfg(windows)]
        if let Some(member) = &self.spread {
            return member.poll_accept(cx, &self.inner);
        }
        self.inner.poll_accept(cx)
    }
}

impl Drop for TcpListener {
    fn drop(&mut self) {
        // Before the socket is closed, which happens when `inner` is dropped.
        if let Some(held) = self.held.take() {
            if self.lent.get() {
                held.release_lent();
            } else {
                held.release(self.inner.socket());
            }
        }
        // A connection this listener's own accept took goes to the others
        // that share the address, with those still waiting for it.
        #[cfg(windows)]
        if let Some(member) = &self.spread {
            if member.shared() {
                if let Some(sock) = self.inner.take_accepted() {
                    member.give_back(sock);
                }
            }
        }
    }
}

#[cfg(unix)]
impl AsRawFd for TcpListener {
    /// The descriptor. Once it has been taken, dropping the listener only
    /// closes it, so that copies made of it (with `dup`, or passed to another
    /// process with [`UnixStream::send_with_fds`]) keep listening.
    ///
    #[cfg_attr(
        not(target_os = "linux"),
        doc = "[`UnixStream::send_with_fds`]: https://docs.rs/giong/latest/giong/net/struct.UnixStream.html#method.send_with_fds"
    )]
    fn as_raw_fd(&self) -> RawFd {
        self.lent.set(true);
        self.inner.socket().as_raw_fd()
    }
}

#[cfg(unix)]
impl std::os::fd::AsFd for TcpListener {
    /// The descriptor, with the same effect on drop as
    /// [`as_raw_fd`](AsRawFd::as_raw_fd).
    fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        self.lent.set(true);
        std::os::fd::AsFd::as_fd(self.inner.socket())
    }
}

#[cfg(windows)]
impl std::os::windows::io::AsRawSocket for TcpListener {
    fn as_raw_socket(&self) -> std::os::windows::io::RawSocket {
        self.lent.set(true);
        std::os::windows::io::AsRawSocket::as_raw_socket(self.inner.socket())
    }
}

impl std::fmt::Debug for TcpListener {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Not `self.as_raw_fd()`, which would mark the descriptor lent.
        f.debug_struct("TcpListener")
            .field("fd", &self.inner.socket().as_raw_fd())
            .finish()
    }
}

/// The list of addresses to try was empty.
pub(crate) fn no_addresses() -> io::Error {
    raise(
        Code::NoAddresses,
        "could not resolve to any address",
        "pass at least one address, or a name that resolves to one.",
    )
}

/// The kernel returned something giong does not expect.
pub(crate) fn unexpected(what: &'static str) -> io::Error {
    raise(
        Code::Unexpected,
        what,
        "this is a bug in giong or the kernel; please report it with your kernel version \
         (uname -r) at https://github.com/giong-run/Giong/issues.",
    )
}

pub(crate) fn inet_addr(addr: SockAddr) -> io::Result<SocketAddr> {
    addr.as_socket()
        .ok_or_else(|| io::ErrorKind::AddrNotAvailable.into())
}

// ---------------------------------------------------------------------- stream

/// How a TCP connection checks that a quiet peer is still there, for
/// [`TcpStream::set_keepalive`]: after `idle` with nothing received, the
/// kernel sends a probe, then one every `interval`, and drops the
/// connection after `retries` probes in a row go unanswered. A read or
/// write on it then fails with `TimedOut`.
///
/// The kernels count in whole seconds: `idle` and `interval` are rounded
/// up to one, and must come to 1 to 32,767 seconds; `retries` must be 1 to
/// 127. A peer that vanished is noticed after about
/// `idle + interval * retries`.
///
/// ```
/// use std::time::Duration;
/// use giong::net::Keepalive;
///
/// // A vanished peer is noticed after about a minute.
/// let keepalive = Keepalive {
///     idle: Duration::from_secs(30),
///     interval: Duration::from_secs(10),
///     retries: 3,
/// };
/// # let _ = keepalive;
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Keepalive {
    /// How long the connection stays quiet before the first probe
    /// (`TCP_KEEPIDLE`; `TCP_KEEPALIVE` on macOS).
    pub idle: Duration,
    /// The time between probes (`TCP_KEEPINTVL`).
    pub interval: Duration,
    /// How many unanswered probes drop the connection (`TCP_KEEPCNT`).
    pub retries: u32,
}

/// The longest keepalive time Linux takes, in seconds (`MAX_TCP_KEEPIDLE`,
/// `MAX_TCP_KEEPINTVL`), and the most probes (`MAX_TCP_KEEPCNT`).
const KEEPALIVE_MAX_SECS: u64 = 32_767;
const KEEPALIVE_MAX_RETRIES: u32 = 127;

impl Keepalive {
    /// The timings in whole seconds, rounded up, and the retries, checked.
    fn checked(&self) -> io::Result<(u32, u32, u32)> {
        let secs = |d: Duration, name: &str| {
            let s = d.as_secs() + u64::from(d.subsec_nanos() > 0);
            if (1..=KEEPALIVE_MAX_SECS).contains(&s) {
                Ok(s as u32)
            } else {
                Err(raise(
                    Code::TcpOptionOutOfRange,
                    format!("keepalive {name} of {d:?} is out of range"),
                    format!(
                        "give a {name} from 1 to {KEEPALIVE_MAX_SECS} seconds; 15 to 60 seconds \
                         suits most services."
                    ),
                ))
            }
        };
        let idle = secs(self.idle, "idle")?;
        let interval = secs(self.interval, "interval")?;
        if !(1..=KEEPALIVE_MAX_RETRIES).contains(&self.retries) {
            return Err(raise(
                Code::TcpOptionOutOfRange,
                format!("keepalive retries of {} is out of range", self.retries),
                format!(
                    "give from 1 to {KEEPALIVE_MAX_RETRIES} retries; 3 to 5 suits most services."
                ),
            ));
        }
        Ok((idle, interval, self.retries))
    }
}

/// The one of a host's addresses that [`TcpStream::reach`] connected to: the
/// name may lead to another server next time.
///
/// Hidden from the documentation and outside the semver promise: it exists
/// for `giong-mysql`.
#[doc(hidden)]
#[derive(Clone, Debug)]
pub struct Reached {
    /// The name that led there. Only giong makes one of these, after a
    /// lookup, so that a grant for the name is one for the address.
    #[cfg(feature = "unstable-grants")]
    host: Box<str>,
    addr: SocketAddr,
}

impl Reached {
    /// Connects there again. A grant in force is asked about the name, as
    /// for the first time.
    ///
    /// Cancel safe, like [`TcpStream::connect`]: if the future is dropped, the
    /// socket it opened is closed.
    pub async fn connect(&self) -> io::Result<TcpStream> {
        #[cfg(feature = "unstable-grants")]
        if crate::grant::active() {
            return self.connect_granted().await;
        }
        self.open().await
    }

    /// Like every other connect through the one `connect_first`, though there
    /// is one address: called from here too, `connect_addr` would no longer be
    /// inlined there, and each connect would take some 60 instructions more.
    async fn open(&self) -> io::Result<TcpStream> {
        addr::connect_first(vec![self.addr], TcpStream::connect_addr).await
    }

    #[cfg(feature = "unstable-grants")]
    async fn connect_granted(&self) -> io::Result<TcpStream> {
        let (host, port) = (&*self.host, self.addr.port());
        crate::grant::check_name(host, port)?;
        crate::grant::check_open(host, port, || Ok(self.addr))?;
        let mut stream = self.open().await?;
        let named = crate::grant::has_secrets();
        stream.peer = named.then(|| Box::new(crate::grant::Peer::new(host, port)));
        Ok(stream)
    }
}

/// A TCP connection.
///
/// All methods take `&self`, so a stream can be shared (e.g. in an `Rc`)
/// between one reading task and one writing task. Only one task may read and
/// only one may write at any given time.
pub struct TcpStream {
    inner: StreamSocket,
    /// Where it was connected by name under a capability grant.
    #[cfg(feature = "unstable-grants")]
    peer: Option<Box<crate::grant::Peer>>,
}

impl TcpStream {
    /// Opens a connection to `addr`: a socket address, or a host name and port
    /// such as `"db.internal:5432"`, resolved without blocking (see
    /// [`lookup_host`]).
    ///
    /// When there are several addresses, they are tried the "Happy Eyeballs"
    /// way (RFC 8305): IPv6 and IPv4 alternate, each attempt gets 250 ms
    /// before the next one starts alongside it, and the first connection made
    /// wins. An address that does not answer therefore costs 250 ms, not a TCP
    /// timeout. Wrap the call in [`timeout`](crate::time::timeout) to bound
    /// the whole thing:
    ///
    /// ```no_run
    /// # use std::time::Duration;
    /// # use giong::net::TcpStream;
    /// # giong::block_on(async {
    /// let stream = giong::time::timeout(Duration::from_secs(3), TcpStream::connect("db.internal:5432"))
    ///     .await
    ///     .map_err(|_| std::io::Error::from(std::io::ErrorKind::TimedOut))??;
    /// # Ok::<_, std::io::Error>(())
    /// # }).unwrap();
    /// ```
    ///
    /// Cancel safe: if the future is dropped, every socket it opened is closed,
    /// so no connection is left behind (the server may have seen one open and
    /// close).
    pub async fn connect<A: ToSocketAddrs>(addr: A) -> io::Result<Self> {
        // Under a capability grant: the name is checked before it is
        // resolved, an address before it is connected to, and a stream
        // connected by name remembers where it goes, for secrets. Both ways
        // share one `connect_first`, so that its code (and this future) is
        // not doubled by the feature.
        #[cfg(feature = "unstable-grants")]
        let (addrs, peer) = if crate::grant::active() {
            use addr::sealed::Target;
            match addr.target()? {
                Target::Host(host, port) => {
                    let found = addr::lookup_granted_for_connect(host, port).await?;
                    let named = || Box::new(crate::grant::Peer::new(host, port));
                    (found.addrs, found.secrets.then(named))
                }
                Target::Resolved(addrs) => {
                    for a in &addrs {
                        crate::grant::check_connect(*a)?;
                    }
                    (addrs, None)
                }
            }
        } else {
            (lookup_host(addr).await?, None)
        };
        #[cfg(not(feature = "unstable-grants"))]
        let addrs = lookup_host(addr).await?;
        #[cfg_attr(not(feature = "unstable-grants"), allow(unused_mut))]
        let mut stream = addr::connect_first(addrs, Self::connect_addr).await?;
        #[cfg(feature = "unstable-grants")]
        {
            stream.peer = peer;
        }
        Ok(stream)
    }

    /// [`connect`](Self::connect) to `port` of `host`, and where that went,
    /// for connecting to the same server once more (`None` if the connection
    /// is lost already).
    ///
    /// Hidden from the documentation and outside the semver promise: it
    /// exists for `giong-mysql`.
    #[doc(hidden)]
    pub async fn reach(host: &str, port: u16) -> io::Result<(Self, Option<Reached>)> {
        let stream = Self::connect((host, port)).await?;
        let reached = stream.peer_addr().ok().map(|addr| Reached {
            #[cfg(feature = "unstable-grants")]
            host: host.into(),
            addr,
        });
        Ok((stream, reached))
    }

    /// [`connect`](Self::connect) to `port` of `host`. Calls `left_out` before
    /// it connects, if `host` leads to addresses that the capability grants in
    /// force keep the work from: whoever waits for this connection too, and may
    /// go there, can do better.
    ///
    /// Hidden from the documentation and outside the semver promise: it
    /// exists for `giong-http`.
    #[doc(hidden)]
    pub async fn connect_telling(
        host: &str,
        port: u16,
        left_out: impl FnOnce(),
    ) -> io::Result<Self> {
        #[cfg(feature = "unstable-grants")]
        if crate::grant::active() {
            use addr::sealed::{Sealed, Target};
            let to = (host, port);
            if let Target::Host(host, port) = to.target()? {
                // Boxed, so that this future stays the size it is without the
                // feature.
                let connect = async move {
                    let found = addr::lookup_granted_for_connect(host, port).await?;
                    if found.left_out {
                        left_out();
                    }
                    let mut stream = addr::connect_first(found.addrs, Self::connect_addr).await?;
                    let named = || Box::new(crate::grant::Peer::new(host, port));
                    stream.peer = found.secrets.then(named);
                    Ok(stream)
                };
                return Box::pin(connect).await;
            }
        }
        let _ = left_out;
        Self::connect((host, port)).await
    }

    /// Connects to exactly this address, without name resolution.
    pub(crate) async fn connect_addr(addr: SocketAddr) -> io::Result<Self> {
        let make = |nonblocking| {
            new_socket(
                Domain::for_address(addr),
                Type::STREAM,
                Some(Protocol::TCP),
                nonblocking,
            )
        };
        let inner = StreamSocket::connect_new(make, addr.into()).await?;
        Ok(Self {
            inner,
            #[cfg(feature = "unstable-grants")]
            peer: None,
        })
    }

    /// Wraps a connected stream created by the standard library.
    pub fn from_std(stream: std::net::TcpStream) -> Self {
        // SAFETY: we take over the descriptor that `stream` owned.
        let sock = unsafe { Socket::from_raw_fd(stream.into_raw_fd()) };
        // macOS has no per-send flag against `SIGPIPE`: the socket carries
        // the option. `sys::socket` sets it on the sockets it creates; this covers
        // one that came from somewhere else (`from_std`).
        #[cfg(target_os = "macos")]
        drop(sock.set_nosigpipe(true));
        Self {
            inner: StreamSocket::new(sock),
            #[cfg(feature = "unstable-grants")]
            peer: None,
        }
    }

    /// Receives the next chunk of data.
    ///
    /// The returned [`RecvBuf`] borrows a buffer from the worker's pool; drop
    /// it as soon as you are done with the bytes. **An empty buffer means the
    /// peer closed the connection.**
    ///
    /// Cancel safe: dropping the future (for instance through
    /// [`timeout`](crate::time::timeout)) loses no data — whatever arrives in
    /// the meantime is returned by the next call.
    pub async fn recv(&self) -> io::Result<RecvBuf> {
        self.inner.recv().await
    }

    /// Says that the stream is about to wait a long time for its next data
    /// (giong-http parks an idle connection): on io_uring, its receive's
    /// queue of results, empty, gives its memory back (96 bytes), and it
    /// waits in the kernel with a poll request, which holds about 600 bytes
    /// less there than a receive. Nothing else changes; a receive
    /// afterwards works as before.
    ///
    /// Hidden from the documentation and outside the semver promise: it
    /// exists for `giong-http`.
    #[doc(hidden)]
    pub fn recv_idle(&self) {
        self.inner.recv_idle();
    }

    /// Takes the connection out of this process's driver so that its
    /// descriptor can be handed to another process (a new build of the
    /// service, on deploy): the bytes the driver had already received for
    /// it come with the descriptor, in order, so nothing that arrived is
    /// lost and nothing is read twice. Fails, giving the stream back as it
    /// was, while a send of it is in flight or once the peer has ended its
    /// side.
    ///
    /// Not cancel safe: if the future is dropped, the connection is closed
    /// (it was moved into the future).
    ///
    /// Hidden from the documentation and outside the semver promise: a
    /// prototype for giong-http's connection hand-over (`unstable-handoff`).
    #[doc(hidden)]
    #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
    pub async fn detach(self) -> Result<Detached, (Self, io::Error)> {
        #[cfg(feature = "unstable-grants")]
        let peer = self.peer;
        match self.inner.detach().await {
            Ok(detached) => Ok(detached),
            Err((inner, e)) => Err((
                Self {
                    inner,
                    #[cfg(feature = "unstable-grants")]
                    peer,
                },
                e,
            )),
        }
    }

    /// Says that a receive can come back short while more data is queued,
    /// as on a socket with kernel TLS, where each receive stops at the end
    /// of a record. The epoll driver otherwise takes a short receive to
    /// mean the socket is empty and waits for the next event before
    /// receiving again, which saves a system call per message; with data
    /// still queued, that event would never come.
    ///
    /// Hidden from the documentation and outside the semver promise: it
    /// exists for `giong-tls`.
    #[doc(hidden)]
    pub fn recv_stops_short(&self) {
        self.inner.recv_stops_short();
    }

    /// Waits until the stream has something to read (data, the end of the
    /// stream or an error), without reading it: what is there stays in the
    /// socket, for [`recv_now`](Self::recv_now) or for another holder of the
    /// socket. A wake-up can be spurious, so the caller loops: `recv_now`,
    /// and `readable` again when that would block.
    ///
    /// The stream must not be received from through the driver as well
    /// ([`recv`](Self::recv), [`read`](Self::read),
    /// [`recv_into`](Self::recv_into)): those take the data as it arrives.
    /// One task at a time waits on a stream this way, as one task at a
    /// time receives from it: only the waker of the latest wait is sure to
    /// be woken ([`poll_recv`](Self::poll_recv) has the same rule).
    ///
    /// Cancel safe: nothing is read, so nothing is lost.
    ///
    /// Where another thread reads from the same socket, ask
    /// [`readable_when_shared`] first: on a few kernels this wait can then
    /// be lost.
    ///
    /// Hidden from the documentation and outside the semver promise: it
    /// exists for `giong-http`, whose rescue of unstarted requests leaves a
    /// request in the socket until a worker claims its connection.
    #[doc(hidden)]
    #[cfg(target_os = "linux")]
    pub async fn readable(&self) -> io::Result<()> {
        self.inner.readable().await
    }

    /// [`readable`](Self::readable) as a future with a name that does not
    /// borrow the stream, for a holder that keeps the wait beside the
    /// stream it is for, in one place and without an allocation (giong-http
    /// does, for an idle connection that has given its task up).
    ///
    /// Cancel safe, like `readable`: dropping the future ends the wait.
    ///
    /// Hidden from the documentation and outside the semver promise: it
    /// exists for `giong-http`.
    ///
    /// # Safety
    ///
    /// The future is dropped before the stream. The wait is on the stream's
    /// descriptor, which nothing keeps open for it: kept past the stream,
    /// it would wait on whatever gets the descriptor's number next.
    #[doc(hidden)]
    #[cfg(target_os = "linux")]
    pub unsafe fn readable_unbound(&self) -> Readable {
        // SAFETY: the caller's promise is this function's.
        unsafe { self.inner.readable_unbound() }
    }

    /// Receives what the socket holds right now into the free capacity at
    /// the end of `buf`, whose length grows by the count returned, with a
    /// system call of its own (`recv(2)` with `MSG_DONTWAIT`) instead of
    /// through the driver: `Ok(0)` is the end of the stream (or a `buf`
    /// without free capacity), and `WouldBlock` means nothing has arrived
    /// (wait with [`readable`](Self::readable)).
    ///
    /// On the epoll driver, a receive that comes back short tells the
    /// driver the socket is empty, so that the `readable` that follows
    /// waits for the next event without asking the kernel first.
    ///
    /// Must be called on the worker the stream is used on. Not recorded by
    /// `unstable-record`.
    ///
    /// Hidden from the documentation and outside the semver promise: it
    /// exists for `giong-http` (see [`readable`](Self::readable)).
    #[doc(hidden)]
    #[cfg(target_os = "linux")]
    pub fn recv_now(&self, buf: &mut Vec<u8>) -> io::Result<usize> {
        self.inner.recv_now(buf)
    }

    /// A count that moves (and wraps around) whenever a write that found the
    /// socket full sends something later: also when it is polled again
    /// before the system reports the socket writable, which some do only
    /// once megabytes have gone. `None` where no poll sends before that
    /// (io_uring, Windows), or before the stream's first operation.
    ///
    /// Hidden from the documentation and outside the semver promise: it
    /// exists for the write timeout of `giong-http`.
    #[doc(hidden)]
    pub fn sent_late(&self) -> Option<u8> {
        let fd = self.inner.socket().as_raw_fd();
        runtime::try_with_worker(|w| w.driver.try_borrow().ok()?.sent_late(fd)).flatten()
    }

    /// Closes a stream whose descriptor is one of several for its socket (a
    /// duplicate another thread or task keeps open). On the epoll driver, a
    /// descriptor is in the worker's epoll set from its first operation on,
    /// and the kernel takes it out by itself only when the last descriptor
    /// of the socket is closed: dropped like any other stream, this one
    /// would go on waking the worker for whatever arrives on the socket,
    /// for as long as the other descriptor lives. This takes it out first.
    /// On io_uring, the same as dropping the stream.
    ///
    /// Hidden from the documentation and outside the semver promise: it
    /// exists for `giong-http` (see [`readable`](Self::readable)).
    #[doc(hidden)]
    #[cfg(target_os = "linux")]
    pub fn close_copy(self) {
        let fd = self.as_raw_fd();
        runtime::try_with_worker(|w| {
            if let Ok(mut driver) = w.driver.try_borrow_mut() {
                driver.release_fd(fd);
            }
        });
    }

    /// The poll form of [`recv`](Self::recv), for futures written by hand
    /// and for adapters to poll-based I/O traits (giong-compat's `Compat`).
    ///
    /// Returns `Poll::Pending` and arranges for `cx`'s waker to be woken when
    /// data or the end of the stream arrives. Only the waker of the most
    /// recent call is woken, so one task at a time should poll a stream.
    /// Nothing is lost by not calling it again: whatever arrives waits for
    /// the next call, as with `recv`.
    ///
    /// Must be called on the worker the stream is used on; it panics outside
    /// a giong runtime.
    pub fn poll_recv(&self, cx: &mut Context<'_>) -> Poll<io::Result<RecvBuf>> {
        self.inner.poll_recv(cx)
    }

    /// Reads into `buf` (from its start, up to its capacity) with a one-off
    /// receive, returning the buffer with its length set to the bytes read.
    /// `Ok(0)` means the peer closed the connection, or that `buf` has no
    /// capacity (`Vec::new()`), as in the standard library: give it room
    /// with `Vec::with_capacity`.
    ///
    /// Prefer [`recv`](Self::recv) for servers. The two must not be mixed on
    /// one stream: once `recv` has been used, `read` fails with `InvalidInput`.
    /// To receive a large message into your own buffer after `recv`, use
    /// [`recv_into`](Self::recv_into).
    ///
    /// Not cancel safe: if the future is dropped, bytes the receive had
    /// already taken from the socket are lost. [`recv`](Self::recv) is.
    pub async fn read<B: IoBufMut>(&self, buf: B) -> (io::Result<usize>, B) {
        self.inner.read(buf).await
    }

    /// Receives into the free capacity at the end of `buf` (from `buf.len()`
    /// up to its capacity, 8 KiB being made free if there is none), returning
    /// the vector with the bytes appended and how many there were. `Ok(0)`
    /// means the peer closed the connection.
    ///
    /// For a large message whose size you know, such as an HTTP body of
    /// 64 KiB or more after its head: [`recv`](Self::recv) hands out the
    /// runtime's pool buffers of at most 16 KiB each (by default), which you
    /// then copy into a buffer of your own, while `recv_into` has the kernel
    /// write straight into yours, as large a piece as it holds. Reserve what
    /// is still to come and call it until the message is complete. A server
    /// that collects 1 MiB uploads this way spends about half the CPU on each
    /// and moves 1.8 times as many bytes per second as one that copies them
    /// out of `recv`'s buffers (`bench/results/public-recv-into`).
    ///
    /// Unlike [`read`](Self::read), it can be mixed with `recv` on one
    /// stream, before or after it: it first hands over, in order, what the
    /// pooled receive has already taken from the socket (as one append per
    /// call), and the next `recv` starts the pooled receive again. After a
    /// `recv_into`, the stream's pooled receives take one buffer at a time
    /// until several small messages have come in a row, so that the next
    /// large message is still in the socket when its head has been read.
    ///
    /// ```no_run
    /// # use giong::net::TcpStream;
    /// # async fn demo(stream: TcpStream, head: &[u8], body_len: usize) -> std::io::Result<()> {
    /// // `head` came from `recv`; it ended with the first bytes of the body.
    /// let mut body = Vec::with_capacity(body_len);
    /// body.extend_from_slice(head);
    /// while body.len() < body_len {
    ///     let (res, buf) = stream.recv_into(body).await;
    ///     body = buf;
    ///     if res? == 0 {
    ///         break; // the peer closed the connection early
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// Not cancel safe, like `read`: if the future is dropped, bytes the
    /// receive had already taken from the socket are lost. Wrap the whole
    /// message in one [`timeout`](crate::time::timeout) and drop the stream
    /// when it fires, rather than retrying a cancelled receive.
    pub async fn recv_into(&self, buf: Vec<u8>) -> (io::Result<usize>, Vec<u8>) {
        self.inner.recv_into(buf).await
    }

    /// Writes some bytes of `buf`, returning how many were written.
    ///
    /// Not cancel safe: if the future is dropped, some bytes may have been
    /// sent without the caller learning how many.
    pub async fn write<B: IoBuf>(&self, buf: B) -> (io::Result<usize>, B) {
        self.inner.write(buf).await
    }

    /// Writes all of `buf`. The buffer is handed back so it can be reused.
    ///
    /// 16 KiB and more from bytes that cannot change (`&'static [u8]`,
    /// `Rc<[u8]>`, `Arc<[u8]>`) go out without a copy into the kernel on
    /// Linux 6.2 and newer
    /// ([`IoUringFeature::ZeroCopySend`](crate::IoUringFeature::ZeroCopySend));
    /// other buffers are copied, as is everything on the epoll driver.
    ///
    /// Not cancel safe: if the future is dropped, part of the data may have
    /// been sent.
    pub async fn write_all<B: IoBuf>(&self, buf: B) -> (io::Result<()>, B) {
        self.inner.write_all(buf).await
    }

    /// Writes some bytes of `bufs`, taken as one sequence, with one system
    /// call, returning how many were written.
    ///
    /// Not cancel safe, like [`write`](Self::write).
    pub async fn write_vectored<B: IoBuf>(&self, bufs: Vec<B>) -> (io::Result<usize>, Vec<B>) {
        self.inner.write_vectored(bufs).await
    }

    /// Writes all of `bufs`, one after the other, without copying them into
    /// one buffer first: each `sendmsg` takes up to 1024 of them. The buffers
    /// are handed back so they can be reused.
    ///
    /// Use it to send a header and a large body that live in different
    /// buffers. Small pieces are faster copied into one buffer and sent with
    /// [`write_all`](Self::write_all). A large body from bytes that cannot
    /// change goes out without a copy, as with `write_all`, when the other
    /// buffers hold at most 4 KiB.
    ///
    /// Not cancel safe: if the future is dropped, part of the data may have
    /// been sent.
    pub async fn write_all_vectored<B: IoBuf>(&self, bufs: Vec<B>) -> (io::Result<()>, Vec<B>) {
        self.inner.write_all_vectored(bufs).await
    }

    /// Sends `buf` with one `sendmsg(2)` that carries the ancillary data
    /// (control messages) in `control`, returning how many bytes of `buf`
    /// were sent. Both buffers are handed back.
    ///
    /// `control` holds complete control messages, each a `cmsghdr` followed
    /// by its data and padded the way `CMSG_SPACE` says (an empty `control`
    /// sends none). This is how a protocol layered on the socket tells the
    /// kernel something about one message, such as the record type of a
    /// kernel TLS record (`giong-tls` uses it to send TLS alerts once the
    /// kernel encrypts the connection).
    ///
    /// Not cancel safe: if the future is dropped, the message may have been
    /// sent.
    ///
    /// Hidden from the documentation and outside the semver promise: the
    /// bytes of `control` are Linux's layout, which other systems lay out
    /// differently. It exists for `giong-tls`, and a typed form will replace
    /// it before other systems are supported.
    #[doc(hidden)]
    pub async fn send_with_control<B: IoBuf, C: IoBuf>(
        &self,
        buf: B,
        control: C,
    ) -> (io::Result<usize>, B, C) {
        self.inner.send_with_control(buf, control).await
    }

    /// Sends `len` bytes of `file`, starting at `offset`, straight from the
    /// kernel's page cache with `sendfile(2)`: the bytes are never copied
    /// into the program. The file's own position is neither used nor moved,
    /// so many streams can send from one open file at once.
    ///
    /// On a stream whose TLS records the kernel encrypts (kernel TLS, see
    /// `giong-tls`), the kernel encrypts the file as it sends it; that is
    /// the fastest way to serve a file over TLS.
    ///
    /// Two things to know:
    ///
    /// - The file is read where the call is made: a part of the file that
    ///   is not in the page cache is read from disk while the worker waits,
    ///   as with nginx's `sendfile on`. Files that are served often stay
    ///   cached; for cold files on slow disks, read with
    ///   [`File::read_at`](crate::fs::File::read_at) and write instead.
    /// - `sendfile` cannot ask the kernel not to raise `SIGPIPE` when the
    ///   peer has gone. Rust programs ignore `SIGPIPE` unless they change
    ///   that, and then the call fails with `BrokenPipe`.
    ///
    /// On Windows the file goes out with `TransmitFile`, from the system's
    /// file cache and through the worker's completion port: the worker does
    /// not wait for the disk there, and neither note above applies. The
    /// desktop editions of Windows run two such sends at a time and queue
    /// the others; the server editions have no such limit.
    ///
    /// Fails with [`FileTooShort`](crate::error::Code::FileTooShort) if the
    /// file ends before `offset + len`, after sending what it had.
    ///
    /// Not cancel safe: if the future is dropped, part of the file may have
    /// been sent, and the peer cannot tell where it stops. (On Windows the
    /// piece being sent when the future is dropped is sent to its end; the
    /// rest is not.) After the first call, the socket is non-blocking (on
    /// Unix).
    ///
    /// ```no_run
    /// # use giong::net::TcpStream;
    /// # async fn serve(stream: &TcpStream) -> std::io::Result<()> {
    /// let file = giong::fs::File::open("index.html").await?;
    /// let len = file.len()?;
    /// let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {len}\r\n\r\n");
    /// stream.write_all(head.into_bytes()).await.0?;
    /// stream.send_file(&file, 0, len).await
    /// # }
    /// ```
    pub async fn send_file(&self, file: &crate::fs::File, offset: u64, len: u64) -> io::Result<()> {
        #[cfg(unix)]
        return self.inner.send_file(file.as_raw_fd(), offset, len).await;
        #[cfg(windows)]
        return self.inner.send_file(file, offset, len).await;
    }

    /// Moves bytes from this stream to `to` until this stream ends or
    /// `limit` bytes have moved, and returns how many moved: what a proxy
    /// does with a request body or a tunnel. Pass `u64::MAX` as `limit` to
    /// move everything until the peer closes its side.
    ///
    /// On Linux the bytes never enter the program: `splice(2)` hands the
    /// kernel's own buffers from one socket to the other through a pipe,
    /// which saves the copy into user space and back that
    /// [`recv`](Self::recv) and [`write_all`](Self::write_all) make. A
    /// one-worker proxy moved 8 streams with 23% less CPU per GiB than a
    /// `read` and `write_all` loop through its own buffer, and forwarded
    /// 64 KiB bodies with 32% less (`bench/pipelines`). A call of 4 KiB or
    /// less copies through a buffer instead, which costs the same as such a
    /// loop. On macOS and Windows every call copies through one 64 KiB
    /// buffer, with the same result.
    ///
    /// It may follow [`recv`](Self::recv) on this stream: what `recv` has
    /// already taken from the socket goes to `to` first, in order, and the
    /// next `recv` takes over where this call stopped. `to` is a
    /// [`TcpStream`] or a [`UnixStream`]; this call does not shut down its
    /// write half when this stream ends. To forward both directions, run one
    /// call per direction, in two tasks.
    ///
    /// On Linux each call holds a pipe (two descriptors), and each worker
    /// keeps up to 4 empty ones for later calls. A call whose limit is above
    /// 64 KiB enlarges its pipe to 1 MiB while the process holds fewer such
    /// pipes than a quarter of the user's pipe pages allow
    /// (`fs.pipe-user-pages-soft`, 16 pipes by default), and past that uses
    /// a 64 KiB pipe, which moves less per step but leaves the pipes of
    /// other programs of the same user alone. Errors from either socket are
    /// returned as the kernel gave them; as with
    /// [`send_file`](Self::send_file), writing to a peer that has gone fails
    /// with `BrokenPipe` unless the program has changed how Rust ignores
    /// `SIGPIPE`.
    ///
    /// Not cancel safe: if the future is dropped, bytes that left this
    /// stream may not have reached `to`. After the first call, both sockets
    /// are non-blocking (on Linux).
    ///
    /// ```no_run
    /// # use giong::net::TcpStream;
    /// # async fn proxy(client: TcpStream, upstream: TcpStream) -> std::io::Result<()> {
    /// let (client, upstream) = (std::rc::Rc::new(client), std::rc::Rc::new(upstream));
    /// let (c, u) = (client.clone(), upstream.clone());
    /// let up = giong::spawn(async move { c.splice_to(&*u, u64::MAX).await });
    /// let down = upstream.splice_to(&*client, u64::MAX).await?;
    /// let up = up.await.expect("the task ran")?;
    /// println!("{up} bytes up, {down} bytes down");
    /// # Ok(())
    /// # }
    /// ```
    pub async fn splice_to<S: SpliceStream>(&self, to: &S, limit: u64) -> io::Result<u64> {
        self.inner.splice_to(to.stream(), limit).await
    }

    /// Shuts down the read half, the write half, or both. Shutting down the
    /// read half ends a [`recv`](Self::recv) that waits: it returns the end
    /// of the stream.
    pub fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        self.inner.shutdown(how)
    }

    /// Enables or disables Nagle's algorithm (`TCP_NODELAY`).
    pub fn set_nodelay(&self, nodelay: bool) -> io::Result<()> {
        self.inner.socket().set_tcp_nodelay(nodelay)
    }

    /// Turns TCP keepalive on with the given timings, or off with `None`.
    /// Without it a connection to a peer that vanished (a host that lost
    /// power, a NAT that forgot the connection) stays open for ever while
    /// nothing is sent; a client that holds idle connections, such as a
    /// database pool, should turn it on. Off by default, as the kernel
    /// makes sockets.
    ///
    /// # Errors
    ///
    /// [`Code::TcpOptionOutOfRange`]
    /// for timings outside what [`Keepalive`] allows; nothing is changed.
    /// Otherwise the kernel's error.
    ///
    /// ```no_run
    /// # giong::block_on(async {
    /// use std::time::Duration;
    /// use giong::net::{Keepalive, TcpStream};
    ///
    /// let stream = TcpStream::connect("127.0.0.1:5432").await?;
    /// stream.set_keepalive(Some(Keepalive {
    ///     idle: Duration::from_secs(30),
    ///     interval: Duration::from_secs(10),
    ///     retries: 3,
    /// }))?;
    /// # Ok::<(), std::io::Error>(())
    /// # }).unwrap();
    /// ```
    pub fn set_keepalive(&self, keepalive: Option<Keepalive>) -> io::Result<()> {
        match keepalive {
            Some(k) => {
                let (idle, interval, retries) = k.checked()?;
                self.inner
                    .socket()
                    .set_tcp_keepalive(idle, interval, retries)
            }
            None => self.inner.socket().set_keepalive_off(),
        }
    }

    /// How long sent data may go unacknowledged before Linux drops the
    /// connection (`TCP_USER_TIMEOUT`), or `None` for the kernel's default
    /// (retransmissions for about 15 minutes). With keepalive on, it also
    /// bounds how long unanswered probes keep the connection. Rounded up
    /// to whole milliseconds. Linux only.
    ///
    /// # Errors
    ///
    /// [`Code::TcpOptionOutOfRange`]
    /// for a timeout of zero or longer than `u32::MAX` milliseconds (about
    /// 49 days); nothing is changed. Otherwise the kernel's error.
    #[cfg(target_os = "linux")]
    pub fn set_user_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        let ms = match timeout {
            None => 0,
            Some(d) => {
                let ms = d.as_millis() + u128::from(d.subsec_nanos() % 1_000_000 > 0);
                match u32::try_from(ms) {
                    Ok(ms) if ms > 0 => ms,
                    _ => {
                        return Err(raise(
                            Code::TcpOptionOutOfRange,
                            format!("TCP user timeout of {d:?} is out of range"),
                            "give a timeout from 1 ms to u32::MAX ms (about 49 days), or None \
                             for the kernel's default; 30 to 120 seconds suits most services.",
                        ))
                    }
                }
            }
        };
        self.inner.socket().set_tcp_user_timeout(ms)
    }

    /// The remote address of this connection.
    pub fn peer_addr(&self) -> io::Result<SocketAddr> {
        inet_addr(self.inner.socket().peer_addr()?)
    }

    /// The local address of this connection.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        inet_addr(self.inner.socket().local_addr()?)
    }
}

#[cfg(unix)]
impl AsRawFd for TcpStream {
    fn as_raw_fd(&self) -> RawFd {
        self.inner.socket().as_raw_fd()
    }
}

#[cfg(unix)]
impl std::os::fd::AsFd for TcpStream {
    fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        std::os::fd::AsFd::as_fd(self.inner.socket())
    }
}

#[cfg(windows)]
impl std::os::windows::io::AsRawSocket for TcpStream {
    fn as_raw_socket(&self) -> std::os::windows::io::RawSocket {
        std::os::windows::io::AsRawSocket::as_raw_socket(self.inner.socket())
    }
}

#[cfg(feature = "unstable-grants")]
impl crate::grant::Destination for TcpStream {
    fn peer(&self) -> Option<&crate::grant::Peer> {
        self.peer.as_deref()
    }
}

impl std::fmt::Debug for TcpStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TcpStream")
            .field("fd", &self.as_raw_fd())
            .finish()
    }
}

#[cfg(test)]
#[cfg_attr(windows, allow(unused_imports))]
mod tests {
    use std::borrow::Cow;

    use super::share::check_bound;
    use super::*;

    /// A socket that is writable and refuses all the same is tried again with
    /// pauses that grow.
    #[cfg(target_os = "linux")]
    #[test]
    #[cfg_attr(miri, ignore = "Miri has no driver to wait with")]
    fn a_writable_socket_that_refuses_is_tried_with_pauses() {
        let tries = || async {
            let (sock, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
            sock.set_nonblocking(true).unwrap();
            let mut refused = Refused::default();
            let start = std::time::Instant::now();
            for _ in 0..9 {
                refused.wait(sock.as_raw_fd()).await.unwrap();
            }
            // Two at once, then 1, 2, 4, 8, 16, 32 and 32 ms.
            assert!(start.elapsed() >= Duration::from_millis(95));
            assert_eq!(refused.misled, 9);
        };
        crate::block_on(tries());
        runtime::Builder::new()
            .driver(crate::DriverKind::Epoll)
            .block_on(tries())
            .unwrap();
    }

    /// What Linux 6.0.19 leaves behind when its bind(2) returns 1 for a busy
    /// address: a socket without a port, which listen(2) would put on a free
    /// one. `check_bound` must call that `AddrInUse`.
    #[cfg(unix)]
    #[test]
    fn a_socket_that_bind_left_unbound_counts_as_address_in_use() {
        let asked: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        let any_port: SocketAddr = "127.0.0.1:0".parse().unwrap();

        let unbound = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)).unwrap();
        for addr in [asked, any_port] {
            let err = check_bound(&unbound, addr).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::AddrInUse, "{addr}");
            assert_eq!(
                err.raw_os_error(),
                Some(crate::sys::errno::EADDRINUSE),
                "{addr}"
            );
        }

        let bound = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)).unwrap();
        bound.bind(&any_port.into()).unwrap();
        let local = bound.local_addr().unwrap().as_socket().unwrap();
        check_bound(&bound, local).unwrap();
        check_bound(&bound, any_port).unwrap();
        // On another port than the one asked for.
        let other = SocketAddr::new(local.ip(), local.port() ^ 1);
        let err = check_bound(&bound, other).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AddrInUse);
    }

    /// A socket that refuses zero-copy sends, as a kernel TLS socket does
    /// with `EOPNOTSUPP`, gets the same bytes sent again with a copy and
    /// stops trying. A Unix socket refuses them the same way.
    #[cfg(unix)]
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot call sendmsg")]
    fn a_refused_zero_copy_send_is_sent_again_with_a_copy() {
        crate::block_on(async {
            let (a, b) = Socket::pair(Domain::UNIX, Type::STREAM, None).unwrap();
            let (a, b) = (StreamSocket::new(a), StreamSocket::new(b));
            let zero_copy = runtime::with_worker(|w| w.driver.borrow().zero_copy_min()).is_some();
            let data: Vec<u8> = (0..256 * 1024).map(|i| (i % 251) as u8).collect();
            let data: &'static [u8] = Box::leak(data.into_boxed_slice());
            for way in ["static", "rc", "vectored"] {
                a.zero_copy.set(true);
                if let Some(copied) = a.zero_copy_copied.get() {
                    copied.set(false);
                }
                let reader = crate::spawn({
                    let len = data.len();
                    let b = b.socket().try_clone().unwrap();
                    async move {
                        let b = StreamSocket::new(b);
                        let mut got = Vec::new();
                        while got.len() < len {
                            got.extend_from_slice(&b.recv().await.unwrap());
                        }
                        got
                    }
                });
                match way {
                    "static" => a.write_all(data).await.0.unwrap(),
                    "rc" => a.write_all(Rc::<[u8]>::from(data)).await.0.unwrap(),
                    _ => {
                        // A head that can change, copied aside, and a body
                        // that cannot.
                        let (head, body) = data.split_at(1000);
                        let pieces = vec![Cow::Owned(head.to_vec()), Cow::Borrowed(body)];
                        a.write_all_vectored(pieces).await.0.unwrap();
                    }
                }
                assert!(reader.await.unwrap() == data, "{way}");
                if zero_copy {
                    // Refused once, never tried again on this socket.
                    assert!(a.zero_copy_report(data.len()).is_none(), "{way}");
                    assert!(!a.zero_copy.get(), "{way}");
                }
            }
            drop(b);
        });
    }
}
