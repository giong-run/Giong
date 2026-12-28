//! The accept loop and the per-connection state machine.

use std::any::Any;
use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::hash_map::{Entry, HashMap};
use std::fmt;
use std::future::{poll_fn, Future};
use std::io::{self, Write as _};
use std::mem;
use std::net::{IpAddr, Shutdown, SocketAddr};
use std::ops::Deref;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::pin::{pin, Pin};
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use giong::net::{TcpListener, TcpStream, UnixListener, UnixStream};
use giong::observe::RequestTrace;
use giong::time::{sleep, timeout, Alarm, Rang};

use crate::body::{Failure, Next, Piece, Pipe, RateClock, StreamBody};
use crate::budget::{self, Charge, FREE};
use crate::chunked::{Decoder, Progress};
use crate::h2::PREFACE;
use crate::heap::HeapFuture;
use crate::large;
use crate::park::{AnyParking, Parkable, Parking, Reserved, Revive, Was};
use crate::parse::{find_head_end, parse_head, Head};
use crate::request::{BodyBytes, Request};
use crate::response::{Body, Response};
use crate::spread::{Spread, Waiting};
#[cfg(target_os = "linux")]
use crate::stall;
use crate::stall::Stall;
use crate::trailers::Trailers;

/// Responses to pipelined requests are sent together, up to this many bytes.
const FLUSH_AT: usize = 64 * 1024;
/// How many times a write of a streamed body waits a turn of the worker for
/// the producer's next small piece to join it, while the producer has one
/// ready each time: 16 pieces of 4 KiB fill a write of `FLUSH_AT`, and tiny
/// ones are not held back for longer than that. A producer that had nothing
/// ready is not waited for again until it sends faster than the connection
/// writes.
pub(crate) const GATHER_ROUNDS: u8 = 16;
/// A body at least this large is not copied after its head: the two go out
/// in one vectored write instead (see `Transport::write_all_with_body`).
const SEPARATE_BODY_AT: usize = 32 * 1024;

/// A shared piece of a streamed body at least this large is written from
/// where it is (see `Transport::write_all_with_shared`). Smaller than
/// `SEPARATE_BODY_AT`, so that a client that has stopped reading holds no
/// copy of the event it got stuck on. Measured with 1,000 subscribers over
/// loopback, the vectored write costs what the copy does at 3 KiB, and 10%
/// less at 4 KiB.
const SHARED_PIECE_AT: usize = 4 * 1024;

/// The rest of a request body of at least this many bytes is received
/// straight into the read buffer (`Transport::recv_into`), not copied out of
/// the runtime's receive buffers.
const RECV_INTO_AT: usize = 64 * 1024;
/// How much of a body read as a stream, or sent in chunks, is received at a
/// time without the runtime's receive buffers. From 128 KiB on, glibc's
/// `malloc` maps each piece anew and the kernel clears its pages: measured,
/// that costs more than the calls it saves.
pub(crate) const DIRECT_PIECE: usize = 64 * 1024;
/// A peer that sent this much at once is worth waiting for with a buffer of
/// its own. One that sends less waits without one.
pub(crate) const DIRECT_AT: usize = 8 * 1024;

/// How many pieces of a streamed body one connection takes and hands to its
/// handler in a turn, while the client keeps up: about a megabyte. With one
/// piece a turn, the pieces of many connections push each other out of the
/// CPU's cache, and each costs a turn of the worker: 5 MB bodies from 8
/// clients went up at half the speed. More would keep the other
/// connections waiting for longer than a small answer takes.
const PUMP_ROUNDS: u32 = 16;

/// The room `recv_body_into` makes in the read buffer at a time: as much as
/// the buffer already holds, at least `FIRST_STEP` and at most `RESERVE_STEP`.
const FIRST_STEP: usize = 1024 * 1024;
const RESERVE_STEP: usize = 8 * 1024 * 1024;

/// After an error response, how long the connection keeps discarding input so
/// that the client can read the response instead of getting a reset.
const ERROR_LINGER: Duration = Duration::from_secs(1);
/// Blank lines before a request that still count as an idle connection.
const IDLE_BLANK_LINES: usize = 2;

/// Runs `f`; a panic comes back as `Err` instead of unwinding into the
/// connection. The panic hook has reported it by then.
pub(crate) fn catching<R>(f: impl FnOnce() -> R) -> Result<R, ()> {
    catch_unwind(AssertUnwindSafe(f)).map_err(drop_payload)
}

/// Drops `value`, and swallows a panic of its destructor: a handler's
/// future that panicked once may panic again while it is dropped.
pub(crate) fn drop_quietly<T>(value: T) {
    let _ = catching(move || drop(value));
}

/// Drops what a panic carried. It is the application's as well, and may panic
/// when it is dropped; what that one carries is leaked.
#[cold]
#[inline(never)]
fn drop_payload(payload: Box<dyn Any + Send>) {
    mem::forget(catch_unwind(AssertUnwindSafe(move || drop(payload))));
}

/// A handler's future whose panic becomes `Err`. A handler that panics
/// gets its request answered with `500` instead of taking down the
/// connection with it.
///
/// While requests are traced, it also carries the request's trace, and
/// polls the handler through it (see `giong::observe::RequestTrace`): one
/// branch per poll when they are not. It lives on the heap with the
/// handler's future, so that tracing does not make the connection's own
/// future larger; once the handler is done, the trace goes back through
/// `HANDED_BACK` (see `handed_back`).
struct Caught<F> {
    fut: F,
    trace: Option<Box<RequestTrace>>,
}

thread_local! {
    /// The trace of the handler that just finished, between `Caught`
    /// answering and its connection taking it back in the same poll.
    static HANDED_BACK: Cell<Option<Box<RequestTrace>>> = const { Cell::new(None) };
}

/// The trace of the handler `Caught` just finished, if requests are traced.
/// Called right after the handler's future answers, in the same poll, so
/// no other connection's handler can have finished meanwhile.
#[cold]
fn handed_back() -> Option<Box<RequestTrace>> {
    HANDED_BACK.with(Cell::take)
}

/// Empties `HANDED_BACK` before a traced handler starts. Every path that
/// finishes a traced `Caught` takes its trace back in the same poll, so the
/// slot is empty here; a path that forgot would otherwise give its stale
/// trace to the next traced request on this worker. A stale trace is
/// dropped and counted as abandoned. Only this crate's own tests panic on
/// it: a service's debug build (what `giong dev` runs) must not.
#[cold]
fn clear_handed_back() {
    let stale = handed_back();
    #[cfg(test)]
    assert!(
        stale.is_none(),
        "giong-http: a finished handler's request trace was not taken back in the poll that \
         finished it"
    );
    drop(stale);
}

impl<F: Future> Future for Caught<F> {
    type Output = Result<F::Output, ()>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // SAFETY: `fut` is pinned along with `self` (structural pinning):
        // it is never moved out, and `Caught` has no `Drop` of its own.
        // `trace` is not pinned.
        let this = unsafe { self.get_unchecked_mut() };
        let fut = unsafe { Pin::new_unchecked(&mut this.fut) };
        if this.trace.is_some() {
            return poll_traced(fut, &mut this.trace, cx);
        }
        match catching(|| fut.poll(cx)) {
            Ok(Poll::Pending) => Poll::Pending,
            Ok(Poll::Ready(value)) => Poll::Ready(Ok(value)),
            Err(()) => Poll::Ready(Err(())),
        }
    }
}

/// `Caught::poll` while requests are traced: polls the handler through its
/// trace, and hands the trace back once the handler is done.
#[cold]
#[inline(never)]
fn poll_traced<F: Future>(
    mut fut: Pin<&mut F>,
    trace: &mut Option<Box<RequestTrace>>,
    cx: &mut Context<'_>,
) -> Poll<Result<F::Output, ()>> {
    let polled = match trace {
        Some(t) => t.poll(|| catching(|| fut.as_mut().poll(cx))),
        None => catching(|| fut.as_mut().poll(cx)),
    };
    let answer = match polled {
        Ok(Poll::Pending) => return Poll::Pending,
        Ok(Poll::Ready(value)) => Ok(value),
        Err(()) => Err(()),
    };
    HANDED_BACK.set(trace.take());
    Poll::Ready(answer)
}

/// The answer to a request whose handler panicked.
pub(crate) fn panicked() -> Response {
    Response::new(500)
}

/// Capacity of a fresh connection buffer.
const BUFFER_SIZE: usize = 4 * 1024;
/// Largest buffer kept for reuse. A bigger one (grown for a large request or
/// response) is freed instead: handed to a small request, it would be held
/// for as long as that request's handler runs.
const POOL_MAX_BUFFER: usize = 16 * 1024;
/// Most bytes of buffers one worker keeps for reuse.
const POOL_BYTES: usize = 4 * 1024 * 1024;

/// Buffers recycled between the connections of one worker. A connection
/// holds none while it is idle, so keep-alive connections cost little.
struct Pool {
    buffers: Vec<Vec<u8>>,
    /// Capacity of all of `buffers`.
    bytes: usize,
}

thread_local! {
    static BUFFERS: RefCell<Pool> = const {
        RefCell::new(Pool {
            buffers: Vec::new(),
            bytes: 0,
        })
    };
}

pub(crate) fn take_buffer() -> Vec<u8> {
    BUFFERS
        .with(|pool| {
            let mut pool = pool.borrow_mut();
            let buf = pool.buffers.pop()?;
            pool.bytes -= buf.capacity();
            Some(buf)
        })
        .unwrap_or_else(|| {
            #[cfg(test)]
            tests::BUFFERS_MADE.set(tests::BUFFERS_MADE.get() + 1);
            Vec::with_capacity(BUFFER_SIZE)
        })
}

pub(crate) fn give_buffer(mut buf: Vec<u8>) {
    buf.clear();
    let capacity = buf.capacity();
    if capacity > POOL_MAX_BUFFER {
        return large::give(buf);
    }
    // Not a smaller one than a new one is (the first bytes of an HTTP/2
    // connection): thousands of those, each a small block on the heap, kept
    // the memory around them.
    if capacity < BUFFER_SIZE {
        return;
    }
    BUFFERS.with(|pool| {
        let mut pool = pool.borrow_mut();
        if pool.bytes + capacity <= POOL_BYTES {
            pool.bytes += capacity;
            pool.buffers.push(buf);
        }
    });
}

/// A byte stream that HTTP can be served over: a [`TcpStream`], or a TLS
/// stream with the `tls` feature.
///
/// The methods follow [`TcpStream`]: buffers are passed by value and handed
/// back, and `recv` must be cancel safe (dropping its future loses no data),
/// because the server wraps it in timeouts.
pub trait Transport: 'static {
    /// What `recv` returns; released before the server awaits anything else.
    type Chunk: Deref<Target = [u8]>;

    /// Receives the next piece of data. Empty means end of stream.
    fn recv(&self) -> impl Future<Output = io::Result<Self::Chunk>>;

    /// The connection has waited `Server::park_idle_after` for its next
    /// request and stays open: memory the transport can build again may go
    /// back. Nothing by default; `giong_tls::TlsStream` drops its record
    /// keys.
    #[doc(hidden)]
    fn idle(&self) {}

    /// How many bytes the peer's side has taken so far (the low 32 bits), or
    /// any count that moves when it takes some, if the transport can tell:
    /// how `write_timeout` tells a slow client from one that takes nothing
    /// (see `crate::stall`). Not part of the API.
    #[doc(hidden)]
    fn taken(&self) -> Option<u32> {
        None
    }

    /// [`taken`](Self::taken) where that is the system's own count of the
    /// bytes the peer acknowledged. Not part of the API.
    #[doc(hidden)]
    fn acknowledged(&self) -> Option<u32> {
        None
    }

    /// Sends all of `buf` and hands it back.
    fn write_all(&self, buf: Vec<u8>) -> impl Future<Output = (io::Result<()>, Vec<u8>)>;

    /// Sends all of `head`, then all of `body`, and hands `head` back. The
    /// server uses it for large bodies.
    ///
    /// The default copies the body after the head and calls
    /// [`write_all`](Self::write_all). [`TcpStream`] and [`UnixStream`] send
    /// both with one vectored write instead, without the copy, and
    /// `giong_tls::TlsStream` hands both to TLS without the copy.
    fn write_all_with_body(
        &self,
        head: Vec<u8>,
        body: Body,
    ) -> impl Future<Output = (io::Result<()>, Vec<u8>)> {
        async move {
            let mut head = head;
            let len = head.len();
            head.extend_from_slice(&body.into_cow());
            let (res, mut head) = self.write_all(head).await;
            head.truncate(len);
            (res, head)
        }
    }

    /// Sends all of `head`, then all of `piece`, then `end`, and hands a
    /// buffer back for the next head: a piece sent with
    /// [`BodySender::send_shared`](crate::BodySender::send_shared), in its
    /// chunk. Not part of the API: it may change in any release.
    ///
    /// The default copies the piece after the head, as
    /// [`write_all_with_body`](Self::write_all_with_body) does; the
    /// transports that send a large body from where it is do so here too.
    #[doc(hidden)]
    fn write_all_with_shared(
        &self,
        head: Vec<u8>,
        piece: Arc<[u8]>,
        end: &'static [u8],
    ) -> impl Future<Output = (io::Result<()>, Vec<u8>)> {
        async move {
            let mut head = head;
            head.extend_from_slice(&piece);
            head.extend_from_slice(end);
            drop(piece);
            self.write_all(head).await
        }
    }

    /// Sends all of `head`, then `len` bytes of `file` from `offset`, and
    /// hands `head` back. The server uses it for [`Body::File`].
    ///
    /// The default sends the head, then reads the file in pieces of up to
    /// 256 KiB and writes each with [`write_all`](Self::write_all).
    /// [`TcpStream`] and `giong_tls::TlsStream` use their `send_file`
    /// instead, which over plain TCP and kernel TLS sends the file straight
    /// from the page cache. A file that ends before `offset + len` is an
    /// error (`GIONG-E0201`) after what it had was sent.
    fn write_all_with_file(
        &self,
        head: Vec<u8>,
        file: &giong::fs::File,
        offset: u64,
        len: u64,
    ) -> impl Future<Output = (io::Result<()>, Vec<u8>)> {
        async move {
            let (res, mut head) = self.write_all(head).await;
            if res.is_err() {
                return (res, head);
            }
            let res = copy_file(file, offset, len, |piece| self.write_all(piece)).await;
            head.clear();
            (res, head)
        }
    }

    /// Closes the sending direction, so the peer sees the end of the stream
    /// while the server can still read what it sends.
    fn close_write(&self) -> impl Future<Output = ()>;

    /// Whether [`recv_into`](Self::recv_into) receives into its buffer
    /// without copying, and how many bytes of a large one it leaves free then.
    /// Not part of the API either.
    #[doc(hidden)]
    const RECEIVES_INTO: Option<usize> = None;

    /// Receives into the free capacity at the end of `buf` and hands it back
    /// with the number of bytes added; `Ok(0)` is the end of the stream. The
    /// server uses it for the rest of a large request body, whose size it
    /// knows. Not part of the API: it may change in any release.
    ///
    /// The default appends what [`recv`](Self::recv) returns.
    /// [`TcpStream`] and [`UnixStream`] receive straight into `buf`,
    /// without copying the body out of the runtime's receive buffers. Unlike
    /// `recv`, it need not be cancel safe: the server closes the connection
    /// when it gives up on one.
    #[doc(hidden)]
    fn recv_into(&self, buf: Vec<u8>) -> impl Future<Output = (io::Result<usize>, Vec<u8>)> {
        async move {
            let mut buf = buf;
            match self.recv().await {
                Ok(chunk) => {
                    buf.extend_from_slice(&chunk);
                    (Ok(chunk.len()), buf)
                }
                Err(e) => (Err(e), buf),
            }
        }
    }

    /// The address of the remote end, if the transport has one. Handlers see
    /// it as [`Request::peer_addr`]. The default is `None`.
    fn peer_addr(&self) -> Option<SocketAddr> {
        None
    }

    /// The transport is a connection of another worker, taken over by this
    /// one for the requests that wait on it (`Server::rescue_after`, see
    /// `crate::rescue`): it is served without ever waiting for input, and
    /// handed back instead of closed. Not part of the API.
    #[doc(hidden)]
    #[cfg(all(feature = "rescue", target_os = "linux"))]
    const RESCUED: bool = false;

    /// The connection is about to wait for its next request, with nothing
    /// of it received and every response sent. Nothing by default; a
    /// connection that can be rescued lets other workers take it from here
    /// until its next `recv` returns. Not part of the API.
    #[doc(hidden)]
    #[cfg(all(feature = "rescue", target_os = "linux"))]
    #[inline(always)]
    fn awaits_request(&self) {}

    /// Whether another worker has ever answered a request on the
    /// connection: it has had its first request then, though its own
    /// worker saw none. Not part of the API.
    #[doc(hidden)]
    #[cfg(all(feature = "rescue", target_os = "linux"))]
    #[inline(always)]
    fn served_elsewhere(&self) -> bool {
        false
    }

    /// When another worker last answered a request on the connection, if
    /// one has since this was last asked (now, while one is answering): the
    /// connection was not idle until then, whatever its own worker saw of
    /// it. Not part of the API.
    #[doc(hidden)]
    #[cfg(all(feature = "rescue", target_os = "linux"))]
    #[inline(always)]
    fn answered_elsewhere(&self) -> Option<Instant> {
        None
    }

    /// With [`RESCUED`](Self::RESCUED): what the socket holds right now,
    /// `WouldBlock` for nothing. Not part of the API.
    #[doc(hidden)]
    #[cfg(all(feature = "rescue", target_os = "linux"))]
    fn recv_at_once(&self) -> io::Result<Self::Chunk> {
        Err(io::ErrorKind::Unsupported.into())
    }

    /// With [`RESCUED`](Self::RESCUED): the connection goes back to its
    /// worker, with the bytes received and not answered. Not part of the
    /// API.
    #[doc(hidden)]
    #[cfg(all(feature = "rescue", target_os = "linux"))]
    fn hand_back(&self, unread: &[u8]) {
        let _ = unread;
    }
}

impl Transport for TcpStream {
    type Chunk = giong::RecvBuf;

    fn recv(&self) -> impl Future<Output = io::Result<Self::Chunk>> {
        TcpStream::recv(self)
    }

    fn taken(&self) -> Option<u32> {
        let late = || self.sent_late().map(u32::from);
        self.acknowledged().or_else(late)
    }

    #[cfg(target_os = "linux")]
    fn acknowledged(&self) -> Option<u32> {
        stall::taken(fd_of(self))
    }

    fn write_all(&self, buf: Vec<u8>) -> impl Future<Output = (io::Result<()>, Vec<u8>)> {
        TcpStream::write_all(self, buf)
    }

    const RECEIVES_INTO: Option<usize> = Some(0);

    fn recv_into(&self, buf: Vec<u8>) -> impl Future<Output = (io::Result<usize>, Vec<u8>)> {
        TcpStream::recv_into(self, buf)
    }

    async fn write_all_with_body(&self, head: Vec<u8>, body: Body) -> (io::Result<()>, Vec<u8>) {
        let bufs = vec![Cow::Owned(head), body.into_cow()];
        let (res, bufs) = TcpStream::write_all_vectored(self, bufs).await;
        (res, into_head(bufs))
    }

    async fn write_all_with_shared(
        &self,
        head: Vec<u8>,
        piece: Arc<[u8]>,
        end: &'static [u8],
    ) -> (io::Result<()>, Vec<u8>) {
        let bufs = around(&head, piece, end);
        (TcpStream::write_all_vectored(self, bufs).await.0, head)
    }

    async fn write_all_with_file(
        &self,
        head: Vec<u8>,
        file: &giong::fs::File,
        offset: u64,
        len: u64,
    ) -> (io::Result<()>, Vec<u8>) {
        let (res, head) = TcpStream::write_all(self, head).await;
        if res.is_err() {
            return (res, head);
        }
        (TcpStream::send_file(self, file, offset, len).await, head)
    }

    async fn close_write(&self) {
        let _ = self.shutdown(Shutdown::Write);
    }

    fn peer_addr(&self) -> Option<SocketAddr> {
        TcpStream::peer_addr(self).ok()
    }
}

impl Transport for UnixStream {
    type Chunk = giong::RecvBuf;

    fn recv(&self) -> impl Future<Output = io::Result<Self::Chunk>> {
        UnixStream::recv(self)
    }

    fn write_all(&self, buf: Vec<u8>) -> impl Future<Output = (io::Result<()>, Vec<u8>)> {
        UnixStream::write_all(self, buf)
    }

    const RECEIVES_INTO: Option<usize> = Some(0);

    fn recv_into(&self, buf: Vec<u8>) -> impl Future<Output = (io::Result<usize>, Vec<u8>)> {
        UnixStream::recv_into(self, buf)
    }

    async fn write_all_with_body(&self, head: Vec<u8>, body: Body) -> (io::Result<()>, Vec<u8>) {
        let bufs = vec![Cow::Owned(head), body.into_cow()];
        let (res, bufs) = UnixStream::write_all_vectored(self, bufs).await;
        (res, into_head(bufs))
    }

    async fn write_all_with_shared(
        &self,
        head: Vec<u8>,
        piece: Arc<[u8]>,
        end: &'static [u8],
    ) -> (io::Result<()>, Vec<u8>) {
        let bufs = around(&head, piece, end);
        (UnixStream::write_all_vectored(self, bufs).await.0, head)
    }

    async fn close_write(&self) {
        let _ = self.shutdown(Shutdown::Write);
    }
}

#[cfg(feature = "tls")]
impl Transport for giong_tls::TlsStream {
    type Chunk = giong_tls::Received;

    fn recv(&self) -> impl Future<Output = io::Result<Self::Chunk>> {
        giong_tls::TlsStream::recv(self)
    }

    fn idle(&self) {
        giong_tls::TlsStream::idle(self)
    }

    fn taken(&self) -> Option<u32> {
        Transport::taken(self.tcp())
    }

    fn acknowledged(&self) -> Option<u32> {
        self.tcp().acknowledged()
    }

    fn write_all(&self, buf: Vec<u8>) -> impl Future<Output = (io::Result<()>, Vec<u8>)> {
        giong_tls::TlsStream::write_all(self, buf)
    }

    // Kernel TLS receives in the runtime's buffers either way.
    const RECEIVES_INTO: Option<usize> = Some(giong_tls::TlsStream::RECV_INTO_SPARE);

    fn recv_into(&self, buf: Vec<u8>) -> impl Future<Output = (io::Result<usize>, Vec<u8>)> {
        giong_tls::TlsStream::recv_into(self, buf)
    }

    async fn write_all_with_body(&self, head: Vec<u8>, body: Body) -> (io::Result<()>, Vec<u8>) {
        let bufs = vec![Cow::Owned(head), body.into_cow()];
        let (res, bufs) = giong_tls::TlsStream::write_all_vectored(self, bufs).await;
        (res, into_head(bufs))
    }

    async fn write_all_with_shared(
        &self,
        head: Vec<u8>,
        piece: Arc<[u8]>,
        end: &'static [u8],
    ) -> (io::Result<()>, Vec<u8>) {
        // In the process, what follows the piece is a record and a send of
        // its own: a piece that is not large is cheaper to copy.
        if piece.len() < SEPARATE_BODY_AT && !self.is_ktls() {
            let mut head = head;
            head.extend_from_slice(&piece);
            head.extend_from_slice(end);
            drop(piece);
            return giong_tls::TlsStream::write_all(self, head).await;
        }
        let bufs = around(&head, piece, end);
        (
            giong_tls::TlsStream::write_all_vectored(self, bufs).await.0,
            head,
        )
    }

    async fn write_all_with_file(
        &self,
        head: Vec<u8>,
        file: &giong::fs::File,
        offset: u64,
        len: u64,
    ) -> (io::Result<()>, Vec<u8>) {
        let (res, head) = giong_tls::TlsStream::write_all(self, head).await;
        if res.is_err() {
            return (res, head);
        }
        (
            giong_tls::TlsStream::send_file(self, file, offset, len).await,
            head,
        )
    }

    async fn close_write(&self) {
        let _ = self.shutdown().await;
    }

    fn peer_addr(&self) -> Option<SocketAddr> {
        self.tcp().peer_addr().ok()
    }
}

/// What answers requests: an `async fn(Request) -> Response`, a closure
/// returning a future, or a type of its own, such as a router.
///
/// Every function or closure `Fn(Request) -> impl Future<Output = Response>`
/// is a handler already; implement the trait for a type that needs to borrow
/// from itself while it answers.
///
/// ```
/// use giong_http::{Handler, Request, Response};
///
/// struct Greeter {
///     greeting: String,
/// }
///
/// impl Handler for Greeter {
///     async fn call(&self, req: Request) -> Response {
///         Response::text(format!("{}, {}", self.greeting, req.path()))
///     }
/// }
/// ```
pub trait Handler: 'static {
    /// Answers one request. The future may borrow from `self`; the server
    /// keeps the handler alive until every connection using it has closed.
    fn call(&self, req: Request) -> impl Future<Output = Response>;

    /// Whether to read the body of `req` as it arrives, and up to how many
    /// bytes.
    ///
    /// Called once the head of a request with a body has arrived, before
    /// any of the body is read ([`Request::body`] is empty then). `None`,
    /// the default, receives the whole body first, up to the server's
    /// [`max_body_size`](Server::max_body_size), and then calls the
    /// handler, as usual.
    ///
    /// `Some(limit)` calls the handler right away instead, with the body
    /// readable through [`Request::body_stream`] (see
    /// [`BodyStream`](crate::BodyStream)). A body announced as longer than
    /// `limit` gets `413 Content Too Large` without calling the handler; a
    /// chunked body that grows past it fails with `GIONG-E1111`. The
    /// server's `max_body_size` does not apply.
    ///
    /// A handler that answers before reading the body to its end makes the
    /// connection close after the response over HTTP/1.1; over HTTP/2 only
    /// its stream ends (the client is told to stop sending with
    /// `RST_STREAM`).
    fn stream_body(&self, req: &Request) -> Option<u64> {
        let _ = req;
        None
    }
}

/// A handler shared between servers: one `App` serving a plain port and a
/// TLS port, say, through `Rc::new(app)` and a clone for each. Both calls go
/// to the shared handler, [`stream_body`](Handler::stream_body) included.
impl<H: Handler> Handler for Rc<H> {
    fn call(&self, req: Request) -> impl Future<Output = Response> {
        (**self).call(req)
    }

    fn stream_body(&self, req: &Request) -> Option<u64> {
        (**self).stream_body(req)
    }
}

impl<F, Fut> Handler for F
where
    F: Fn(Request) -> Fut + 'static,
    Fut: Future<Output = Response>,
{
    fn call(&self, req: Request) -> impl Future<Output = Response> {
        self(req)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Config {
    pub(crate) idle_timeout: Duration,
    pub(crate) request_timeout: Duration,
    pub(crate) write_timeout: Duration,
    pub(crate) max_head_size: usize,
    pub(crate) max_body_size: usize,
    pub(crate) shutdown_linger: Duration,
    pub(crate) max_connections: usize,
    pub(crate) http2: bool,
    pub(crate) http2_prior_knowledge: bool,
    pub(crate) max_concurrent_streams: u32,
    /// `Server::max_stream_resets`; 0 for what `max_concurrent_streams`
    /// gives.
    pub(crate) max_stream_resets: u32,
    /// The QPACK dynamic table HTTP/3 clients may fill, in bytes; 0 for
    /// none.
    pub(crate) qpack_table_size: u32,
    /// `Server::max_queue_delay` in microseconds; 0 for off (see
    /// `crate::overload`).
    pub(crate) max_queue_delay_us: u32,
    /// What an HTTP/2 connection may hold of request bodies and of
    /// responses not sent yet, instead of the larger of `max_body_size`
    /// and 1 MiB: for the fuzz harness, which needs a small one. `0` for
    /// none: an `Option` would take 8 bytes more in every connection.
    pub(crate) http2_budget: u64,
    pub(crate) max_buffered_request_bytes: BufferedLimit,
    pub(crate) min_body_rate: crate::body::MinRate,
    /// `Server::park_idle_after` for the connections of `Server::serve`
    /// that may park (see `Parking`) and those of `Server::serve_tls`, which
    /// give back their TLS record keys then (`Transport::idle`);
    /// `Duration::ZERO` for the others.
    pub(crate) park_after: Duration,
    /// `Server::ignore_memory_limit`: the runtime's memory limit neither
    /// refuses nor pauses this server's work.
    pub(crate) memory_exempt: bool,
    /// `Server::spread_connections` (see `crate::spread`).
    pub(crate) spread: bool,
}

/// A server's configuration as its connections on this worker have it, and
/// with it the server's place among those whose `max_queue_delay` counts
/// there.
#[derive(Debug)]
pub(crate) struct SharedConfig {
    cfg: Config,
    _target: Option<crate::overload::Target>,
}

impl std::ops::Deref for SharedConfig {
    type Target = Config;
    fn deref(&self) -> &Config {
        &self.cfg
    }
}

thread_local! {
    /// The configuration the connections of this thread share (see
    /// [`shared_config`]), while there are any: kept for good, a server that
    /// has ended would go on counting.
    static SHARED_CONFIG: std::cell::RefCell<std::rc::Weak<SharedConfig>> =
        const { std::cell::RefCell::new(std::rc::Weak::new()) };
}

/// One copy of `cfg` for every connection of this thread that has the same
/// configuration: a connection holds a pointer instead of the 120 bytes of
/// a copy of its own. A server is usually one per thread; one with other
/// settings replaces the copy known here, and its connections share the new
/// one.
pub(crate) fn shared_config(cfg: &Config) -> Rc<SharedConfig> {
    SHARED_CONFIG.with(|shared| {
        let mut shared = shared.borrow_mut();
        if let Some(kept) = shared.upgrade().filter(|kept| kept.cfg == *cfg) {
            return kept;
        }
        let new = Rc::new(SharedConfig {
            cfg: *cfg,
            _target: crate::overload::Target::new(cfg.max_queue_delay_us),
        });
        *shared = Rc::downgrade(&new);
        new
    })
}

impl Config {
    /// The worker's budget for requests received in full (see
    /// `Server::max_buffered_request_bytes`). Worked out on the worker, the
    /// first time it is needed.
    pub(crate) fn buffered_limit(&self) -> u64 {
        match self.max_buffered_request_bytes {
            BufferedLimit::AUTO => {
                let single = (self.max_body_size as u64).saturating_add(self.max_head_size as u64);
                crate::budget::auto_limit(single)
            }
            BufferedLimit(limit) => limit,
        }
    }
}

/// `Server::max_buffered_request_bytes`: a number of bytes, or
/// [`AUTO`](Self::AUTO) for the default, which depends on the worker count
/// and the cgroup the process runs in and so is worked out on the worker.
/// Not an `Option`, which would take 8 bytes more in every connection.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct BufferedLimit(pub(crate) u64);

impl BufferedLimit {
    pub(crate) const AUTO: Self = Self(u64::MAX);

    fn bytes(bytes: usize) -> Self {
        // `u64::MAX` bytes is no limit anyway.
        Self((bytes as u64).min(u64::MAX - 1))
    }
}

impl fmt::Debug for BufferedLimit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::AUTO => {
                f.write_str("auto (64 MiB, or the cgroup memory limit / 4 / workers if less)")
            }
            Self(bytes) => write!(f, "{bytes}"),
        }
    }
}

/// An HTTP/1.1 and HTTP/2 server. Configure it, then call
/// [`serve`](Server::serve) from each worker of a giong runtime.
///
/// ```no_run
/// use std::time::Duration;
/// use giong::net::TcpListener;
/// use giong_http::{Request, Response, Server};
///
/// async fn hello(req: Request) -> Response {
///     match (req.method(), req.path()) {
///         ("GET", "/") => Response::text("hello"),
///         _ => Response::new(404),
///     }
/// }
///
/// fn main() -> std::io::Result<()> {
///     giong::Builder::new()
///         .shutdown_on_signals(true)
///         .shutdown_grace(Duration::from_secs(10))
///         .build()?
///         .run(|_worker| async {
///             let listener = TcpListener::bind("0.0.0.0:8080").expect("bind");
///             Server::new().serve(listener, hello).await;
///         })
/// }
/// ```
#[derive(Clone, Debug)]
pub struct Server {
    pub(crate) cfg: Config,
    /// `min_free_memory`, or `u64::MAX` for the default. Kept out of
    /// `Config`, which every connection carries: only the accept loop needs
    /// it.
    min_free_memory: u64,
    /// `0` for none. Only the accept loop needs it.
    max_connections_per_ip: u32,
    /// `Duration::ZERO` for none. Only the accept loop needs it: a
    /// connection keeps the deadline it gives in its `deadline`.
    first_request_timeout: Duration,
    /// See [`park_idle_after`](Self::park_idle_after). Only the accept loop
    /// needs it: its connections find it in their slot's `Parking`.
    park_idle_after: Duration,
    /// See [`rescue_after`](Self::rescue_after); `Duration::ZERO` for off.
    /// Only the accept loop needs it.
    #[cfg(feature = "rescue")]
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    rescue_after: Duration,
    /// See [`handoff_path`](Self::handoff_path).
    #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
    handoff: Option<std::path::PathBuf>,
    /// See [`handoff_allow_exe`](Self::handoff_allow_exe).
    #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
    handoff_exe: Option<std::path::PathBuf>,
}

