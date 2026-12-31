//! One WebSocket connection: the transport, receiving frames into
//! messages, the queue of frames to send, the closing handshake.

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::future::{poll_fn, Future};
use std::io;
use std::net::SocketAddr;
use std::ops::Deref;
use std::pin::{pin, Pin};
use std::rc::Rc;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use giong::error::{Code, Error};
use giong::net::{TcpStream, UnixStream};
use giong::time::{Alarm, Rang};

use super::deflate::{Codec, InflateError, MIN_SIZE};
use super::frame::{self, Bad};
use super::{CloseCode, CloseFrame, Message};
use crate::Transport;

/// How long a closing handshake may take: from our close frame to the
/// peer's.
pub(crate) const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// Payloads from this size are sent from their own buffer (a vectored
/// write), not copied after their head.
const SEPARATE_AT: usize = 16 * 1024;

/// A batch of frames up to this many bytes is copied into one buffer
/// before it is written.
const COALESCE_UP_TO: usize = 4096;
/// Pieces a single write takes at most.
const MAX_PIECES: usize = 64;
/// A shared [`Frame`](super::Frame) up to this size is copied onto the
/// queue's last buffer instead of being queued as a piece of its own:
/// thousands of small broadcast frames then wait as a few buffers that
/// each write takes whole, not as thousands of pieces that a write takes
/// [`MAX_PIECES`] at a time.
const SHARE_FROM: usize = 1024;
/// The first size of a buffer that small frames are copied into.
const START_BUFFER: usize = 512;

/// The limits of a connection, from [`Config`](super::Config).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Settings {
    pub(crate) max_message: usize,
    pub(crate) idle: Duration,
    pub(crate) max_queued: usize,
}

// ------------------------------------------------------------- transport

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

/// A transport whose type is not one giong knows: reached through boxed
/// futures.
pub(crate) trait Erased {
    fn recv(&self) -> Pin<Box<dyn Future<Output = io::Result<Vec<u8>>> + '_>>;
    fn write_all(&self, buf: Vec<u8>) -> BoxFuture<'_, (io::Result<()>, Vec<u8>)>;
    fn close_write(&self) -> Pin<Box<dyn Future<Output = ()> + '_>>;
}

impl<T: Transport> Erased for T {
    fn recv(&self) -> Pin<Box<dyn Future<Output = io::Result<Vec<u8>>> + '_>> {
        Box::pin(async move { Transport::recv(self).await.map(|c| c.to_vec()) })
    }
    fn write_all(&self, buf: Vec<u8>) -> BoxFuture<'_, (io::Result<()>, Vec<u8>)> {
        Box::pin(Transport::write_all(self, buf))
    }
    fn close_write(&self) -> Pin<Box<dyn Future<Output = ()> + '_>> {
        Box::pin(Transport::close_write(self))
    }
}

/// The connection under the WebSocket.
pub(crate) enum Io {
    Tcp(TcpStream),
    Unix(UnixStream),
    /// Boxed: a TLS stream is several times the size of the others, and
    /// every connection's state holds an `Io`.
    #[cfg(any(feature = "tls", feature = "client"))]
    Tls(Box<giong_tls::TlsStream>),
    Other(Box<dyn Erased>),
}

/// Received bytes, as the transport hands them over.
pub(crate) enum Chunk {
    Ring(giong::RecvBuf),
    Vec(Vec<u8>),
    #[cfg(any(feature = "tls", feature = "client"))]
    Tls(giong_tls::Received),
}

impl Deref for Chunk {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Chunk::Ring(b) => b,
            Chunk::Vec(v) => v,
            #[cfg(any(feature = "tls", feature = "client"))]
            Chunk::Tls(r) => r,
        }
    }
}

/// What one write sends: a single buffer, or several in one vectored
/// write.
pub(crate) enum Batch {
    One(Piece),
    Many(Vec<Piece>),
}

/// Bytes waiting to be sent: our own, or a frame shared with other
/// connections ([`Frame`](super::Frame)).
pub(crate) enum Piece {
    Owned(Vec<u8>),
    Shared(Rc<[u8]>),
}

impl AsRef<[u8]> for Piece {
    fn as_ref(&self) -> &[u8] {
        match self {
            Piece::Owned(v) => v,
            Piece::Shared(s) => s,
        }
    }
}

// SAFETY: both kinds keep their bytes on the heap, where they stay when the
// `Piece` moves; a `Vec` changes only through its owner, and an `Rc<[u8]>`
// cannot change while shared (the write holds a reference).
unsafe impl giong::IoBuf for Piece {
    fn as_ptr(&self) -> *const u8 {
        self.as_ref().as_ptr()
    }
    fn len(&self) -> usize {
        self.as_ref().len()
    }
}

impl Io {
    /// The transport behind `stream`: one of the types giong knows,
    /// called directly, or any other through [`Erased`].
    pub(crate) fn from_transport<T: Transport>(stream: T) -> Io {
        let mut slot = Some(stream);
        let any = &mut slot as &mut dyn Any;
        if let Some(s) = any.downcast_mut::<Option<TcpStream>>() {
            return Io::Tcp(s.take().expect("present"));
        }
        if let Some(s) = any.downcast_mut::<Option<UnixStream>>() {
            return Io::Unix(s.take().expect("present"));
        }
        #[cfg(any(feature = "tls", feature = "client"))]
        if let Some(s) = any.downcast_mut::<Option<giong_tls::TlsStream>>() {
            return Io::Tls(Box::new(s.take().expect("present")));
        }
        Io::Other(Box::new(slot.take().expect("present")))
    }

    async fn recv(&self) -> io::Result<Chunk> {
        match self {
            Io::Tcp(s) => s.recv().await.map(Chunk::Ring),
            Io::Unix(s) => s.recv().await.map(Chunk::Ring),
            #[cfg(any(feature = "tls", feature = "client"))]
            // Boxed, as below: a TLS receive's or write's future is
            // several times a TCP one's, and would size every
            // connection's waiting state.
            Io::Tls(s) => Box::pin(s.recv()).await.map(Chunk::Tls),
            Io::Other(s) => s.recv().await.map(Chunk::Vec),
        }
    }

    /// The peer has been silent for long and may stay so: the wait for its
    /// next bytes is made to hold less memory (see
    /// `TcpStream::recv_idle`).
    fn rest(&self) {
        match self {
            Io::Tcp(s) => s.recv_idle(),
            #[cfg(any(feature = "tls", feature = "client"))]
            Io::Tls(s) => s.tcp().recv_idle(),
            Io::Unix(_) | Io::Other(_) => {}
        }
    }