impl Default for Server {
    fn default() -> Self {
        Self::new()
    }
}

impl Server {
    /// A server with the default limits and timeouts.
    pub fn new() -> Self {
        Self {
            cfg: Config {
                idle_timeout: Duration::from_secs(60),
                request_timeout: Duration::from_secs(30),
                write_timeout: Duration::from_secs(30),
                max_head_size: 64 * 1024,
                max_body_size: 1024 * 1024,
                shutdown_linger: Duration::from_millis(100),
                max_connections: 10_000,
                http2: true,
                http2_prior_knowledge: true,
                max_concurrent_streams: 100,
                max_stream_resets: 0,
                qpack_table_size: 0,
                max_queue_delay_us: 0,
                park_after: Duration::ZERO,
                memory_exempt: false,
                spread: false,
                http2_budget: 0,
                max_buffered_request_bytes: BufferedLimit::AUTO,
                min_body_rate: crate::body::MinRate {
                    per_sec: 0,
                    grace_ms: 0,
                },
            },
            min_free_memory: u64::MAX,
            max_connections_per_ip: 0,
            first_request_timeout: Duration::ZERO,
            park_idle_after: Duration::from_secs(1),
            #[cfg(feature = "rescue")]
            rescue_after: Duration::ZERO,
            #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
            handoff: None,
            #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
            handoff_exe: None,
        }
    }

    /// Hands live connections to the next process of the service on
    /// deploy, so that its keep-alive clients neither connect again nor
    /// repeat a TLS handshake (feature `unstable-handoff`, Linux; off
    /// unless called).
    ///
    /// At start the server binds `path`, a Unix socket (bound beside it and
    /// renamed over it, so the path always leads to a live process), and
    /// takes up the connections an older process of the service hands it
    /// there, spread evenly over its workers that serve then. At shutdown it
    /// hands its own idle HTTP/1.1 connections, plain or TLS 1.3, to the
    /// process that bound `path` since: the socket and, for TLS, the
    /// connection's record state (about 100 bytes). Requests being answered
    /// finish first, their connections left open, and follow: the serving
    /// future ends once every connection that can move has moved or closed,
    /// or [`write_timeout`](Self::write_timeout) after the
    /// [`shutdown_linger`](Self::shutdown_linger), whichever comes first.
    /// The receiver must run as the same user, from the same executable file
    /// or the one [`handoff_allow_exe`](Self::handoff_allow_exe)
    /// names (`GIONG-E0055` otherwise). With no newer process at `path`, the
    /// server shuts down as without it.
    ///
    /// Needs:
    ///
    /// - the listening socket shared with the next process, as for any
    ///   restart that drops nothing: systemd socket activation
    ///   (`giong::net::activated_sockets`), or a supervisor that passes it;
    /// - connection parking ([`park_idle_after`](Self::park_idle_after), on
    ///   by default): only parked connections move;
    /// - the old process stopped (`SIGTERM`) once the new one has started;
    /// - `path` in a directory only the service's user can write, such as
    ///   systemd's `$RUNTIME_DIRECTORY`;
    /// - a `path` for each server of the process, where it has several (a
    ///   public one and an internal one, HTTP beside HTTPS): those that share
    ///   one share the connections that come in by it, so each would answer
    ///   clients of the other.
    ///
    /// HTTP/2, kernel TLS and TLS 1.2 connections close as at any shutdown.
    /// A connection handed over cannot change its TLS keys later: a
    /// `KeyUpdate` from the client closes it, and the client connects
    /// again. Failures are printed on stderr with their codes
    /// (`GIONG-E0055` to `GIONG-E0058`) and counted in
    /// [`handoff_stats`](crate::handoff_stats); connections not handed over
    /// close, and are never served by both processes.
    ///
    /// ```no_run
    /// # async fn run(listener: giong::net::TcpListener) {
    /// use giong_http::{Request, Response, Server};
    ///
    /// async fn hello(_: Request) -> Response {
    ///     Response::new(200).body("hello")
    /// }
    ///
    /// // `listener` came from systemd (`giong::net::activated_sockets`).
    /// Server::new()
    ///     .handoff_path("/run/app/handoff.sock")
    ///     .serve(listener, hello)
    ///     .await;
    /// # }
    /// ```
    #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
    pub fn handoff_path(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        self.handoff = Some(path.into());
        self
    }

    /// The executable file a process at the
    /// [`handoff_path`](Self::handoff_path) may run to take this process's
    /// connections, when a deploy installs the new build at another path
    /// than the running one's (a versioned directory, a new store path).
    /// Without it, only a process of this process's own executable file
    /// may (compared by device and inode). The file is looked at when the
    /// hand-over starts, so a symlink the deploy switches to the new build
    /// before stopping the old process names the new one.
    ///
    /// ```no_run
    /// let server = giong_http::Server::new()
    ///     .handoff_path("/run/app/handoff.sock")
    ///     .handoff_allow_exe("/srv/app/current/app");
    /// ```
    #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
    pub fn handoff_allow_exe(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        self.handoff_exe = Some(path.into());
        self
    }

    /// How long a keep-alive connection may sit between requests before it is
    /// closed (default: 60 s).
    pub fn idle_timeout(mut self, timeout: Duration) -> Self {
        self.cfg.idle_timeout = crate::bounded(timeout);
        self
    }

    /// How long a keep-alive connection of [`serve`](Self::serve) or
    /// [`serve_tls`](Self::serve_tls) waits for its next request before it
    /// is parked (default: 1 s).
    ///
    /// A parked connection gives up its task: only its socket (with its TLS
    /// session), still watched for the next request, and its place under
    /// [`max_connections`](Self::max_connections) are kept: about 190 bytes
    /// of resident memory per idle plain connection instead of 1.2 KiB, and
    /// 1.2 KiB per idle HTTPS one instead of 3.0 KiB (a TLS
    /// connection also gives back its record keys, built again for its next
    /// request). An HTTP/2 connection parks once none of its streams is
    /// open, and keeps its header compression tables and flow-control
    /// windows too: 350 bytes instead of 2.4 KiB, and 1.8 KiB instead of
    /// 3.7 KiB over TLS. When the client sends its next request (or closes),
    /// a new task serves the connection as the old one would have. An
    /// HTTP/2 connection whose client came back within 8 times
    /// `park_idle_after` of its last park waits 10 times as long before the
    /// next: one with a request every few seconds is not parked and woken
    /// for each. The idle
    /// timeout is unchanged. A connection that receives a request at least
    /// once per `park_idle_after` never parks, so busy connections pay
    /// nothing for it; a parked one pays for a task spawn when it wakes up.
    /// Zero, or a value of at least [`idle_timeout`](Self::idle_timeout),
    /// turns parking off, as does an idle timeout of 24 days or more. Unix
    /// socket connections are not parked, nor are HTTP/2 connections with
    /// `rescue_after`.
    ///
    /// `serve_h3` parks its connections too, on giong-quic's own engine
    /// (the default), but not those with a QPACK table (`qpack_table_size`).
    pub fn park_idle_after(mut self, after: Duration) -> Self {
        self.park_idle_after = crate::bounded(after);
        self
    }

    /// Lets a worker with nothing to do answer the HTTP/1.1 requests that
    /// wait on the connections of a worker held up in one task for `after`
    /// or longer (default: off). Needs the `rescue` feature, which is off by
    /// default: without it, none of this is compiled.
    ///
    /// A connection stays on the worker that accepted it. A handler that
    /// computes or blocks for long (it should not: see
    /// `giong::spawn_compute` and `giong::spawn_blocking`) therefore holds
    /// up every other connection of its worker, while other workers may
    /// have nothing to do. With `rescue_after`, each worker of
    /// [`serve`](Self::serve) looks at the others every `after` while
    /// requests arrive. One found in the same poll of a task twice in a row
    /// is held up: a worker that ran out of work of its own since its last
    /// look then reads the requests waiting on that worker's connections,
    /// answers them with its own copy of the handler, and gives each
    /// connection back, until the worker moves on. So a waiting request is
    /// taken up after between one and two times `after`. Responses keep the
    /// order of their requests, and a connection is only ever taken between
    /// two requests. Nothing of a connection moves to another thread: the
    /// handler that answers is the one the other worker passed to its own
    /// `serve`, so the workers must serve the same address with the same
    /// handler, as they do in `Runtime::run`.
    ///
    /// What another worker answers is a request whose head and body have
    /// arrived in full on a connection between requests. It leaves to the
    /// connection's own worker: a request still arriving, a body the handler
    /// reads as a stream ([`Handler::stream_body`]), `Expect: 100-continue`,
    /// an upgrade (WebSocket), HTTP/2, and every request it would refuse.
    /// The request the held-up worker is in, and those behind it on the
    /// same connection, wait for that worker.
    ///
    /// It costs something while it is on. A connection's requests are
    /// received with a system call each instead of through io_uring's
    /// multishot receive (measured in `bench/results/rescue`), every
    /// connection takes one more system call when it is accepted, an idle
    /// connection that has parked ([`park_idle_after`](Self::park_idle_after))
    /// keeps more memory than one of a server without it (other workers
    /// still answer on it, and it gets its task back after each such
    /// answer), the connections are not handed to a new process, and each
    /// worker wakes up every `after` while requests arrive anywhere (never
    /// while none do).
    /// Not set, it costs nothing as the server runs; the feature alone adds
    /// the code of the mechanism to the program.
    ///
    /// `after` below 100 µs is raised to it; the looks are timed by a
    /// kernel timer per worker, so it may be finer than the runtime's
    /// timers are. Linux only (io_uring and epoll): elsewhere, and for
    /// [`serve_unix`](Self::serve_unix), [`serve_tls`](Self::serve_tls) and
    /// HTTP/3, it has no effect. Nor has it with the io_uring driver on
    /// Linux 6.0 and on 6.1 before 6.1.7, whose io_uring can lose a wait on
    /// a socket two threads read from (fixed in 6.1.7 and 6.2); the epoll
    /// driver rescues on those kernels too. Zero turns it off.
    ///
    /// ```no_run
    /// # use std::time::Duration;
    /// let server = giong_http::Server::new().rescue_after(Duration::from_millis(1));
    /// ```
    #[cfg(feature = "rescue")]
    pub fn rescue_after(mut self, after: Duration) -> Self {
        self.rescue_after = crate::bounded(after);
        self
    }

    /// How long a client may take to send one complete request, counted from
    /// the moment the server first has to wait for more of it (default: 30 s).
    /// Slower clients get `408 Request Timeout`.
    pub fn request_timeout(mut self, timeout: Duration) -> Self {
        self.cfg.request_timeout = crate::bounded(timeout);
        self
    }

    /// How long a client may go without taking any of what the server sends
    /// before the connection is dropped (default: 30 s). It counts from the
    /// last progress, so a large response to a slow client may take longer
    /// in all, as long as the client keeps reading.
    ///
    /// It sets no minimum rate: a client that takes a few bytes within each
    /// timeout keeps its connection. What bounds such clients is how many
    /// connections they may open
    /// ([`max_connections_per_ip`](Self::max_connections_per_ip)) and, over
    /// HTTP/2, how many response bytes a connection may hold.
    pub fn write_timeout(mut self, timeout: Duration) -> Self {
        self.cfg.write_timeout = crate::bounded(timeout);
        self
    }

    /// Largest accepted request head, in bytes (default: 64 KiB). Larger heads
    /// get `431 Request Header Fields Too Large`.
    pub fn max_head_size(mut self, bytes: usize) -> Self {
        self.cfg.max_head_size = bytes.max(64);
        self
    }

    /// Largest accepted request body, in bytes (default: 1 MiB). Larger bodies
    /// get `413 Content Too Large`. A body read as a stream has the limit its
    /// handler gives instead (see [`Handler::stream_body`]).
    pub fn max_body_size(mut self, bytes: usize) -> Self {
        self.cfg.max_body_size = bytes;
        self
    }

    /// Most bytes of requests one worker holds while receiving them
    /// (default: 64 MiB, or less in a container: see below).
    ///
    /// [`max_head_size`](Self::max_head_size) and
    /// [`max_body_size`](Self::max_body_size) bound one request, and
    /// [`max_connections`](Self::max_connections) the number of
    /// connections, but not the sum: 10,000 clients each sending a 1 MiB
    /// body slowly would make one worker hold about 11 GiB. This bounds the
    /// sum. It counts what the server receives in full before calling the
    /// handler, over HTTP/1.1 and HTTP/2, on every connection of the worker
    /// (every `Server` serving on it shares the count, each against its own
    /// limit), from the moment the bytes arrive until the request is
    /// dropped. Over HTTP/1.1 the first 4 KiB of each request are not
    /// counted, so that ordinary requests keep being served while uploads
    /// fill the budget. Over HTTP/2 and HTTP/3 the same holds for a
    /// request's head: its first 4 KiB, as decoded, are not counted and
    /// the rest is (HPACK and QPACK let a client name a field of 4 KiB
    /// with one byte, so the head it is sent says little about the head
    /// the server holds). A body read as a stream (see
    /// [`Handler::stream_body`]) is not counted: it holds one piece at a
    /// time.
    ///
    /// A request that would take the count past the limit is refused
    /// without calling the handler, with `503 Service Unavailable`,
    /// `Retry-After: 1` and `Connection: close` over HTTP/1.1 (before its
    /// body is read, if its `Content-Length` does not fit; otherwise as
    /// soon as the next bytes would not), and with `REFUSED_STREAM` over
    /// HTTP/2 (`H3_REQUEST_REJECTED` over HTTP/3), which clients retry. The
    /// body of the `503` names
    /// `GIONG-E1120`, and each worker says on stderr, at most once a
    /// minute, how many requests it refused. A request larger than the
    /// limit itself gets `413 Content Too Large`.
    ///
    /// The default is 64 MiB per worker, or, when the process has a cgroup
    /// memory limit (a container's memory limit, systemd's `MemoryMax`), a
    /// quarter of that limit divided among the workers if that is less; but
    /// never less than one request of `max_head_size` plus `max_body_size`.
    /// With one worker in 128 MiB that is 32 MiB. It follows a cgroup limit
    /// that changes under the running server. `Debug` shows `auto` for
    /// it, since the worker count is only known on the worker.
    ///
    /// What a worker holds is then about this limit plus what its
    /// connections cost on their own (about 1.2 KiB each while idle over
    /// HTTP/1.1, 2.5 KiB over HTTP/2, 5.0 KiB over HTTPS and 6.2 KiB over
    /// HTTP/2 with TLS, and up to the 4 KiB above while a request arrives,
    /// for each stream a connection has open over HTTP/2 and HTTP/3); see
    /// `docs/DEPLOYMENT.md` for sizing a container.
    pub fn max_buffered_request_bytes(mut self, bytes: usize) -> Self {
        self.cfg.max_buffered_request_bytes = BufferedLimit::bytes(bytes);
        self
    }

    /// The slowest average rate, in bytes per second, at which a request
    /// body read as a stream (see [`Handler::stream_body`]) may arrive once
    /// `grace` has passed (default: off).
    ///
    /// [`request_timeout`](Self::request_timeout) bounds the wait for each
    /// piece of a streamed body, not the whole body, so a client that sends
    /// one byte every 29 seconds holds a handler, its buffers and a
    /// connection (over HTTP/2 and HTTP/3, a stream) for as long as it
    /// likes: the slow-POST form of slowloris. With a minimum rate, the
    /// body may take the grace period plus the time its bytes earn at the
    /// rate, counting only the time the server waits for the client (not
    /// the time the handler takes with a piece, during which flow control
    /// holds the client back). A body that falls behind is cut: the
    /// handler's [`BodyStream::chunk`](crate::BodyStream::chunk) fails with
    /// `GIONG-E1112`, and the connection closes after the response (over
    /// HTTP/2 and HTTP/3, the stream is reset). The average is over the
    /// whole body, so a client that sent quickly at first may pause later.
    ///
    /// For uploads, 240 bytes per second after 10 seconds (what ASP.NET
    /// Core's Kestrel uses by default) cuts a trickle and no real client.
    /// Leave it off for long-lived streams that send little (a gRPC
    /// client stream of rare messages, a log tail), which
    /// `request_timeout` already bounds between two pieces. `0` turns it
    /// off; the grace is kept to whole milliseconds, at most about 49 days.
    pub fn min_body_rate(mut self, bytes_per_sec: u32, grace: Duration) -> Self {
        self.cfg.min_body_rate = crate::body::MinRate {
            per_sec: bytes_per_sec,
            grace_ms: u32::try_from(grace.as_millis()).unwrap_or(u32::MAX),
        };
        self
    }

    /// After a shutdown is requested, how long the server keeps picking up
    /// connections and requests that were already on their way (default:
    /// 100 ms). Requests in progress are not affected by this: they get the
    /// runtime's [`shutdown_grace`](giong::Builder::shutdown_grace).
    ///
    /// Over HTTP/3 the shutdown of a connection goes in two steps (RFC 9114,
    /// section 5.2): a first GOAWAY stops new requests and refuses none, the
    /// requests the client sent before it heard of it are taken for this
    /// long (at least a round trip, which adds at most 1 s on a slow path),
    /// and then the GOAWAY that names the first request refused. `0` sends
    /// that GOAWAY at once, as before 1.6. The connection is closed once the
    /// requests in progress are answered, and no sooner than ten round trips
    /// and 50 ms after that GOAWAY (1 s at most), unless the client closes it
    /// first: closed at once, it would not deliver it. The runtime's
    /// `shutdown_grace` has to leave room for that. Where it ends first, the
    /// client is not told that the connection is closed, and keeps it until
    /// its idle timeout.
    pub fn shutdown_linger(mut self, linger: Duration) -> Self {
        self.cfg.shutdown_linger = crate::bounded(linger);
        self
    }

    /// Most connections one [`serve`](Self::serve) call keeps open at once
    /// (default: 10,000). Normally every worker makes its own call, so the
    /// limit applies per worker.
    ///
    /// An idle connection costs a few KiB (about 1.2 KiB over HTTP/1.1, 2.5
    /// KiB over HTTP/2, 5.0 KiB over HTTPS, 6.2 KiB over HTTP/2 with TLS,
    /// plus the kernel's socket buffers), so the default holds a worker's idle connections to tens
    /// of MiB. The requests the connections are receiving have a bound of
    /// their own, shared by all of them:
    /// [`max_buffered_request_bytes`](Self::max_buffered_request_bytes).
    /// Raise this limit for many long-lived connections per worker (event
    /// streams), lower it to bound memory more tightly, as in a small
    /// container.
    ///
    /// At the limit, when a new client arrives, the connection that has
    /// been idle longest (HTTP/1.1 between requests, HTTP/2 with no request
    /// open; not an HTTP/1.1 connection still waiting for its first request,
    /// nor one whose next request has arrived) is closed to make room for it, as nginx does with keep-alive
    /// connections: idle connections, from one client or from many
    /// browsers, cannot keep new clients out. The idle connection ends as
    /// if its client had closed it (HTTP/2 sends `GOAWAY`), and clients
    /// open a new one when they need it. A request the client sent just as
    /// its connection was closed is lost, as with any keep-alive close, and
    /// clients retry it on a new connection only if it is idempotent (`GET`,
    /// `PUT`, `DELETE`...). A connection receiving or answering a request is
    /// never closed for this. If none is idle, the
    /// server stops accepting until a connection closes, and new clients
    /// wait in the kernel's listen queue instead of being refused, so the
    /// server does not run out of file descriptors because of the number
    /// of clients (one client past the limit is accepted and waits). Idle
    /// connections are closed this way on Linux and macOS; on Windows the
    /// server waits. Connections handed to
    /// [`serve_connection`](Self::serve_connection) are not counted, and
    /// HTTP/3 connections are not closed this way.
    ///
    /// Below the limit, new connections are refused while the process is
    /// low on memory: see [`min_free_memory`](Self::min_free_memory).
    pub fn max_connections(mut self, max: usize) -> Self {
        self.cfg.max_connections = max.max(1);
        self
    }

    /// Most connections one client address may have open at once on one
    /// [`serve`](Self::serve) call (default: no limit). Normally every
    /// worker makes its own call, so the limit applies per worker, as
    /// [`max_connections`](Self::max_connections) does.
    ///
    /// [`max_connections`](Self::max_connections) keeps the connections of
    /// a worker within what it can hold, but one client may take all of
    /// them: connections that never send a request are not idle (their
    /// client would not retry a request lost on them), so they are not
    /// closed to make room, and each holds its place until
    /// [`idle_timeout`](Self::idle_timeout), or
    /// [`first_request_timeout`](Self::first_request_timeout) if sooner.
    /// With this limit, a client that has `max` connections open has its
    /// next one refused at once, before an idle connection is asked to
    /// make room for it: plain HTTP/1.1 clients get `429 Too Many Requests`
    /// with `Retry-After: 1`, `Connection: close` and `GIONG-E1124` in the
    /// body, TLS clients a closed connection (before the handshake, which
    /// is what costs). The other clients keep being served. Each worker
    /// says on stderr, at most once a minute, how many connections it
    /// refused and the last address refused.
    ///
    /// An IPv4 address counts as one client, and so does an IPv6 /64
    /// network, the block one subscriber is usually given (an IPv4 address
    /// mapped into IPv6 counts as that IPv4 address). Connections on a Unix
    /// socket ([`serve_unix`](Self::serve_unix)) and HTTP/3 connections are
    /// not counted, nor those handed to
    /// [`serve_connection`](Self::serve_connection).
    ///
    /// Behind a load balancer or a reverse proxy, every connection comes
    /// from the proxy's few addresses: leave this off there (the proxy is
    /// where to limit clients), or set it above what the proxy opens. Many
    /// people may also share one IPv4 address (carrier-grade NAT, an
    /// office), so a public server should allow some hundreds: a browser
    /// opens up to 6 HTTP/1.1 connections to a host, and one over HTTP/2.
    /// `0` turns the limit off. With it on, the accept loop looks up each
    /// new connection's address (one `getpeername` call) and keeps a count
    /// per address that has connections open.
    pub fn max_connections_per_ip(mut self, max: usize) -> Self {
        self.max_connections_per_ip = u32::try_from(max).unwrap_or(u32::MAX);
        self
    }

    /// How long a new connection may take, from the moment it is accepted,
    /// to send the head of its first request (default: off, so the first
    /// request waits like any other: [`idle_timeout`](Self::idle_timeout)
    /// for its first byte, then [`request_timeout`](Self::request_timeout)).
    ///
    /// A connection that has sent no request holds a place under
    /// [`max_connections`](Self::max_connections) that is never given to a
    /// new client (see there), for 60 seconds by default and up to
    /// [`request_timeout`](Self::request_timeout) more if it trickles a
    /// head: the cheapest way for a crowd of clients to keep a server's
    /// places taken. With a deadline of a few seconds each such connection
    /// holds its place that long instead. Over TLS
    /// ([`serve_tls`](Self::serve_tls)) the deadline counts from before the
    /// handshake, which has its own limit (giong-tls's
    /// `TlsAcceptor::handshake_timeout`, 10 seconds by default). A
    /// connection that has sent nothing by then is closed; one in the
    /// middle of a head gets `408 Request Timeout`. The body is not
    /// counted: once the head is in, it has
    /// [`request_timeout`](Self::request_timeout) as usual. HTTP/2 with
    /// prior knowledge must have sent its preface by then; HTTP/2 chosen
    /// through ALPN, and later requests on a connection, are not affected.
    ///
    /// Clients send their first request as soon as they connect; a
    /// browser that opened a connection ahead of need (a preconnect) may
    /// hold it unused for a while, and opens another if it was closed. Go's
    /// `ReadHeaderTimeout` and ASP.NET Core's `RequestHeadersTimeout` (30
    /// seconds by default) are the same limit. `Duration::ZERO` turns it
    /// off. It applies to [`serve`](Self::serve),
    /// [`serve_unix`](Self::serve_unix), [`serve_tls`](Self::serve_tls) and
    /// [`serve_connection`](Self::serve_connection).
    pub fn first_request_timeout(mut self, timeout: Duration) -> Self {
        self.first_request_timeout = crate::bounded(timeout);
        self
    }

    /// Memory to keep free: while less than this is left to the process,
    /// new connections are refused (default: a tenth of the memory limit,
    /// between 16 and 256 MiB; see below). `0` turns the check off.
    ///
    /// The other limits bound what each connection and each request may
    /// hold, but not what the process holds in all: a worker's
    /// [`max_connections`](Self::max_connections) idle HTTPS connections
    /// take about 170 MiB with the kernel's socket memory, and more workers
    /// or a higher limit take more. Past the memory the process may use,
    /// the kernel's out-of-memory killer ends it, with every connection it
    /// holds. Instead, the accept loop checks what is left before it takes
    /// on a connection, and while less than this is left, it accepts and
    /// closes new connections at once: plain HTTP/1.1 clients get `503
    /// Service Unavailable` with `Retry-After: 1` and `GIONG-E1121` in the
    /// body, TLS clients a closed connection. The connections the server
    /// has keep being served, and new ones are taken on again as soon as
    /// memory is freed. Each worker says on stderr, at most once a minute,
    /// how many connections it refused.
    ///
    /// What is left is the smaller of what the process's cgroup allows (a
    /// container's memory limit or systemd's `MemoryMax`: `memory.max`, or
    /// `memory.high` if lower, less what the cgroup uses apart from the
    /// page cache the kernel can reclaim) and what the machine has
    /// (`MemAvailable` in `/proc/meminfo`; on macOS, which has no cgroups,
    /// the free and inactive pages the kernel reports). A worker reads it at
    /// most every 50 ms while far from the limit and on every accept close
    /// to it. A cgroup limit that changes under the running server (a
    /// Kubernetes pod resized in place, `docker update --memory`) counts
    /// within a tenth of a second, and the default below follows it.
    ///
    /// The default is a tenth of the cgroup's memory limit, or of the
    /// machine's memory without one, but at least 16 MiB, at most 256 MiB,
    /// and never more than a quarter of the memory: 51 MiB in a container
    /// of 512 MiB. Raise it if the program allocates large amounts outside
    /// of its connections (caches, a database client's buffers), so that
    /// those allocations still find room when connections have filled the
    /// rest.
    pub fn min_free_memory(mut self, bytes: usize) -> Self {
        self.min_free_memory = (bytes as u64).min(u64::MAX - 1);
        self
    }

    /// Whether to speak HTTP/2 (default: yes).
    ///
    /// Over TLS ([`serve_tls`](Self::serve_tls)) the server offers `h2` and
    /// `http/1.1` through ALPN, and each client picks; browsers pick `h2`.
    /// Without TLS, a connection that starts with the HTTP/2 preface is
    /// served over HTTP/2 ("prior knowledge", as gRPC clients and proxies
    /// such as Envoy speak to backends), and any other over HTTP/1.1; see
    /// [`http2_prior_knowledge`](Self::http2_prior_knowledge) to keep plain
    /// connections on HTTP/1.1. Handlers are the same either way:
    /// [`Request::version`] tells them apart.
    ///
    /// `false` serves HTTP/1.1 only, and offers only `http/1.1` through
    /// ALPN.
    ///
    /// [`Request::version`]: crate::Request::version
    pub fn http2(mut self, enabled: bool) -> Self {
        self.cfg.http2 = enabled;
        self
    }

    /// Whether a connection without TLS that starts with the HTTP/2
    /// preface is served over HTTP/2 (default: yes, when
    /// [`http2`](Self::http2) is on).
    ///
    /// `false` keeps HTTP/2 to TLS connections that choose it through ALPN:
    /// for a server whose plain port sits behind a proxy that speaks
    /// HTTP/1.1 only, so that nothing but HTTP/1.1 is spoken there. A
    /// connection that starts with the preface then gets `505 HTTP Version
    /// Not Supported`, as with `http2(false)`.
    pub fn http2_prior_knowledge(mut self, enabled: bool) -> Self {
        self.cfg.http2_prior_knowledge = enabled;
        self
    }

    /// Most requests one HTTP/2 connection may have in progress at once
    /// (default: 100, the least RFC 9113 recommends). Further streams are
    /// refused with `REFUSED_STREAM`, and the client retries them later.
    ///
    /// Memory does not grow with it as it would with as many connections.
    /// Request bodies: the bodies one connection holds share a budget of
    /// the larger of [`max_body_size`](Self::max_body_size) and 1 MiB. Each
    /// stream may send its share of the budget (half the budget divided by
    /// this limit, at least 4 KiB and at most 64 KiB) before the server
    /// grants more; the server grants more while the budget allows, after
    /// setting aside the shares of streams that may still open, and always to
    /// the oldest stream still receiving, so that past the budget bodies are
    /// received in turn instead of together. A connection therefore holds
    /// at most the budget and 256 KiB more, or this limit times 4 KiB if
    /// that is larger.
    ///
    /// Responses: handlers run while the response bytes a connection holds
    /// (answered, not sent yet) are within the same budget. A client that
    /// does not take what it asked for keeps the other handlers of its
    /// connection waiting, as an HTTP/1.1 client that does not read keeps
    /// its next request waiting, so a connection holds at most the budget
    /// and the answer that went past it. A `&'static` body does not count,
    /// and a file only for the 64 KiB piece of it being sent.
    ///
    /// Handlers that were already running wait too, at their next `.await`,
    /// and keep what they hold across it until the client takes its answers
    /// or `write_timeout` resets the stream it does not take. Letting them
    /// run on would let one connection hold every answer it asked for, so
    /// keep a pool connection taken for a transaction, or a lock, only as
    /// long as the work needs it, and build a large answer after letting go
    /// of it: statements run on the pool itself hold no connection while
    /// they wait.
    pub fn max_concurrent_streams(mut self, max: u32) -> Self {
        self.cfg.max_concurrent_streams = max.max(1);
        self
    }

    /// Most streams a second one HTTP/2 connection may have cancelled
    /// (`RST_STREAM`) before their answer was complete, or reset by the
    /// server for breaking the protocol (default:
    /// [`max_concurrent_streams`](Self::max_concurrent_streams), at least
    /// 50). Twice as many may come at once; the allowance refills at this
    /// rate. A connection that overdraws it is closed with
    /// `ENHANCE_YOUR_CALM` and `GIONG-E1116`: opening streams and
    /// cancelling them at once makes a server start work nobody waits for
    /// (the rapid reset attack, CVE-2023-44487).
    ///
    /// Raise it on a listener whose clients are proxies of yours that end
    /// streams by cancelling them: Envoy ends every stream to an external
    /// processor (`ext_proc`) that way, however the request went, so such a
    /// service needs the limit above the requests a second one connection
    /// of the proxy carries. Leave the default on a listener the internet
    /// reaches. Values below 1 count as 1.
    pub fn max_stream_resets(mut self, per_second: u32) -> Self {
        self.cfg.max_stream_resets = per_second.max(1);
        self
    }

    /// Refuse part of the new requests while ready work waits longer than
    /// `delay` for its worker (default: off). Refused requests are answered
    /// without running their handler, so that the requests admitted are
    /// served in time instead of every request being late.
    ///
    /// Under more load than a worker can serve, every request waits behind
    /// the others: latency climbs for everyone long before any fixed limit
    /// such as [`max_connections`](Self::max_connections) trips, and past
    /// the clients' timeouts the server spends its time on answers nobody
    /// waits for. With this on, each worker measures how long work waits
    /// for it, with a timer that asks to run every few milliseconds (a
    /// quarter of `delay`, at most 5 ms) while the worker is given requests:
    /// the wait is how late the timer ran, or, if longer, how long the
    /// worker has gone without running out of work (requests that wait in
    /// the kernel, unseen by a timer, wait no longer than that). When the
    /// wait has stayed above `delay` for 100 ms (a standing queue, not a
    /// burst), the worker admits a smaller share of new requests, the faster
    /// the longer the wait; time below `delay` admits more again, all of
    /// them within half a second after the wait is back below it. Requests
    /// already admitted always finish. The shape is CoDel's (a target on
    /// queueing delay, over an interval) with Breakwater's admission
    /// (additive increase, multiplicative decrease).
    ///
    /// A refused request gets `503 Service Unavailable` with `Retry-After:
    /// 1` and `GIONG-E1135` in the body over HTTP/1.1 (the connection stays
    /// open unless the request's body was still to be read),
    /// `REFUSED_STREAM` over HTTP/2 and `H3_REQUEST_REJECTED` over HTTP/3:
    /// each tells the client that nothing was done and the request may be
    /// sent again. While a worker refuses requests, it refuses the same
    /// share of new connections at once (plain: `503`, then close; TLS:
    /// closed before the handshake, the costly part). Each worker says on
    /// stderr, at most once a minute, how many it refused, and giong-mcp's
    /// `sources` shows each worker's wait, the share it admits and how many
    /// it refused (`giong-http overload control`).
    ///
    /// Off, it costs nothing; on, one comparison per request while the
    /// worker keeps up, a timer every few milliseconds while it serves
    /// requests (none on an idle worker), and a look at the driver before
    /// the worker sleeps (a system call on epoll and kqueue). `delay` is at least 5 ms (timers
    /// fire within a millisecond) and at most a minute; `Duration::ZERO`
    /// turns it off. Pick it below the clients' timeout and above the
    /// longest a worker normally takes over one turn of its ready tasks:
    /// 10 to 50 ms suits most APIs. The state is per worker; with several
    /// servers on one worker, the shortest `delay` of those that set one
    /// applies, for as long as that server accepts connections or has one
    /// open.
    ///
    /// ```no_run
    /// # async fn run(listener: giong::net::TcpListener) {
    /// use std::time::Duration;
    /// use giong_http::{Request, Response, Server};
    ///
    /// async fn hello(_: Request) -> Response {
    ///     Response::text("hello")
    /// }
    ///
    /// Server::new()
    ///     .max_queue_delay(Duration::from_millis(20))
    ///     .serve(listener, hello)
    ///     .await;
    /// # }
    /// ```
    pub fn max_queue_delay(mut self, delay: Duration) -> Self {
        self.cfg.max_queue_delay_us = crate::overload::target_us(delay);
        self
    }

    /// Lets a worker with more to do than the others close some of its
    /// connections, so that their clients open new ones, which other workers
    /// may accept (off by default).
    ///
    /// A connection stays on the worker that accepted it, and most HTTP
    /// clients reuse the connection they used last: Go's `net/http` and
    /// Node's `http.Agent` do unless told otherwise. After a slow spell (a
    /// database that was busy for a few seconds) one worker can then keep
    /// most of the load for as long as the clients keep their connections,
    /// with every request on it waiting, while the others have time to
    /// spare. With this on, such a worker closes the connection after at most
    /// one in ten of its answers and at most 100 a second, until it has no
    /// more than about twice what the least loaded worker has; more and more
    /// rarely if that does not help.
    ///
    /// A worker counts as full after two tenths of a second in which its
    /// handlers that wait were more than twice those of the worker with the
    /// fewest (among those with time to spare), and 4 more; or in which it
    /// hardly ever slept, and its tasks that are ready to run, those that
    /// have nothing to do with a connection included, were more than twice
    /// those of the worker with the fewest, and 4 more. Only workers that
    /// serve the same address in this process are compared, and a handler
    /// counts if the present call of `serve` accepted its connection.
    /// Nothing is closed while one of the workers is held up in a task or
    /// has [`max_connections`](Self::max_connections) open, idle ones
    /// included, or while memory is low. Requests that wait much longer than
    /// the others (long polls) do not drive the others away. giong-mcp's
    /// `sources` shows each worker's side of it and how many connections it
    /// closed (`giong-http connection spreading`).
    ///
    /// Over HTTP/1.1 the answer says `Connection: close`. Requests received
    /// together with the one answered are answered first; one that a client
    /// sends behind it while its handler runs may go unanswered, as on any
    /// connection that closes. Over HTTP/2 a `GOAWAY` asks the client to go
    /// on elsewhere, and the server answers whatever it still sends. Some
    /// clients fail requests then all the same. Python's `httpx` fails all
    /// those open on the connection. Others now and then fail one that they
    /// are about to send: Chrome (its `fetch`, also a `GET`), Node's `http2`,
    /// `undici` with a streamed body, and Go's `net/http` with a body it
    /// cannot send again (a `Request` without `GetBody`).
    ///
    /// Leave it off for clients that do not try such a request again, so for
    /// browsers that connect over HTTP/2 with no proxy in between, and where
    /// a new connection costs the client a lot. Each worker needs a listening
    /// socket of its own (`TcpListener::bind` in each): with one that the
    /// workers share, all new connections can go to the same worker. With
    /// [`max_connections_per_ip`](Self::max_connections_per_ip), leave some
    /// room in the limit: a client can open its next connection before the
    /// last one has ended. It does not go with
    /// [`Builder::spin_before_park`](giong::Builder::spin_before_park) of a
    /// millisecond or more: a worker that busy-polls instead of sleeping does
    /// not count as one with time to spare.
    ///
    /// It does nothing with one worker, for connections passed to
    /// [`serve_connection`](Self::serve_connection) and for HTTP/3. It never
    /// cuts a WebSocket or an answer that is being streamed short, and does
    /// not count them as handlers that wait.
    ///
    /// ```no_run
    /// # use giong_http::{Request, Response, Server};
    /// # async fn handler(_: Request) -> Response { Response::new(200) }
    /// # async fn run(listener: giong::net::TcpListener) {
    /// Server::new()
    ///     .spread_connections(true)
    ///     .serve(listener, handler)
    ///     .await;
    /// # }
    /// ```
    pub fn spread_connections(mut self, enabled: bool) -> Self {
        self.cfg.spread = enabled;
        self
    }

    /// This worker's place among those that serve `address`, with
    /// [`spread_connections`](Self::spread_connections) on.
    fn join_spread<A: fmt::Debug>(
        &self,
        address: impl FnOnce() -> io::Result<A>,
    ) -> Option<crate::spread::Joined> {
        if !self.cfg.spread {
            return None;
        }
        let address = format!("{:?}", address().ok()?);
        Some(crate::spread::join(address, self.min_free_memory))
    }

    /// Leaves this server out of the runtime's memory limit
    /// (`giong::Builder::memory_limit`): it neither refuses nor pauses its
    /// work near the limit. For servers that hold little and must keep
    /// answering then, such as giong-mcp's, which an agent asks why the
    /// service is short of memory. Not part of the API.
    #[doc(hidden)]
    pub fn ignore_memory_limit(mut self) -> Self {
        self.cfg.memory_exempt = true;
        self
    }

    /// Accepts connections on `listener` and answers their requests with
    /// `handler` until the runtime is asked to shut down.
    ///
    /// Each connection runs as its own task on the current worker. When a
    /// shutdown is requested, the listener stops accepting, idle connections
    /// are closed, and requests being handled are finished and answered with
    /// `Connection: close` (over HTTP/2: a GOAWAY, after which the streams
    /// in progress finish), within the grace period configured on the
    /// runtime.
    ///
    /// A handler that panics has its request answered with `500 Internal
    /// Server Error` (the panic hook reports the panic as usual, on the
    /// worker: with `RUST_BACKTRACE` set, the standard hook symbolizes a
    /// backtrace there, and every connection on the worker waits for it;
    /// `giong::observe::install_panic_hook` moves that off the worker). Over
    /// HTTP/1.1 its connection then closes; over HTTP/2 only its stream
    /// ends, and the other requests on the connection go on. A handler
    /// whose answer had begun when it panicked (a streamed body's producer
    /// runs elsewhere, so this is rare) has its stream reset instead.
    ///
    /// Cancel safe: if the future is dropped, the listener is closed;
    /// connections already accepted go on as their own tasks.
    pub async fn serve<H: Handler>(&self, listener: TcpListener, handler: H) {
        let handler = Rc::new(handler);
        #[cfg(all(feature = "rescue", target_os = "linux"))]
        if !self.rescue_after.is_zero() {
            if let Some(joined) = self.join_rescue(&listener, &handler) {
                return self.serve_rescuable(&listener, handler, joined).await;
            }
        }
        // The waker of a parked connection names it in 64 bits, and its
        // deadline is kept in wrapping milliseconds (see `Parking`).
        let parks = cfg!(target_pointer_width = "64")
            && !self.park_idle_after.is_zero()
            && self.park_idle_after < self.cfg.idle_timeout
            && self.cfg.idle_timeout < crate::park::LONGEST_IDLE;
        let cfg = if parks {
            shared_config(&Config {
                park_after: self.park_idle_after,
                ..self.cfg
            })
        } else {
            shared_config(&self.cfg)
        };
        let first = self.first_request_timeout;
        let accept = || listener.accept();
        let revive: Option<Revive<TcpStream>> = parks.then(|| {
            let (cfg, handler) = (cfg.clone(), handler.clone());
            Box::new(move |stream: TcpStream, slot: Slot, peer, was: Was| {
                revive_conn(stream, slot, peer, was, &cfg, &handler)
            }) as Revive<TcpStream>
        });
        self.accept_loop(
            accept,
            fd_of,
            tcp_peer_ip,
            |stream: TcpStream, slot| {
                let _ = stream.set_nodelay(true);
                drop(giong::spawn(
                    Conn::new(stream, cfg.clone(), Some(slot))
                        .first_request_by(first_deadline(first))
                        .serve(handler.clone()),
                ));
            },
            refuse,
            revive,
            self.join_spread(|| listener.local_addr()),
        )
        .await;
    }

    /// This worker's place among the workers that serve `listener`'s address
    /// with [`rescue_after`](Self::rescue_after); `None` where there is none
    /// to be had, and the accept loop goes on without.
    #[cfg(all(feature = "rescue", target_os = "linux"))]
    fn join_rescue<H: Handler>(
        &self,
        listener: &TcpListener,
        handler: &Rc<H>,
    ) -> Option<crate::rescue::Joined> {
        let addr = listener.local_addr().ok()?;
        let (cfg, handler) = (shared_config(&self.cfg), handler.clone());
        // A connection of another worker, for the requests that wait on it:
        // no slot (it has its own worker's) and no deadline for a first
        // request (nothing of it is waited for here).
        let run = move |stream: crate::rescue::Rescued| {
            drop(giong::spawn(
                Conn::new(stream, cfg.clone(), None).serve(handler.clone()),
            ));
        };
        crate::rescue::join(addr, self.rescue_after, Box::new(run))
    }

    /// [`serve`](Self::serve) with [`rescue_after`](Self::rescue_after): the
    /// connections are ones other workers can take waiting requests from
    /// (`crate::rescue`). They park as those of `serve` do, each as a
    /// `crate::rescue::Parked` that other workers still take requests from.
    #[cfg(all(feature = "rescue", target_os = "linux"))]
    async fn serve_rescuable<H: Handler>(
        &self,
        listener: &TcpListener,
        handler: Rc<H>,
        joined: crate::rescue::Joined,
    ) {
        use crate::rescue::Parked;
        // As in `serve`.
        let parks = cfg!(target_pointer_width = "64")
            && !self.park_idle_after.is_zero()
            && self.park_idle_after < self.cfg.idle_timeout
            && self.cfg.idle_timeout < crate::park::LONGEST_IDLE;
        // A connection that could not be shared is a plain one in an accept
        // loop whose `Parking` is not for those: it does not park.
        let plain = shared_config(&self.cfg);
        let cfg = if parks {
            shared_config(&Config {
                park_after: self.park_idle_after,
                ..self.cfg
            })
        } else {
            plain.clone()
        };
        let first = self.first_request_timeout;
        let revive: Option<Revive<Parked>> = parks.then(|| {
            let (cfg, handler) = (cfg.clone(), handler.clone());
            Box::new(move |parked: Parked, slot: Slot, _peer, was: Was| {
                // HTTP/2 connections are plain TCP ones here, and stay in
                // their tasks (`AnyParking::holds`).
                let Was::Http1(received) = was else {
                    return;
                };
                drop(giong::spawn(
                    Conn::new(parked.revive(), cfg.clone(), Some(slot))
                        .revived(received)
                        .serve(handler.clone()),
                ));
            }) as Revive<Parked>
        });
        self.accept_loop(
            || listener.accept(),
            fd_of,
            tcp_peer_ip,
            |stream: TcpStream, slot| {
                let _ = stream.set_nodelay(true);
                match joined.share(stream) {
                    Ok(stream) => drop(giong::spawn(
                        Conn::new(stream, cfg.clone(), Some(slot))
                            .first_request_by(first_deadline(first))
                            .serve(handler.clone()),
                    )),
                    // Served as a connection like any other.
                    Err(stream) => drop(giong::spawn(
                        Conn::new(stream, plain.clone(), Some(slot))
                            .first_request_by(first_deadline(first))
                            .serve(handler.clone()),
                    )),
                }
            },
            refuse,
            revive,
            self.join_spread(|| listener.local_addr()),
        )
        .await;
    }

    /// Like [`serve`](Self::serve), on a Unix domain socket: the usual way to
    /// sit behind a reverse proxy on the same machine.
    ///
    /// ```no_run
    /// # use giong::net::UnixListener;
    /// # use giong_http::{Request, Response, Server};
    /// # async fn handler(_: Request) -> Response { Response::new(200) }
    /// # async fn demo() -> std::io::Result<()> {
    /// let listener = UnixListener::bind("/run/app.sock")?;
    /// Server::new().serve_unix(listener, handler).await;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// Cancel safe, like [`serve`](Self::serve).
    pub async fn serve_unix<H: Handler>(&self, listener: UnixListener, handler: H) {
        let handler = Rc::new(handler);
        let cfg = shared_config(&self.cfg);
        let first = self.first_request_timeout;
        let accept = || listener.accept();
        self.accept_loop(
            accept,
            fd_of,
            |_: &UnixStream| None,
            |stream: UnixStream, slot| {
                drop(giong::spawn(
                    Conn::new(stream, cfg.clone(), Some(slot))
                        .first_request_by(first_deadline(first))
                        .serve(handler.clone()),
                ));
            },
            refuse,
            None::<Revive<TcpStream>>,
            self.join_spread(|| listener.local_addr()),
        )
        .await;
    }

    /// Like [`serve`](Self::serve), over TLS: every accepted connection first
    /// completes a TLS handshake with `acceptor`.
    ///
    /// ```no_run
    /// # use giong::net::TcpListener;
    /// # use giong_http::{Request, Response, Server};
    /// # async fn handler(_: Request) -> Response { Response::new(200) }
    /// # async fn demo() -> std::io::Result<()> {
    /// let acceptor = giong_tls::TlsAcceptor::with_certificates(&giong_tls::Certificates::from_pem(
    ///     &std::fs::read("cert.pem")?,
    ///     &std::fs::read("key.pem")?,
    /// )?)?;
    /// let listener = TcpListener::bind("0.0.0.0:8443")?;
    /// Server::new().serve_tls(listener, acceptor, handler).await;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// Cancel safe, like [`serve`](Self::serve).
    #[cfg(feature = "tls")]
    pub async fn serve_tls<H: Handler>(
        &self,
        listener: TcpListener,
        acceptor: giong_tls::TlsAcceptor,
        handler: H,
    ) {
        let handler = Rc::new(handler);
        // Idle connections give back their record keys after
        // `park_idle_after` (see `Conn::idle_mode`, and the HTTP/2 loop), and
        // HTTP/1.1 ones park, as those of `serve` do.
        let rests = !self.park_idle_after.is_zero() && self.park_idle_after < self.cfg.idle_timeout;
        let parks = rests
            && cfg!(target_pointer_width = "64")
            && self.cfg.idle_timeout < crate::park::LONGEST_IDLE;
        let cfg = if rests {
            shared_config(&Config {
                park_after: self.park_idle_after,
                ..self.cfg
            })
        } else {
            shared_config(&self.cfg)
        };
        // The server says which protocols it speaks, whatever the acceptor
        // was configured with.
        let acceptor = if cfg.http2 {
            acceptor.alpn(&[b"h2", b"http/1.1"])
        } else {
            acceptor.alpn(&[b"http/1.1"])
        };
        let first = self.first_request_timeout;
        let accept = || listener.accept();
        let revive: Option<Revive<giong_tls::TlsStream>> = parks.then(|| {
            let (cfg, handler) = (cfg.clone(), handler.clone());
            Box::new(
                move |stream: giong_tls::TlsStream, slot: Slot, peer, was: Was| {
                    revive_conn(stream, slot, peer, was, &cfg, &handler)
                },
            ) as Revive<giong_tls::TlsStream>
        });
        self.accept_loop(
            accept,
            fd_of,
            tcp_peer_ip,
            |stream: TcpStream, slot| {
                let _ = stream.set_nodelay(true);
                let acceptor = acceptor.clone();
                let handler = handler.clone();
                let cfg = cfg.clone();
                // Counted from the accept, so the handshake is within it.
                let first = first_deadline(first);
                // The handshake, on the heap for its length only, holding what
                // the connection needs (the acceptor and TCP stream for the
                // handshake, then the rest), and reading the connection's address
                // and protocol. The connection's task then holds the TLS stream
                // once, inside the HTTP state, and nothing else: an input the
                // task captures, or a local of it that is borrowed, keeps its
                // bytes in the task for as long as the connection lasts.
                let handshake = HeapFuture::with(move || async move {
                    let tls = acceptor.accept(stream).await?;
                    let h2 = tls.alpn_protocol().as_deref() == Some(b"h2");
                    let peer = Transport::peer_addr(&tls);
                    io::Result::Ok((tls, h2, peer, cfg, slot, handler, first))
                });
                drop(giong::spawn(async move {
                    // A failed handshake (a port scan, a plain-HTTP client, an
                    // unknown protocol version) just ends the connection.
                    let Ok((tls, h2, peer, cfg, slot, handler, first)) = handshake.await else {
                        return;
                    };
                    if h2 {
                        // A task of its own, and this one ends: this task is
                        // as large as the HTTP/1.1 state, which an HTTP/2
                        // connection has no use for, and HTTP/1.1
                        // connections do not carry the HTTP/2 state.
                        drop(giong::spawn(serve_h2(
                            tls,
                            cfg,
                            peer,
                            handler,
                            slot,
                            Was::Http1(Vec::new()),
                        )));
                    } else {
                        Conn::new(tls, cfg, Some(slot))
                            .first_request_by(first)
                            .serve(handler)
                            .await;
                    }
                }));
            },
            // Nothing can be said before the handshake, which is what
            // costs memory: just close.
            |stream, _| drop(stream),
            revive,
            self.join_spread(|| listener.local_addr()),
        )
        .await;
    }

    /// The dynamic table an HTTP/3 client's QPACK encoder may fill, in
    /// bytes (default: 0, none). Needs the `http3` feature.
    ///
    /// With a table, a client sends a field it repeats (a cookie, its
    /// `user-agent`, the `:authority`) once and refers to it after, so
    /// requests take fewer bytes and the server decodes fewer literals. A
    /// connection holds at most this many bytes of table, counted as RFC
    /// 9204 counts them (each field's name and value and 32 bytes), and is
    /// charged for it only once the client inserts something. At most 16
    /// requests of a connection may wait for insertions at once; one more
    /// is a connection error, as RFC 9204 says, and so is a client that
    /// leaves more than 16 KiB of the server's acknowledgments unread
    /// (`H3_EXCESSIVE_LOAD`).
    ///
    /// Responses still use the static table alone.
    #[cfg(feature = "http3")]
    pub fn qpack_table_size(mut self, bytes: u32) -> Self {
        self.cfg.qpack_table_size = bytes;
        self
    }

    /// Serves HTTP/3 (RFC 9114) on a QUIC endpoint until a shutdown is
    /// requested, with the same handler and the same limits as the other
    /// `serve` methods. Needs the `http3` feature.
    ///
    /// The endpoint's configuration must name the ALPN protocol `h3`
    /// (`giong_quic::ServerConfig::alpn`).
    /// Bind one endpoint on every worker, each with its own call of this
    /// method, as with a TCP listener.
    ///
    /// What differs from HTTP/2, because QUIC decides it: the number of
    /// requests a client may have open at once is the endpoint's
    /// `TransportConfig::max_streams` (not `max_concurrent_streams`), and an
    /// idle connection is closed after the endpoint's
    /// `TransportConfig::idle_timeout` (not `idle_timeout`). On shutdown the
    /// client is told with `GOAWAY`, requests in flight are finished, and
    /// later ones are refused with `H3_REQUEST_REJECTED`, which lets the
    /// client retry them elsewhere.
    ///
    /// Responses a client does not take have the bound they have over
    /// HTTP/2 (see [`max_concurrent_streams`](Self::max_concurrent_streams)):
    /// handlers run while the response bytes a connection holds are within
    /// the larger of `max_body_size` and 1 MiB, so that a client asking for
    /// many large answers and giving no flow-control credit holds at most
    /// that, the answer that went past it, and what QUIC itself buffers (its
    /// connection window, 8 MiB by default).
    ///
    /// Clients find HTTP/3 through the `Alt-Svc` header field of responses
    /// over TCP (RFC 7838): have the server that answers on TCP add it
    /// with `Response::header("alt-svc", "h3=\":443\"; ma=86400")`, with
    /// the UDP port this endpoint is bound to.
    ///
    /// ```no_run
    /// # use giong_http::{Request, Response, Server};
    /// # async fn handler(_: Request) -> Response { Response::new(200) }
    /// # async fn demo() -> std::io::Result<()> {
    /// let config = giong_quic::ServerConfig::from_pem(
    ///     &std::fs::read("cert.pem")?,
    ///     &std::fs::read("key.pem")?,
    /// )?
    /// .alpn(&[b"h3"]);
    /// let endpoint = giong_quic::Endpoint::server("0.0.0.0:443".parse().unwrap(), config)?;
    /// Server::new().serve_h3(endpoint, handler).await;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// Cancel safe, like [`serve`](Self::serve): dropping the future stops
    /// accepting; connections already accepted are served to their end.
    #[cfg(feature = "http3")]
    pub async fn serve_h3<H: Handler>(&self, endpoint: giong_quic::Endpoint, handler: H) {
        use crate::h3::server::{serve, Away, Start};
        let handler = Rc::new(handler);
        let mut cfg = self.cfg;
        // As in `serve`; `Conn` of `h3::server` parks. A QPACK table would
        // have to be kept.
        let parks = cfg!(target_pointer_width = "64")
            && endpoint.can_park()
            && self.cfg.qpack_table_size == 0
            && !self.park_idle_after.is_zero()
            && self.park_idle_after < self.cfg.idle_timeout;
        if parks {
            cfg.park_after = self.park_idle_after;
        }
        let cfg = shared_config(&cfg);
        let revive: Option<Revive<Away>> = parks.then(|| {
            let (cfg, handler) = (cfg.clone(), handler.clone());
            Box::new(move |away: Away, slot: Slot, _peer, _was: Was| {
                let start = Start::Again(away);
                drop(giong::spawn(serve(
                    start,
                    cfg.clone(),
                    handler.clone(),
                    slot,
                )));
            }) as Revive<Away>
        });
        let accept = || async {
            endpoint.accept().await.ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotConnected, "the QUIC endpoint is closed")
            })
        };
        self.accept_loop(
            accept,
            // QUIC connections share the endpoint's socket.
            |_| -1,
            // Not counted by `max_connections_per_ip`.
            |_| None,
            |conn: giong_quic::Connection, slot| {
                let start = Start::New(conn);
                drop(giong::spawn(serve(
                    start,
                    cfg.clone(),
                    handler.clone(),
                    slot,
                )));
            },
            // Memory is low: H3_EXCESSIVE_LOAD (RFC 9114, section 8.1).
            |conn: giong_quic::Connection, _| conn.close(0x107, b""),
            revive,
            None,
        )
        .await;
    }

    /// Accepts until a shutdown is requested, then for a moment longer.
    /// Waits for a free slot under `max_connections` before each accept, and
    /// hands a connection to `refuse` instead of `spawn` while memory is low
    /// (`min_free_memory`) or when its client's address has
    /// `max_connections_per_ip` open (`peer_ip` gives the address, and is
    /// only called with that limit on). `spread`: this accept loop among those
    /// of the other workers (`spread_connections`), left when it ends.
    #[allow(clippy::too_many_arguments)]
    async fn accept_loop<S, A, P: Parkable>(
        &self,
        accept: impl Fn() -> A,
        fd: impl Fn(&S) -> i32,
        peer_ip: impl Fn(&S) -> Option<IpAddr>,
        spawn: impl Fn(S, Slot),
        refuse: impl Fn(S, &'static [u8]),
        revive: Option<Revive<P>>,
        spread: Option<crate::spread::Joined>,
    ) where
        A: Future<Output = io::Result<S>>,
    {
        let reserve = self.min_free_memory;
        crate::memory::open(reserve);
        let max_per_ip = self.max_connections_per_ip;
        let queue_delay = self.cfg.max_queue_delay_us;
        crate::memlimit::attach();
        let memory_exempt = self.cfg.memory_exempt;
        // `None` for a connection refused before it had a slot.
        let spawn = |stream: S, slot: Option<Slot>, ip: Option<IpAddr>| {
            let Some(mut slot) = slot else {
                refuse(stream, TOO_MANY_FROM_ADDRESS);
                note_refused_address(max_per_ip, ip);
                return;
            };
            slot.set_fd(fd(&stream));
            if crate::memory::low(reserve) {
                drop(slot);
                refuse(stream, LOW_MEMORY);
                note_refused_connection(crate::memory::last_reserve());
            } else if crate::memlimit::refusing(memory_exempt) {
                drop(slot);
                refuse(stream, MEMORY_REFUSED);
            } else if queue_delay != 0 && !crate::overload::admit() {
                drop(slot);
                refuse(stream, OVERLOADED);
            } else if !slot.count_ip(ip) {
                drop(slot);
                refuse(stream, TOO_MANY_FROM_ADDRESS);
                note_refused_address(max_per_ip, ip);
            } else {
                spawn(stream, slot);
            }
        };
        let mut slots = Slots::new(self.cfg.max_connections, max_per_ip);
        slots.spread = spread.as_ref().map(crate::spread::Joined::spread);
        // Not with connections other workers answer on (`rescue_after`):
        // one of those is not this worker's alone to give away.
        #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
        let handoff = self
            .handoff
            .clone()
            .filter(|_| !P::SHARED && !P::COMES_BACK)
            .map(|path| crate::handoff::Config {
                path,
                allow_exe: self.handoff_exe.clone(),
            });
        #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
        let parking =
            revive.map(|revive| Parking::start(self.cfg.shutdown_linger, revive, handoff.clone()));
        #[cfg(not(all(feature = "unstable-handoff", target_os = "linux")))]
        let parking = revive.map(|revive| Parking::start(self.cfg.shutdown_linger, revive));
        slots.parking = parking
            .clone()
            .map(|parking| -> Rc<dyn AnyParking> { parking });
        let slots = Rc::new(slots);
        // Where this accept loop's connections go at shutdown, if anywhere.
        #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
        let handing_over = handoff.as_ref().and(parking.clone());
        #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
        let _taking_over = match (&handoff, parking) {
            (Some(cfg), Some(parking)) => take_over(&cfg.path, &slots, parking),
            _ => None,
        };
        // The client's address, only for `max_connections_per_ip`.
        let ip_of = |stream: &S| {
            if max_per_ip == 0 {
                None
            } else {
                peer_ip(stream)
            }
        };
        open_files_limits();
        // Below the limit, a slot first and then the connection. At the
        // limit, the connection first, so that an idle connection is asked
        // to make room only for a client that is there (one connection past
        // the limit waits meanwhile, instead of in the listen queue), and
        // not for one past its address's share, which is refused first.
        //
        // Cancel safe: a slot taken by a dropped future is given back, and
        // `accept` itself loses no connection, except the one accepted at
        // the limit while it waits for its slot.
        let next = || async {
            if slots.full() {
                let stream = accept().await?;
                let ip = ip_of(&stream);
                if slots.address_full(ip) {
                    return Ok((stream, None, ip));
                }
                Ok((stream, Some(slots.take(true).await), ip))
            } else {
                let slot = slots.take(false).await;
                accept().await.map(|stream| {
                    let ip = ip_of(&stream);
                    (stream, Some(slot), ip)
                })
            }
        };
        while let Some(accepted) = giong::until_shutdown(next()).await {
            match accepted {
                Ok((stream, slot, ip)) => spawn(stream, slot, ip),
                // For example EMFILE: back off instead of spinning.
                Err(e) => {
                    if matches!(e.raw_os_error(), Some(EMFILE | ENFILE)) {
                        note_out_of_files(&e);
                    }
                    sleep(Duration::from_millis(50)).await
                }
            }
        }
        // Connections established just before the shutdown still get served.
        let deadline = Instant::now() + self.cfg.shutdown_linger;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match timeout(left, next()).await {
                Ok(Ok((stream, slot, ip))) => spawn(stream, slot, ip),
                _ => break,
            }
        }
        // Handing connections over: not before every connection has moved or
        // closed, or the runtime drops the hand-over with its tasks (#933).
        // The linger alone is no bound for that: the hand-over needs turns
        // of the worker and of the new process, and the linger's timer none,
        // so a pause of the machine longer than the linger let it end first.
        #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
        if let Some(parking) = handing_over {
            let wait = poll_fn(|cx| {
                // Slots are given back as connections close or are sent.
                slots.waiting.add(cx.waker());
                match parking.poll_handed_over(cx.waker()) {
                    // Requests being answered: their connections follow.
                    Poll::Ready(true) if slots.open.get() > slots.staying.get() => Poll::Pending,
                    Poll::Ready(_) => Poll::Ready(()),
                    Poll::Pending => Poll::Pending,
                }
            });
            let _ = timeout(self.cfg.write_timeout, wait).await;
        }
    }

    /// Serves a single, already established connection until it is closed.
    /// For servers that run their own accept loop or their own transport.
    pub fn serve_connection<T, H>(&self, stream: T, handler: Rc<H>) -> impl Future<Output = ()>
    where
        T: Transport,
        H: Handler,
    {
        crate::memlimit::attach();
        Conn::new(stream, shared_config(&self.cfg), None)
            .first_request_by(first_deadline(self.first_request_timeout))
            .serve(handler)
    }
}

/// The task of [`take_over`], which ends with its accept loop.
#[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
struct TakingOver(giong::JoinHandle<()>);