    async fn write(&self, batch: Batch) -> io::Result<()> {
        match (self, batch) {
            (Io::Tcp(s), Batch::One(p)) => s.write_all(p).await.0,
            (Io::Tcp(s), Batch::Many(v)) => s.write_all_vectored(v).await.0,
            (Io::Unix(s), Batch::One(p)) => s.write_all(p).await.0,
            (Io::Unix(s), Batch::Many(v)) => s.write_all_vectored(v).await.0,
            #[cfg(any(feature = "tls", feature = "client"))]
            (Io::Tls(s), Batch::One(p)) => Box::pin(s.write_all_vectored(vec![p])).await.0,
            #[cfg(any(feature = "tls", feature = "client"))]
            (Io::Tls(s), Batch::Many(v)) => Box::pin(s.write_all_vectored(v)).await.0,
            (Io::Other(s), Batch::One(Piece::Owned(v))) => s.write_all(v).await.0,
            (Io::Other(s), batch) => {
                let pieces = match batch {
                    Batch::One(p) => vec![p],
                    Batch::Many(v) => v,
                };
                let mut all = Vec::with_capacity(pieces.iter().map(|p| p.as_ref().len()).sum());
                for p in &pieces {
                    all.extend_from_slice(p.as_ref());
                }
                s.write_all(all).await.0
            }
        }
    }

    async fn close_write(&self) {
        match self {
            Io::Tcp(s) => {
                let _ = s.shutdown(std::net::Shutdown::Write);
            }
            Io::Unix(s) => {
                let _ = s.shutdown(std::net::Shutdown::Write);
            }
            #[cfg(any(feature = "tls", feature = "client"))]
            Io::Tls(s) => {
                let _ = s.shutdown().await;
            }
            Io::Other(s) => s.close_write().await,
        }
    }
}

// ----------------------------------------------------------------- errors

fn error(code: Code, message: &'static str, fix: &'static str) -> io::Error {
    Error::new(code, message, fix).into()
}

/// `GIONG-E1133`: [`Inner::queue`] refused a frame.
#[cold]
fn queue_full() -> io::Error {
    error(
        Code::WebSocketQueueFull,
        "the peer reads slower than frames are queued for it: its send queue \
         is at max_queued_bytes",
        "drop the frame for this peer, or close it (a slow consumer); raise \
         websocket::Config::max_queued_bytes for larger bursts",
    )
}

pub(crate) fn closed() -> io::Error {
    error(
        Code::WebSocketClosed,
        "the WebSocket is closed",
        "stop sending once recv returns Ok(None) or an error, or once close was called; \
         the connection ends when the on_open future returns",
    )
}

/// Why the peer's frames could not be taken. Each fails the connection
/// with a close code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fail {
    Head(Bad),
    /// A data frame where a continuation was due, or a continuation with
    /// no message started.
    Sequence,
    /// A close frame whose payload is one byte or whose code may not be
    /// sent.
    CloseFrame,
    Utf8,
    TooLarge,
    Compression,
}

impl Fail {
    fn close_code(self) -> u16 {
        match self {
            Fail::Utf8 | Fail::Compression => 1007,
            Fail::TooLarge => 1009,
            _ => 1002,
        }
    }

    fn into_error(self) -> io::Error {
        let (code, message, fix): (Code, &'static str, &'static str) = match self {
            Fail::Head(bad) => (
                Code::WebSocketProtocol,
                bad.detail(),
                "the peer does not follow RFC 6455; fix or replace the client",
            ),
            Fail::Sequence => (
                Code::WebSocketProtocol,
                "a message's frames came out of order (a new message before the last one \
                 ended, or a continuation with no message started)",
                "the peer does not follow RFC 6455; fix or replace the client",
            ),
            Fail::CloseFrame => (
                Code::WebSocketProtocol,
                "a close frame has a 1-byte payload or a close code that may not be sent",
                "the peer does not follow RFC 6455; fix or replace the client",
            ),
            Fail::Utf8 => (
                Code::WebSocketInvalidUtf8,
                "a text message or a close reason is not valid UTF-8",
                "send binary messages for data that is not text",
            ),
            Fail::TooLarge => (
                Code::WebSocketTooLarge,
                "a message is larger than the connection's max_message_size",
                "raise websocket::Config::max_message_size, or send smaller messages",
            ),
            Fail::Compression => (
                Code::WebSocketCompression,
                "a compressed message is not valid deflate data",
                "the peer's permessage-deflate is broken; turn compression off on one side",
            ),
        };
        error(code, message, fix)
    }
}

// --------------------------------------------------------------- receiving

/// A frame whose payload is being received.
#[derive(Clone, Copy, Debug)]
struct InFrame {
    opcode: u8,
    fin: bool,
    left: u64,
    mask: Option<[u8; 4]>,
    /// Payload bytes received so far, for the mask's position.
    offset: usize,
}

/// A message whose frames have all arrived, not yet decompressed.
pub(crate) struct Raw {
    pub(crate) opcode: u8,
    pub(crate) payload: Vec<u8>,
    pub(crate) compressed: bool,
}

/// What [`Parser::feed`] found.
pub(crate) enum Event {
    /// Everything given was used; more is needed.
    More,
    Message(Raw),
    Control(u8, Vec<u8>),
}

/// Turns received bytes into messages and control frames.
pub(crate) struct Parser {
    /// Frames from the peer are masked (it is a client).
    masked: bool,
    /// permessage-deflate was agreed: RSV1 may be set.
    deflate: bool,
    max: usize,
    frame: Option<InFrame>,
    /// The message being received: its opcode (0 for none), payload, and
    /// whether it is compressed.
    op: u8,
    msg: Vec<u8>,
    compressed: bool,
    /// How much of an uncompressed text message is known to be UTF-8.
    checked: usize,
    control: Vec<u8>,
}

impl Parser {
    pub(crate) fn new(masked: bool, deflate: bool, max: usize) -> Self {
        Self {
            masked,
            deflate,
            max,
            frame: None,
            op: 0,
            msg: Vec::new(),
            compressed: false,
            checked: 0,
            control: Vec::new(),
        }
    }