#[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
impl Drop for TakingOver {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Takes up, until a shutdown or the end of the accept loop, the connections
/// older processes hand over at `path` (see `crate::handoff`): each gets a
/// slot of this accept loop and is served as a connection revived from
/// parking.
#[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
fn take_over<P: Parkable>(
    path: &std::path::Path,
    slots: &Rc<Slots>,
    parking: Rc<Parking<P>>,
) -> Option<TakingOver> {
    let (listener, path) = match crate::handoff::listener(path) {
        Ok(bound) => bound,
        Err(e) => {
            use std::io::Write as _;
            let _ = writeln!(
                std::io::stderr(),
                "giong-http: cannot take connections over at {}: {e}",
                path.display()
            );
            return None;
        }
    };
    // The task holds the slots only while a hand-over runs: otherwise the
    // accept loop's `Parking` would never see its slots go.
    let weak = Rc::downgrade(slots);
    let attach = |(fd, state): crate::handoff::Incoming, mut slot: Slot, parking: &Parking<P>| {
        slot.set_fd(std::os::fd::AsRawFd::as_raw_fd(&fd));
        match P::attach(fd, state) {
            Ok((stream, received)) => parking.adopt(stream, slot, received),
            // That connection closes; the others go on.
            Err(e) => crate::handoff::note_failure(&e),
        }
    };
    // This loop's share of what any loop of the process receives. Whichever
    // loop deals it out, its connections are this one's: under its grants, in
    // its budget.
    let take_up = {
        let (weak, parking) = (weak.clone(), parking.clone());
        let made = giong::companion::MadeUnder::new();
        let budget = giong::budget::current();
        move |share: &crate::handoff::Share| {
            let take = || {
                let Some(slots) = weak.upgrade() else {
                    return;
                };
                // The slot first: a connection taken out of the share runs.
                while let Some(slot) = slots.try_take() {
                    let Some(conn) = share.next() else {
                        return;
                    };
                    attach(conn, slot, &parking);
                }
            };
            made.call(|| giong::budget::within(budget.as_ref(), take));
        }
    };
    let round = crate::handoff::join_round(&path, P::KIND, Rc::new(take_up));
    let path: Rc<std::path::Path> = path.into();
    Some(TakingOver(giong::spawn(async move {
        // No longer than that: the round holds the `Parking`, too.
        let _round = round;
        while let Some(Ok(stream)) = giong::until_shutdown(listener.accept()).await {
            let (weak, parking, path) = (weak.clone(), parking.clone(), path.clone());
            drop(giong::spawn(async move {
                let adopt = |batch| async {
                    for conn in
                        crate::handoff::deal(&path, P::KIND, batch, crate::handoff::TAKE_WITHIN)
                            .await
                    {
                        let Some(slots) = weak.upgrade() else {
                            return;
                        };
                        attach(conn, slots.take(false).await, &parking);
                    }
                };
                if let Err(e) = crate::handoff::receive(stream, P::KIND, adopt).await {
                    crate::handoff::note_failure(&e);
                    use std::io::Write as _;
                    let _ = writeln!(
                        std::io::stderr(),
                        "giong-http: a hand-over from an older process failed: {e}"
                    );
                }
            }));
        }
    })))
}

/// The open connections of one accept loop, against its limit. Only the
/// accept loop waits for a slot, so one waker is enough.
///
/// At the limit, with a new client waiting, an idle connection (HTTP/1.1
/// between requests, HTTP/2 with no stream open) is asked to close, so that
/// idle keep-alive connections cannot keep new clients out, as nginx reuses
/// its keep-alive connections. The accept loop asks by shutting down the
/// reading side of the connection's socket: the connection reads the end
/// of its stream, as if the client had closed it, and closes as it would
/// then. So no connection keeps a waker for this, and the accept loop keeps
/// three bits and two numbers per connection, in places numbered from 0
/// and reused: memory follows the connections this loop had open at once,
/// not the file descriptor numbers of the process. A connection marks
/// itself idle and busy (an HTTP/1.1 connection only after its first
/// request); the search for the one idle longest runs only at the limit,
/// and passes over a connection whose next request has arrived. Only on Unix: elsewhere connections are not marked, and the
/// accept loop waits for one to close.
struct Slots {
    open: Cell<usize>,
    max: usize,
    waiting: SlotWaiters,
    /// Per place: the connection's socket, and when it last became idle.
    places: RefCell<Vec<Place>>,
    /// A bit per place: a connection is in it.
    used: RefCell<Vec<u64>>,
    /// A bit per place: the connection in it is idle.
    idle: RefCell<Vec<u64>>,
    /// A bit per place: the connection in it was asked to close.
    evicted: RefCell<Vec<u64>>,
    /// No word of `used` below this one has a free place.
    free_from: Cell<usize>,
    next_idle: Cell<u32>,
    /// Connections asked to close that have not closed yet.
    evicting: Cell<usize>,
    /// `max_connections_per_ip`, when it is on.
    per_ip: Option<PerIp>,
    /// Where idle connections park (`Server::park_idle_after`), for an
    /// accept loop whose connections may.
    parking: Option<Rc<dyn AnyParking>>,
    /// With `Server::spread_connections`.
    spread: Option<Rc<Spread>>,
    /// Open connections that never move to a new process (see
    /// [`Slot::stays`]).
    #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
    staying: Cell<usize>,
}

/// The tasks that wait for a change in [`Slots`]: the accept loop, and those
/// that take connections over from an older process.
#[derive(Default)]
struct SlotWaiters(RefCell<Vec<Waker>>);

impl SlotWaiters {
    fn add(&self, waker: &Waker) {
        let mut waiting = self.0.borrow_mut();
        if !waiting
            .iter()
            .any(|w| giong::companion::wakes_same(w, waker))
        {
            waiting.push(giong::companion::kept_waker(waker));
        }
    }

    /// Wakes them all: each looks again whether it can go on, and waits
    /// again if not.
    fn wake(&self) {
        let waiting = self.0.borrow().len();
        for _ in 0..waiting {
            // Not under the borrow.
            let waker = self.0.borrow_mut().pop();
            if let Some(waker) = waker {
                crate::wake(waker);
            }
        }
    }
}

/// The counts behind `Server::max_connections_per_ip`, in [`Slots`].
struct PerIp {
    max: u32,
    /// Connections open by client, under [`ip_key`]; a client with none
    /// has no entry. `HashMap`'s keyed hash, since clients choose their
    /// addresses.
    open: RefCell<HashMap<u64, u32>>,
    /// Per place: the client its connection is counted under.
    keys: RefCell<Vec<Option<u64>>>,
}

/// The client a connection is counted under by `max_connections_per_ip`:
/// its IPv4 address, or the /64 network of its IPv6 address, the block one
/// subscriber is usually given (an IPv4 address mapped into IPv6 is taken
/// as that IPv4 address).
fn ip_key(ip: IpAddr) -> u64 {
    // IPv4 keys look like IPv6 networks in ff00::/8 (multicast), which no
    // TCP client has.
    const V4: u64 = 0xffff_ffff_0000_0000;
    match ip {
        IpAddr::V4(v4) => V4 | u64::from(u32::from(v4)),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => V4 | u64::from(u32::from(v4)),
            None => (u128::from(v6) >> 64) as u64,
        },
    }
}

/// One connection's entry in [`Slots`].
#[derive(Clone, Copy)]
struct Place {
    #[cfg_attr(not(unix), allow(dead_code))]
    fd: i32,
    /// When the connection last became idle, in `next_idle` order
    /// (wrapping).
    since: u32,
}

/// A [`Slot`] with no place: the accept loop does not shut its connection
/// down (QUIC, or not on Unix).
const NO_PLACE: u32 = u32::MAX;

impl Slots {
    fn new(max: usize, max_per_ip: u32) -> Self {
        Self {
            open: Cell::new(0),
            max,
            waiting: SlotWaiters::default(),
            places: RefCell::new(Vec::new()),
            used: RefCell::new(Vec::new()),
            idle: RefCell::new(Vec::new()),
            evicted: RefCell::new(Vec::new()),
            free_from: Cell::new(0),
            next_idle: Cell::new(0),
            evicting: Cell::new(0),
            #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
            staying: Cell::new(0),
            per_ip: (max_per_ip > 0).then(|| PerIp {
                max: max_per_ip,
                open: RefCell::new(HashMap::new()),
                keys: RefCell::new(Vec::new()),
            }),
            parking: None,
            spread: None,
        }
    }

    fn full(&self) -> bool {
        self.open.get() >= self.max
    }

    /// The client at `ip` has `max_connections_per_ip` connections open.
    fn address_full(&self, ip: Option<IpAddr>) -> bool {
        match (&self.per_ip, ip) {
            (Some(per_ip), Some(ip)) => per_ip
                .open
                .borrow()
                .get(&ip_key(ip))
                .is_some_and(|&n| n >= per_ip.max),
            _ => false,
        }
    }

    /// Waits until fewer than `max` connections are open, then takes a slot.
    /// Meanwhile, with `evict` (a new connection waits for the slot), asks
    /// an idle connection to close, unless one asked is still closing.
    async fn take(self: &Rc<Self>, evict: bool) -> Slot {
        poll_fn(|cx| match self.try_take() {
            Some(slot) => Poll::Ready(slot),
            None => {
                self.waiting.add(cx.waker());
                if evict && self.evicting.get() == 0 {
                    self.evict_one();
                }
                Poll::Pending
            }
        })
        .await
    }

    /// Takes a slot, if fewer than `max` connections are open.
    fn try_take(self: &Rc<Self>) -> Option<Slot> {
        if self.full() {
            return None;
        }
        self.open.set(self.open.get() + 1);
        if let Some(spread) = &self.spread {
            spread.connections(self.open.get(), self.full());
        }
        Some(Slot {
            slots: self.clone(),
            place: NO_PLACE,
            ready: Cell::new(false),
            port: Cell::new(0),
            #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
            stays: Cell::new(false),
        })
    }

    /// Asks the connection idle longest to close, if one is idle.
    ///
    /// A connection whose next request has already arrived is passed over
    /// (it is about to be busy): shutting the reading side of a socket down
    /// discards what it holds on macOS and the BSDs, where Linux keeps it
    /// readable, and the request would be lost.
    #[cfg(unix)]
    fn evict_one(&self) {
        let mut idle = self.idle.borrow_mut();
        let places = self.places.borrow();
        let now = self.next_idle.get();
        let place = loop {
            let mut oldest: Option<(u32, usize)> = None;
            for (word, &bits) in idle.iter().enumerate() {
                let mut bits = bits;
                while bits != 0 {
                    let place = word * 64 + bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    let age = now.wrapping_sub(places[place].since);
                    if oldest.map_or(true, |(a, _)| age > a) {
                        oldest = Some((age, place));
                    }
                }
            }
            let Some((_, place)) = oldest else {
                return;
            };
            idle[place / 64] &= !(1u64 << (place % 64));
            if !has_input(places[place].fd) {
                break place;
            }
        };
        let (word, bit) = (place / 64, 1u64 << (place % 64));
        let mut evicted = self.evicted.borrow_mut();
        if evicted[word] & bit == 0 {
            evicted[word] |= bit;
            self.evicting.set(self.evicting.get() + 1);
        }
        // SAFETY: `fd` is the socket of an open connection of this loop,
        // which keeps it open until its slot is dropped (right after it
        // closes the socket, in the same poll), and `ManuallyDrop` never
        // closes it here.
        let socket = mem::ManuallyDrop::new(unsafe {
            <std::net::TcpStream as std::os::fd::FromRawFd>::from_raw_fd(
                places[place].fd as std::os::fd::RawFd,
            )
        });
        // `shutdown` is the same call for TCP and Unix sockets. It fails
        // only if the client is already gone, and the connection then reads
        // the end of its stream anyway.
        let _ = socket.shutdown(std::net::Shutdown::Read);
    }

    #[cfg(not(unix))]
    fn evict_one(&self) {}
}

/// One open connection; frees its slot when dropped.
pub(crate) struct Slot {
    slots: Rc<Slots>,
    /// The connection's place in [`Slots`], or [`NO_PLACE`].
    place: u32,
    /// The connection may be marked idle: it has received something (see
    /// [`set_idle`](Self::set_idle)), or is HTTP/2. In the padding after
    /// `place`.
    ready: Cell<bool>,
    /// While the connection is parked, its client's port if the parked entry
    /// has its address, else 0. In the padding after `place`.
    pub(crate) port: Cell<u16>,
    /// See [`stays`](Self::stays). In the padding after `place`.
    #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
    stays: Cell<bool>,
}

impl Slot {
    /// Records the connection's socket, accepted after the slot was taken,
    /// in the lowest free place.
    fn set_fd(&mut self, fd: i32) {
        let slots = &*self.slots;
        // No socket to shut down: QUIC, which is not counted per address
        // either, or a connection not on Unix, which gets a place only to
        // be counted by `max_connections_per_ip` (`evict_one` does nothing
        // there).
        if fd < 0 && (cfg!(unix) || slots.per_ip.is_none()) {
            return;
        }
        let mut used = slots.used.borrow_mut();
        let mut word = slots.free_from.get();
        while word < used.len() && used[word] == u64::MAX {
            word += 1;
        }
        if word == used.len() {
            used.push(0);
            slots.idle.borrow_mut().push(0);
            slots.evicted.borrow_mut().push(0);
        }
        let bit = (!used[word]).trailing_zeros() as usize;
        used[word] |= 1 << bit;
        slots.free_from.set(word);
        let place = word * 64 + bit;
        let mut places = slots.places.borrow_mut();
        // Every place below this one is taken, so it is at most one past
        // the end.
        let entry = Place { fd, since: 0 };
        match places.get_mut(place) {
            Some(p) => *p = entry,
            None => places.push(entry),
        }
        self.place = place as u32;
    }

    /// Marks the connection idle again after `set_idle(false)`, keeping
    /// its place in the order: it went on waiting (it parks). A connection
    /// that has received nothing stays unmarked, as in
    /// [`set_idle`](Self::set_idle): parking does not make it idle.
    #[cold]
    pub(crate) fn stay_idle(&self) {
        if self.place == NO_PLACE || !self.ready.get() {
            return;
        }
        let place = self.place as usize;
        let slots = &*self.slots;
        slots.idle.borrow_mut()[place / 64] |= 1u64 << (place % 64);
        if slots.full() {
            slots.waiting.wake();
        }
    }

    /// The connection waits for its next request (`true`) or is serving
    /// one (`false`). Becoming idle while the accept loop waits at the limit
    /// wakes it, to ask this connection or another idle one to close.
    ///
    /// A connection is marked idle only once it has been busy (it received
    /// something), or after [`allow_idle`](Self::allow_idle): a new HTTP/1.1
    /// connection waiting for its first request is not idle, as its client
    /// would not retry a request lost on it (clients retry only on a
    /// connection they have used before).
    pub(crate) fn set_idle(&self, idle: bool) {
        if !idle {
            self.ready.set(true);
        }
        self.mark(idle);
    }

    /// The connection serves a request. If it was asked to close, the
    /// request arrived just before: it closes after it, but that may take
    /// long, so another idle connection may be asked meanwhile.
    #[inline]
    pub(crate) fn serves(&self) {
        if self.slots.evicting.get() != 0 {
            self.serves_on();
        }
    }

    #[cold]
    #[inline(never)]
    fn serves_on(&self) {
        let slots = &*self.slots;
        if self.place == NO_PLACE {
            return;
        }
        let (word, bit) = (self.place as usize / 64, 1u64 << (self.place % 64));
        let mut evicted = slots.evicted.borrow_mut();
        if evicted[word] & bit != 0 {
            evicted[word] &= !bit;
            drop(evicted);
            slots.evicting.set(slots.evicting.get() - 1);
            slots.waiting.wake();
        }
    }

    /// The wait for the next request ended without anything received (the
    /// connection parks, or its deadline passed): no longer idle, but
    /// unlike `set_idle(false)` this does not count as having been busy.
    /// A new connection whose first request has not arrived stays one that
    /// is never marked idle, even once it has parked.
    pub(crate) fn end_idle_wait(&self) {
        self.mark(false);
    }

    fn mark(&self, idle: bool) {
        if self.place == NO_PLACE || (idle && !self.ready.get()) {
            return;
        }
        let place = self.place as usize;
        let (word, bit) = (place / 64, 1u64 << (place % 64));
        let slots = &*self.slots;
        let mut bits = slots.idle.borrow_mut();
        if !idle {
            bits[word] &= !bit;
        } else if bits[word] & bit == 0 {
            // A connection asked to close may come back here once (if a
            // request was on its way), then reads the end of its stream:
            // nothing else is asked to close meanwhile (`evicting`).
            bits[word] |= bit;
            let order = slots.next_idle.get();
            slots.next_idle.set(order.wrapping_add(1));
            slots.places.borrow_mut()[place].since = order;
            if slots.full() {
                slots.waiting.wake();
            }
        }
    }
}

impl Drop for Slots {
    fn drop(&mut self) {
        // The accept loop and its connections are gone: the sweeper ends
        // once nothing is parked.
        if let Some(parking) = &self.parking {
            parking.wake_sweeper();
        }
    }
}

impl Slot {
    /// The connection never moves to a new process (HTTP/2, WebSocket):
    /// at shutdown, an accept loop that hands its connections over
    /// (`Server::handoff_path`) does not wait for it, and it ends as at any
    /// shutdown.
    pub(crate) fn stays(&self) {
        #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
        if !self.stays.replace(true) {
            let slots = &*self.slots;
            slots.staying.set(slots.staying.get() + 1);
            slots.waiting.wake();
        }
    }

    /// Where the connection parks when it has been idle for a while, if it
    /// may.
    pub(crate) fn parking(&self) -> Option<&Rc<dyn AnyParking>> {
        self.slots.parking.as_ref()
    }

    /// What decides whether the connection closes for another worker to get
    /// its client's next one, with `Server::spread_connections`.
    pub(crate) fn spread(&self) -> Option<&Rc<Spread>> {
        self.slots.spread.as_ref()
    }

    /// Lets the connection be marked idle before it receives anything: an
    /// HTTP/2 connection closes with a `GOAWAY` that tells its client which
    /// requests were not served, and so may be retried.
    pub(crate) fn allow_idle(&self) {
        self.ready.set(true);
    }

    /// Counts the connection under its client's address for
    /// `max_connections_per_ip`, unless the client has that many open
    /// already: then `false`. Always `true` with the limit off, or without
    /// an address (a Unix socket, or one that could not be read).
    fn count_ip(&self, ip: Option<IpAddr>) -> bool {
        let (Some(per_ip), Some(ip)) = (&self.slots.per_ip, ip) else {
            return true;
        };
        if self.place == NO_PLACE {
            return true;
        }
        let key = ip_key(ip);
        let mut open = per_ip.open.borrow_mut();
        let n = open.entry(key).or_insert(0);
        if *n >= per_ip.max {
            return false;
        }
        *n += 1;
        let place = self.place as usize;
        let mut keys = per_ip.keys.borrow_mut();
        if keys.len() <= place {
            keys.resize(place + 1, None);
        }
        keys[place] = Some(key);
        true
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let slots = &*self.slots;
        if self.place != NO_PLACE {
            let place = self.place as usize;
            if let Some(per_ip) = &slots.per_ip {
                let key = per_ip
                    .keys
                    .borrow_mut()
                    .get_mut(place)
                    .and_then(Option::take);
                if let Some(key) = key {
                    if let Entry::Occupied(mut n) = per_ip.open.borrow_mut().entry(key) {
                        *n.get_mut() -= 1;
                        if *n.get() == 0 {
                            n.remove();
                        }
                    }
                }
            }
            let (word, bit) = (place / 64, 1u64 << (place % 64));
            slots.used.borrow_mut()[word] &= !bit;
            slots.idle.borrow_mut()[word] &= !bit;
            let mut evicted = slots.evicted.borrow_mut();
            if evicted[word] & bit != 0 {
                evicted[word] &= !bit;
                slots.evicting.set(slots.evicting.get() - 1);
            }
            if word < slots.free_from.get() {
                slots.free_from.set(word);
            }
        }
        slots.open.set(slots.open.get() - 1);
        if let Some(spread) = &slots.spread {
            spread.connections(slots.open.get(), slots.full());
        }
        #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
        if self.stays.get() {
            slots.staying.set(slots.staying.get() - 1);
        }
        slots.waiting.wake();
    }
}

/// Whether bytes wait to be read on `fd`, without taking them and without
/// blocking (sockets accepted by io_uring are blocking).
#[cfg(unix)]
fn has_input(fd: i32) -> bool {
    let mut byte = 0u8;
    // SAFETY: `fd` is an open socket (see `Slots::evict_one`), and one byte
    // of `byte` is writable. `MSG_PEEK` leaves the byte in the socket.
    let n = unsafe {
        libc::recv(
            fd,
            (&mut byte as *mut u8).cast(),
            1,
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )
    };
    n > 0
}

/// The socket of a connection, for [`Slots`].
#[cfg(unix)]
fn fd_of<S: std::os::fd::AsRawFd>(stream: &S) -> i32 {
    stream.as_raw_fd()
}

#[cfg(not(unix))]
fn fd_of<S>(_: &S) -> i32 {
    -1
}

/// Runs `write`, a write to `conn`'s stream, until it completes, or until it
/// has made no progress for the write timeout: then `None`, and the write is
/// dropped.
///
/// A transport's write only completes, so its progress is seen from outside:
/// a write future that returns `Pending` waits for the socket, and is polled
/// again when the socket took bytes (a send completed, or the socket became
/// writable). So where the kernel does not say what the client took, every
/// poll after the first that the alarm did not cause is progress. Something
/// else waking the connection's task counts as progress too, which can only
/// make the wait longer, by the timeout at most for each such wake. Where the
/// kernel says it (see [`Stall`]), only that counts: it shows a client that
/// takes less than the kernel wants gone before it reports the socket
/// writable, and one that takes nothing, however often the write is polled.
/// A write done at its first poll does not touch the alarm.
///
/// The wait is on the connection's alarm (the one its reads wait on), not a
/// timer of its own: a write that waits once, as every write does while a
/// busy worker batches its sends, then only moves the alarm's deadline
/// instead of arming a timer and cancelling it. The alarm is left armed
/// after the write, as after a read (see `recv_until`), and a shutdown wakes
/// it, which does not end the write: it goes on through a shutdown.
///
/// A future of its own, not an `async fn`: it lives in every connection's
/// future, and an `async fn` would keep the write future twice.
fn until_stalled<T: Transport, F: Future>(conn: &Conn<T>, write: F) -> UntilStalled<'_, T, F> {
    UntilStalled {
        write,
        conn,
        stall: None,
    }
}

struct UntilStalled<'a, T, F> {
    /// Pinned with the `UntilStalled`: never moved out.
    write: F,
    /// For its stream, write timeout and alarm: one reference, not three, in
    /// every connection's future.
    conn: &'a Conn<T>,
    /// From the first wait on.
    stall: Option<Stall>,
}

impl<T: Transport, F: Future> Future for UntilStalled<'_, T, F> {
    type Output = Option<F::Output>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // SAFETY: `write` is structurally pinned: it is only reached through
        // the pinned reference made here and never moved. The other fields
        // are `Unpin`.
        let this = unsafe { self.get_unchecked_mut() };
        // SAFETY: `write` is structurally pinned (see above).
        let write = unsafe { Pin::new_unchecked(&mut this.write) };
        if let Poll::Ready(done) = write.poll(cx) {
            return Poll::Ready(Some(done));
        }
        // The alarm compares with the worker's clock of the turn, so this
        // reads the same clock: no second read of the real one.
        let now = giong::time::turn_clock();
        let timeout = this.conn.cfg.write_timeout;
        let stall = match &mut this.stall {
            // The alarm went off: time to look at the socket. Or it did not,
            // and what the client takes will tell.
            Some(stall) if now >= stall.look_at() || stall.counts() => stall,
            // The write waits for the first time, or moved: count from now,
            // which only changes the deadline the alarm keeps.
            stall => stall.insert(Stall::new(now, timeout)),
        };
        let mut alarm = this.conn.alarm.take();
        let mut given_up = false;
        while !given_up && alarm.poll_deadline(stall.look_at(), cx).is_ready() {
            given_up = stall.given_up_by(now, timeout, &this.conn.stream);
        }
        this.conn.alarm.set(alarm);
        if given_up {
            return Poll::Ready(None);
        }
        Poll::Pending
    }
}

/// Refused connections a worker may still be answering at once; past this
/// they are closed without an answer, so that refusing costs no memory.
const MAX_REFUSING: usize = 64;

thread_local! {
    /// Refused connections being answered on this worker.
    static REFUSING: Cell<usize> = const { Cell::new(0) };
    /// Connections refused since the worker last said so, and when it did.
    static REFUSED: Cell<(u64, Option<Instant>)> = const { Cell::new((0, None)) };
    /// Accepts that failed for want of file descriptors since the worker
    /// last said so, and when it did.
    static OUT_OF_FILES: Cell<(u64, Option<Instant>)> = const { Cell::new((0, None)) };
    /// Connections refused under `max_connections_per_ip` since the worker
    /// last said so, and when it did.
    static REFUSED_ADDRESS: Cell<(u64, Option<Instant>)> = const { Cell::new((0, None)) };
}

/// `accept` errors for want of file descriptors: the process's limit, and
/// the system's (the same numbers on Linux and macOS).
const EMFILE: i32 = 24;
const ENFILE: i32 = 23;

/// The answer to a connection refused because memory is low.
const LOW_MEMORY: &[u8] = b"HTTP/1.1 503 Service Unavailable\r\n\
    retry-after: 1\r\n\
    connection: close\r\n\
    content-type: text/plain; charset=utf-8\r\n\
    content-length: 102\r\n\
    \r\n\
    GIONG-E1121: the server is low on memory and takes no new connections \
    (min_free_memory). Retry later.\n";

/// The answer to a connection refused because its worker refuses part of
/// its new work (`max_queue_delay`).
const OVERLOADED: &[u8] = b"HTTP/1.1 503 Service Unavailable\r\n\
    retry-after: 1\r\n\
    connection: close\r\n\
    content-type: text/plain; charset=utf-8\r\n\
    content-length: 112\r\n\
    \r\n\
    GIONG-E1135: the server is overloaded: work waits longer than its max_queue_delay \
    for this worker. Retry later.\n";

/// The answer to a connection refused because the runtime's memory limit
/// is nearly reached (`giong::Builder::memory_limit`).
const MEMORY_REFUSED: &[u8] = b"HTTP/1.1 503 Service Unavailable\r\n\
    retry-after: 1\r\n\
    connection: close\r\n\
    content-type: text/plain; charset=utf-8\r\n\
    content-length: 84\r\n\
    \r\n\
    GIONG-E0082: the server is near its memory limit and refuses new work. \
    Retry later.\n";

/// The answer to a connection refused because its client's address has
/// `max_connections_per_ip` connections open.
const TOO_MANY_FROM_ADDRESS: &[u8] = b"HTTP/1.1 429 Too Many Requests\r\n\
    retry-after: 1\r\n\
    connection: close\r\n\
    content-type: text/plain; charset=utf-8\r\n\
    content-length: 115\r\n\
    \r\n\
    GIONG-E1124: this address has as many connections open as the server allows \
    (max_connections_per_ip). Retry later.\n";

/// Refuses a connection without TLS (low memory, or its address over
/// `max_connections_per_ip`): sends `answer`, then closes, in a small task
/// of its own that holds no read buffer until the answer is out.
fn refuse<T: Transport>(stream: T, answer: &'static [u8]) {
    let busy = REFUSING.with(|n| {
        if n.get() >= MAX_REFUSING {
            return true;
        }
        n.set(n.get() + 1);
        false
    });
    if busy {
        return;
    }
    drop(giong::spawn(async move {
        struct Done;
        impl Drop for Done {
            fn drop(&mut self) {
                let _ = REFUSING.try_with(|n| n.set(n.get() - 1));
            }
        }
        let _done = Done;
        let answer = async {
            let (res, _) = stream.write_all(answer.to_vec()).await;
            if res.is_err() {
                return;
            }
            // Close the sending side and read what the client sends until it
            // closes too, so that the client reads the answer instead of a
            // reset for unread data.
            stream.close_write().await;
            while let Ok(chunk) = stream.recv().await {
                if chunk.is_empty() {
                    break;
                }
            }
        };
        let _ = timeout(ERROR_LINGER, answer).await;
    }));
}

/// Notes a connection refused for low memory; at most once a minute per
/// worker, says so on stderr, with the code and how many were refused.
fn note_refused_connection(reserve: u64) {
    let _ = REFUSED.try_with(|refused| {
        let (count, last) = refused.get();
        let now = Instant::now();
        if last.is_some_and(|last| now.duration_since(last) < Duration::from_secs(60)) {
            refused.set((count + 1, last));
            return;
        }
        refused.set((0, Some(now)));
        use std::io::Write as _;
        let _ = writeln!(
            std::io::stderr(),
            "giong-http: GIONG-E1121 refused {} connection(s) on this worker: less than {} MiB \
             of memory is left to the process, its min_free_memory; see docs/errors/E1121.md",
            count + 1,
            reserve >> 20
        );
    });
}

/// Notes a connection refused under `max_connections_per_ip`; at most once
/// a minute per worker, says so on stderr, with the code, how many were
/// refused and the last address.
fn note_refused_address(max: u32, ip: Option<IpAddr>) {
    let _ = REFUSED_ADDRESS.try_with(|refused| {
        let (count, last) = refused.get();
        let now = Instant::now();
        if last.is_some_and(|last| now.duration_since(last) < Duration::from_secs(60)) {
            refused.set((count + 1, last));
            return;
        }
        refused.set((0, Some(now)));
        let from = ip
            .map(|ip| format!(", the last from {ip}"))
            .unwrap_or_default();
        use std::io::Write as _;
        let _ = writeln!(
            std::io::stderr(),
            "giong-http: GIONG-E1124 refused {} connection(s) on this worker from addresses that \
             had {max} open, its max_connections_per_ip{from}; see docs/errors/E1124.md",
            count + 1,
        );
    });
}

/// The client's address of a TCP connection, for `max_connections_per_ip`.
fn tcp_peer_ip(stream: &TcpStream) -> Option<IpAddr> {
    stream.peer_addr().ok().map(|addr| addr.ip())
}

/// When a connection accepted now must have sent its first request's head,
/// under `Server::first_request_timeout` (`ZERO` for none).
fn first_deadline(timeout: Duration) -> Option<Instant> {
    if timeout.is_zero() {
        None
    } else {
        Some(Instant::now() + timeout)
    }
}

/// Says on stderr, at most once a minute per worker, that connections wait
/// because the process is out of file descriptors (GIONG-E1123): without it
/// a server at its limit serves the connections it has and says nothing,
/// while new clients wait in the listen queue.
fn note_out_of_files(e: &io::Error) {
    let _ = OUT_OF_FILES.try_with(|failed| {
        let (count, last) = failed.get();
        let now = Instant::now();
        if last.is_some_and(|last| now.duration_since(last) < Duration::from_secs(60)) {
            failed.set((count + 1, last));
            return;
        }
        failed.set((0, Some(now)));
        let limits = open_files_limits()
            .map(|(soft, hard)| format!(" (open files: {soft}, hard limit {hard})"))
            .unwrap_or_default();
        use std::io::Write as _;
        let _ = writeln!(
            std::io::stderr(),
            "giong-http: GIONG-E1123 could not accept {} connection(s) on this worker: {e}{limits}; \
             new clients wait in the listen queue until a connection closes. Raise the hard \
             limit on open files (docker run --ulimit nofile=, LimitNOFILE= in systemd) or \
             lower max_connections; see docs/errors/E1123.md",
            count + 1,
        );
    });
}

/// The soft and hard limits on open files, from `/proc/self/limits`, read by
/// each accept loop as it starts until one could: reading them needs a
/// descriptor, which is what is missing when they are wanted.
pub(crate) fn open_files_limits() -> Option<&'static (String, String)> {
    static LIMITS: OnceLock<(String, String)> = OnceLock::new();
    if LIMITS.get().is_none() {
        let limits = std::fs::read_to_string("/proc/self/limits").ok()?;
        let line = limits.lines().find(|l| l.starts_with("Max open files"))?;
        let mut fields = line.split_whitespace().skip(3);
        let _ = LIMITS.set((fields.next()?.to_owned(), fields.next()?.to_owned()));
    }
    LIMITS.get()
}

/// An HTTP/2 connection of an accept loop, chosen through ALPN or by its
/// preface: its own task body. `was`: what has been received already
/// (`Was::Http1`), or what the connection parked with.
///
/// Not an `async fn`: one keeps its arguments twice (as received, and moved
/// into its body), and the stream, a TLS session, is over a kilobyte.
#[allow(clippy::manual_async_fn)]
fn serve_h2<T: Transport, H: Handler>(
    stream: T,
    cfg: Rc<SharedConfig>,
    peer: Option<SocketAddr>,
    handler: Rc<H>,
    slot: Slot,
    was: Was,
) -> impl Future<Output = ()> {
    slot.stays();
    async move {
        let (input, parked) = match was {
            Was::Http1(input) => (input, false),
            Was::Http2(rested) => (rested, true),
        };
        let place = Some(&slot);
        let served = crate::h2::serve(&stream, &cfg, &peer, &*handler, input, parked, place).await;
        match served {
            Some((reserved, rested)) => park_in(reserved, stream, slot, peer, Some(rested)),
            // Closed before the slot gives the connection's place back.
            None => drop(stream),
        }
    }
}

/// Serves a connection that parked again, in a new task.
fn revive_conn<T: Transport, H: Handler>(
    stream: T,
    slot: Slot,
    peer: Option<SocketAddr>,
    was: Was,
    cfg: &Rc<SharedConfig>,
    handler: &Rc<H>,
) {
    let (cfg, handler) = (cfg.clone(), handler.clone());
    match was {
        Was::Http1(received) => drop(giong::spawn(
            Conn::with_peer(stream, cfg, Some(slot), peer)
                .revived(received)
                .serve(handler),
        )),
        Was::Http2(rested) => {
            let peer = peer.or_else(|| stream.peer_addr());
            drop(giong::spawn(serve_h2(
                stream,
                cfg,
                peer,
                handler,
                slot,
                Was::Http2(rested),
            )));
        }
    }
}

/// Puts a connection in the entry `reserved` for it in its slot's `Parking`.
#[cold]
fn park_in<T: Transport>(
    reserved: Reserved,
    stream: T,
    slot: Slot,
    peer: Option<SocketAddr>,
    http2: Option<crate::h2::Rested>,
) {
    let parking = slot.parking().expect("parks only with a Parking").clone();
    // The `Parking` of `serve` holds TCP streams, that of `serve_tls` TLS
    // ones: the connection's stream is one of them.
    let any = parking.clone().into_any();
    let mut stream = Some(stream);
    let held: &mut dyn std::any::Any = &mut stream;
    if let (Some(p), Some(tcp)) = (
        any.downcast_ref::<Parking<TcpStream>>(),
        held.downcast_mut::<Option<TcpStream>>(),
    ) {
        if let Some(tcp) = tcp.take() {
            p.park(reserved, tcp, slot, peer, http2);
            return;
        }
    }
    #[cfg(feature = "tls")]
    if let (Some(p), Some(tls)) = (
        any.downcast_ref::<Parking<giong_tls::TlsStream>>(),
        held.downcast_mut::<Option<giong_tls::TlsStream>>(),
    ) {
        if let Some(tls) = tls.take() {
            p.park(reserved, tls, slot, peer, http2);
            return;
        }
    }
    #[cfg(all(feature = "rescue", target_os = "linux"))]
    if let (Some(p), Some(shared)) = (
        any.downcast_ref::<Parking<crate::rescue::Parked>>(),
        held.downcast_mut::<Option<crate::rescue::Shared>>(),
    ) {
        if let Some(shared) = shared.take() {
            // (The connection's link has the address.)
            p.park(
                reserved,
                crate::rescue::Parked::new(shared),
                slot,
                None,
                None,
            );
            return;
        }
    }
    // Not reached: a `Parking` holds the streams of its accept loop.
    parking.unreserve(reserved);
}

/// A buffer that held `.1` bytes before what was just received.
struct Onto(Vec<u8>, usize);

impl Deref for Onto {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.0[self.1..]
    }
}

/// What is left to receive of a request's body.
enum Wait {
    /// The rest of a chunked body, decoded so far by this decoder.
    Chunked(Decoder),
    /// Until the read buffer holds this many bytes of body.
    Length(usize),
}

/// What a connection waiting for its next request does once idle for
/// `cfg.park_after` (see [`Conn::idle_mode`]).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Idle {
    /// Nothing: it waits until its deadline.
    Wait,
    /// It parks (see `Parking`).
    Park,
    /// It tells its stream (`Transport::idle`), then waits on.
    Rest,
}

/// Whether `T` is a TLS stream of `serve_tls`, whose record keys can go back
/// while its connection is idle (`Transport::idle`).
#[cfg(feature = "tls")]
#[inline(always)]
pub(crate) fn is_tls<T: 'static>() -> bool {
    std::any::TypeId::of::<T>() == std::any::TypeId::of::<giong_tls::TlsStream>()
}

#[cfg(not(feature = "tls"))]
#[inline(always)]
#[allow(clippy::extra_unused_type_parameters)] // the same signature as with `tls`
pub(crate) fn is_tls<T: 'static>() -> bool {
    false
}

/// Whether `T` is a connection of `serve` with `Server::rescue_after`, on
/// the worker that accepted it (`crate::rescue::Shared`).
#[cfg(all(feature = "rescue", target_os = "linux"))]
#[inline(always)]
fn is_shared<T: 'static>() -> bool {
    std::any::TypeId::of::<T>() == std::any::TypeId::of::<crate::rescue::Shared>()
}

#[cfg(not(all(feature = "rescue", target_os = "linux")))]
#[inline(always)]
#[allow(clippy::extra_unused_type_parameters)] // the same signature as with `rescue`
fn is_shared<T: 'static>() -> bool {
    false
}

/// The park time of `Conn::recv_until` has come (`mode` is `Idle::Rest` or
/// `Idle::Park`): the stream is told it is idle, the wait goes on to the
/// idle timeout, and a connection that may park polls its receive once more
/// with the waker of an entry reserved in its slot's `Parking`, ending the
/// wait (`Waited::Park`) unless that receives something. Out of line, so
/// that the request path keeps no room for it.
#[cold]
#[inline(never)]
fn went_idle<T: Transport, F: Future<Output = io::Result<T::Chunk>>>(
    mode: &mut Idle,
    deadline: &mut Instant,
    cfg: &Config,
    stream: &T,
    slot: &Option<Slot>,
    recv: Pin<&mut F>,
) -> Option<Waited<T::Chunk>> {
    // Not idle for that long if another worker answered on the connection
    // meanwhile (`rescue_after`), or is answering: the park time counts
    // from then, as it does from an answer of the connection's own worker.
    #[cfg(all(feature = "rescue", target_os = "linux"))]
    if let Some(answered) = stream.answered_elsewhere() {
        *deadline = answered + cfg.park_after;
        return None;
    }
    let parks = *mode == Idle::Park;
    *mode = Idle::Wait;
    *deadline += cfg.idle_timeout - cfg.park_after;
    // A TLS stream gives back its record keys, parked or not (nothing for a
    // TCP one).
    stream.idle();
    let parking = slot.as_ref().and_then(Slot::parking).filter(|_| parks)?;
    let (reserved, waker) = parking.reserve(*deadline);
    let mut cx = Context::from_waker(&waker);
    Some(match recv.poll(&mut cx) {
        Poll::Ready(received) => {
            parking.unreserve(reserved);
            Waited::Received(received)
        }
        Poll::Pending => Waited::Park(reserved),
    })
}

/// How [`Conn::recv_until`] ended.
enum Waited<C> {
    Received(io::Result<C>),
    TimedOut,
    /// Idle for `Server::park_idle_after`: the socket's receive now wakes
    /// the entry reserved for the connection in its slot's `Parking`.
    Park(Reserved),
}

/// Why a connection stops reading requests.
enum End {
    /// Close without a response: end of stream, idle timeout, I/O error.
    Close,
    /// Answer with this error status, then close.
    Status(u16),
    /// The connection starts with the HTTP/2 preface: hand it over.
    Http2,
    /// The worker holds as many request bytes as it may
    /// (`max_buffered_request_bytes`): answer `503`, then close.
    Busy,
    /// Idle long enough to park (see `Waited::Park`).
    Park(Reserved),
    /// A connection taken over from another worker (`Transport::RESCUED`)
    /// goes back to it: nothing more to read right now, or a request this
    /// worker leaves to the connection's own (see `crate::rescue`).
    #[cfg(all(feature = "rescue", target_os = "linux"))]
    HandBack,
    /// The handler answered `101`: the connection becomes a WebSocket once
    /// the head is sent.
    #[cfg(feature = "websocket")]
    Upgrade(Box<crate::websocket::Upgrade>),
}

/// How [`Conn::run`] ended, for what follows in the connection's task.
enum Ran {
    /// The connection is done with.
    Done,
    /// The connection is HTTP/2: what has been received of it.
    Http2(Vec<u8>),
    /// The connection parks, in the entry reserved for it.
    Park(Reserved),
    /// The connection is a WebSocket: its upgrade, and what has been
    /// received after the upgrade request.
    #[cfg(feature = "websocket")]
    Upgrade(Box<crate::websocket::Upgrade>, Vec<u8>),
}

/// The answer to a request refused because the worker holds as many
/// request bytes as it may.
fn busy() -> Response {
    Response::new(503)
        .header("retry-after", "1")
        .header("content-type", "text/plain; charset=utf-8")
        .body(
            &b"GIONG-E1120: the server is receiving as many requests as its memory budget \
               allows (max_buffered_request_bytes). Retry later.\n"[..],
        )
}

/// The answer to a request refused because its worker refuses part of its
/// new work (`max_queue_delay`). Out of line: a `Response` built in `run`
/// would be kept in every connection's future.
#[cold]
#[inline(never)]
fn overloaded() -> Response {
    Response::new(503)
        .header("retry-after", "1")
        .header("content-type", "text/plain; charset=utf-8")
        .body(
            &b"GIONG-E1135: the server is overloaded: work waits longer than its \
               max_queue_delay for this worker. Retry later.\n"[..],
        )
}

/// The answer to a request refused because the runtime's memory limit is
/// nearly reached (`giong::Builder::memory_limit`). Out of line, like
/// [`overloaded`].
#[cold]
#[inline(never)]
fn memory_refused() -> Response {
    Response::new(503)
        .header("retry-after", "1")
        .header("content-type", "text/plain; charset=utf-8")
        .body(
            &b"GIONG-E0082: the server is near its memory limit and refuses new work. \
               Retry later.\n"[..],
        )
}

/// A request body read as it arrives (see `Handler::stream_body`).
struct Streamed {
    pipe: Rc<Pipe>,
    chunked: bool,
    /// The announced length, for a body that is not chunked.
    length: u64,
    limit: u64,
    /// The client waits for `100 Continue` before sending the body.
    expect_continue: bool,
}

/// Appends `n` in hexadecimal, as a chunk size.
fn push_hex(out: &mut Vec<u8>, n: usize) {
    let _ = write!(out, "{n:x}");
}

/// Reads `len` bytes of `file` from `offset` in pieces of up to 256 KiB and
/// hands each to `write`: [`Transport::write_all_with_file`] for transports
/// that cannot send from the file itself.
async fn copy_file<W, F>(file: &giong::fs::File, offset: u64, len: u64, write: W) -> io::Result<()>
where
    W: Fn(Vec<u8>) -> F,
    F: Future<Output = (io::Result<()>, Vec<u8>)>,
{
    const PIECE: u64 = 256 * 1024;
    let mut buf = Vec::with_capacity(len.min(PIECE) as usize);
    let (mut at, mut left) = (offset, len);
    while left > 0 {
        let (res, mut b) = file.read_at(buf, at).await;
        let n = match res {
            Ok(0) => {
                return Err(giong::error::Error::new(
                    giong::error::Code::FileTooShort,
                    format!(
                        "the file ended at byte {at}, {left} bytes short of the {len} the \
                         response announced"
                    ),
                    "take the length from the open file (Body::file does), and replace a \
                     file that is being served by renaming a new one over it, not by \
                     rewriting it.",
                )
                .into())
            }
            Ok(n) => (n as u64).min(left),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                buf = b;
                continue;
            }
            Err(e) => return Err(e),
        };
        b.truncate(n as usize);
        let (res, back) = write(b).await;
        res?;
        buf = back;
        at += n;
        left -= n;
    }
    Ok(())
}

/// The head buffer back from a vectored write of `[head, body]`.
fn into_head(mut bufs: Vec<Cow<'static, [u8]>>) -> Vec<u8> {
    match bufs.swap_remove(0) {
        Cow::Owned(head) => head,
        Cow::Borrowed(_) => Vec::new(),
    }
}

/// `piece` between `head` and `end`, for one vectored write. The two are
/// short, and copied: buffers of one kind need no type of their own, and
/// since none of them can change, a write without a copy may take them all.
fn around(head: &[u8], piece: Arc<[u8]>, end: &'static [u8]) -> Vec<Arc<[u8]>> {
    let mut bufs = Vec::with_capacity(3);
    bufs.push(Arc::from(head));
    bufs.push(piece);
    if !end.is_empty() {
        bufs.push(Arc::from(end));
    }
    bufs
}

struct Conn<T> {
    stream: T,
    /// Shared by the connections of the thread (see [`shared_config`]).
    cfg: Rc<SharedConfig>,
    /// The client's address, looked up once per connection.
    peer: Option<SocketAddr>,
    /// Received bytes. Shared with the requests handed to the handler, so it
    /// is only modified in place once those have been dropped.
    buf: Rc<Vec<u8>>,
    /// Where the unparsed data starts in `buf`.
    pos: usize,
    /// How much of the unparsed data has been searched for the end of a head.
    /// While a large body is awaited (`body_into`), how many bytes from `pos`
    /// the read buffer must hold instead: no head is searched for then.
    scanned: usize,
    /// Responses not sent yet.
    out: Vec<u8>,
    /// A large body to send right after `out`, which ends with its head.
    body: Body,
    /// The server is shutting down: answer what arrives, then close.
    closing: bool,
    /// Deadline for the request currently being received. Set before the
    /// first request under `Server::first_request_timeout`, and then the
    /// only time it is set while the connection waits with nothing
    /// received (see `read_more`).
    deadline: Option<Instant>,
    /// `deadline` is `first_request_timeout`'s, which ends with the first
    /// head: the body then has `request_timeout`.
    head_deadline: bool,
    /// The timeout of the wait for a request, and the shutdown signal, armed
    /// once for the connection rather than once per wait (see `recv_until`).
    alarm: Cell<Alarm>,
    /// Nothing has been parsed yet: the connection may still turn out to be
    /// HTTP/2 with prior knowledge.
    first: bool,
    /// A large body is awaited: `read_more` receives it straight into the
    /// read buffer, until the buffer holds `scanned` bytes from `pos`. (A
    /// flag beside the others, and a field that is idle meanwhile, so that
    /// no connection grows.)
    body_into: bool,
    /// What the unparsed data and the body being decoded hold against the
    /// worker's budget for requests (see `budget`).
    charge: Charge,
    /// Where the requests followed while request tracing is on (see
    /// `giong::observe::RequestTrace`) are kept, in the worker's `TRACES`:
    /// its index plus one, 0 for none. Kept there and not in the connection,
    /// so that tracing does not make idle connections larger (this fits in
    /// what the connection's layout leaves free).
    traces: TracesAt,
    /// The connection's place under `max_connections`, given back when the
    /// connection is dropped. Declared last, so that the stream is closed
    /// first.
    _slot: Option<Slot>,
}

/// See `Conn::traces`.
#[derive(Default)]
struct Traces {
    /// The request being received or answered. Its handler's wrapper
    /// (`Caught`) holds it while the handler runs.
    current: Option<Box<RequestTrace>>,
    /// Requests answered whose answers are in `out`, finished once it is
    /// written.
    answered: Vec<RequestTrace>,
}

thread_local! {
    /// The worker's `Traces`, by connection (see `Conn::traces`); `None`
    /// marks a free entry, listed in `free`.
    static TRACES: RefCell<TraceSlab> = const {
        RefCell::new(TraceSlab {
            entries: Vec::new(),
            free: Vec::new(),
        })
    };
}

struct TraceSlab {
    entries: Vec<Option<Traces>>,
    free: Vec<u32>,
}

/// A new entry in `TRACES`, as `Conn::traces` names it.
fn new_traces() -> u32 {
    TRACES
        .try_with(|slab| {
            let mut slab = slab.borrow_mut();
            if let Some(i) = slab.free.pop() {
                slab.entries[i as usize] = Some(Traces::default());
                return i + 1;
            }
            let Ok(i) = u32::try_from(slab.entries.len()) else {
                return 0;
            };
            if i == u32::MAX {
                return 0;
            }
            slab.entries.push(Some(Traces::default()));
            i + 1
        })
        .unwrap_or(0)
}

/// Runs `f` on the entry `slot` of `TRACES` (not 0).
fn with_traces<R>(slot: u32, f: impl FnOnce(&mut Traces) -> R) -> Option<R> {
    TRACES
        .try_with(|slab| {
            let mut slab = slab.borrow_mut();
            slab.entries
                .get_mut(slot as usize - 1)
                .and_then(Option::as_mut)
                .map(f)
        })
        .ok()
        .flatten()
}

/// Frees the entry `slot` of `TRACES` (not 0). The requests it still
/// follows are dropped, after the slab is released: they count as
/// abandoned.
fn free_traces(slot: u32) {
    let traces = TRACES
        .try_with(|slab| {
            let mut slab = slab.borrow_mut();
            let traces = slab
                .entries
                .get_mut(slot as usize - 1)
                .and_then(Option::take);
            if traces.is_some() {
                slab.free.push(slot - 1);
            }
            traces
        })
        .ok()
        .flatten();
    drop(traces);
}

/// See `Conn::traces`: where a connection's traces are kept in `TRACES`,
/// its index plus one, 0 for none. The entry is freed with this, and not by
/// a `Drop` of the connection, so that a connection handed over to HTTP/2
/// can be taken apart (see `Conn::serve`).
struct TracesAt(u32);

impl Drop for TracesAt {
    fn drop(&mut self) {
        if self.0 != 0 {
            free_traces(self.0);
        }
    }
}

impl<T: Transport> Conn<T> {
    /// Whether the connection is another worker's, taken over by this one
    /// (`Transport::RESCUED`): known when the code is compiled, and never
    /// without the `rescue` feature.
    #[cfg(all(feature = "rescue", target_os = "linux"))]
    const RESCUED: bool = T::RESCUED;
    #[cfg(not(all(feature = "rescue", target_os = "linux")))]
    const RESCUED: bool = false;

    fn new(stream: T, cfg: Rc<SharedConfig>, slot: Option<Slot>) -> Self {
        Self::with_peer(stream, cfg, slot, None)
    }

    /// [`new`](Self::new) for a stream whose client's address is known;
    /// `None` asks the stream.
    fn with_peer(
        stream: T,
        cfg: Rc<SharedConfig>,
        slot: Option<Slot>,
        peer: Option<SocketAddr>,
    ) -> Self {
        Self {
            peer: peer.or_else(|| stream.peer_addr()),
            stream,
            cfg,
            buf: Rc::new(Vec::new()),
            pos: 0,
            scanned: 0,
            out: Vec::new(),
            body: Body::Empty,
            closing: false,
            deadline: None,
            head_deadline: false,
            alarm: Cell::new(Alarm::new()),
            first: true,
            body_into: false,
            charge: Charge::none(),
            traces: TracesAt(0),
            _slot: slot,
        }
    }

    /// Gives the first request until `deadline` for its head
    /// (`Server::first_request_timeout`).
    fn first_request_by(mut self, deadline: Option<Instant>) -> Self {
        self.head_deadline = deadline.is_some();
        self.deadline = deadline;
        self
    }

    /// Starts following a request whose first bytes are in, if it is not
    /// followed yet. Called when `RequestTrace::is_on`.
    #[cold]
    #[inline(never)]
    fn trace_arrival(&mut self) {
        if self.traces.0 != 0 && with_traces(self.traces.0, |t| t.current.is_some()) == Some(true) {
            return;
        }
        if let Some(trace) = RequestTrace::start("http/1.1") {
            if self.traces.0 == 0 {
                self.traces.0 = new_traces();
            }
            if self.traces.0 != 0 {
                with_traces(self.traces.0, |t| t.current = Some(Box::new(trace)));
            }
        }
    }

    /// The trace of the request whose handler is about to be called, taken
    /// out for the handler's wrapper to hold.
    #[cold]
    #[inline(never)]
    fn trace_handler(&mut self) -> Option<Box<RequestTrace>> {
        if self.traces.0 == 0 {
            return None;
        }
        clear_handed_back();
        let mut trace = with_traces(self.traces.0, |t| t.current.take()).flatten()?;
        trace.started();
        Some(trace)
    }

    /// The handler is done with the trace `trace_handler` took.
    #[cold]
    #[inline(never)]
    fn trace_back(&mut self, trace: Option<Box<RequestTrace>>) {
        if let (true, Some(trace)) = (self.traces.0 != 0, trace) {
            with_traces(self.traces.0, |t| t.current = Some(trace));
        }
    }

    /// The handler answered with `status`: the answer goes out with the
    /// next write. The trace is the one given back with `trace_back`, or
    /// else the one its wrapper (`Caught`) just handed back.
    #[cold]
    #[inline(never)]
    fn trace_answered(&mut self, status: u16) {
        let handed = handed_back();
        if self.traces.0 != 0 {
            with_traces(self.traces.0, |t| {
                if let Some(mut trace) = t.current.take().or(handed) {
                    trace.responded(status);
                    t.answered.push(*trace);
                }
            });
        }
    }

    /// Everything answered has been written.
    #[inline]
    fn trace_written(&mut self) {
        if self.traces.0 != 0 {
            self.trace_written_slow();
        }
    }

    #[cold]
    #[inline(never)]
    fn trace_written_slow(&mut self) {
        // Finishing a trace does not reach `TRACES`.
        with_traces(self.traces.0, |t| {
            for trace in t.answered.drain(..) {
                trace.finish();
            }
        });
    }

    /// The connection's task.
    ///
    /// The connection lives in this future and [`run`](Self::run) borrows
    /// it there. An `async fn` that took it by value would keep it twice
    /// (the argument, and the variable it is moved into), and every idle
    /// connection would pay for the copy.
    ///
    /// A connection of an accept loop that turns out to be HTTP/2 (the
    /// preface, with prior knowledge) goes on in a task of its own with what
    /// HTTP/2 needs of it, and this one ends: this task is as large as the
    /// HTTP/1.1 state, which HTTP/2 has no use for.
    fn serve<H: Handler>(self, handler: Rc<H>) -> impl Future<Output = ()> {
        let mut conn = self;
        async move {
            let ran = conn.run(&*handler).await;
            if Self::RESCUED {
                // Handed back, or closed: never another protocol's.
                return;
            }
            match ran {
                Ran::Done => {}
                Ran::Http2(input) => conn.hand_over_to_h2(handler, input),
                Ran::Park(reserved) => conn.park(reserved),
                #[cfg(feature = "websocket")]
                Ran::Upgrade(upgrade, input) => {
                    if let Some(serving) = conn.hand_over_to_websocket(*upgrade, input) {
                        let _ = serving.await;
                    }
                }
            }
        }
    }

    /// A connection that parked, served again (see [`Parking`]). If it
    /// parked before it received anything, what comes now is its first
    /// request, or the preface of HTTP/2.
    /// `received`: bytes that arrived for it and that its stream does not
    /// hold (a connection handed over from another process), read first.
    fn revived(mut self, received: Vec<u8>) -> Self {
        self.first = false;
        if let Some(slot) = &self._slot {
            self.first = !slot.ready.get();
            slot.allow_idle();
        }
        if !received.is_empty() {
            self.append(&received);
        }
        self
    }

    /// Whether the connection's accept loop hands its connections to a new
    /// process at this shutdown (see `crate::handoff`).
    #[cold]
    fn hands_over(&self) -> bool {
        #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
        return self
            ._slot
            .as_ref()
            .and_then(Slot::parking)
            .is_some_and(|p| p.hands_over());
        #[cfg(not(all(feature = "unstable-handoff", target_os = "linux")))]
        false
    }

    /// Counts a handler that waits, with `Server::spread_connections`.
    #[inline(always)]
    fn waiting(&self) -> Option<Waiting> {
        if !self.cfg.spread {
            return None;
        }
        Some(self._slot.as_ref()?.spread()?.waiting())
    }

    /// Whether the connection closes after this answer, for its client to
    /// open another one (see `crate::spread`). `waited`: how long the handler
    /// did. Not while the connection has more requests to answer.
    fn closes_to_spread(&self, waited: Duration) -> bool {
        self.pos == self.buf.len()
            && self
                ._slot
                .as_ref()
                .and_then(Slot::spread)
                .is_some_and(|spread| spread.closes(1, waited, || 1))
    }

    /// Hands the socket and the slot to the slot's `Parking`; the task then
    /// ends. Out of line, as `hand_over_to_h2`.
    #[cold]
    #[inline(never)]
    fn park(self, reserved: Reserved) {
        let Conn {
            stream,
            _slot: Some(slot),
            peer,
            ..
        } = self
        else {
            unreachable!("only a connection with a slot parks");
        };
        slot.stay_idle();
        park_in(reserved, stream, slot, peer, None);
    }

    /// Goes on with a WebSocket in a task of its own, sized for it rather
    /// than for HTTP/1.1. A connection of an accept loop keeps its slot in
    /// that task, and this one ends; for any other (`serve_connection`),
    /// the caller waits for the returned task, so that serving the
    /// connection still ends when it closes.
    #[cfg(feature = "websocket")]
    #[cold]
    #[inline(never)]
    fn hand_over_to_websocket(
        self,
        upgrade: crate::websocket::Upgrade,
        input: Vec<u8>,
    ) -> Option<giong::JoinHandle<()>> {
        let Conn {
            stream,
            peer,
            _slot: slot,
            ..
        } = self;
        let detached = slot.is_some();
        if let Some(slot) = &slot {
            slot.stays();
        }
        // A connection other workers could take requests from goes on as
        // the TCP stream it is.
        #[cfg(all(feature = "rescue", target_os = "linux"))]
        let stream = match crate::rescue::plain(stream) {
            Ok(stream) => {
                drop(giong::spawn(crate::websocket::serve(
                    stream, peer, upgrade, input, slot,
                )));
                return None;
            }
            Err(stream) => stream,
        };
        let task = giong::spawn(crate::websocket::serve(stream, peer, upgrade, input, slot));
        if detached {
            drop(task);
            None
        } else {
            Some(task)
        }
    }

    /// Goes on with an accept loop's HTTP/2 connection in a task of its own
    /// (see [`serve`](Self::serve)). Out of line: inline, the spawn made the
    /// connection's future too large to poll from the executor's loop
    /// without a call, which every HTTP/1.1 request paid for.
    #[cold]
    #[inline(never)]
    fn hand_over_to_h2<H: Handler>(self, handler: Rc<H>, input: Vec<u8>) {
        let Conn {
            stream,
            cfg,
            peer,
            _slot: Some(slot),
            ..
        } = self
        else {
            unreachable!("only a connection with a slot is handed over");
        };
        // A connection other workers could take requests from goes on as
        // the TCP stream it is: HTTP/2 is served by the code that serves it
        // on every other TCP connection.
        #[cfg(all(feature = "rescue", target_os = "linux"))]
        let stream = match crate::rescue::plain(stream) {
            Ok(stream) => {
                drop(giong::spawn(serve_h2(
                    stream,
                    cfg,
                    peer,
                    handler,
                    slot,
                    Was::Http1(input),
                )));
                return;
            }
            Err(stream) => stream,
        };
        drop(giong::spawn(serve_h2(
            stream,
            cfg,
            peer,
            handler,
            slot,
            Was::Http1(input),
        )));
    }

    /// Serves the connection's requests until it closes. Returns what has
    /// been received of an HTTP/2 connection, which the caller serves, if
    /// the connection is an accept loop's (it has a slot); any other
    /// connection is served to the end here.
    async fn run<H: Handler>(&mut self, handler: &H) -> Ran {
        // Set when the connection closes with part of a request body unread.
        let mut linger = false;
        // Why the connection stops reading requests. Nothing is awaited
        // inside the `match` on `next_request`: the result it matches on (a
        // request, 200 bytes) would be kept in the connection's future across
        // that `.await`, beside every other state, idle or not.
        let end = loop {
            let (req, streamed) = match self.next_request(handler).await {
                Ok(next) => next,
                Err(end) => break end,
            };
            // What the connection needs from the request, read in a block of
            // its own: a local that has been borrowed is kept in the
            // connection's future across every later `.await`, so `req` must
            // only be moved from here on.
            let (minor, head_only, connect, wants_keep_alive, req) = {
                let req = req;
                let minor = req.head.minor;
                let method = req.method();
                let head_only = method == "HEAD";
                let connect = method == "CONNECT";
                let wants_keep_alive = !req.head.close && (minor == 1 || req.head.keep_alive);
                (minor, head_only, connect, wants_keep_alive, req)
            };

            let traced = self.traces.0 != 0;
            // Only small values cross an `.await` from here on: a local kept
            // across more than one `.await` has its room in every state of
            // this future, waiting for the next request included.
            let delay = self.cfg.max_queue_delay_us;
            // (The last one: how long the handler waited, counted with
            // `Server::spread_connections`.)
            let (resp, body_read, waited) = if crate::memlimit::refusing(self.cfg.memory_exempt) {
                // Refused without running the handler, as below.
                drop(req);
                (memory_refused(), streamed.is_none(), Duration::ZERO)
            } else if delay != 0 && !crate::overload::admit() {
                // Refused without running the handler. A body read in full
                // leaves the connection usable; one still to be read
                // closes it.
                drop(req);
                (overloaded(), streamed.is_none(), Duration::ZERO)
            } else {
                match streamed {
                    None => {
                        // Poll the handler once before deciding what to do with
                        // responses that are waiting: if it answers at once (the
                        // common case), they all go out in one write; if it has
                        // to wait, they go out first.
                        //
                        // The handler's future lives on the heap for the length
                        // of one request. Kept inside the connection's own
                        // future, it would make every connection as large as the
                        // largest handler future (a database query, a call to
                        // another service) even while idle.
                        let made = {
                            let mut trace = if traced { self.trace_handler() } else { None };
                            let made = catching(|| {
                                HeapFuture::with(|| Caught {
                                    fut: handler.call(req),
                                    trace: trace.take(),
                                })
                            });
                            if traced && made.is_err() {
                                self.trace_back(trace);
                            }
                            made
                        };
                        let (answer, waited) = match made {
                            Ok(mut fut) => {
                                let first =
                                    poll_fn(|cx| Poll::Ready(Pin::new(&mut fut).poll(cx))).await;
                                match first {
                                    Poll::Ready(answer) => (answer, Duration::ZERO),
                                    Poll::Pending => {
                                        // Moved whole: matched and left in place,
                                        // it would be kept across the waits.
                                        drop(first);
                                        if self.flush().await.is_err() {
                                            return Ran::Done;
                                        }
                                        let waiting = self.waiting();
                                        let answer = fut.await;
                                        (answer, Waiting::end(waiting))
                                    }
                                }
                            }
                            Err(()) => (Err(()), Duration::ZERO),
                        };
                        match answer {
                            Ok(resp) => (resp, true, waited),
                            // The connection closes after the answer, as after
                            // a body that was not read: requests behind it are
                            // dropped, and the client still reads the `500`.
                            Err(()) => (panicked(), false, waited),
                        }
                    }
                    Some(body) => {
                        // The body may take long to arrive: answers to earlier
                        // requests go out first. On the heap like the handler's
                        // future, so that the rarer streaming paths do not make
                        // every connection larger.
                        let answer = HeapFuture::with(|| async {
                            self.flush().await?;
                            let waiting = self.waiting();
                            let (resp, read) = self.answer_streaming(handler, req, body).await;
                            Ok::<_, End>((resp, read, Waiting::end(waiting)))
                        });
                        match answer.await {
                            Ok(answered) => answered,
                            Err(_) => return Ran::Done,
                        }
                    }
                }
            };
            // What the connection needs of the response, in a block of its
            // own like the request's above: borrowed, `resp` would be kept
            // in the connection's future across every later `.await`.
            let (stream, keep_alive) = {
                let mut resp = resp;
                if traced {
                    self.trace_answered(resp.status());
                }
                // Decided after the handler ran: a shutdown may have begun
                // meanwhile.
                self.closing |= giong::is_shutting_down() && !self.hands_over();
                #[cfg(feature = "websocket")]
                if resp.status() == 101 {
                    match self.take_upgrade(&mut resp, minor, body_read) {
                        Ok(upgrade) => break End::Upgrade(upgrade),
                        Err(refused) => resp = refused,
                    }
                }
                let streams = resp.is_streaming() && resp.sends_body(head_only);
                // Without chunked encoding (HTTP/1.0), a streamed body ends
                // when the connection does.
                // After a 2xx to CONNECT, the client and the proxies on the
                // way take what follows on the connection for a tunnel (RFC
                // 9110, section 9.3.6), which the server has none of: what a
                // proxy in front passes on blindly must not be read as
                // requests it never saw.
                let tunnel = connect && (200..300).contains(&resp.status());
                let keep_alive = wants_keep_alive
                    && !self.closing
                    && body_read
                    && !(streams && minor == 0)
                    && !tunnel
                    && !(self.cfg.spread && self.closes_to_spread(waited));
                self.reserve_out();
                let stream = if streams {
                    resp.write_head(&mut self.out, minor, keep_alive);
                    match resp.take_body() {
                        Body::Stream(body) => Some(body),
                        _ => None,
                    }
                } else if resp.sends_body(head_only)
                    && (resp.body_len() >= SEPARATE_BODY_AT || resp.body_is_file())
                {
                    // Sent from where it is, right after its head.
                    resp.write_head(&mut self.out, minor, keep_alive);
                    self.body = resp.take_body();
                    None
                } else {
                    // A streamed body that is not sent (`HEAD`, 204, 304) is
                    // dropped here, which tells its sender.
                    resp.write_to(&mut self.out, minor, keep_alive, head_only);
                    None
                };
                (stream, keep_alive)
            };
            if let Some(body) = stream {
                if self.write_stream(&body, minor == 1).await.is_err() {
                    return Ran::Done;
                }
            }
            if !keep_alive {
                // A client that sends requests without waiting for answers
                // may have sent more to a connection that closes for the
                // workers' sake.
                linger = !body_read || (wants_keep_alive && self.cfg.spread && !self.closing);
                break End::Close;
            }
            // Nothing may be appended after a separate body: send it now.
            let send_now = self.out.len() >= FLUSH_AT || !matches!(self.body, Body::Empty);
            if send_now && self.flush().await.is_err() {
                return Ran::Done;
            }
        };
        // A connection taken over from another worker goes back to it with
        // what was not answered: a request this worker has no answer for (a
        // malformed one, or one over a limit) is refused by the connection's
        // own worker, which then closes it as it closes any other.
        #[cfg(all(feature = "rescue", target_os = "linux"))]
        if T::RESCUED {
            let end = match end {
                End::Status(_) | End::Busy => End::HandBack,
                end => end,
            };
            return self.end_rescued(end, linger).await;
        }
        match end {
            // Only of a connection taken over, which ended above.
            #[cfg(all(feature = "rescue", target_os = "linux"))]
            End::HandBack => {}
            End::Close => {
                if self.flush().await.is_ok() {
                    if linger {
                        self.lingering_close().await;
                    } else {
                        self.close_write().await;
                    }
                }
            }
            End::Http2 => {
                let input = self.buf[self.pos..].to_vec();
                self.release_read_buffer_all();
                self.charge.shrink_to(0);
                if self._slot.is_some() {
                    return Ran::Http2(input);
                }
                HeapFuture::with(|| {
                    crate::h2::serve(
                        &self.stream,
                        &self.cfg,
                        &self.peer,
                        handler,
                        input,
                        false,
                        None,
                    )
                })
                .await;
            }
            End::Status(_) | End::Busy => {
                self.write_refusal(end);
                if self.flush().await.is_ok() {
                    self.lingering_close().await;
                }
            }
            End::Park(reserved) => return Ran::Park(reserved),
            #[cfg(feature = "websocket")]
            End::Upgrade(upgrade) => {
                if self.flush().await.is_err() {
                    return Ran::Done;
                }
                let input = self.buf[self.pos..].to_vec();
                self.release_read_buffer_all();
                self.charge.shrink_to(0);
                return Ran::Upgrade(upgrade, input);
            }
        }
        Ran::Done
    }