    /// Takes frames from `data` until a message or a control frame is
    /// complete, or `data` is used up. Returns how many bytes it used: a
    /// head cut short is not used, and must be given again with what
    /// follows it.
    pub(crate) fn feed(&mut self, data: &[u8]) -> (usize, Result<Event, Fail>) {
        let mut at = 0;
        loop {
            if let Some(f) = &mut self.frame {
                let take = (f.left.min((data.len() - at) as u64)) as usize;
                let control = f.opcode >= frame::CLOSE;
                let dest = if control {
                    &mut self.control
                } else {
                    &mut self.msg
                };
                frame::extend_masked(dest, &data[at..at + take], f.mask, f.offset);
                f.offset += take;
                f.left -= take as u64;
                at += take;
                let (done, fin, opcode) = (f.left == 0, f.fin, f.opcode);
                if !control && self.op == frame::TEXT && !self.compressed {
                    if let Err(e) = self.check_utf8(done && fin) {
                        return (at, Err(e));
                    }
                }
                if !done {
                    return (at, Ok(Event::More));
                }
                self.frame = None;
                if control {
                    let payload = std::mem::take(&mut self.control);
                    return (at, Ok(Event::Control(opcode, payload)));
                }
                if fin {
                    let raw = Raw {
                        opcode: self.op,
                        payload: std::mem::take(&mut self.msg),
                        compressed: self.compressed,
                    };
                    self.op = 0;
                    self.checked = 0;
                    self.compressed = false;
                    return (at, Ok(Event::Message(raw)));
                }
                continue;
            }
            let head = match frame::parse_head(&data[at..], self.masked, self.deflate) {
                Err(bad) => return (at, Err(Fail::Head(bad))),
                Ok(None) => return (at, Ok(Event::More)),
                Ok(Some(head)) => head,
            };
            match head.opcode {
                frame::TEXT | frame::BINARY => {
                    if self.op != 0 {
                        return (at, Err(Fail::Sequence));
                    }
                    self.op = head.opcode;
                    self.compressed = head.rsv1;
                }
                frame::CONTINUATION if self.op == 0 => {
                    return (at, Err(Fail::Sequence));
                }
                _ => {}
            }
            if head.opcode < frame::CLOSE {
                let total = (self.msg.len() as u64).saturating_add(head.len);
                if total > self.max as u64 {
                    return (at, Err(Fail::TooLarge));
                }
                self.msg.reserve(head.len as usize);
            }
            at += head.size;
            self.frame = Some(InFrame {
                opcode: head.opcode,
                fin: head.fin,
                left: head.len,
                mask: head.mask,
                offset: 0,
            });
        }
    }

    /// Checks the text received so far, failing at the first byte that
    /// cannot be UTF-8 (`end`: the message is complete, so a character cut
    /// short is wrong too).
    fn check_utf8(&mut self, end: bool) -> Result<(), Fail> {
        match std::str::from_utf8(&self.msg[self.checked..]) {
            Ok(_) => {
                self.checked = self.msg.len();
                Ok(())
            }
            Err(e) => {
                if e.error_len().is_some() || end {
                    return Err(Fail::Utf8);
                }
                self.checked += e.valid_up_to();
                Ok(())
            }
        }
    }
}

/// The peer's close frame, parsed.
pub(crate) fn parse_close(payload: &[u8]) -> Result<CloseFrame, Fail> {
    match payload.len() {
        0 => Ok(CloseFrame {
            code: CloseCode::NO_STATUS,
            reason: String::new(),
        }),
        1 => Err(Fail::CloseFrame),
        _ => {
            let code = u16::from_be_bytes([payload[0], payload[1]]);
            if !frame::valid_close_code(code) {
                return Err(Fail::CloseFrame);
            }
            let reason = std::str::from_utf8(&payload[2..]).map_err(|_| Fail::Utf8)?;
            Ok(CloseFrame {
                code: CloseCode(code),
                reason: reason.to_owned(),
            })
        }
    }
}

/// Received bytes not used yet, and the parser.
struct Rx {
    rest: Vec<u8>,
    pos: usize,
    parser: Parser,
}

// ----------------------------------------------------------------- sending

/// The frames waiting to be sent, and who sends them.
#[derive(Default)]
struct Tx {
    /// Taken from the front by the writer, appended to at the back: a
    /// deque, so that a write of the first [`MAX_PIECES`] does not move
    /// all the others.
    queue: VecDeque<Piece>,
    /// Bytes in `queue`.
    queued: usize,
    /// A task is writing: the one whose `send` found nobody writing, or a
    /// writer task of its own.
    writing: bool,
    /// Bytes written so far, and queued so far (written included).
    written: u64,
    total: u64,
    waiters: Vec<Waker>,
    /// A write failed, or a writer was dropped part-way: nothing more can
    /// be sent.
    failed: bool,
    /// Our close frame is queued: no data frame may follow it.
    closed: bool,
    /// Close the sending side once the queue is written, and whether that
    /// was done.
    shutdown: bool,
    shut: bool,
    /// How many of our own bytes the last write took: the size a new
    /// buffer for small frames starts at, so that a steady broadcast does
    /// not grow one from a single frame each turn.
    last_owned: u16,
}

impl Tx {
    /// Appends bytes, to the last piece if it is ours and small.
    fn push_bytes(&mut self, bytes: &[u8]) {
        match self.queue.back_mut() {
            Some(Piece::Owned(v)) if v.len() + bytes.len() <= SEPARATE_AT * 4 => {
                v.extend_from_slice(bytes)
            }
            _ => {
                // Room for the frames that usually follow (a broadcast
                // queues frame after frame), instead of growing 2x from
                // one small frame.
                let start = START_BUFFER.max(usize::from(self.last_owned));
                let mut v = Vec::with_capacity(bytes.len().max(start));
                v.extend_from_slice(bytes);
                self.queue.push_back(Piece::Owned(v));
            }
        }
        self.queued += bytes.len();
        self.total += bytes.len() as u64;
    }

    /// Appends a buffer of ours: taken as it is when nothing small waits
    /// before it, copied onto the last piece otherwise.
    fn push_owned(&mut self, bytes: Vec<u8>) {
        match self.queue.back() {
            Some(Piece::Owned(v)) if v.len() + bytes.len() <= SEPARATE_AT * 4 => {
                self.push_bytes(&bytes)
            }
            _ => {
                let n = bytes.len();
                if self.queue.capacity() == 0 {
                    self.queue.reserve(8);
                }
                self.queue.push_back(Piece::Owned(bytes));
                self.queued += n;
                self.total += n as u64;
            }
        }
    }

    fn push_piece(&mut self, piece: Piece) {
        let n = piece.as_ref().len();
        match &piece {
            Piece::Owned(v) if v.len() < SEPARATE_AT => return self.push_bytes(v),
            Piece::Shared(s) if s.len() <= SHARE_FROM => return self.push_bytes(s),
            _ => {}
        }
        if self.queue.capacity() == 0 {
            // Room for a burst at once (a broadcast queues frame after
            // frame), instead of growing 4, 8, 16.
            self.queue.reserve(8);
        }
        self.queue.push_back(piece);
        self.queued += n;
        self.total += n as u64;
    }