    /// The end of [`run`](Self::run) for a connection taken over from another
    /// worker: it goes back to that worker with what was received and not
    /// answered, or it is closed, which that worker then finds.
    #[cfg(all(feature = "rescue", target_os = "linux"))]
    async fn end_rescued(&mut self, end: End, linger: bool) -> Ran {
        if self.flush().await.is_ok() {
            match end {
                End::Close if linger => self.lingering_close().await,
                End::Close => self.close_write().await,
                _ => self.stream.hand_back(&self.buf[self.pos..]),
            }
        }
        Ran::Done
    }

    /// Takes the WebSocket upgrade out of a `101` and writes its head, or
    /// returns what to answer instead: `503` once a shutdown has begun,
    /// `500` if the `101` is not an upgrade's or cannot be one here
    /// (HTTP/1.0, a body not read). Out of line: only upgrades pay for it.
    #[cfg(feature = "websocket")]
    #[cold]
    #[inline(never)]
    fn take_upgrade(
        &mut self,
        resp: &mut Response,
        minor: u8,
        body_read: bool,
    ) -> Result<Box<crate::websocket::Upgrade>, Response> {
        match resp.take_extension::<crate::websocket::Upgrade>() {
            Some(_) if self.closing => Err(Response::new(503)),
            // Never from a connection taken over from another worker, which
            // goes back to it as an HTTP/1.1 connection.
            Some(upgrade) if minor == 1 && body_read && !Self::RESCUED => {
                self.reserve_out();
                resp.write_upgrade_head(&mut self.out, &upgrade.accept);
                Ok(upgrade)
            }
            _ => Err(panicked()),
        }
    }

    /// Writes the answer to a request that is refused without its handler
    /// (an error status, or `503` for a full budget). Not inline in `run`:
    /// a `Response` there would be kept in every connection's future.
    fn write_refusal(&mut self, end: End) {
        // Nothing more of the request is read: what it holds goes back now
        // rather than after the answer.
        self.release_read_buffer_all();
        self.charge.shrink_to(0);
        self.reserve_out();
        let resp = match end {
            End::Status(status) => Response::new(status),
            _ => busy(),
        };
        resp.write_to(&mut self.out, 1, false, false);
    }

    /// Runs the handler of a request whose body it reads as a stream, while
    /// the connection reads the body into the stream. Returns the response,
    /// and whether the body was read to its end: only then can another
    /// request follow on the connection.
    async fn answer_streaming<H: Handler>(
        &mut self,
        handler: &H,
        req: Request,
        body: Streamed,
    ) -> (Response, bool) {
        let mut pumped = None;
        // Out of the connection, which the pump borrows, while the handler
        // runs.
        let trace = self.trace_handler();
        let traced = trace.is_some();
        let answer = match catching(|| handler.call(req)) {
            Ok(fut) => {
                let mut pump = pin!(self.pump(&body));
                let mut fut = pin!(Caught { fut, trace });
                poll_fn(|cx| {
                    let mut rounds = PUMP_ROUNDS;
                    loop {
                        if pumped.is_none() {
                            if let Poll::Ready(result) = pump.as_mut().poll(cx) {
                                pumped = Some(result);
                            }
                        }
                        let taken = body.pipe.taken();
                        let answer = fut.as_mut().poll(cx);
                        rounds -= 1;
                        if answer.is_ready() || rounds == 0 || body.pipe.taken() == taken {
                            return answer;
                        }
                    }
                })
                .await
            }
            Err(()) => {
                self.trace_back(trace);
                Err(())
            }
        };
        if traced {
            self.trace_back(handed_back());
        }
        // If the handler answered first, nothing reads the rest of the body;
        // a stream it kept says so. (The first end counts.)
        body.pipe.finish(Err(Failure::Abandoned));
        match answer {
            Ok(resp) => (resp, pumped == Some(Ok(()))),
            // The rest of the body is not read, so the connection closes.
            Err(()) => (panicked(), false),
        }
    }

    /// Reads a streamed request body into its pipe, piece by piece, from
    /// the moment the handler first asks for it.
    async fn pump(&mut self, body: &Streamed) -> Result<(), Failure> {
        body.pipe.asked().await;
        let result = if body.chunked {
            match self.pump_chunked(body).await {
                Ok(trailers) => {
                    body.pipe.finish_with(Ok(()), Some(trailers));
                    return Ok(());
                }
                Err(failure) => Err(failure),
            }
        } else {
            self.pump_length(body).await
        };
        body.pipe.finish(result);
        result
    }

    async fn pump_length(&mut self, body: &Streamed) -> Result<(), Failure> {
        let mut left = body.length;
        // What arrived with the head, which counts for `min_body_rate` as
        // what arrives later does.
        let have = (self.buf.len() - self.pos).min(usize::try_from(left).unwrap_or(usize::MAX));
        let mut clock = RateClock {
            got: have as u64,
            ..RateClock::default()
        };
        if have > 0 {
            let piece = self.buf[self.pos..self.pos + have].to_vec();
            self.pos += have;
            left -= have as u64;
            body.pipe.put(piece).await;
        }
        if left > 0 {
            self.continue_body(body).await?;
        }
        let mut direct = T::RECEIVES_INTO.is_some() && have >= DIRECT_AT;
        let spare = T::RECEIVES_INTO.unwrap_or(0);
        while left > 0 {
            if direct && left >= RECV_INTO_AT as u64 {
                // At most `left`: the next request stays in the socket.
                let room = usize::try_from(left).map_or(DIRECT_PIECE, |n| n.min(DIRECT_PIECE));
                let mut piece = self
                    .recv_body_onto(Vec::with_capacity(room + spare), &mut clock)
                    .await?;
                direct = piece.len() >= DIRECT_AT;
                let n = usize::try_from(left).map_or(piece.len(), |left| left.min(piece.len()));
                if n < piece.len() {
                    // The start of the next request: a buffer may have more
                    // room than was asked for, and the transport fill it.
                    self.append(&piece[n..]);
                    piece.truncate(n);
                }
                if n < room / 2 {
                    // The handler may keep it.
                    piece.shrink_to_fit();
                }
                left -= n as u64;
                body.pipe.put(piece).await;
                continue;
            }
            let chunk = self.recv_body(&mut clock, self.stream.recv()).await?;
            direct = T::RECEIVES_INTO.is_some() && chunk.len() >= DIRECT_AT;
            let n = usize::try_from(left).map_or(chunk.len(), |left| left.min(chunk.len()));
            let piece = chunk[..n].to_vec();
            if n < chunk.len() {
                // The start of the next request.
                self.append(&chunk[n..]);
            }
            drop(chunk);
            left -= n as u64;
            body.pipe.put(piece).await;
        }
        Ok(())
    }

    async fn pump_chunked(&mut self, body: &Streamed) -> Result<Trailers, Failure> {
        let mut decoder = Decoder::new(usize::try_from(body.limit).unwrap_or(usize::MAX));
        // What arrived with the head, then what follows, less what the
        // decoder has read.
        let mut input = self.buf[self.pos..].to_vec();
        self.pos = self.buf.len();
        let mut waited = false;
        // What arrived with the head counts for `min_body_rate` as what
        // arrives later does: every byte of the chunked body, framing too.
        let mut clock = RateClock {
            got: input.len() as u64,
            ..RateClock::default()
        };
        let mut direct = false;
        loop {
            // As much as it can hold: growing it chunk by chunk copies it.
            decoder.body.reserve_exact(input.len());
            let progress = decoder.feed(&input);
            let piece = mem::take(&mut decoder.body);
            if !piece.is_empty() {
                body.pipe.put(piece).await;
            }
            match progress {
                Ok(Progress::Done(used)) => {
                    if used < input.len() {
                        // The start of the next request.
                        self.append(&input[used..]);
                    }
                    return Ok(decoder.trailers.take().map(|t| *t).unwrap_or_default());
                }
                Ok(Progress::NeedMore) => {
                    input.drain(..decoder.consume());
                    if !waited {
                        waited = true;
                        self.continue_body(body).await?;
                    }
                    let had = input.len();
                    if direct {
                        input.reserve(DIRECT_PIECE + T::RECEIVES_INTO.unwrap_or(0));
                        input = self.recv_body_onto(input, &mut clock).await?;
                    } else {
                        // Without a buffer while it waits for a slow client.
                        input.shrink_to_fit();
                        let chunk = self.recv_body(&mut clock, self.stream.recv()).await?;
                        input.extend_from_slice(&chunk);
                    }
                    direct = T::RECEIVES_INTO.is_some() && input.len() - had >= DIRECT_AT;
                }
                Err(413) => return Err(Failure::TooLarge(body.limit)),
                Err(_) => return Err(Failure::Malformed),
            }
        }
    }

    /// Answers `Expect: 100-continue` before waiting for a streamed body.
    async fn continue_body(&mut self, body: &Streamed) -> Result<(), Failure> {
        if body.expect_continue {
            self.reserve_out();
            self.out.extend_from_slice(b"HTTP/1.1 100 Continue\r\n\r\n");
            self.flush().await.map_err(|_| Failure::Cut)?;
        }
        Ok(())
    }

    /// The next piece of a streamed request body, received at the end of
    /// `buf` rather than copied there out of the runtime's receive buffers;
    /// otherwise as [`recv_body`](Self::recv_body).
    async fn recv_body_onto(
        &self,
        buf: Vec<u8>,
        clock: &mut RateClock,
    ) -> Result<Vec<u8>, Failure> {
        let had = buf.len();
        let received = async {
            let (res, buf) = self.stream.recv_into(buf).await;
            res.map(|_| Onto(buf, had))
        };
        Ok(self.recv_body(clock, received).await?.0)
    }

    /// What `receive` returns, the next piece of a streamed request body,
    /// within the request timeout, and within `min_body_rate` when it is on
    /// (`clock` counts what the body has received and waited for).
    async fn recv_body<B: Deref<Target = [u8]>>(
        &self,
        clock: &mut RateClock,
        receive: impl Future<Output = io::Result<B>>,
    ) -> Result<B, Failure> {
        if crate::memlimit::pausing(self.cfg.memory_exempt) {
            let deadline = Instant::now() + self.cfg.request_timeout;
            if Box::pin(self.pause_for_memory(deadline)).await.is_err() {
                return Err(Failure::Cut);
            }
        }
        let rate = self.cfg.min_body_rate;
        if !rate.is_on() {
            return match timeout(self.cfg.request_timeout, receive).await {
                Ok(Ok(chunk)) if !chunk.is_empty() => Ok(chunk),
                _ => Err(Failure::Cut),
            };
        }
        let (wait, by_rate) = rate.wait(clock, self.cfg.request_timeout);
        let start = Instant::now();
        let received = timeout(wait, receive).await;
        let now = Instant::now();
        clock.waited += now - start;
        match received {
            Ok(Ok(chunk)) if !chunk.is_empty() => {
                clock.got += chunk.len() as u64;
                Ok(chunk)
            }
            Err(_) if by_rate => Err(Failure::TooSlow(rate.per_sec)),
            _ => Err(Failure::Cut),
        }
    }

    /// Writes a streamed response body as its producer sends it, after the
    /// head that is in `out`: each piece as a chunk (as it is, for HTTP/1.0),
    /// written as soon as it arrives. `Err` if the client stopped reading
    /// or the producer aborted: the connection then closes without ending
    /// the body, so the client can tell it is incomplete.
    ///
    /// Part of every connection's future, so it keeps little across its waits
    /// (and is not an `async fn`, which keeps its arguments twice).
    #[allow(clippy::manual_async_fn)]
    fn write_stream<'a>(
        &'a mut self,
        body: &'a StreamBody,
        chunked: bool,
    ) -> impl Future<Output = Result<(), End>> + 'a {
        async move {
            // A large piece went out without the CRLF that ends its chunk.
            let mut open = false;
            // How often more small pieces may still be waited for before the
            // next write, plus one; 0 once the producer had none ready. A
            // guess at first.
            let mut gather = GATHER_ROUNDS + 1;
            loop {
                let mut waiting = body.is_waiting();
                if waiting
                    && gather > 1
                    && !self.out.is_empty()
                    && self.out.len() < FLUSH_AT
                    && matches!(self.body, Body::Empty)
                {
                    // Taking the last piece woke the producer: it runs before
                    // what there is goes out, so that a producer that is
                    // always ready costs a write per `FLUSH_AT`, not one per
                    // piece.
                    giong::yield_now().await;
                    waiting = body.is_waiting();
                    gather = if waiting { 0 } else { gather - 1 };
                }
                if waiting && self.buf.capacity() != 0 {
                    self.release_read_buffer();
                }
                // Nothing more yet: what there is goes out now. And nothing may
                // be appended after a separate body.
                if waiting || self.out.len() >= FLUSH_AT || !matches!(self.body, Body::Empty) {
                    self.flush().await?;
                    // A producer that kept up still does; one that did not
                    // does now if it sent a piece during the write.
                    if gather > 0 || !body.is_waiting() {
                        gather = GATHER_ROUNDS + 1;
                    }
                }
                // The next piece may be minutes away: neither buffer is kept.
                if body.is_waiting() {
                    give_buffer(mem::take(&mut self.out));
                }
                let next = poll_fn(|cx| body.poll_next(cx.waker())).await;
                self.reserve_out();
                if open {
                    self.out.extend_from_slice(b"\r\n");
                    open = false;
                }
                match next {
                    Next::Piece(piece) => {
                        if chunked {
                            push_hex(&mut self.out, piece.len());
                            self.out.extend_from_slice(b"\r\n");
                        }
                        match piece {
                            // Sent from where they are.
                            Piece::Owned(piece) if piece.len() >= SEPARATE_BODY_AT => {
                                self.body = Body::Owned(piece);
                                open = chunked;
                            }
                            Piece::Shared(piece) if piece.len() >= SHARED_PIECE_AT => {
                                // With the CRLF that ends the chunk: some clients
                                // hold a chunk back until they have it.
                                let end: &[u8] = if chunked { b"\r\n" } else { b"" };
                                self.flush_shared(piece, end).await?;
                            }
                            piece => {
                                self.out.extend_from_slice(&piece);
                                if chunked {
                                    self.out.extend_from_slice(b"\r\n");
                                }
                            }
                        }
                    }
                    Next::End(trailers) => {
                        if chunked {
                            self.out.extend_from_slice(b"0\r\n");
                            if let Some(trailers) = trailers {
                                trailers.write_lines(&mut self.out);
                            }
                            self.out.extend_from_slice(b"\r\n");
                        }
                        return Ok(());
                    }
                    Next::Aborted => {
                        let _ = self.flush().await;
                        return Err(End::Close);
                    }
                }
            }
        }
    }

    /// Receives and parses the next request, body included, unless the
    /// handler reads the body as a stream: the second value then says how.
    async fn next_request<H: Handler>(
        &mut self,
        handler: &H,
    ) -> Result<(Request, Option<Streamed>), End> {
        let mut blank_lines = 0;
        let mut head = loop {
            // Empty lines before a request line are ignored (RFC 9112 §2.2).
            while self.buf[self.pos..].starts_with(b"\r\n") {
                self.pos += 2;
                self.scanned = 0;
                blank_lines += 1;
            }
            // Not the connection's first bytes if another worker answered a
            // request on it before, and not its first request: this one
            // has `request_timeout` from its first bytes, not what is left
            // of `first_request_timeout`.
            #[cfg(all(feature = "rescue", target_os = "linux"))]
            if self.first && self.stream.served_elsewhere() {
                self.first = false;
                if self.head_deadline {
                    self.head_deadline = false;
                    self.deadline = None;
                }
            }
            let data = &self.buf[self.pos..];
            if self.first && self.cfg.http2 && self.cfg.http2_prior_knowledge && !data.is_empty() {
                // HTTP/2 with prior knowledge: the preface, before anything
                // else was sent on the connection.
                let n = data.len().min(PREFACE.len());
                if data[..n] == PREFACE[..n] {
                    #[cfg(all(feature = "rescue", target_os = "linux"))]
                    if T::RESCUED {
                        // HTTP/2 is its own worker's to serve.
                        return Err(End::HandBack);
                    }
                    if n == PREFACE.len() {
                        return Err(End::Http2);
                    }
                    self.read_more(false).await?;
                    continue;
                }
                self.first = false;
            }
            let data = if !data.is_empty() && RequestTrace::is_on() {
                self.trace_arrival();
                &self.buf[self.pos..]
            } else {
                data
            };
            if let Some(end) = find_head_end(data, self.scanned) {
                if end > self.cfg.max_head_size {
                    return Err(End::Status(431));
                }
                break parse_head(&data[..end]).map_err(End::Status)?;
            }
            if data.len() > self.cfg.max_head_size {
                return Err(End::Status(431));
            }
            // The terminator may straddle the next read.
            self.scanned = data.len().saturating_sub(3);
            // A client may end a body with a stray CRLF and then go quiet, so
            // a blank line or two still leave the connection idle. More start
            // the request timeout: otherwise a CRLF every minute would hold
            // the connection open for ever.
            let idle = data.is_empty() && blank_lines <= IDLE_BLANK_LINES;
            self.read_more(idle).await?;
        };
        if self.head_deadline {
            // The first request's head is in within `first_request_timeout`;
            // its body gets `request_timeout`, as any other.
            self.head_deadline = false;
            self.deadline = None;
        }

        if head.chunked || head.content_length.is_some_and(|len| len > 0) {
            let start = self.pos + head.len;
            let mut req = Request {
                buf: self.buf.clone(),
                start: self.pos,
                head,
                body: BodyBytes::InBuffer(start..start),
                peer: self.peer,
                charge: Charge::none(),
                early_data: false,
            };
            let stream_body =
                catching(|| handler.stream_body(&req)).map_err(|()| End::Status(500))?;
            match stream_body {
                // A body read as it arrives is waited for: by the
                // connection's own worker.
                #[cfg(all(feature = "rescue", target_os = "linux"))]
                Some(_) if T::RESCUED => return Err(End::HandBack),
                Some(limit) => {
                    let length = req.head.content_length;
                    if length.is_some_and(|len| len > limit) {
                        return Err(End::Status(413));
                    }
                    let pipe = Rc::new(Pipe::new(length));
                    let streamed = Streamed {
                        pipe: pipe.clone(),
                        chunked: req.head.chunked,
                        length: length.unwrap_or(0),
                        limit,
                        expect_continue: req.head.expect_continue && req.head.minor == 1,
                    };
                    req.body = BodyBytes::Stream(pipe);
                    // The body is the pump's to read from here.
                    self.pos += req.head.len;
                    self.scanned = 0;
                    self.deadline = None;
                    self.settle();
                    return Ok((req, Some(streamed)));
                }
                None => head = req.head,
            }
        }

        // The body, if there is none or all of it is in the read buffer;
        // otherwise what is left to receive.
        let at_hand = if head.chunked {
            let mut decoder = Decoder::new(self.cfg.max_body_size);
            let data = &self.buf[self.pos + head.len..];
            // The decoded body is held as well as the bytes it came from.
            let progress = decoder.feed(data).map_err(End::Status)?;
            self.account(decoder.body.len())?;
            match progress {
                Progress::Done(used) => Ok((BodyBytes::Decoded(decoder.body), head.len + used)),
                Progress::NeedMore => Err(Wait::Chunked(decoder)),
            }
        } else {
            let len = head.content_length.unwrap_or(0);
            if len > self.cfg.max_body_size as u64 {
                return Err(End::Status(413));
            }
            let len = len as usize;
            // Refused before the body is read (and before `100 Continue`)
            // if it cannot fit in the worker's budget.
            self.admit(head.len + len)?;
            if self.buf.len() - self.pos - head.len < len {
                Err(Wait::Length(len))
            } else {
                let start = self.pos + head.len;
                Ok((BodyBytes::InBuffer(start..start + len), head.len + len))
            }
        };
        // A body still on its way is received in a future on the heap: its
        // states (the decoder of a chunked body above all) would otherwise
        // be kept in every connection's future, idle or not.
        let (body, total) = match at_hand {
            Ok(at_hand) => at_hand,
            Err(wait) => HeapFuture::with(|| self.read_body(&head, wait)).await?,
        };

        // What the request holds goes with it, and is given back when the
        // handler drops it; the connection keeps the share of whatever
        // follows it in the buffer.
        let charge = if self.charge.bytes() == 0 {
            // A request within `FREE`: the usual case, and nothing to work out.
            Charge::none()
        } else {
            let rest = self.buf.len() - self.pos - total;
            self.charge.split_off(rest.saturating_sub(FREE) as u64)
        };
        let req = Request {
            buf: self.buf.clone(),
            start: self.pos,
            head,
            body,
            peer: self.peer,
            charge,
            early_data: false,
        };
        #[cfg(all(feature = "rescue", target_os = "linux"))]
        if T::RESCUED && req.header("upgrade").is_some() {
            // A connection that may become something else (a WebSocket)
            // stays with its own worker.
            return Err(End::HandBack);
        }
        self.pos += total;
        self.scanned = 0;
        self.deadline = None;
        Ok((req, None))
    }

    /// Receives the rest of the body of the request whose head is `head`,
    /// from where `next_request` left it (`wait`).
    async fn read_body(&mut self, head: &Head, wait: Wait) -> Result<(BodyBytes, usize), End> {
        let mut interim_sent = false;
        let len = match wait {
            Wait::Chunked(mut decoder) => loop {
                self.send_continue(head, &mut interim_sent);
                if T::RECEIVES_INTO.is_some() && decoder.body.len() >= RECV_INTO_AT {
                    // A large body: received straight into the read buffer
                    // from here on, whatever arrives next.
                    if let Some(buf) = Rc::get_mut(&mut self.buf) {
                        buf.reserve(DIRECT_PIECE);
                        self.body_into = true;
                        self.scanned = buf.len() - self.pos + 1;
                    }
                }
                self.read_more(false).await?;
                self.body_into = false;
                self.scanned = 0;
                let start = self.pos + head.len;
                let come = self.buf.len() - start;
                let body = &mut decoder.body;
                if body.len() >= RECV_INTO_AT && body.capacity() - body.len() < come {
                    // In steps as large as `recv_body_into`'s, for the same
                    // reason: each may copy the body.
                    let step = body.len().clamp(FIRST_STEP, RESERVE_STEP);
                    let most = self.cfg.max_body_size.saturating_sub(body.len());
                    body.reserve_exact(step.min(most.max(come)));
                }
                let progress = decoder.feed(&self.buf[start..]).map_err(End::Status)?;
                if let Progress::Done(used) = progress {
                    if decoder.body.len() < decoder.body.capacity() / 2 {
                        // The handler may keep it.
                        decoder.body.shrink_to_fit();
                    }
                    self.account(decoder.body.len())?;
                    return Ok((BodyBytes::Decoded(decoder.body), head.len + used));
                }
                // What has been decoded is not kept a second time.
                if let Some(buf) = Rc::get_mut(&mut self.buf) {
                    let used = decoder.consume();
                    buf.drain(start..start + used);
                }
                self.account(decoder.body.len())?;
            },
            Wait::Length(len) => len,
        };
        if len >= RECV_INTO_AT {
            self.body_into = true;
            self.scanned = head.len + len;
        }
        while self.buf.len() - self.pos - head.len < len {
            self.send_continue(head, &mut interim_sent);
            self.read_more(false).await?;
        }
        self.body_into = false;
        let start = self.pos + head.len;
        Ok((BodyBytes::InBuffer(start..start + len), head.len + len))
    }

    /// Receives until the read buffer holds `want` bytes from `pos` (a
    /// request with a large body), straight into the buffer: the body is not
    /// copied out of the runtime's receive buffers. Leaves the buffer as it
    /// is if a handler still holds a request in it; the caller's usual loop
    /// then receives the rest.
    async fn recv_body_into(&mut self, want: usize) -> Result<(), End> {
        let Some(buf) = Rc::get_mut(&mut self.buf) else {
            return Ok(());
        };
        if self.pos > 0 {
            buf.drain(..self.pos);
            self.pos = 0;
        }
        let request_timeout = self.cfg.request_timeout;
        let deadline = *self
            .deadline
            .get_or_insert_with(|| Instant::now() + request_timeout);
        let spare = T::RECEIVES_INTO.unwrap_or(0);
        while self.buf.len() < want {
            if crate::memlimit::pausing(self.cfg.memory_exempt) {
                Box::pin(self.pause_for_memory(deadline)).await?;
            }
            let Some(buf) = Rc::get_mut(&mut self.buf) else {
                return Ok(());
            };
            let mut buf = mem::take(buf);
            // Room for more of the body: as much as has arrived (which the
            // budget charges), at least 1 MiB and at most 8 MiB. A client
            // that announces a large body and sends little is not given room
            // for what it announced. Each step past the first may copy the
            // buffer, so they are not smaller: growing from 64 KiB costs a
            // third of the 1 MiB uploads per second on io_uring.
            if buf.capacity() - buf.len() <= spare {
                let step = buf.len().clamp(FIRST_STEP, RESERVE_STEP);
                let more = (want - buf.len()).min(step) + spare;
                let whole = want - buf.len() + spare;
                if let Some(old) = large::grow(&mut buf, more, whole) {
                    give_buffer(old);
                }
            }
            let left = deadline.saturating_duration_since(Instant::now());
            let (res, back) = match timeout(left, self.stream.recv_into(buf)).await {
                Ok(received) => received,
                Err(_) => return Err(End::Status(408)),
            };
            *Rc::get_mut(&mut self.buf).expect("the read buffer is not shared") = back;
            match res {
                Ok(n) if n > 0 => {}
                // Closed by the peer, or an I/O error.
                _ => return Err(End::Close),
            }
            // Charged as it arrives, like what `read_more` receives: past the
            // worker's budget for requests being received, the connection is
            // refused (`Busy`), so stalled uploads cannot hold more than it.
            self.account(0)?;
        }
        Ok(())
    }

    /// Waits while the runtime's memory limit pauses connections that hold
    /// part of a request (see `crate::memlimit`), until `deadline`. `Err`
    /// if this connection is the one closed to stay under the limit.
    /// [`pause_for_memory`](Self::pause_for_memory) until the request's
    /// deadline, boxed and out of line.
    #[cold]
    #[inline(never)]
    fn pause_here(&mut self) -> Pin<Box<dyn Future<Output = Result<(), End>> + '_>> {
        let request_timeout = self.cfg.request_timeout;
        let deadline = *self
            .deadline
            .get_or_insert_with(|| Instant::now() + request_timeout);
        Box::pin(self.pause_for_memory(deadline))
    }

    async fn pause_for_memory(&self, deadline: Instant) -> Result<(), End> {
        match crate::memlimit::pause(self.buf.capacity() as u64, deadline).await {
            crate::memlimit::Resumed::Go => Ok(()),
            crate::memlimit::Resumed::Cut => Err(End::Close),
        }
    }

    /// Answers `Expect: 100-continue` once, before waiting for the body.
    fn send_continue(&mut self, head: &crate::parse::Head, sent: &mut bool) {
        // A connection taken over from another worker goes back to it for
        // the body, and that worker says to go on.
        if head.expect_continue && head.minor == 1 && !*sent && !Self::RESCUED {
            *sent = true;
            self.reserve_out();
            self.out.extend_from_slice(b"HTTP/1.1 100 Continue\r\n\r\n");
        }
    }

    /// Sends pending responses, then waits for more input. `idle` means that
    /// no part of a request has been received yet.
    async fn read_more(&mut self, idle: bool) -> Result<(), End> {
        if idle {
            // Every request received has been parsed: the read buffer goes
            // back to the pool now rather than after the send, so that the
            // connections of one turn of the event loop share fewer buffers.
            self.release_read_buffer();
        }
        self.flush().await?;
        #[cfg(all(feature = "rescue", target_os = "linux"))]
        if T::RESCUED {
            return self.read_more_rescued();
        }
        if self.body_into && Rc::get_mut(&mut self.buf).is_some() {
            // Boxed, so that it adds nothing to the state every waiting
            // connection keeps.
            return Box::pin(self.recv_body_into(self.scanned)).await;
        }
        let received = if idle {
            if self.closing {
                return Err(End::Close);
            }
            give_buffer(mem::take(&mut self.out));
            // At `max_connections`, the accept loop may shut the reading side
            // of an idle connection down: it then reads the end of its
            // stream here, and closes.
            if let Some(slot) = &self._slot {
                slot.set_idle(true);
            }
            // Nothing of a request has arrived, so a deadline is
            // `first_request_timeout`'s: the connection has sent nothing yet,
            // and is closed without an answer when it passes. Otherwise the
            // idle timeout, from the worker's clock of this turn: never more
            // than the turn has run so far before now.
            // Once it has had a request, a connection of `serve` parks if
            // it is still idle after `cfg.park_after` (see `Parking`): the
            // wait then ends at the park time, and goes on parked until the
            // idle timeout.
            // What a wait that started again counts from: the last request
            // another worker answered.
            #[cfg(all(feature = "rescue", target_os = "linux"))]
            let mut since_elsewhere = None;
            // Once: the wait starts again only for a connection that other
            // workers answered meanwhile (`rescue_after`).
            #[cfg_attr(
                not(all(feature = "rescue", target_os = "linux")),
                allow(clippy::never_loop)
            )]
            let waited = loop {
                let (deadline, mode) = match self.deadline {
                    Some(deadline) => (deadline, Idle::Wait),
                    None => {
                        let mode = self.idle_mode();
                        let wait = if mode == Idle::Wait {
                            self.cfg.idle_timeout
                        } else {
                            self.cfg.park_after
                        };
                        #[cfg(all(feature = "rescue", target_os = "linux"))]
                        let since = since_elsewhere.unwrap_or_else(giong::time::turn_clock);
                        #[cfg(not(all(feature = "rescue", target_os = "linux")))]
                        let since = giong::time::turn_clock();
                        (since + wait, mode)
                    }
                };
                // Shutting down: a request that was already on its way is
                // still answered (with `Connection: close`, as every
                // response once the shutdown has begun), then the
                // connection closes.
                // Nothing received and nothing owed: with `rescue_after`,
                // the connection's next request may be another worker's
                // from here.
                #[cfg(all(feature = "rescue", target_os = "linux"))]
                self.stream.awaits_request();
                let waited = self
                    .recv_until(deadline, Some(self.cfg.shutdown_linger), mode)
                    .await;
                // Not idle for that long if other workers answered requests
                // on it meanwhile: the idle timeout counts from the last of
                // those.
                #[cfg(all(feature = "rescue", target_os = "linux"))]
                if matches!(waited, Waited::TimedOut) {
                    since_elsewhere = self.idle_since_elsewhere();
                    if since_elsewhere.is_some() {
                        continue;
                    }
                }
                break waited;
            };
            if let Some(slot) = &self._slot {
                if matches!(waited, Waited::Received(_)) {
                    slot.set_idle(false);
                } else {
                    slot.end_idle_wait();
                }
            }
            match waited {
                Waited::Received(received) => received,
                Waited::TimedOut => return Err(End::Close),
                // Marked idle again as it parks.
                Waited::Park(reserved) => return Err(End::Park(reserved)),
            }
        } else {
            if crate::memlimit::pausing(self.cfg.memory_exempt) {
                // Out of line, so that it adds nothing to the state every
                // waiting connection keeps.
                self.pause_here().await?;
            }
            let request_timeout = self.cfg.request_timeout;
            let deadline = *self
                .deadline
                .get_or_insert_with(|| Instant::now() + request_timeout);
            // Unlike the wait for a request, the rest of one is not cut
            // short by a shutdown: it is answered.
            match self.recv_until(deadline, None, Idle::Wait).await {
                Waited::Received(received) => received,
                Waited::TimedOut | Waited::Park(_) => return Err(End::Status(408)),
            }
        };
        match received {
            Ok(chunk) if !chunk.is_empty() => {
                if let Some(slot) = &self._slot {
                    slot.serves();
                }
                self.append(&chunk);
                drop(chunk);
                self.account(0)
            }
            // Idle for too long, an I/O error, or closed by the peer.
            _ => Err(End::Close),
        }
    }

    /// The wait for the next request reached its deadline. If other
    /// workers answered requests on the connection meanwhile
    /// (`Transport::answered_elsewhere`), it was idle only since the last
    /// of them: when its wait goes on from, as after a request its own
    /// worker answered. It has had its first request then. `None` if nobody
    /// did, or once a shutdown has begun, which idle connections do not
    /// outlast.
    #[cfg(all(feature = "rescue", target_os = "linux"))]
    #[cold]
    #[inline(never)]
    fn idle_since_elsewhere(&mut self) -> Option<Instant> {
        let answered = self.stream.answered_elsewhere()?;
        if giong::is_shutting_down() {
            return None;
        }
        self.first = false;
        self.head_deadline = false;
        self.deadline = None;
        if let Some(slot) = &self._slot {
            // Idle like any connection that has had a request: one the
            // accept loop may ask to close at `max_connections`. It was
            // refused that before the wait, as one still to be used.
            slot.allow_idle();
            slot.set_idle(true);
        }
        Some(answered)
    }

    /// [`read_more`](Self::read_more) for a connection taken over from
    /// another worker: what the socket holds now, without waiting. With
    /// nothing there, the connection goes back to its worker, which waits
    /// for the rest (of a request too: its first bytes go back with it).
    #[cfg(all(feature = "rescue", target_os = "linux"))]
    #[cold]
    #[inline(never)]
    fn read_more_rescued(&mut self) -> Result<(), End> {
        match self.stream.recv_at_once() {
            Ok(chunk) if !chunk.is_empty() => {
                self.append(&chunk);
                drop(chunk);
                self.account(0)
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Err(End::HandBack),
            // The end of the stream or an error: the connection's worker
            // finds the same, and closes it.
            _ => Err(End::Close),
        }
    }

    /// What the connection does once idle for `cfg.park_after`: a plain
    /// TCP connection of `serve` whose requests are not being traced parks
    /// (see `Parking`), a TLS one of `serve_tls` gives back its record keys
    /// (`Transport::idle`) and goes on waiting.
    #[inline(always)]
    fn idle_mode(&self) -> Idle {
        if self.cfg.park_after.is_zero() {
            Idle::Wait
        } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<TcpStream>()
            || is_shared::<T>()
        {
            if self.traces.0 == 0 {
                Idle::Park
            } else {
                Idle::Wait
            }
        } else if is_tls::<T>() {
            // A TLS connection parks too, its keys given back first; without
            // a `Parking` (see `Server::serve_tls`) the wait goes on, as with
            // `Idle::Rest`.
            if self.traces.0 == 0 {
                Idle::Park
            } else {
                Idle::Rest
            }
        } else {
            Idle::Wait
        }
    }

    /// Receives the next chunk unless `deadline` passes first, with the
    /// connection's alarm: a wait arms no timer and registers no shutdown
    /// waker of its own, and a later deadline than the last wait's costs
    /// nothing in the timer wheel. At a shutdown, the deadline becomes
    /// `linger` from then, or stays (`None`). The alarm stays armed after
    /// the wait (it is dropped with the connection), so between requests
    /// the task may be woken once by an old deadline: every await of the
    /// connection is fine with a spurious wake-up.
    ///
    /// With `Idle::Park`, `deadline` is the park time (`cfg.park_after`): a
    /// wait still going on then parks the connection, unless a shutdown has
    /// begun. With `Idle::Rest` it is the same time, at which the stream is
    /// told it is idle (`Transport::idle`) and the wait goes on to the idle
    /// timeout. Its receive is polled once more with the waker of an entry
    /// reserved in the slot's `Parking`, with the rest of the idle timeout
    /// as its deadline, and unless that receives something, the wait ends
    /// with `Waited::Park`.
    fn recv_until(
        &mut self,
        mut deadline: Instant,
        mut linger: Option<Duration>,
        mut mode: Idle,
    ) -> impl Future<Output = Waited<T::Chunk>> + '_ {
        let stream = &self.stream;
        let recv = stream.recv();
        let alarm = self.alarm.get_mut();
        let slot = &self._slot;
        let cfg = &self.cfg;
        let mut shut = false;
        async move {
            let mut recv = pin!(recv);
            poll_fn(move |cx| {
                // What was received first, before the deadline, as a timeout
                // does, and before a shutdown. The alarm is armed only when
                // there is a wait, and keeps an earlier deadline while input
                // is ready (it then wakes the connection once in vain).
                if let Poll::Ready(received) = recv.as_mut().poll(cx) {
                    return Poll::Ready(Waited::Received(received));
                }
                loop {
                    let rang = if shut {
                        alarm.poll_deadline(deadline, cx)
                    } else {
                        alarm.poll_until(deadline, cx)
                    };
                    match rang {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(Rang::Deadline) if mode != Idle::Wait => {
                            if let Some(waited) = went_idle(
                                &mut mode,
                                &mut deadline,
                                cfg,
                                stream,
                                slot,
                                recv.as_mut(),
                            ) {
                                return Poll::Ready(waited);
                            }
                        }
                        Poll::Ready(Rang::Deadline) => return Poll::Ready(Waited::TimedOut),
                        Poll::Ready(Rang::Shutdown) => {
                            // Handing connections over: an idle one parks
                            // now, to be handed over with the others.
                            #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
                            if linger.is_some()
                                && mode == Idle::Park
                                && slot
                                    .as_ref()
                                    .and_then(Slot::parking)
                                    .is_some_and(|p| p.hands_over())
                            {
                                if let Some(waited) = went_idle(
                                    &mut mode,
                                    &mut deadline,
                                    cfg,
                                    stream,
                                    slot,
                                    recv.as_mut(),
                                ) {
                                    return Poll::Ready(waited);
                                }
                            }
                            mode = Idle::Wait;
                            shut = true;
                            if let Some(linger) = linger.take() {
                                deadline = Instant::now() + linger;
                            }
                        }
                    }
                }
            })
            .await
        }
    }

    /// Adds received bytes to the buffer, dropping what has been consumed.
    fn append(&mut self, chunk: &[u8]) {
        match Rc::get_mut(&mut self.buf) {
            Some(buf) => {
                if self.pos > 0 {
                    buf.drain(..self.pos);
                    self.pos = 0;
                }
                if buf.capacity() == 0 {
                    *buf = take_buffer();
                }
                buf.extend_from_slice(chunk);
            }
            // A handler kept a request alive: leave its buffer alone.
            None => {
                let mut fresh = take_buffer();
                fresh.extend_from_slice(&self.buf[self.pos..]);
                fresh.extend_from_slice(chunk);
                self.buf = Rc::new(fresh);
                self.pos = 0;
            }
        }
    }

    /// Charges the unparsed data, less the first `FREE` bytes, and `extra`
    /// (a body being decoded) against the worker's budget. `Busy` if that
    /// would take the worker past its limit.
    fn account(&mut self, extra: usize) -> Result<(), End> {
        let unparsed = self.buf.len() - self.pos;
        if unparsed <= FREE && extra == 0 {
            return Ok(());
        }
        let held = (unparsed.saturating_sub(FREE) + extra) as u64;
        if held <= self.charge.bytes() {
            return Ok(());
        }
        let limit = self.cfg.buffered_limit();
        if self.charge.grow_to(held, limit) {
            Ok(())
        } else {
            budget::note_refused(limit);
            Err(End::Busy)
        }
    }

    /// Whether a request taking `total` bytes from `pos` can be received:
    /// `413` if it is larger than the worker's whole budget, `Busy` if the
    /// budget cannot take it now. Nothing is charged: bytes are, as they
    /// arrive.
    fn admit(&mut self, total: usize) -> Result<(), End> {
        let held = (total.saturating_sub(FREE)) as u64;
        let Some(more) = held
            .checked_sub(self.charge.bytes())
            .filter(|&more| more > 0)
        else {
            return Ok(());
        };
        let limit = self.cfg.buffered_limit();
        if held > limit {
            return Err(End::Status(413));
        }
        if budget::fits(more, limit) {
            Ok(())
        } else {
            budget::note_refused(limit);
            Err(End::Busy)
        }
    }

    /// Gives back what is charged beyond the unparsed data's share.
    fn settle(&mut self) {
        let held = (self.buf.len() - self.pos).saturating_sub(FREE);
        self.charge.shrink_to(held as u64);
    }

    fn reserve_out(&mut self) {
        if self.out.capacity() == 0 {
            self.out = take_buffer();
        }
    }

    /// Hands the read buffer back, whatever is left in it.
    fn release_read_buffer_all(&mut self) {
        self.pos = self.buf.len();
        self.release_read_buffer();
    }

    /// Hands the read buffer back to the worker's pool if all of it has
    /// been parsed. A handler that still holds a request keeps its copy.
    fn release_read_buffer(&mut self) {
        if self.pos == self.buf.len() {
            match Rc::get_mut(&mut self.buf) {
                Some(buf) => give_buffer(mem::take(buf)),
                None => self.buf = Rc::new(Vec::new()),
            }
            self.pos = 0;
            self.charge.shrink_to(0);
        }
    }

    /// Writes everything in `out`. One send per batch of responses.
    async fn flush(&mut self) -> Result<(), End> {
        if self.out.is_empty() && matches!(self.body, Body::Empty) {
            self.trace_written();
            return Ok(());
        }
        let out = mem::take(&mut self.out);
        // The write timeout counts from the write's last progress, as on
        // HTTP/2 and HTTP/3: a large body to a slow client may take longer
        // than the timeout in all, as long as the client keeps taking it.
        // A body sent from where it is (a file, or 32 KiB and more) is
        // written from the heap: its write futures are the largest, and
        // inline they would make every connection's future larger, idle or
        // not, for the rarer answers.
        //
        // No `match` on the body taken out of `self.body` around the plain
        // write: the value matched would be kept across its `.await` too.
        let wrote = if matches!(self.body, Body::Empty) {
            until_stalled(self, self.stream.write_all(out)).await
        } else {
            let body = mem::take(&mut self.body);
            let conn = &*self;
            match body {
                Body::File(f) => {
                    HeapFuture::with(|| {
                        until_stalled(
                            conn,
                            conn.stream
                                .write_all_with_file(out, &f.file, f.offset, f.len),
                        )
                    })
                    .await
                }
                body => {
                    HeapFuture::with(|| {
                        until_stalled(conn, conn.stream.write_all_with_body(out, body))
                    })
                    .await
                }
            }
        };
        self.wrote(wrote)
    }

    /// Writes everything in `out`, then `piece` from where it is, then `end`.
    /// The piece is let go once it is written. On the heap, as the write of
    /// a large body.
    async fn flush_shared(&mut self, piece: Arc<[u8]>, end: &'static [u8]) -> Result<(), End> {
        let out = mem::take(&mut self.out);
        let conn = &*self;
        let wrote = HeapFuture::with(|| {
            until_stalled(conn, conn.stream.write_all_with_shared(out, piece, end))
        })
        .await;
        self.wrote(wrote)
    }

    /// Keeps the buffer a write handed back, or ends the connection.
    fn wrote(&mut self, wrote: Option<(io::Result<()>, Vec<u8>)>) -> Result<(), End> {
        match wrote {
            Some((Ok(()), mut out)) => {
                out.clear();
                self.out = out;
                self.trace_written();
                Ok(())
            }
            _ => Err(End::Close),
        }
    }

    /// Tells the peer that nothing more will be sent: a FIN, and over TLS a
    /// `close_notify` before it, so that the client can tell a complete
    /// response from a connection that was cut off.
    async fn close_write(&mut self) {
        let _ = timeout(self.cfg.write_timeout, self.stream.close_write()).await;
    }

    /// Closing a socket that still has unread input makes the kernel send a
    /// reset, which can destroy the error response before the client reads it.
    /// So: stop sending, then discard input for a moment.
    async fn lingering_close(&mut self) {
        self.close_write().await;
        let deadline = Instant::now() + ERROR_LINGER;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match timeout(left, self.stream.recv()).await {
                Ok(Ok(chunk)) if !chunk.is_empty() => {}
                _ => return,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::os::unix::net::UnixStream;

    use super::*;

    /// The few bytes an HTTP/2 connection starts with came in a buffer of
    /// their size: kept, thousands of them held the pages of the heap they
    /// lay in, and the next connection got one to read into.
    #[test]
    fn buffers_smaller_than_a_new_one_are_not_kept() {
        while BUFFERS.with(|pool| !pool.borrow().buffers.is_empty()) {
            take_buffer();
        }
        give_buffer(Vec::with_capacity(57));
        assert!(BUFFERS.with(|pool| pool.borrow().buffers.is_empty()));
        assert!(take_buffer().capacity() >= BUFFER_SIZE);
        give_buffer(Vec::with_capacity(BUFFER_SIZE));
        assert_eq!(BUFFERS.with(|pool| pool.borrow().buffers.len()), 1);
    }

    /// A write that is polled again and again while the client takes nothing,
    /// as one is that the kernel refuses for want of memory for sockets: the
    /// kernel's count ends it at the write timeout, not the number of polls.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_write_that_is_only_polled_makes_no_progress() {
        const TIMEOUT: Duration = Duration::from_millis(200);
        giong::block_on(async {
            let listener = giong::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let client = giong::net::TcpStream::connect(addr).await.unwrap();
            let stream = listener.accept().await.unwrap();
            // Before the first byte is acknowledged the count says nothing.
            stream.write_all(b"x".to_vec()).await.0.unwrap();
            assert_eq!(client.recv().await.unwrap()[..], b"x"[..]);
            if std::env::var_os("GIONG_TEST_GVISOR").is_some() {
                // It never says anything there.
                return assert_eq!(stream.acknowledged(), None);
            }

            let server = Server::new().write_timeout(TIMEOUT);
            let conn = Conn::new(stream, shared_config(&server.cfg), None);
            let polls = Cell::new(0);
            let write = async {
                loop {
                    giong::time::sleep(Duration::from_millis(1)).await;
                    polls.set(polls.get() + 1);
                }
            };
            let start = Instant::now();
            let ends = giong::time::timeout(TIMEOUT * 50, until_stalled(&conn, write)).await;
            assert!(
                matches!(ends, Ok(None::<()>)),
                "polled {} times",
                polls.get()
            );
            assert!(start.elapsed() >= TIMEOUT);
            assert!(polls.get() >= 5, "polled {} times", polls.get());
        });
    }

    /// A transport without a count of what the client acknowledged, as every
    /// one is on macOS and in gVisor, and a Unix socket. `taken` stands still.
    struct Uncounted {
        taken: Option<u32>,
    }

    impl Transport for Uncounted {
        type Chunk = Vec<u8>;

        async fn recv(&self) -> io::Result<Vec<u8>> {
            Ok(Vec::new())
        }

        fn taken(&self) -> Option<u32> {
            self.taken
        }

        async fn write_all(&self, buf: Vec<u8>) -> (io::Result<()>, Vec<u8>) {
            (Ok(()), buf)
        }

        async fn close_write(&self) {}

        fn peer_addr(&self) -> Option<SocketAddr> {
            None
        }
    }

    /// Where the system does not say what the client acknowledged, a write
    /// that is polled again moved: a client that takes a long answer slowly
    /// gets it whole. The count of late sends does not tell otherwise. It
    /// stands still while the client takes all there is at once.
    #[test]
    fn without_a_count_a_write_that_is_polled_makes_progress() {
        const TIMEOUT: Duration = Duration::from_secs(1);
        let write_with = |taken| async move {
            let server = Server::new().write_timeout(TIMEOUT);
            let conn = Conn::new(Uncounted { taken }, shared_config(&server.cfg), None);
            let write = async {
                let start = Instant::now();
                while start.elapsed() < TIMEOUT * 5 / 2 {
                    giong::time::sleep(Duration::from_millis(20)).await;
                }
            };
            let ends = until_stalled(&conn, write).await;
            assert!(ends.is_some(), "given up with {taken:?}");
        };
        giong::block_on(async {
            let late = giong::spawn(write_with(Some(7)));
            write_with(None).await;
            late.await.unwrap();
        });
    }

    /// What the client of a [`Scripted`] transport does next.
    enum Step {
        Sends(Vec<u8>),
        /// It sends that in the very poll with which its connection would
        /// park: the one with another waker than its task's.
        SendsAsItParks(Vec<u8>),
        Waits,
    }

    /// An HTTP/2 client that takes its steps, and then closes. The loop it is
    /// served by holds connections like it, but none may get there.
    struct Scripted {
        steps: RefCell<std::vec::IntoIter<Step>>,
        written: Rc<RefCell<Vec<u8>>>,
    }

    impl Scripted {
        fn new(steps: Vec<Step>) -> Self {
            Self {
                steps: RefCell::new(steps.into_iter()),
                written: Rc::default(),
            }
        }

        /// The preface, SETTINGS, that it took the server's, and request 1.
        fn start() -> Vec<u8> {
            let mut start = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
            for flags in [0, 1] {
                start.extend_from_slice(&[0, 0, 0, 4, flags, 0, 0, 0, 0]);
            }
            start.extend_from_slice(&Self::get(1));
            start
        }

        /// GET / of `http://t`, as request `id`.
        fn get(id: u8) -> Vec<u8> {
            vec![0, 0, 6, 1, 5, 0, 0, 0, id, 0x82, 0x86, 0x84, 0x01, 1, b't']
        }
    }

    impl Transport for Scripted {
        type Chunk = Vec<u8>;

        #[allow(clippy::disallowed_methods)] // tells the two wakers of one task apart
        async fn recv(&self) -> io::Result<Vec<u8>> {
            let step = self.steps.borrow_mut().next();
            let late = match step {
                None => return Ok(Vec::new()),
                Some(Step::Sends(bytes)) => return Ok(bytes),
                Some(Step::SendsAsItParks(bytes)) => Some(bytes),
                Some(Step::Waits) => None,
            };
            let mut task: Option<Waker> = None;
            poll_fn(|cx| {
                let task = task.get_or_insert_with(|| cx.waker().clone());
                match &late {
                    Some(bytes) if !cx.waker().will_wake(task) => Poll::Ready(Ok(bytes.clone())),
                    _ => Poll::Pending,
                }
            })
            .await
        }

        async fn write_all(&self, buf: Vec<u8>) -> (io::Result<()>, Vec<u8>) {
            self.written.borrow_mut().extend_from_slice(&buf);
            (Ok(()), buf)
        }

        async fn close_write(&self) {}

        fn peer_addr(&self) -> Option<SocketAddr> {
            Some("[2001:db8::1]:4433".parse().unwrap())
        }
    }

    impl Parkable for Scripted {
        fn parked(&mut self, _: &Waker) {
            panic!("in the loop's list");
        }

        #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
        const KIND: u8 = 0;

        #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
        async fn detach(self) -> Result<crate::handoff::Outgoing, Self> {
            Err(self)
        }

        #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
        fn attach(
            _: std::os::fd::OwnedFd,
            _: crate::handoff::Secret,
        ) -> io::Result<(Self, Vec<u8>)> {
            Err(io::ErrorKind::Unsupported.into())
        }
    }

    /// The place of a connection in a loop that parks those idle for 5 ms.
    async fn parking_place() -> (Slot, Rc<SharedConfig>) {
        let mut slots = Slots::new(1, 0);
        let revive: Revive<Scripted> = Box::new(|_, _, _, _| panic!("never parked"));
        slots.parking = Some(Parking::start(
            Duration::ZERO,
            revive,
            #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
            None,
        ));
        let mut cfg = Server::new().cfg;
        cfg.park_after = Duration::from_millis(5);
        (Rc::new(slots).take(false).await, shared_config(&cfg))
    }

    #[test]
    fn a_request_that_comes_as_its_http2_connection_parks_is_answered() {
        let served = giong::block_on(async {
            let (slot, cfg) = parking_place().await;
            let stream = Scripted::new(vec![
                Step::Sends(Scripted::start()),
                Step::SendsAsItParks(Scripted::get(3)),
            ]);
            let written = stream.written.clone();
            let handler = Rc::new(|_: Request| async { Response::new(204) });
            let conn = serve_h2(stream, cfg, None, handler, slot, Was::Http1(Vec::new()));
            let served = giong::time::timeout(Duration::from_secs(20), conn).await;
            served.expect("the request was lost");
            written.take()
        });
        // The streams of the HEADERS frames.
        let (mut at, mut answered) = (0, Vec::new());
        while let Some(&[a, b, c, kind, _, _, _, _, id]) = served.get(at..at + 9) {
            if kind == 1 {
                answered.push(id);
            }
            at += 9 + u32::from_be_bytes([0, a, b, c]) as usize;
        }
        assert_eq!(answered, [1, 3]);
    }

    /// The place it parks in has room for an IPv4 address only: another one
    /// is asked for again.
    #[test]
    fn an_http2_connection_that_parked_knows_its_ipv6_client() {
        let peers = giong::block_on(async {
            let (slot, cfg) = parking_place().await;
            let (tx, mut rx) = giong::sync::mpsc::unbounded();
            let handler = Rc::new(move |req: Request| {
                tx.send(req.peer_addr()).unwrap();
                async { Response::new(204) }
            });
            let before = Scripted::new(vec![Step::Sends(Scripted::start()), Step::Waits]);
            let peer = before.peer_addr();
            let (place, input) = (Some(&slot), Vec::new());
            let conn = crate::h2::serve(&before, &cfg, &peer, &*handler, input, false, place);
            let served = giong::time::timeout(Duration::from_secs(20), conn).await;
            let (_, rested) = served.expect("it parks").expect("it parks");
            let after = Scripted::new(vec![Step::Sends(Scripted::get(3))]);
            let was = Was::Http2(rested.0.into_inner());
            revive_conn(after, slot, None, was, &cfg, &handler);
            [rx.recv().await, rx.recv().await]
        });
        assert_eq!(peers, [Some("[2001:db8::1]:4433".parse().ok()); 2]);
    }

    /// Nothing but its end, or that it is served again, which it is told of.
    struct Still<const COMES_BACK: bool>(giong::sync::mpsc::UnboundedSender<&'static str>);

    impl<const COMES_BACK: bool> Drop for Still<COMES_BACK> {
        fn drop(&mut self) {
            let _ = self.0.send("closed");
        }
    }

    impl<const COMES_BACK: bool> Parkable for Still<COMES_BACK> {
        const COMES_BACK: bool = COMES_BACK;

        fn parked(&mut self, _: &Waker) {}

        #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
        const KIND: u8 = 0;

        #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
        async fn detach(self) -> Result<crate::handoff::Outgoing, Self> {
            Err(self)
        }

        #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
        fn attach(
            _: std::os::fd::OwnedFd,
            _: crate::handoff::Secret,
        ) -> io::Result<(Self, Vec<u8>)> {
            Err(io::ErrorKind::Unsupported.into())
        }
    }

    /// What becomes of a connection that is parked when its deadline comes.
    async fn at_its_deadline<const COMES_BACK: bool>() -> Option<&'static str> {
        let mut slots = Slots::new(1, 0);
        let revive: Revive<Still<COMES_BACK>> = Box::new(|still, _, _, _| {
            let _ = still.0.send("served again");
        });
        let parking = Parking::start(
            Duration::ZERO,
            revive,
            #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
            None,
        );
        slots.parking = Some(parking.clone());
        let slot = Rc::new(slots).take(false).await;
        let (tx, mut rx) = giong::sync::mpsc::unbounded();
        let (reserved, _) = parking.reserve(giong::time::turn_clock() + Duration::from_millis(5));
        parking.park(reserved, Still(tx), slot, None, None);
        let told = giong::time::timeout(Duration::from_secs(20), rx.recv()).await;
        told.expect("the deadline")
    }

    /// An HTTP/3 connection, whose own idle timeout may be none, is served
    /// again at its deadline, not closed without a word.
    #[test]
    fn a_connection_that_comes_back_does_so_at_its_deadline() {
        giong::block_on(async {
            assert_eq!(at_its_deadline::<true>().await, Some("served again"));
            assert_eq!(at_its_deadline::<false>().await, Some("closed"));
        });
    }

    /// A client that sends `bytes` in pieces of the sizes `sizes` gives, and
    /// a transport that fills the buffer it is given, as sockets do.
    struct Uploads {
        bytes: Vec<u8>,
        at: Cell<usize>,
        random: Cell<u64>,
        written: Rc<RefCell<Vec<u8>>>,
        filled: Rc<Cell<usize>>,
        /// Hands out all that there is room for, whatever `random` says.
        fast: bool,
    }

    fn next(random: &Cell<u64>) -> usize {
        // Xorshift.
        let mut x = random.get();
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        random.set(x);
        (x >> 8) as usize
    }

    impl Uploads {
        fn take(&self, most: usize) -> &[u8] {
            let rest = &self.bytes[self.at.get()..];
            // Fast for a while, then slow for a while.
            let n = match next(&self.random) % 8 {
                _ if self.fast => usize::MAX,
                0 => 1 + next(&self.random) % 40,
                1 | 2 => 1 + next(&self.random) % 9_000,
                _ => 60_000,
            };
            let n = n.min(most).min(rest.len());
            self.at.set(self.at.get() + n);
            &rest[..n]
        }
    }

    impl Transport for Uploads {
        type Chunk = Vec<u8>;

        // Not true, `recv_into` leaves nothing free: what it receives past a
        // body must still not be the handler's.
        const RECEIVES_INTO: Option<usize> = Some(17);

        async fn recv(&self) -> io::Result<Vec<u8>> {
            Ok(self.take(16 * 1024).to_vec())
        }

        async fn recv_into(&self, mut buf: Vec<u8>) -> (io::Result<usize>, Vec<u8>) {
            let room = buf.capacity() - buf.len();
            assert!(room > 0, "nowhere to receive to");
            let came = self.take(room);
            buf.extend_from_slice(came);
            self.filled.set(self.filled.get() + 1);
            (Ok(came.len()), buf)
        }

        async fn write_all(&self, buf: Vec<u8>) -> (io::Result<()>, Vec<u8>) {
            self.written.borrow_mut().extend_from_slice(&buf);
            (Ok(()), buf)
        }

        async fn close_write(&self) {}
    }

    /// Answers with the length of the body and a sum of it, read whole
    /// (`/whole`) or as a stream.
    struct Sums;

    fn sum(all: &[u8]) -> String {
        let sum = all.iter().fold(7u64, |sum, &b| {
            sum.wrapping_mul(31).wrapping_add(u64::from(b))
        });
        format!("[{} {sum:x}]", all.len())
    }

    impl Handler for Sums {
        fn stream_body(&self, req: &Request) -> Option<u64> {
            (req.path() != "/whole").then_some(u64::MAX)
        }

        async fn call(&self, req: Request) -> Response {
            let Some(body) = req.body_stream() else {
                return Response::text(sum(req.body()));
            };
            let mut all = Vec::new();
            while let Some(piece) = body.chunk().await.unwrap() {
                assert!(!piece.is_empty());
                all.extend_from_slice(&piece);
            }
            Response::text(sum(&all))
        }
    }

    /// Bodies of many sizes, announced and in chunks, read whole and as a
    /// stream, one behind the other on one connection, in pieces that end
    /// anywhere: each handler gets its body and no byte of the next request.
    #[test]
    fn bodies_received_in_any_pieces_are_the_ones_sent() {
        let mut filled = 0;
        for seed in 1..=60u64 {
            let random = Cell::new(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
            let (mut bytes, mut expected) = (Vec::new(), Vec::new());
            for _ in 0..8 {
                let most = [30, 5_000, 70_000, 400_000][next(&random) % 4];
                let len = next(&random) % most;
                let body: Vec<u8> = (0..len).map(|i| (i * 7 + i / 251) as u8).collect();
                expected.push(sum(&body));
                let path = ["/whole", "/stream"][next(&random) % 2];
                bytes.extend_from_slice(format!("POST {path} HTTP/1.1\r\nHost: t\r\n").as_bytes());
                if next(&random) % 2 == 0 {
                    bytes.extend_from_slice(format!("Content-Length: {len}\r\n\r\n").as_bytes());
                    bytes.extend_from_slice(&body);
                    continue;
                }
                bytes.extend_from_slice(b"Transfer-Encoding: chunked\r\n\r\n");
                let largest = [20, 2_000, 100_000][next(&random) % 3];
                let mut rest = &body[..];
                while !rest.is_empty() {
                    let n = (1 + next(&random) % largest).min(rest.len());
                    bytes.extend_from_slice(format!("{n:x}\r\n").as_bytes());
                    bytes.extend_from_slice(&rest[..n]);
                    bytes.extend_from_slice(b"\r\n");
                    rest = &rest[n..];
                }
                bytes.extend_from_slice(b"0\r\n\r\n");
            }
            let stream = Uploads {
                bytes,
                at: Cell::new(0),
                random,
                written: Rc::default(),
                filled: Rc::default(),
                fast: false,
            };
            let into = stream.filled.clone();
            assert_eq!(answers(stream), expected, "seed {seed}");
            filled += into.get();
        }
        assert!(filled > 500, "{filled} times straight into the buffer");
    }

    /// What `Sums` answered to each request.
    fn answers(stream: Uploads) -> Vec<String> {
        let written = stream.written.clone();
        giong::block_on(Server::new().serve_connection(stream, Rc::new(Sums)));
        let written = String::from_utf8(written.take()).unwrap();
        written
            .split_inclusive(']')
            .filter_map(|part| part.rfind('[').map(|at| part[at..].to_owned()))
            .collect()
    }

    /// A streamed body whose rest just fits the buffer it is received into,
    /// when that has some bytes more room and the transport fills those too:
    /// they are the next request's, not the handler's.
    #[test]
    fn a_streamed_body_ends_where_it_was_announced_to() {
        // What the first receive brings: the head and the start of the body.
        const FIRST: usize = 16 * 1024;
        for rest in DIRECT_PIECE - 2..DIRECT_PIECE + 20 {
            let head = |len| {
                format!("POST /stream HTTP/1.1\r\nHost: t\r\nContent-Length: {len:07}\r\n\r\n")
            };
            let len = FIRST - head(0).len() + rest;
            let body = vec![b'x'; len];
            let mut bytes = head(len).into_bytes();
            bytes.extend_from_slice(&body);
            bytes.extend_from_slice(head(6).as_bytes());
            bytes.extend_from_slice(b"second");
            let stream = Uploads {
                bytes,
                at: Cell::new(0),
                random: Cell::new(1),
                written: Rc::default(),
                filled: Rc::default(),
                fast: true,
            };
            let expected = [sum(&body), sum(b"second")];
            assert_eq!(answers(stream), expected, "{rest} bytes after the first");
        }
    }

    /// A client whose upload never waits does not keep the worker: other
    /// tasks have a turn after every `PUMP_ROUNDS` pieces.
    #[test]
    fn a_fast_upload_leaves_other_tasks_their_turns() {
        const PIECES: usize = 40 * PUMP_ROUNDS as usize;
        let len = PIECES * DIRECT_PIECE;
        let head = format!("POST /stream HTTP/1.1\r\nHost: t\r\nContent-Length: {len}\r\n\r\n");
        let mut bytes = head.into_bytes();
        bytes.resize(bytes.len() + len, b'x');
        let stream = Uploads {
            bytes,
            at: Cell::new(0),
            random: Cell::new(1),
            written: Rc::default(),
            filled: Rc::default(),
            fast: true,
        };
        let filled = stream.filled.clone();
        let most = giong::block_on(async move {
            let upload = giong::spawn(Server::new().serve_connection(stream, Rc::new(Sums)));
            let (mut most, mut before) = (0, 0);
            while !upload.is_finished() {
                giong::yield_now().await;
                most = most.max(filled.get() - before);
                before = filled.get();
            }
            assert!(before >= PIECES - 1, "{before} pieces");
            most
        });
        assert!(most <= PUMP_ROUNDS as usize, "{most} pieces in one turn");
    }

    /// From `SHARED_PIECE_AT` on, the transport gets a shared piece itself,
    /// with its chunk's frame around it; a smaller one, and one of `send`, in
    /// the plain write it always went out in.
    #[test]
    fn a_shared_piece_of_4_kib_goes_to_the_transport_uncopied() {
        /// What reached the transport: plain bytes, or a piece with what goes
        /// before and after it.
        enum Wrote {
            Plain(Vec<u8>),
            Shared(Vec<u8>, *const u8, &'static [u8]),
        }
        struct Notes(Cell<bool>, Rc<RefCell<Vec<Wrote>>>);

        impl Transport for Notes {
            type Chunk = Vec<u8>;

            async fn recv(&self) -> io::Result<Vec<u8>> {
                let asked = self.0.replace(true);
                Ok(if asked {
                    ""
                } else {
                    "GET / HTTP/1.1\r\nHost: t\r\n\r\n"
                }
                .into())
            }

            async fn write_all(&self, buf: Vec<u8>) -> (io::Result<()>, Vec<u8>) {
                self.1.borrow_mut().push(Wrote::Plain(buf.clone()));
                (Ok(()), buf)
            }

            async fn write_all_with_shared(
                &self,
                head: Vec<u8>,
                piece: Arc<[u8]>,
                end: &'static [u8],
            ) -> (io::Result<()>, Vec<u8>) {
                let wrote = Wrote::Shared(head.clone(), piece.as_ptr(), end);
                self.1.borrow_mut().push(wrote);
                (Ok(()), head)
            }

            async fn close_write(&self) {}
        }

        let small: Arc<[u8]> = vec![b's'; SHARED_PIECE_AT - 1].into();
        let large: Arc<[u8]> = vec![b'l'; SHARED_PIECE_AT].into();
        let notes = Rc::new(RefCell::new(Vec::new()));
        giong::block_on(async {
            let (small, large) = (small.clone(), large.clone());
            let handler = move |_: Request| {
                let (tx, body) = Body::channel();
                let (small, large) = (small.clone(), large.clone());
                drop(giong::spawn(async move {
                    tx.send_shared(small).await.unwrap();
                    tx.send_shared(large.clone()).await.unwrap();
                    tx.send(large.to_vec()).await.unwrap();
                }));
                async { Response::new(200).body(body) }
            };
            let stream = Notes(Cell::new(false), notes.clone());
            Server::new()
                .serve_connection(stream, Rc::new(handler))
                .await;
        });
        let wrote = notes.take();
        let shared: Vec<_> = wrote
            .iter()
            .filter_map(|w| match w {
                Wrote::Shared(head, piece, end) => Some((head, *piece, *end)),
                Wrote::Plain(_) => None,
            })
            .collect();
        let [(head, piece, b"\r\n")] = shared[..] else {
            panic!("{} shared writes", shared.len());
        };
        assert_eq!(piece, large.as_ptr());
        // What was sent before it may be in the same write.
        assert!(head.ends_with(b"\r\n1000\r\n"));
        for piece in [&small, &large] {
            let chunk = [format!("{:x}\r\n", piece.len()).as_bytes(), piece, b"\r\n"].concat();
            let copied = |w: &Wrote| match w {
                Wrote::Plain(bytes) | Wrote::Shared(bytes, ..) => {
                    bytes.windows(chunk.len()).any(|w| w == chunk)
                }
            };
            assert!(wrote.iter().any(copied), "{} bytes", piece.len());
        }
        assert_eq!(
            (Arc::strong_count(&small), Arc::strong_count(&large)),
            (1, 1)
        );
    }

    /// Serves `request` over a transport that keeps each write apart, with a
    /// body of which `produce` sends the pieces from a task of its own; it
    /// can see what was written so far.
    fn writes_of_a_streamed_body<P, F>(request: Vec<u8>, produce: P) -> Vec<Vec<u8>>
    where
        P: Fn(crate::BodySender, Rc<RefCell<Vec<Vec<u8>>>>) -> F + 'static,
        F: Future<Output = ()> + 'static,
    {
        struct Writes(RefCell<Vec<u8>>, Rc<RefCell<Vec<Vec<u8>>>>);

        impl Transport for Writes {
            type Chunk = Vec<u8>;

            async fn recv(&self) -> io::Result<Vec<u8>> {
                Ok(self.0.take())
            }

            // In flight for a few turns, as in the kernel.
            async fn write_all(&self, buf: Vec<u8>) -> (io::Result<()>, Vec<u8>) {
                self.1.borrow_mut().push(buf.clone());
                turns(3).await;
                (Ok(()), buf)
            }

            async fn close_write(&self) {}
        }

        let writes = Rc::new(RefCell::new(Vec::new()));
        let finished = Rc::new(Cell::new(false));
        giong::block_on(async {
            let (seen, finished) = (writes.clone(), finished.clone());
            let handler = move |_: Request| {
                let (tx, body) = Body::channel();
                let (producing, finished) = (produce(tx, seen.clone()), finished.clone());
                drop(giong::spawn(async move {
                    producing.await;
                    finished.set(true);
                }));
                async { Response::new(200).body(body) }
            };
            let stream = Writes(RefCell::new(request), writes.clone());
            let server = Server::new().http2_prior_knowledge(true);
            server.serve_connection(stream, Rc::new(handler)).await;
        });
        assert!(finished.get(), "the producer panicked");
        writes.take()
    }

    /// GET / over HTTP/1.1, and over HTTP/2 with windows of 16 MiB.
    fn both_requests() -> [Vec<u8>; 2] {
        let http1 = b"GET / HTTP/1.1\r\nHost: t\r\n\r\n".to_vec();
        let mut http2 = Scripted::start();
        http2.extend_from_slice(&[0, 0, 6, 4, 0, 0, 0, 0, 0, 0, 4, 1, 0, 0, 0]);
        http2.extend_from_slice(&[0, 0, 4, 8, 0, 0, 0, 0, 0, 1, 0, 0, 0]);
        [http1, http2]
    }

    /// A producer that always has its next piece ready paid for a write, and
    /// a turn of the worker, with every piece.
    #[test]
    fn small_pieces_of_a_fast_producer_leave_together() {
        for request in both_requests() {
            let writes = writes_of_a_streamed_body(request, |tx, _| async move {
                for i in 0..60 {
                    tx.send(vec![b'A' + i; 1024]).await.unwrap();
                }
            });
            assert!(
                writes.len() <= 10,
                "{} writes for 60 pieces of 1 KiB",
                writes.len()
            );
            let all = writes.concat();
            for i in 0..60 {
                let sent = all.iter().filter(|&&b| b == b'A' + i).count();
                assert!(sent >= 1024, "piece {i}: {sent} bytes");
            }
            // In order.
            let at = |i| all.windows(64).position(|w| w == [b'A' + i; 64]).unwrap();
            assert!((1..60).all(|i| at(i - 1) < at(i)));
        }
    }

    /// A download from a producer that is always ready goes out as it is
    /// made: neither a write nor what waits for one grows with the body.
    #[test]
    fn a_long_body_leaves_in_writes_of_about_64_kib() {
        const PIECE: usize = 16_000;
        for request in both_requests() {
            let writes = writes_of_a_streamed_body(request, |tx, seen| async move {
                for i in 1..=64 {
                    tx.send(vec![b'x'; PIECE]).await.unwrap();
                    let written: usize = seen.borrow().iter().map(Vec::len).sum();
                    let held = (i * PIECE).saturating_sub(written);
                    assert!(held <= 2 * FLUSH_AT, "{held} bytes held at piece {i}");
                }
            });
            let sent: usize = writes.iter().map(Vec::len).sum();
            assert!(sent > 64 * PIECE);
            let largest = writes.iter().map(Vec::len).max().unwrap();
            assert!(largest <= FLUSH_AT + PIECE + 100, "a write of {largest}");
            assert!(writes.len() <= 24, "{} writes", writes.len());
        }
    }

    /// Lets the worker's other tasks run this many times.
    async fn turns(count: u32) {
        for _ in 0..count {
            giong::yield_now().await;
        }
    }

    /// The turns of the worker until `piece`, just sent, is written.
    async fn turns_until_written(seen: &RefCell<Vec<Vec<u8>>>, piece: &[u8]) -> u32 {
        let written = || {
            seen.borrow()
                .concat()
                .windows(piece.len())
                .any(|w| w == piece)
        };
        let mut took = 0;
        while !written() {
            took += 1;
            assert!(took < 20, "a piece is held back");
            turns(1).await;
        }
        took
    }

    /// Nothing is held back for a producer that pauses: each piece is written
    /// before the next one is asked for.
    #[test]
    fn a_piece_leaves_at_once_when_no_other_is_ready() {
        for request in both_requests() {
            let writes = writes_of_a_streamed_body(request, |tx, seen| async move {
                let mut first = None;
                for i in 0..5 {
                    let piece = [b'A' + i; 100];
                    tx.send(piece).await.unwrap();
                    let took = turns_until_written(&seen, &piece).await;
                    turns(10).await;
                    // The first was held for one more, which did not come.
                    let first = *first.get_or_insert(took);
                    assert!(i == 0 || took < first, "piece {i}: {took} turns");
                }
            });
            assert!(writes.len() >= 5);
        }
    }

    /// One that paused is waited for again once it sends faster than the
    /// connection writes.
    #[test]
    fn pieces_leave_together_again_after_a_pause() {
        for request in both_requests() {
            let writes = writes_of_a_streamed_body(request, |tx, seen| async move {
                for i in 0..3 {
                    let piece = [b'A' + i; 100];
                    tx.send(piece).await.unwrap();
                    turns_until_written(&seen, &piece).await;
                    turns(10).await;
                }
                for _ in 0..60 {
                    tx.send(vec![b'x'; 1024]).await.unwrap();
                }
            });
            assert!(writes.len() <= 16, "{} writes", writes.len());
        }
    }

    /// A shared handler answers through the handler it shares, and keeps its
    /// choice of streaming: a closure around it would lose that.
    #[test]
    fn a_shared_handler_keeps_its_streaming_routes() {
        struct Streams;
        impl Handler for Streams {
            async fn call(&self, _req: Request) -> Response {
                Response::new(204)
            }
            fn stream_body(&self, _req: &Request) -> Option<u64> {
                Some(5)
            }
        }
        let shared = Rc::new(Streams);
        let other = Rc::clone(&shared);
        let req = Request::from_bytes(b"POST / HTTP/1.1\r\nHost: a\r\n\r\n").unwrap();
        assert_eq!(other.stream_body(&req), Some(5));
        let status = giong::block_on(async { shared.call(req).await.status() });
        assert_eq!(status, 204);
    }

    /// `HANDED_BACK` is empty when a traced handler starts: a trace left
    /// there by a path that did not take it back is dropped (counted as
    /// abandoned) rather than adopted by the next request, and this crate's
    /// tests fail on it (issue #374).
    #[test]
    fn a_stale_handed_back_trace_is_not_adopted() {
        let leftover = giong::block_on(async {
            giong::handle().set_request_tracing(true);
            giong::yield_now().await;
            let trace = RequestTrace::start("test").expect("tracing is on");
            HANDED_BACK.set(Some(Box::new(trace)));
            let cleared = catch_unwind(clear_handed_back);
            giong::handle().set_request_tracing(false);
            (cleared.is_err(), handed_back().is_none())
        });
        assert_eq!(leftover, (true, true));
    }

    /// The accept loop and a hand-over can wait for a slot at once: each gets
    /// one as they come free, whichever began to wait last.
    #[test]
    fn everyone_who_waits_for_a_slot_gets_one() {
        giong::block_on(async {
            let slots = Rc::new(Slots::new(2, 0));
            let held = [slots.take(false).await, slots.take(false).await];
            let wait = |slots: Rc<Slots>| giong::spawn(async move { slots.take(false).await });
            let first = wait(slots.clone());
            giong::yield_now().await;
            let second = wait(slots.clone());
            giong::yield_now().await;
            drop(held);
            for taken in [first, second] {
                let taken = giong::time::timeout(Duration::from_secs(20), taken).await;
                taken.expect("a slot").expect("taken");
            }
            assert_eq!(slots.open.get(), 0);
        });
    }

    /// Who waits for a slot, for a piece of a body or for room for one may
    /// have a waker of its own: it is called under the capability grants of who
    /// waits, not under those of who wakes, and once however often it waited.
    #[cfg(feature = "unstable-grants")]
    #[test]
    fn a_waker_that_waits_has_its_grant() {
        use giong::grant::{live, Grant};
        use std::sync::{Arc, Mutex};

        type Called = Arc<Mutex<Vec<(&'static str, String)>>>;

        /// Notes the grant it is called under.
        struct Notes(&'static str, Called);

        impl std::task::Wake for Notes {
            fn wake(self: Arc<Self>) {
                let label = live().pop().unwrap().label().to_owned();
                self.1.lock().unwrap().push((self.0, label));
            }
        }

        /// Waits for `what` as two tasks do, each polled twice.
        fn wait<F: Future>(name: &'static str, called: &Called, what: impl Fn() -> F) {
            for _ in 0..2 {
                let waker = Waker::from(Arc::new(Notes(name, called.clone())));
                for _ in 0..2 {
                    let polled = pin!(what()).poll(&mut Context::from_waker(&waker));
                    assert!(polled.is_pending(), "{name}");
                }
            }
        }

        let called = Called::default();
        giong::block_on(async {
            let grant = |label: &str| Grant::builder(label).build().unwrap();
            let slots = Rc::new(Slots::new(1, 0));
            let slot = slots.take(false).await;
            let pipe = Rc::new(crate::body::Pipe::new(None));
            let request = crate::BodyStream::new(pipe.clone());
            let (sender, response) = crate::body::channel();
            sender.send("one").await.unwrap();
            let waits = || async {
                wait("slot", &called, || slots.take(false));
                wait("piece", &called, || request.chunk());
                wait("room", &called, || sender.send("two"));
            };
            grant("waits").scope(waits).await;
            let wakes = || async {
                drop(slot);
                pipe.offer(vec![1], Waker::noop()).unwrap();
                drop(response);
            };
            grant("wakes").scope(wakes).await;
        });
        let each = ["slot", "slot", "piece", "piece", "room", "room"];
        let each = each.map(|name| (name, "waits".to_owned()));
        assert_eq!(*called.lock().unwrap(), each);
    }

    /// A connection that waits for its next request: its slot and both ends.
    #[cfg(unix)]
    async fn idle_connection(slots: &Rc<Slots>) -> (Slot, UnixStream, UnixStream) {
        let (ours, client) = UnixStream::pair().unwrap();
        ours.set_nonblocking(true).unwrap();
        let mut slot = slots.take(false).await;
        slot.set_fd(std::os::fd::AsRawFd::as_raw_fd(&ours));
        slot.set_idle(false);
        slot.set_idle(true);
        (slot, ours, client)
    }

    /// Whether the server's end of a connection was asked to close.
    #[cfg(unix)]
    fn asked(mut ours: &UnixStream) -> bool {
        matches!(io::Read::read(&mut ours, &mut [0]), Ok(0))
    }

    /// A connection asked to close may have received a request just before.
    /// While it serves that one, which may take for ever (an event stream),
    /// another idle connection is asked to make room.
    #[cfg(unix)]
    #[test]
    fn a_connection_that_serves_on_does_not_keep_others_from_making_room() {
        giong::block_on(async {
            let slots = Rc::new(Slots::new(2, 0));
            let mut held = vec![idle_connection(&slots).await, idle_connection(&slots).await];
            let asked = |i: usize| asked(&held[i].1);
            let waiter = slots.clone();
            let waiter = giong::spawn(async move { waiter.take(true).await });
            giong::yield_now().await;
            assert_eq!([asked(0), asked(1)], [true, false]);
            // It reads the end, as it should: no reason to ask another.
            held[0].0.end_idle_wait();
            giong::yield_now().await;
            assert!(!asked(1));
            // Or a request.
            held[0].0.set_idle(false);
            held[0].0.serves();
            for _ in 0..100 {
                giong::yield_now().await;
            }
            assert!(asked(1), "nobody makes room");
            drop(held.pop());
            drop(
                giong::time::timeout(Duration::from_secs(20), waiter)
                    .await
                    .unwrap(),
            );
            drop(held);
            assert_eq!((slots.open.get(), slots.evicting.get()), (0, 0));
        });
    }

    /// An HTTP/2 connection does the same for as long as a stream is open.
    #[cfg(unix)]
    #[test]
    fn an_http2_connection_that_serves_on_does_not_keep_others_from_making_room() {
        giong::block_on(async {
            let slots = Rc::new(Slots::new(2, 0));
            let (slot, _socket, _client) = idle_connection(&slots).await;
            let (_other, ours, _other_client) = idle_connection(&slots).await;
            // As `evict_one` leaves it, and then a request comes.
            slots.idle.borrow_mut()[0] &= !1;
            slots.evicted.borrow_mut()[0] |= 1;
            slots.evicting.set(1);
            let waiter = slots.clone();
            let _waiter = giong::spawn(async move { waiter.take(true).await });
            giong::yield_now().await;
            assert!(!asked(&ours));
            let stream = Scripted::new(vec![Step::Sends(Scripted::start()), Step::Waits]);
            let handler = Rc::new(|_: Request| std::future::pending::<Response>());
            let cfg = shared_config(&Server::new().cfg);
            let was = Was::Http1(Vec::new());
            let _conn = giong::spawn(serve_h2(stream, cfg, None, handler, slot, was));
            let asks = async {
                while !asked(&ours) {
                    giong::yield_now().await;
                }
            };
            let asks = giong::time::timeout(Duration::from_secs(20), asks).await;
            asks.expect("nobody makes room");
        });
    }

    /// A connection's place in the accept loop's bookkeeping follows the
    /// connections open at once, not its file descriptor number, and a
    /// freed place is taken again first.
    #[test]
    fn connection_places_are_reused_whatever_the_descriptor() {
        giong::block_on(async {
            let slots = Rc::new(Slots::new(1000, 0));
            let mut held = Vec::new();
            for i in 0..130 {
                let mut slot = slots.take(false).await;
                slot.set_fd(1_000_000 + i);
                assert_eq!(slot.place, i as u32);
                held.push(slot);
            }
            assert_eq!(slots.places.borrow().len(), 130);
            assert_eq!(slots.used.borrow().len(), 3);
            // Free one place in the first word and one in the second.
            drop(held.remove(70));
            drop(held.remove(5));
            let mut slot = slots.take(false).await;
            slot.set_fd(7);
            assert_eq!(slot.place, 5);
            held.push(slot);
            let mut slot = slots.take(false).await;
            slot.set_fd(8);
            assert_eq!(slot.place, 70);
            held.push(slot);
            let mut slot = slots.take(false).await;
            slot.set_fd(9);
            assert_eq!(slot.place, 130);
            held.push(slot);
            assert_eq!(slots.places.borrow().len(), 131);
            // A connection that has received nothing is not marked idle,
            // not even when its wait ends and it parks.
            held[0].set_idle(true);
            assert_eq!(slots.idle.borrow()[0], 0);
            held[0].end_idle_wait();
            held[0].stay_idle();
            assert_eq!(slots.idle.borrow()[0], 0);
            // Idle marks and the age order travel with the place.
            held[0].set_idle(false);
            held[1].allow_idle();
            held[0].set_idle(true);
            held[1].set_idle(true);
            held[0].set_idle(false);
            assert_eq!(slots.idle.borrow()[0], 0b10);
            drop(held);
            assert_eq!(slots.open.get(), 0);
            assert!(slots.used.borrow().iter().all(|&w| w == 0));
            assert!(slots.idle.borrow().iter().all(|&w| w == 0));
        });
    }

    /// `max_connections_per_ip` counts the connections open per client,
    /// gives a place back when its connection closes, and keeps no entry
    /// for a client with none open.
    #[test]
    fn connections_are_counted_per_client_while_open() {
        giong::block_on(async {
            let slots = Rc::new(Slots::new(1000, 2));
            let a: IpAddr = "203.0.113.7".parse().unwrap();
            let b: IpAddr = "2001:db8::1".parse().unwrap();
            let b_too: IpAddr = "2001:db8::2".parse().unwrap();
            let open = |fd: i32, ip: IpAddr| {
                let slots = slots.clone();
                async move {
                    let mut slot = slots.take(false).await;
                    slot.set_fd(fd);
                    let counted = slot.count_ip(Some(ip));
                    (slot, counted)
                }
            };
            let (a1, ok) = open(10, a).await;
            assert!(ok);
            let (a2, ok) = open(11, a).await;
            assert!(ok);
            assert!(slots.address_full(Some(a)));
            let (a3, ok) = open(12, a).await;
            assert!(!ok, "a third connection from one address");
            drop(a3);
            // Another client, as one IPv6 /64.
            let (b1, ok) = open(13, b).await;
            assert!(ok);
            let (b2, ok) = open(14, b_too).await;
            assert!(ok);
            assert!(slots.address_full(Some(b)));
            assert!(!slots.address_full(None));
            // A place given back counts again.
            drop(a1);
            assert!(!slots.address_full(Some(a)));
            let (a4, ok) = open(10, a).await;
            assert!(ok);
            drop((a2, a4, b1, b2));
            let per_ip = slots.per_ip.as_ref().unwrap();
            assert!(per_ip.open.borrow().is_empty());
            assert!(per_ip.keys.borrow().iter().all(Option::is_none));
            assert_eq!(slots.open.get(), 0);
        });
    }

    /// The accept loop looks for input waiting on a socket without taking
    /// it and without blocking.
    #[cfg(unix)]
    #[test]
    fn input_waiting_on_a_socket_is_seen_and_left_there() {
        use std::io::{Read, Write};
        use std::os::fd::AsRawFd;
        let (mut a, mut b) = std::os::unix::net::UnixStream::pair().unwrap();
        assert!(!has_input(b.as_raw_fd()));
        a.write_all(b"GET").unwrap();
        assert!(has_input(b.as_raw_fd()));
        assert!(has_input(b.as_raw_fd()));
        let mut got = [0u8; 3];
        b.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"GET");
        assert!(!has_input(b.as_raw_fd()));
    }

    /// The fixed refusal for low memory announces its own length.
    #[test]
    fn the_low_memory_answer_announces_its_length() {
        let text = std::str::from_utf8(LOW_MEMORY).unwrap();
        let (head, body) = text.split_once("\r\n\r\n").unwrap();
        let length = head
            .lines()
            .find_map(|l| l.strip_prefix("content-length: "))
            .unwrap();
        assert_eq!(length.parse::<usize>().unwrap(), body.len());
        assert!(body.starts_with("GIONG-E1121"));
    }

    /// The fixed refusal under `max_queue_delay` announces its own length.
    #[test]
    fn the_overloaded_answer_announces_its_length() {
        let text = std::str::from_utf8(OVERLOADED).unwrap();
        let (head, body) = text.split_once("\r\n\r\n").unwrap();
        let length = head
            .lines()
            .find_map(|l| l.strip_prefix("content-length: "))
            .unwrap();
        assert_eq!(length.parse::<usize>().unwrap(), body.len());
        assert!(head.starts_with("HTTP/1.1 503 "));
        assert!(head.contains("\r\nretry-after: 1\r\n"));
        assert!(body.starts_with("GIONG-E1135"));
    }

    #[test]
    fn the_memory_refusal_announces_its_length() {
        let text = std::str::from_utf8(MEMORY_REFUSED).unwrap();
        let (head, body) = text.split_once("\r\n\r\n").unwrap();
        let length = head
            .lines()
            .find_map(|l| l.strip_prefix("content-length: "))
            .unwrap();
        assert_eq!(length.parse::<usize>().unwrap(), body.len());
        assert!(head.starts_with("HTTP/1.1 503 "));
        assert!(head.contains("\r\nretry-after: 1\r\n"));
        assert!(body.starts_with("GIONG-E0082"));
    }

    /// The fixed refusal under `max_connections_per_ip` announces its own
    /// length.
    #[test]
    fn the_address_limit_answer_announces_its_length() {
        let text = std::str::from_utf8(TOO_MANY_FROM_ADDRESS).unwrap();
        let (head, body) = text.split_once("\r\n\r\n").unwrap();
        let length = head
            .lines()
            .find_map(|l| l.strip_prefix("content-length: "))
            .unwrap();
        assert_eq!(length.parse::<usize>().unwrap(), body.len());
        assert!(head.starts_with("HTTP/1.1 429 "));
        assert!(body.starts_with("GIONG-E1124"));
    }

    /// An IPv4 address is one client, an IPv6 /64 network another; an
    /// IPv4-mapped IPv6 address is its IPv4 address; no two kinds meet.
    #[test]
    fn clients_are_counted_by_ipv4_address_and_ipv6_network() {
        let key = |s: &str| ip_key(s.parse().unwrap());
        assert_eq!(key("203.0.113.7"), key("::ffff:203.0.113.7"));
        assert_ne!(key("203.0.113.7"), key("203.0.113.8"));
        assert_eq!(
            key("2001:db8:1:2::1"),
            key("2001:db8:1:2:ffff:ffff:ffff:ffff")
        );
        assert_ne!(key("2001:db8:1:2::1"), key("2001:db8:1:3::1"));
        assert_ne!(key("127.0.0.1"), key("::1"));
        assert_ne!(key("0.0.0.0"), key("::"));
        // The /64 an IPv4 key would stand for is multicast.
        assert_eq!(key("203.0.113.7") >> 56, 0xff);
    }

    /// Near the memory limit, a connection that holds part of a request
    /// stops receiving until the stage is lower again, and in the `Cut`
    /// stage the paused connection holding the most is closed.
    #[test]
    fn near_the_memory_limit_partial_requests_wait_and_the_biggest_is_cut() {
        use giong::observe::MemoryStage;
        use std::io::{Read, Write};
        use std::net::TcpStream as StdStream;

        fn set(stage: Option<MemoryStage>) {
            crate::memlimit::FORCED.with(|f| f.set(stage));
        }
        async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
            giong::spawn_blocking(f).await.expect("blocking task")
        }
        giong::Builder::new()
            .block_on(async {
                let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
                let addr = listener.local_addr().expect("address");
                let _server = giong::spawn(async move {
                    Server::new()
                        .serve(listener, |_req: Request| async { Response::new(200) })
                        .await
                });
                // B: a large body on its way.
                let b = blocking(move || {
                    let mut s = StdStream::connect(addr).unwrap();
                    s.write_all(b"POST / HTTP/1.1\r\nhost: t\r\ncontent-length: 900000\r\n\r\n")
                        .unwrap();
                    s.write_all(&vec![b'x'; 512 * 1024]).unwrap();
                    s
                })
                .await;
                giong::time::sleep(Duration::from_millis(200)).await;
                set(Some(MemoryStage::Pause));
                // B receives one more piece, then pauses holding what it has.
                let b = blocking(move || {
                    let mut b = b;
                    b.write_all(b"x").unwrap();
                    b
                })
                .await;
                // A: a head in two parts; the second waits unread.
                let a = blocking(move || {
                    let mut s = StdStream::connect(addr).unwrap();
                    s.write_all(b"GET / HTTP/1.1\r\n").unwrap();
                    s
                })
                .await;
                giong::time::sleep(Duration::from_millis(100)).await;
                let (a, early) = blocking(move || {
                    let mut a = a;
                    a.write_all(b"host: t\r\n\r\n").unwrap();
                    a.set_read_timeout(Some(Duration::from_millis(300)))
                        .unwrap();
                    let early = a.read(&mut [0u8; 64]).ok();
                    (a, early)
                })
                .await;
                assert_eq!(early, None, "no answer while paused");
                // Cuts once, then stays at `Pause` (see `memlimit::pause`).
                set(Some(MemoryStage::Cut));
                let b_closed = blocking(move || {
                    let mut b = b;
                    b.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                    let mut got = Vec::new();
                    match b.read_to_end(&mut got) {
                        Ok(_) => got.is_empty(),
                        Err(e) => e.kind() == std::io::ErrorKind::ConnectionReset,
                    }
                })
                .await;
                assert!(
                    b_closed,
                    "the biggest paused connection is closed without an answer"
                );
                set(None);
                let answer = blocking(move || {
                    let mut a = a;
                    a.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                    let mut got = [0u8; 64];
                    let n = a.read(&mut got).unwrap();
                    String::from_utf8_lossy(&got[..n]).into_owned()
                })
                .await;
                assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
            })
            .expect("runtime");
    }

    thread_local! {
        /// Buffers `take_buffer` made on this thread.
        pub(super) static BUFFERS_MADE: Cell<usize> = const { Cell::new(0) };
    }

    /// Reads from `stream` until what was received ends with `end`.
    async fn read_until(stream: &TcpStream, end: &[u8]) {
        let mut got = Vec::new();
        while !got.ends_with(end) {
            let chunk = giong::time::timeout(Duration::from_secs(30), stream.recv());
            let chunk = chunk.await.expect("an answer in time").expect("recv");
            let so_far = String::from_utf8_lossy(&got);
            assert!(!chunk.is_empty(), "closed after {so_far:?}");
            got.extend_from_slice(&chunk);
        }
    }

    /// Opens event streams with `request`, whose first event ends with
    /// `first`, and checks that the server keeps no buffer for one that waits
    /// for its producer: every buffer made is back in the worker's pool. The
    /// same after another event, which comes with `more` around it.
    fn quiet_event_streams_keep_no_buffer(request: Vec<u8>, first: &'static [u8], more: &[u8]) {
        async fn all_buffers_are_back() {
            let start = Instant::now();
            while BUFFERS.with_borrow(|pool| pool.buffers.len()) < BUFFERS_MADE.get() {
                let kept = BUFFERS_MADE.get() - BUFFERS.with_borrow(|pool| pool.buffers.len());
                assert!(
                    start.elapsed() < Duration::from_secs(30),
                    "{kept} buffers kept"
                );
                giong::time::sleep(Duration::from_millis(1)).await;
            }
        }
        giong::block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
            let addr = listener.local_addr().expect("address");
            let senders: Rc<RefCell<Vec<crate::BodySender>>> = Rc::default();
            let kept = senders.clone();
            let handler = move |_: Request| {
                let kept = kept.clone();
                async move {
                    let (tx, body) = Body::channel();
                    tx.send("data: one\n\n").await.expect("the first event");
                    kept.borrow_mut().push(tx);
                    Response::new(200).body(body)
                }
            };
            let server = Server::new().http2_prior_knowledge(true);
            let _server = giong::spawn(async move { server.serve(listener, handler).await });
            let mut clients = Vec::new();
            for _ in 0..4 {
                let client = TcpStream::connect(addr).await.expect("connect");
                client.write_all(request.clone()).await.0.expect("write");
                read_until(&client, first).await;
                clients.push(client);
                all_buffers_are_back().await;
            }
            assert!(BUFFERS_MADE.get() > 0, "the test counts no buffer");
            let senders = mem::take(&mut *senders.borrow_mut());
            for (tx, client) in senders.iter().zip(&clients) {
                tx.send("data: two\n\n").await.expect("the second event");
                read_until(client, more).await;
            }
            all_buffers_are_back().await;
        });
    }

    #[test]
    fn a_quiet_http1_event_stream_keeps_no_buffer() {
        quiet_event_streams_keep_no_buffer(
            b"GET / HTTP/1.1\r\nHost: t\r\n\r\n".to_vec(),
            b"b\r\ndata: one\n\n\r\n",
            b"b\r\ndata: two\n\n\r\n",
        );
    }

    #[test]
    fn a_quiet_http2_event_stream_keeps_no_buffer() {
        let mut request = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
        // SETTINGS, its acknowledgement for the server's, and the HEADERS of
        // GET / on stream 1 (:method GET, :scheme http, :path /, :authority t).
        request.extend_from_slice(&[0, 0, 0, 4, 0, 0, 0, 0, 0]);
        request.extend_from_slice(&[0, 0, 0, 4, 1, 0, 0, 0, 0]);
        request.extend_from_slice(&[0, 0, 6, 1, 5, 0, 0, 0, 1, 0x82, 0x86, 0x84, 1, 1, b't']);
        quiet_event_streams_keep_no_buffer(request, b"data: one\n\n", b"data: two\n\n");
    }

    /// The future that writes a streamed body is part of the connection's:
    /// it must not become the largest state of it, for idle connections pay
    /// for that one.
    #[test]
    fn a_streamed_body_adds_nothing_to_a_connection_future() {
        giong::block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
            let addr = listener.local_addr().expect("address");
            let stream = TcpStream::connect(addr).await.expect("connect");
            let mut conn = Conn::new(stream, shared_config(&Server::new().cfg), None);
            let handler = |_: Request| async { Response::new(200) };
            let waits = mem::size_of_val(&conn.next_request(&handler));
            let (_tx, body) = crate::body::channel();
            let writes = mem::size_of_val(&conn.write_stream(&body, true));
            assert!(
                writes <= waits,
                "writing a body takes {writes} bytes, waiting for a request {waits}"
            );
        });
    }

    /// What an idle connection costs is mostly its task, the connection's
    /// future. That future must not grow with the handler's (which lives on
    /// the heap only while a request is handled) or keep copies of itself.
    #[test]
    fn a_connection_future_stays_small_whatever_the_handler() {
        giong::Builder::new()
            .block_on(async {
                let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
                let addr = listener.local_addr().expect("address");
                let client = giong::spawn(async move { TcpStream::connect(addr).await });
                let stream = listener.accept().await.expect("accept");
                let _client = client.await.expect("task").expect("connect");

                // A handler that keeps 16 KiB across an `.await`.
                let handler = |_req: Request| async move {
                    let state = [7u8; 16 * 1024];
                    giong::time::sleep(Duration::from_millis(1)).await;
                    Response::new(200 + u16::from(std::hint::black_box(&state)[0] - 7))
                };
                let conn = Conn::new(stream, shared_config(&Server::new().cfg), None)
                    .serve(Rc::new(handler));
                let size = mem::size_of_val(&conn);
                assert!(size <= 2048, "a connection's future takes {size} bytes");
            })
            .expect("runtime");
    }
}