    fn wake_all(&mut self) {
        for w in self.waiters.drain(..) {
            crate::wake(w);
        }
    }
}

/// Marks the connection broken if a writer is dropped part-way: what it
/// wrote of a frame is unknown, so nothing more can follow it.
struct Driving<'a> {
    tx: &'a RefCell<Tx>,
    armed: bool,
}

impl Drop for Driving<'_> {
    fn drop(&mut self) {
        if self.armed {
            if let Ok(mut tx) = self.tx.try_borrow_mut() {
                tx.failed = true;
                tx.writing = false;
                tx.wake_all();
            }
        }
    }
}

// -------------------------------------------------------------- connection

/// Clears the receiving flag when a `recv` ends or is dropped.
struct Receiving<'a>(&'a Cell<bool>);

impl Drop for Receiving<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

/// What processing received bytes came to.
enum Step {
    More,
    Message(Message),
    Closed,
}

/// What a wait for input ended with.
enum Woken {
    Input(io::Result<Chunk>),
    Alarm(Rang),
}

pub(crate) struct Inner {
    io: RefCell<Option<Io>>,
    /// We are the server: frames we send are not masked.
    server: bool,
    settings: Settings,
    protocol: Option<Box<str>>,
    peer: Option<SocketAddr>,
    /// Boxed, like `peer_close`: most connections have none, and each
    /// byte here is paid by every open connection.
    codec: Option<Box<RefCell<Codec>>>,
    rx: RefCell<Rx>,
    tx: RefCell<Tx>,
    alarm: RefCell<Alarm>,
    receiving: Cell<bool>,
    /// When something last arrived, and whether a ping went out since.
    last_input: Cell<Instant>,
    ping_sent: Cell<bool>,
    /// Receiving is over: `recv` returns `Ok(None)` from now on.
    rx_done: Cell<bool>,
    /// When our close frame was queued.
    close_sent: Cell<Option<Instant>>,
    peer_close: RefCell<Option<Box<CloseFrame>>>,
}

impl Inner {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        io: Io,
        server: bool,
        settings: Settings,
        protocol: Option<String>,
        peer: Option<SocketAddr>,
        codec: Option<Codec>,
        input: Vec<u8>,
    ) -> Self {
        let deflate = codec.is_some();
        Self {
            io: RefCell::new(Some(io)),
            server,
            settings,
            protocol: protocol.map(String::into_boxed_str),
            peer,
            codec: codec.map(|c| Box::new(RefCell::new(c))),
            rx: RefCell::new(Rx {
                rest: input,
                pos: 0,
                parser: Parser::new(server, deflate, settings.max_message),
            }),
            tx: RefCell::new(Tx::default()),
            alarm: RefCell::new(Alarm::new()),
            receiving: Cell::new(false),
            last_input: Cell::new(giong::time::turn_clock()),
            ping_sent: Cell::new(false),
            rx_done: Cell::new(false),
            close_sent: Cell::new(None),
            peer_close: RefCell::new(None),
        }
    }

    pub(crate) fn protocol(&self) -> Option<&str> {
        self.protocol.as_deref()
    }

    pub(crate) fn peer_addr(&self) -> Option<SocketAddr> {
        self.peer
    }

    pub(crate) fn peer_close(&self) -> Option<CloseFrame> {
        self.peer_close.borrow().as_deref().cloned()
    }

    pub(crate) fn queued_bytes(&self) -> usize {
        self.tx.borrow().queued
    }

    pub(crate) fn is_closed(&self) -> bool {
        let tx = self.tx.borrow();
        tx.closed || tx.failed
    }

    // ---- receiving

    // The transport is borrowed across the wait: shared borrows only, and
    // the one mutable borrow (`finish` dropping it) is a `try_borrow_mut`.
    #[allow(clippy::await_holding_refcell_ref)]
    pub(crate) async fn recv(self: &Rc<Self>) -> io::Result<Option<Message>> {
        assert!(
            !self.receiving.replace(true),
            "giong-http: two tasks called WebSocket::recv at once; only one task may receive"
        );
        let _receiving = Receiving(&self.receiving);
        loop {
            if self.rx_done.get() {
                return Ok(None);
            }
            match self.process(None)? {
                Step::Message(m) => return Ok(Some(m)),
                Step::Closed => return Ok(None),
                Step::More => {}
            }
            let woken = {
                let io = self.io.borrow();
                let Some(io) = io.as_ref() else {
                    self.rx_done.set(true);
                    return Ok(None);
                };
                let mut input = pin!(io.recv());
                let deadline = self.deadline();
                let watch_shutdown = self.close_sent.get().is_none();
                poll_fn(|cx| {
                    if let Poll::Ready(r) = input.as_mut().poll(cx) {
                        return Poll::Ready(Woken::Input(r));
                    }
                    let mut alarm = self.alarm.borrow_mut();
                    let rang = if watch_shutdown {
                        alarm.poll_until(deadline, cx)
                    } else {
                        alarm.poll_deadline(deadline, cx)
                    };
                    rang.map(Woken::Alarm)
                })
                .await
            };
            match woken {
                Woken::Input(Ok(chunk)) if chunk.is_empty() => {
                    self.rx_done.set(true);
                    let we_closed = self.close_sent.get().is_some();
                    {
                        let mut tx = self.tx.borrow_mut();
                        tx.closed = true;
                        tx.shutdown = true;
                    }
                    self.kick();
                    if we_closed {
                        return Ok(None);
                    }
                    return Err(error(
                        Code::WebSocketAbnormalClose,
                        "the peer closed the connection without a close frame",
                        "nothing to fix here if the peer went away (a closed tab, a lost \
                         network); otherwise make the client close with a close frame",
                    ));
                }
                Woken::Input(Ok(chunk)) => {
                    self.last_input.set(giong::time::turn_clock());
                    self.ping_sent.set(false);
                    match self.process(Some(&chunk))? {
                        Step::Message(m) => return Ok(Some(m)),
                        Step::Closed => return Ok(None),
                        Step::More => {}
                    }
                }
                Woken::Input(Err(e)) => {
                    self.rx_done.set(true);
                    let mut tx = self.tx.borrow_mut();
                    tx.closed = true;
                    tx.failed = true;
                    tx.wake_all();
                    return Err(e);
                }
                Woken::Alarm(Rang::Shutdown) => {
                    self.queue_close(1001, b"the server is shutting down");
                }
                Woken::Alarm(Rang::Deadline) => {
                    if self.close_sent.get().is_some() {
                        // The peer did not answer our close in time.
                        self.rx_done.set(true);
                        self.tx.borrow_mut().shutdown = true;
                        self.kick();
                        return Ok(None);
                    }
                    if !self.ping_sent.get() {
                        self.ping_sent.set(true);
                        // Half the idle timeout without a byte: a good sign
                        // that the waits to come are long as well.
                        if let Some(io) = self.io.borrow().as_ref() {
                            io.rest();
                        }
                        self.queue_control(frame::PING, b"");
                        self.kick();
                    } else {
                        self.rx_done.set(true);
                        self.queue_close(1001, b"idle timeout");
                        return Err(error(
                            Code::WebSocketTimeout,
                            "the peer sent nothing, not even a pong, within the idle timeout",
                            "raise websocket::Config::idle_timeout, or check the peer is \
                             still there; giong pings an idle peer after half of it",
                        ));
                    }
                }
                #[allow(unreachable_patterns)]
                Woken::Alarm(_) => {}
            }
        }
    }

    /// When the wait for input must end: the closing handshake's limit,
    /// or the idle timeout's (half of it before a ping).
    fn deadline(&self) -> Instant {
        if let Some(at) = self.close_sent.get() {
            return at + CLOSE_TIMEOUT;
        }
        let idle = crate::bounded(self.settings.idle);
        let last = self.last_input.get();
        if self.ping_sent.get() {
            last + idle
        } else {
            last + idle / 2
        }
    }

    /// Takes frames from what was kept and from `chunk`, until a message,
    /// the close, or the end of the bytes.
    fn process(self: &Rc<Self>, chunk: Option<&[u8]>) -> io::Result<Step> {
        let mut chunk = chunk;
        loop {
            let event = {
                let mut rx = self.rx.borrow_mut();
                let Rx { rest, pos, parser } = &mut *rx;
                if let Some(c) = chunk {
                    if *pos < rest.len() {
                        // A head cut short waits in `rest`: what follows
                        // joins it.
                        rest.extend_from_slice(c);
                        chunk = None;
                    }
                }
                if *pos < rest.len() {
                    let (n, event) = parser.feed(&rest[*pos..]);
                    *pos += n;
                    if *pos == rest.len() {
                        rest.clear();
                        *pos = 0;
                    }
                    event
                } else if let Some(c) = chunk {
                    let (n, event) = parser.feed(c);
                    let left = &c[n..];
                    if matches!(event, Ok(Event::Control(..))) {
                        // Frames may follow in the chunk.
                        chunk = Some(left);
                    } else {
                        // Kept for the next call: a head cut short, or
                        // the frames after a message.
                        rest.extend_from_slice(left);
                        chunk = None;
                    }
                    event
                } else {
                    return Ok(Step::More);
                }
            };
            match event {
                Err(fail) => return Err(self.fail(fail)),
                Ok(Event::More) => return Ok(Step::More),
                Ok(Event::Message(raw)) => return self.finish_message(raw).map(Step::Message),
                Ok(Event::Control(op, payload)) => {
                    if let Some(step) = self.control(op, payload)? {
                        return Ok(step);
                    }
                }
            }
        }
    }

    fn finish_message(self: &Rc<Self>, raw: Raw) -> io::Result<Message> {
        let payload = if raw.compressed {
            let codec = self
                .codec
                .as_ref()
                .expect("RSV1 is refused without deflate");
            match codec
                .borrow_mut()
                .decompress(&raw.payload, self.settings.max_message)
            {
                Ok(p) => p,
                Err(InflateError::TooLarge) => return Err(self.fail(Fail::TooLarge)),
                Err(InflateError::Invalid) => return Err(self.fail(Fail::Compression)),
            }
        } else {
            raw.payload
        };
        if raw.opcode == frame::TEXT {
            match String::from_utf8(payload) {
                Ok(s) => Ok(Message::Text(s)),
                Err(_) => Err(self.fail(Fail::Utf8)),
            }
        } else {
            Ok(Message::Binary(payload))
        }
    }

    /// Handles a control frame: `Some` when it ends receiving.
    fn control(self: &Rc<Self>, op: u8, payload: Vec<u8>) -> io::Result<Option<Step>> {
        match op {
            frame::PING => {
                if self.close_sent.get().is_none() {
                    self.queue_control(frame::PONG, &payload);
                    self.kick();
                }
                Ok(None)
            }
            frame::PONG => Ok(None),
            _ => {
                let close = match parse_close(&payload) {
                    Ok(c) => c,
                    Err(fail) => return Err(self.fail(fail)),
                };
                let code = close.code.0;
                *self.peer_close.borrow_mut() = Some(Box::new(close));
                self.rx_done.set(true);
                if self.close_sent.get().is_none() {
                    // Echo the code (none for none), then end.
                    if code == CloseCode::NO_STATUS.0 {
                        self.queue_control(frame::CLOSE, b"");
                    } else {
                        self.queue_control(frame::CLOSE, &code.to_be_bytes());
                    }
                    self.close_sent.set(Some(giong::time::turn_clock()));
                    self.tx.borrow_mut().closed = true;
                }
                self.tx.borrow_mut().shutdown = true;
                self.kick();
                Ok(Some(Step::Closed))
            }
        }
    }

    /// Fails the connection: our close frame with the code goes out, and
    /// receiving ends.
    fn fail(self: &Rc<Self>, fail: Fail) -> io::Error {
        self.rx_done.set(true);
        self.queue_close(fail.close_code(), b"");
        fail.into_error()
    }

    /// Queues our close frame, once, and the end of sending after it.
    fn queue_close(self: &Rc<Self>, code: u16, reason: &[u8]) {
        if self.close_sent.get().is_some() {
            return;
        }
        let mut payload = Vec::with_capacity(2 + reason.len());
        payload.extend_from_slice(&code.to_be_bytes());
        payload.extend_from_slice(reason);
        self.queue_control(frame::CLOSE, &payload);
        self.close_sent.set(Some(giong::time::turn_clock()));
        {
            let mut tx = self.tx.borrow_mut();
            tx.closed = true;
            if self.rx_done.get() {
                tx.shutdown = true;
            }
        }
        self.kick();
    }

    // ---- sending

    /// Queues a control frame (it may follow our close only if it is the
    /// close itself, which is queued once).
    fn queue_control(&self, opcode: u8, payload: &[u8]) {
        let mut tx = self.tx.borrow_mut();
        if tx.closed || tx.failed {
            return;
        }
        let mut buf = Vec::with_capacity(frame::MAX_HEAD + payload.len());
        self.encode_into(&mut buf, true, false, opcode, payload);
        tx.push_bytes(&buf);
    }

    /// A mask for a frame we send, if we are the client.
    fn mask(&self) -> Option<[u8; 4]> {
        if self.server {
            None
        } else {
            Some(super::random_u32().to_ne_bytes())
        }
    }

    /// Writes a whole frame (head and payload) into `buf`.
    fn encode_into(&self, buf: &mut Vec<u8>, fin: bool, rsv1: bool, opcode: u8, payload: &[u8]) {
        let mask = self.mask();
        frame::write_head(buf, fin, rsv1, opcode, payload.len(), mask);
        let start = buf.len();
        buf.extend_from_slice(payload);
        if let Some(m) = mask {
            frame::apply_mask(&mut buf[start..], m, 0);
        }
    }

    /// Queues a data message; returns how many bytes must be written for
    /// it to be out.
    fn queue_message(&self, msg: Message) -> io::Result<u64> {
        let (opcode, payload) = match msg {
            Message::Text(s) => (frame::TEXT, s.into_bytes()),
            Message::Binary(b) => (frame::BINARY, b),
        };
        let (rsv1, mut payload) = match &self.codec {
            Some(codec) if payload.len() >= MIN_SIZE => {
                let mut out = Vec::with_capacity(payload.len() / 2 + 16);
                codec.borrow_mut().compress(&payload, &mut out);
                (true, out)
            }
            _ => (false, payload),
        };
        let mut tx = self.tx.borrow_mut();
        if tx.failed || tx.closed {
            return Err(closed());
        }
        let mask = self.mask();
        let mut head = Vec::with_capacity(frame::MAX_HEAD);
        frame::write_head(&mut head, true, rsv1, opcode, payload.len(), mask);
        if let Some(m) = mask {
            frame::apply_mask(&mut payload, m, 0);
        }
        if payload.len() >= SEPARATE_AT {
            tx.push_bytes(&head);
            tx.push_piece(Piece::Owned(payload));
        } else if tx.queue.is_empty() && payload.capacity() - payload.len() >= head.len() {
            // The frame built in the payload's own buffer: no copy beyond
            // moving the payload up by the head's few bytes.
            let n = head.len();
            payload.splice(0..0, head);
            debug_assert!(payload.len() >= n);
            tx.push_owned(payload);
        } else {
            head.reserve(payload.len());
            head.extend_from_slice(&payload);
            tx.push_owned(head);
        }
        Ok(tx.total)
    }

    /// Queues a frame encoded once for many connections.
    fn queue_frame(&self, bytes: &Rc<[u8]>) -> io::Result<u64> {
        let mut tx = self.tx.borrow_mut();
        if tx.failed || tx.closed {
            return Err(closed());
        }
        if self.server {
            // The shared bytes themselves, not a copy: one frame for
            // thousands of connections costs a reference count each.
            tx.push_piece(Piece::Shared(bytes.clone()));
        } else {
            // A client masks every frame: the shared bytes are re-encoded.
            let head = frame::parse_head(bytes, false, true)
                .ok()
                .flatten()
                .expect("a Frame holds one valid frame");
            let mut buf = Vec::with_capacity(bytes.len() + 4);
            self.encode_into(
                &mut buf,
                head.fin,
                head.rsv1,
                head.opcode,
                &bytes[head.size..],
            );
            tx.push_bytes(&buf);
        }
        Ok(tx.total)
    }

    pub(crate) async fn send(self: &Rc<Self>, msg: Message) -> io::Result<()> {
        let target = self.queue_message(msg)?;
        if self.batching() {
            return Ok(());
        }
        self.written_up_to(target).await
    }

    pub(crate) async fn send_frame(self: &Rc<Self>, bytes: &Rc<[u8]>) -> io::Result<()> {
        let target = self.queue_frame(bytes)?;
        if self.batching() {
            return Ok(());
        }
        self.written_up_to(target).await
    }

    /// Whether a frame just queued may go out with the next ones instead
    /// of being written now: received bytes wait to be read, so the
    /// handler is about to take its next message without waiting, and the
    /// answers to a burst of messages leave in one write. A writer task
    /// is started, which writes the queue when this task next waits, so
    /// nothing stays queued past that. Not while the queue is over
    /// `max_queued_bytes`: then the sender waits, as always.
    fn batching(self: &Rc<Self>) -> bool {
        let waiting = {
            let rx = self.rx.borrow();
            rx.pos < rx.rest.len()
        };
        if !waiting || self.tx.borrow().queued > self.settings.max_queued {
            return false;
        }
        self.kick();
        true
    }

    pub(crate) fn queue(self: &Rc<Self>, bytes: &Rc<[u8]>) -> io::Result<()> {
        let mut tx = self.tx.borrow_mut();
        if tx.queued + bytes.len() > self.settings.max_queued && tx.queued > 0 {
            return Err(queue_full());
        }
        if self.server && bytes.len() <= SHARE_FROM && !tx.failed && !tx.closed {
            // The broadcast's hot path, once per subscriber and frame: one
            // borrow, the bytes copied onto the last buffer, and a writer
            // started only if none runs.
            tx.push_bytes(bytes);
            if tx.writing {
                return Ok(());
            }
            tx.writing = true;
            drop(tx);
            self.spawn_writer();
            return Ok(());
        }
        drop(tx);
        self.queue_frame(bytes)?;
        self.kick();
        Ok(())
    }

    pub(crate) async fn close(self: &Rc<Self>, code: CloseCode, reason: &str) -> io::Result<()> {
        assert!(
            frame::valid_close_code(code.0),
            "giong-http: close code {} may not be sent; use 1000-1003, 1007-1014 or 3000-4999",
            code.0
        );
        let mut end = reason.len().min(frame::MAX_CONTROL - 2);
        while !reason.is_char_boundary(end) {
            end -= 1;
        }
        if self.close_sent.get().is_some() {
            return Ok(());
        }
        if self.tx.borrow().failed {
            return Err(closed());
        }
        self.queue_close(code.0, &reason.as_bytes()[..end]);
        let target = self.tx.borrow().total;
        self.written_up_to(target).await
    }

    /// Waits until the queue has been written up to `target`, writing it
    /// in this task if nobody else is.
    async fn written_up_to(self: &Rc<Self>, target: u64) -> io::Result<()> {
        loop {
            let drive = poll_fn(|cx| {
                let mut tx = self.tx.borrow_mut();
                if tx.written >= target {
                    return Poll::Ready(Ok(false));
                }
                if tx.failed {
                    return Poll::Ready(Err(closed()));
                }
                if !tx.writing {
                    tx.writing = true;
                    return Poll::Ready(Ok(true));
                }
                tx.waiters.push(giong::companion::kept_waker(cx.waker()));
                Poll::Pending
            })
            .await?;
            if !drive {
                return Ok(());
            }
            // Boxed: a write's future is large, and a `send` future sits in
            // every handler's future for as long as its connection lives,
            // most of it waiting in `recv`. Outside this task's budget: others
            // wait for the one writer, and their frames go out with it.
            Box::pin(giong::budget::run_outside(self.drive(Some(target)))).await?;
        }
    }

    /// Starts a writer task if bytes wait and nobody writes.
    fn kick(self: &Rc<Self>) {
        let mut tx = self.tx.borrow_mut();
        if tx.writing || tx.failed || (tx.queue.is_empty() && !(tx.shutdown && !tx.shut)) {
            return;
        }
        tx.writing = true;
        drop(tx);
        self.spawn_writer();
    }

    /// Starts a writer task. Its first poll comes at the end of the batch
    /// of tasks running now: frames that other tasks of the batch queue
    /// after this one (a broadcast's next messages) go out in the same
    /// write, and that write reaches the kernel in this turn of the event
    /// loop rather than the next.
    fn spawn_writer(self: &Rc<Self>) {
        let me = self.clone();
        let write = async move {
            let _ = me.drive(None).await;
        };
        // For all who send: outside the budget of the task that queued first.
        drop(giong::budget::outside(|| giong::spawn_at_turn_end(write)));
    }

    /// Writes the queue (up to `target`, or all of it), as the one writer.
    // As in `recv`: the transport's borrows across awaits are shared.
    #[allow(clippy::await_holding_refcell_ref)]
    async fn drive(self: &Rc<Self>, target: Option<u64>) -> io::Result<()> {
        let mut guard = Driving {
            tx: &self.tx,
            armed: true,
        };
        let shut = loop {
            let (batch, bytes) = {
                let mut tx = self.tx.borrow_mut();
                let reached = target.is_some_and(|t| tx.written >= t);
                if tx.queue.is_empty() || reached {
                    tx.wake_all();
                    if !tx.queue.is_empty() {
                        // Others' frames wait: a writer task of its own
                        // takes over, so that this send returns.
                        drop(tx);
                        guard.armed = false;
                        self.spawn_writer();
                        return Ok(());
                    }
                    if tx.shutdown && !tx.shut {
                        tx.shut = true;
                        break true;
                    }
                    tx.writing = false;
                    break false;
                }
                let n = tx.queue.len().min(MAX_PIECES);
                let batch: Vec<Piece> = if n == tx.queue.len() {
                    Vec::from(std::mem::take(&mut tx.queue))
                } else {
                    tx.queue.drain(..n).collect()
                };
                let bytes: usize = batch.iter().map(|p| p.as_ref().len()).sum();
                tx.queued -= bytes;
                let owned: usize = batch
                    .iter()
                    .map(|p| match p {
                        Piece::Owned(v) => v.len(),
                        Piece::Shared(_) => 0,
                    })
                    .sum();
                tx.last_owned = owned.min(usize::from(u16::MAX)) as u16;
                let mut batch = batch;
                let batch = if batch.len() == 1 {
                    Batch::One(batch.pop().expect("one"))
                } else if bytes <= COALESCE_UP_TO {
                    // Small frames go out as one buffer: copying them costs
                    // less than the vectored write's list of pieces.
                    let mut one = Vec::with_capacity(bytes);
                    for p in &batch {
                        one.extend_from_slice(p.as_ref());
                    }
                    Batch::One(Piece::Owned(one))
                } else {
                    Batch::Many(batch)
                };
                (batch, bytes)
            };
            let res = {
                let io = self.io.borrow();
                match io.as_ref() {
                    Some(io) => io.write(batch).await,
                    None => Err(closed()),
                }
            };
            let mut tx = self.tx.borrow_mut();
            match res {
                Ok(()) => {
                    tx.written += bytes as u64;
                    tx.wake_all();
                    if target.is_none() {
                        // A writer task of its own, woken by the write's
                        // result at the start of a turn: the frames that
                        // the turn's other tasks queue (a broadcast's next
                        // messages) go out together at its end, rather
                        // than some now and the rest a turn later.
                        drop(tx);
                        giong::yield_to_turn_end().await;
                    }
                }
                Err(e) => {
                    tx.failed = true;
                    tx.writing = false;
                    tx.queue.clear();
                    tx.queued = 0;
                    tx.wake_all();
                    guard.armed = false;
                    return Err(e);
                }
            }
        };
        if shut {
            if let Some(io) = self.io.borrow().as_ref() {
                io.close_write().await;
            }
            let mut tx = self.tx.borrow_mut();
            tx.writing = false;
            tx.wake_all();
        }
        guard.armed = false;
        Ok(())
    }

    /// The end of a server connection, once its `on_open` future returned
    /// (`panicked`: it panicked): our close frame if not sent yet, the
    /// peer's answer read for at most [`CLOSE_TIMEOUT`], then the
    /// transport closed.
    pub(crate) async fn finish(self: &Rc<Self>, panicked: bool) {
        if panicked {
            self.queue_close(1011, b"");
        } else {
            self.queue_close(1000, b"");
        }
        if !self.receiving.get() {
            // Messages that still arrive are dropped.
            while let Ok(Some(_)) = self.recv().await {}
        }
        {
            let mut tx = self.tx.borrow_mut();
            tx.shutdown = true;
        }
        self.kick();
        // The close frame and the end of sending go out, within the limit.
        let until = giong::time::turn_clock() + CLOSE_TIMEOUT;
        let _ = giong::time::timeout(
            until.saturating_duration_since(giong::time::turn_clock()),
            poll_fn(|cx: &mut Context<'_>| {
                let mut tx = self.tx.borrow_mut();
                if !tx.writing || tx.failed {
                    return Poll::Ready(());
                }
                tx.waiters.push(giong::companion::kept_waker(cx.waker()));
                Poll::Pending
            }),
        )
        .await;
        // Clones the handler kept elsewhere no longer hold the socket open.
        if let Ok(mut io) = self.io.try_borrow_mut() {
            drop(io.take());
        }
        let mut tx = self.tx.borrow_mut();
        tx.closed = true;
        tx.failed = true;
        tx.wake_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A broadcast of small frames queues a few buffers per connection,
    /// not a piece per frame, and the writer takes them whole: a backlog
    /// of a million frames once cost a move of every piece left per write
    /// of 64, and the server fell behind for good (#793).
    #[test]
    fn small_shared_frames_wait_as_a_few_buffers() {
        let mut bytes = vec![0x82u8, 62];
        bytes.extend_from_slice(&[7; 62]);
        let frame: Rc<[u8]> = bytes.into();
        let mut tx = Tx::default();
        let n = 100_000;
        for _ in 0..n {
            tx.push_piece(Piece::Shared(frame.clone()));
        }
        let bytes = n * frame.len();
        assert_eq!(tx.queued, bytes);
        assert_eq!(tx.total, bytes as u64);
        assert!(
            tx.queue.len() <= bytes / (SEPARATE_AT * 4) + 1,
            "{} pieces for {n} frames",
            tx.queue.len()
        );
        // Not one shared reference is held: the frames were copied.
        assert_eq!(Rc::strong_count(&frame), 1);
        let joined: Vec<u8> = tx.queue.iter().flat_map(|p| p.as_ref().to_vec()).collect();
        assert!(joined.chunks(frame.len()).all(|c| c == &frame[..]));

        // A large frame stays shared, behind the copies, in order.
        let big: Rc<[u8]> = vec![1u8; SHARE_FROM + 1].into();
        tx.push_piece(Piece::Shared(big.clone()));
        assert_eq!(Rc::strong_count(&big), 2);
        assert!(matches!(tx.queue.back(), Some(Piece::Shared(_))));
    }

    fn client_frame(fin: bool, opcode: u8, payload: &[u8]) -> Vec<u8> {
        let mask = [0x37, 0xfa, 0x21, 0x3d];
        let mut out = Vec::new();
        frame::write_head(&mut out, fin, false, opcode, payload.len(), Some(mask));
        let start = out.len();
        out.extend_from_slice(payload);
        frame::apply_mask(&mut out[start..], mask, 0);
        out
    }

    fn feed_all(p: &mut Parser, data: &[u8], step: usize) -> Vec<Result<(u8, Vec<u8>), Fail>> {
        let mut events = Vec::new();
        let mut rest: Vec<u8> = Vec::new();
        for piece in data.chunks(step.max(1)) {
            rest.extend_from_slice(piece);
            loop {
                let (n, ev) = p.feed(&rest);
                rest.drain(..n);
                match ev {
                    Ok(Event::More) => break,
                    Ok(Event::Message(raw)) => events.push(Ok((raw.opcode, raw.payload))),
                    Ok(Event::Control(op, payload)) => events.push(Ok((op, payload))),
                    Err(e) => {
                        events.push(Err(e));
                        return events;
                    }
                }
            }
        }
        events
    }

    #[test]
    fn fragmented_messages_and_interleaved_control_frames() {
        let mut wire = client_frame(false, frame::TEXT, b"Hel");
        wire.extend(client_frame(true, frame::PING, b"p"));
        wire.extend(client_frame(false, frame::CONTINUATION, b"lo, "));
        wire.extend(client_frame(true, frame::CONTINUATION, "wörld".as_bytes()));
        wire.extend(client_frame(true, frame::BINARY, &[0, 1, 2]));
        wire.extend(client_frame(true, frame::BINARY, &[]));
        for step in [1, 2, 3, 7, 1000] {
            let mut p = Parser::new(true, false, 1 << 20);
            let events = feed_all(&mut p, &wire, step);
            assert_eq!(
                events,
                vec![
                    Ok((frame::PING, b"p".to_vec())),
                    Ok((frame::TEXT, "Hello, wörld".as_bytes().to_vec())),
                    Ok((frame::BINARY, vec![0, 1, 2])),
                    Ok((frame::BINARY, vec![])),
                ],
                "step {step}"
            );
        }
    }

    #[test]
    fn invalid_utf8_fails_at_the_frame_that_has_it() {
        // The first fragment is fine, the second has a byte that can
        // never be UTF-8: the failure comes before the message ends.
        let mut wire = client_frame(false, frame::TEXT, "κόσμε".as_bytes());
        wire.extend(client_frame(
            false,
            frame::CONTINUATION,
            &[0xce, 0xba, 0xff],
        ));
        let mut p = Parser::new(true, false, 1 << 20);
        assert_eq!(feed_all(&mut p, &wire, 1000), vec![Err(Fail::Utf8)]);
        // A character cut between fragments is fine.
        let euro = "€".as_bytes();
        let mut wire = client_frame(false, frame::TEXT, &euro[..1]);
        wire.extend(client_frame(true, frame::CONTINUATION, &euro[1..]));
        let mut p = Parser::new(true, false, 1 << 20);
        assert_eq!(
            feed_all(&mut p, &wire, 1),
            vec![Ok((frame::TEXT, euro.to_vec()))]
        );
        // Cut short at the end of the message is not.
        let wire = client_frame(true, frame::TEXT, &euro[..2]);
        let mut p = Parser::new(true, false, 1 << 20);
        assert_eq!(feed_all(&mut p, &wire, 1000), vec![Err(Fail::Utf8)]);
    }

    #[test]
    fn sequence_and_size_errors() {
        let mut p = Parser::new(true, false, 1 << 20);
        let wire = client_frame(true, frame::CONTINUATION, b"x");
        assert_eq!(feed_all(&mut p, &wire, 100), vec![Err(Fail::Sequence)]);
        let mut wire = client_frame(false, frame::TEXT, b"x");
        wire.extend(client_frame(true, frame::TEXT, b"y"));
        let mut p = Parser::new(true, false, 1 << 20);
        assert_eq!(feed_all(&mut p, &wire, 100), vec![Err(Fail::Sequence)]);
        let mut p = Parser::new(true, false, 10);
        let mut wire = client_frame(false, frame::BINARY, &[0; 6]);
        wire.extend(client_frame(true, frame::CONTINUATION, &[0; 6]));
        assert_eq!(feed_all(&mut p, &wire, 100), vec![Err(Fail::TooLarge)]);
    }

    #[test]
    fn close_payloads() {
        assert_eq!(parse_close(&[]).unwrap().code, CloseCode::NO_STATUS);
        assert_eq!(parse_close(&[3]), Err(Fail::CloseFrame));
        assert_eq!(parse_close(&[0x03, 0xe8]).unwrap().code, CloseCode::NORMAL);
        assert_eq!(parse_close(&[0x03, 0xed]), Err(Fail::CloseFrame));
        let mut p = vec![0x03, 0xe8];
        p.extend_from_slice(b"bye");
        assert_eq!(parse_close(&p).unwrap().reason, "bye");
        p.push(0xff);
        assert_eq!(parse_close(&p), Err(Fail::Utf8));
    }
}
