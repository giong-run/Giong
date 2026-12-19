//! The server side of an HTTP/3 connection (RFC 9114) over giong-quic.
//!
//! QUIC gives every request a stream of its own, with its own flow control,
//! so a connection here is a set of small tasks and no shared state machine:
//! one task per request stream, one per unidirectional stream the client
//! opens (its control stream and its two QPACK streams), and the task that
//! accepts them. Handlers see the same [`Request`] and return the same
//! [`Response`] as over HTTP/1.1 and HTTP/2, and the limits of the server
//! (`max_head_size`, `max_body_size`, the timeouts, the worker's budget for
//! buffered requests) apply the same way.
//!
//! The server encodes its field sections with static references and
//! literals. It announces a QPACK dynamic table for the client's encoder
//! only when `Server::qpack_table_size` asks for one (none by default);
//! a request whose field section needs insertions that have not arrived
//! waits for them.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::future::{poll_fn, Future};
use std::pin::{pin, Pin};
use std::rc::Rc;
use std::task::{Context, Poll, Waker};
use std::time::Instant;

use giong::time::timeout;
use giong_quic::{Connection, RecvStream, SendStream};

use super::frame::{
    self, kind, read_varint, write_varint, Code, Error, Header, Need, On, Settings, StreamType,
};
use super::qpack::{self, Encoder};
use super::qpack_conn::Decoder;
use crate::body::{Failure, Next, Pipe, RateClock};
use crate::budget::{self, Charge};
use crate::h2::hpack::Index;
use crate::h2::request::{Builder, Built, TrailerBlock};
use crate::priority::{self, DEFAULT_URGENCY};
use crate::request::BodyBytes;
use crate::response::{Body, Response};
use crate::server::{catching, drop_quietly, panicked, Config, Handler};
use crate::trailers::Trailers;

/// The largest SETTINGS frame read. The three settings HTTP/3 defines take
/// under 30 bytes.
const MAX_SETTINGS_FRAME: u64 = 4 * 1024;
/// Frames of unknown types (RFC 9114, section 9: to be ignored) and empty
/// DATA frames tolerated on one stream. A client that sends more only
/// keeps the server busy.
const MAX_IDLE_FRAMES: u32 = 1024;
/// Bytes handed to QUIC in one write, each under the write timeout.
const WRITE_PIECE: usize = 16 * 1024;
/// Bytes read from a file at a time.
const FILE_PIECE: u64 = 64 * 1024;
/// A DATA frame up to this size is written together with its header.
const SMALL_BODY: usize = 1024;

/// The largest identifier of a request stream: what the first GOAWAY of a
/// shutdown in two steps announces (RFC 9114, section 5.2), so that the
/// client sends no new requests while those already on their way are
/// still taken.
const LAST_REQUEST_ID: u64 = (1 << 62) - 4;

/// PRIORITY_UPDATE frames kept for requests whose head has not been read
/// yet (RFC 9218, section 7: a server buffers a limited number); the
/// oldest goes when one more comes.
const MAX_PENDING_PRIORITIES: usize = 64;

/// The longest PRIORITY_UPDATE frame read: a stream ID and a short
/// dictionary. Longer ones are skipped, as frames this server does not
/// understand are.
const MAX_PRIORITY_UPDATE: u64 = 256;

/// The longest the round-trip time makes the first step of a shutdown:
/// longer than `shutdown_linger` only on a slow path, and never by more
/// than this.
const MAX_LINGER_RTT: std::time::Duration = std::time::Duration::from_secs(1);

/// Why work on a stream stops early.
enum Stop {
    /// A connection error: the connection is closed with its code.
    Conn(Error),
    /// A stream error: the stream is reset with this code, and the
    /// connection goes on.
    Stream(Code),
    /// The peer reset the stream or the connection is gone: nothing to say.
    Gone,
}

impl From<Error> for Stop {
    fn from(e: Error) -> Self {
        Stop::Conn(e)
    }
}

fn fatal(code: Code, what: &'static str) -> Stop {
    Stop::Conn(Error::new(code, what))
}

/// What the tasks of one connection share.
struct Conn {
    quic: Connection,
    cfg: Config,
    /// A connection error was sent, or the connection was closed.
    closed: Cell<bool>,
    /// Which of the client's critical streams exist: control (1), QPACK
    /// encoder (2), QPACK decoder (4).
    critical: Cell<u8>,
    /// The largest MAX_PUSH_ID the client sent.
    max_push_id: Cell<Option<u64>>,
    /// The identifier in the client's last GOAWAY.
    goaway: Cell<Option<u64>>,
    /// Request streams being served, and who waits for there to be none.
    active: Cell<usize>,
    idle: Cell<Option<Waker>>,
    /// Response bytes the streams hold that QUIC has not taken yet, and how
    /// many they may hold before handlers wait: the rule of HTTP/2 (see
    /// `h2::budget`). Every handler of a connection runs at once, each in
    /// its stream's task, and a client that gives no flow-control credit
    /// would otherwise make the connection hold every answer it asked for
    /// until the write timeout.
    unsent: Cell<u64>,
    unsent_budget: u64,
    /// The tasks of handlers waiting for `unsent` to fall below the budget,
    /// in the order they began to wait. One is woken at a time: when the
    /// bytes fall below the budget, and then by each waiting handler that
    /// gets through, so that a release near the budget wakes one task, not
    /// every waiting one (#282).
    parked: RefCell<VecDeque<Waker>>,
    /// The QPACK decoder, when the client is allowed a dynamic table
    /// (`Server::qpack_table_size`).
    qpack: Option<Rc<Decoder>>,
    /// Urgencies from PRIORITY_UPDATE frames, by request stream, that the
    /// request takes when its head is read: such a frame may come first,
    /// and overrides the request's `priority` field (RFC 9218, section
    /// 7). At most [`MAX_PENDING_PRIORITIES`].
    priorities: RefCell<Vec<(u64, u8)>>,
}

impl Conn {
    /// A PRIORITY_UPDATE for request stream `id`: applied now to a stream
    /// QUIC has, and kept for the request to take when its head is read,
    /// so that the request's `priority` field does not override it.
    fn update_priority(&self, id: u64, urgency: u8) {
        self.quic.set_priority(id, priority::quic_priority(urgency));
        let mut pending = self.priorities.borrow_mut();
        if let Some(entry) = pending.iter_mut().find(|(s, _)| *s == id) {
            entry.1 = urgency;
            return;
        }
        if pending.len() == MAX_PENDING_PRIORITIES {
            pending.remove(0);
        }
        pending.push((id, urgency));
    }

    /// Schedules the response on `send` by `urgency`, the request's, or
    /// by a PRIORITY_UPDATE that came for it.
    fn prioritize(&self, send: &mut SendStream, mut urgency: u8) {
        let mut pending = self.priorities.borrow_mut();
        if !pending.is_empty() {
            let id = send.id();
            if let Some(at) = pending.iter().position(|&(s, _)| s == id) {
                urgency = pending.remove(at).1;
            }
        }
        if urgency != DEFAULT_URGENCY {
            send.set_priority(priority::quic_priority(urgency));
        }
    }

    fn fail(&self, e: Error) {
        if !self.closed.replace(true) {
            self.quic.close(e.code as u32, e.what.as_bytes());
        }
    }

    /// Handlers wait: the connection holds as many response bytes as it
    /// may, and the client has not taken them yet. A waiting handler is
    /// not polled (so not started either) until the bytes are taken.
    /// `waiting` is the handler's own note that its task is in `parked`.
    fn handlers_wait(&self, cx: &Context<'_>, waiting: &mut bool) -> bool {
        if self.unsent.get() < self.unsent_budget {
            if *waiting {
                *waiting = false;
                self.leave(cx.waker());
            }
            return false;
        }
        let mut parked = self.parked.borrow_mut();
        // Woken and over the budget again, or polled for another reason
        // while it waits: its task stays in the queue once.
        if !*waiting || !parked.iter().any(|w| w.will_wake(cx.waker())) {
            #[cfg(test)]
            if *waiting {
                WOKEN_IN_VAIN.with(|n| n.set(n.get() + 1));
            }
            parked.push_back(cx.waker().clone());
        }
        *waiting = true;
        true
    }

    /// A waiting handler got through, or was dropped: its task leaves the
    /// queue, and, while the bytes are below the budget, the next waiting
    /// handler is woken to check for itself.
    fn leave(&self, waker: &Waker) {
        let next = {
            let mut parked = self.parked.borrow_mut();
            parked.retain(|w| !w.will_wake(waker));
            if self.unsent.get() < self.unsent_budget {
                parked.pop_front()
            } else {
                None
            }
        };
        if let Some(next) = next {
            next.wake();
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Waiting handlers woken that found the budget full again.
    pub(super) static WOKEN_IN_VAIN: Cell<usize> = const { Cell::new(0) };
}

/// Response bytes a stream holds, counted against its connection's budget
/// until they are handed to QUIC or the stream ends.
struct Held<'a> {
    conn: &'a Conn,
    bytes: u64,
}

impl<'a> Held<'a> {
    fn new(conn: &'a Conn) -> Self {
        Self { conn, bytes: 0 }
    }

    fn add(&mut self, n: usize) {
        self.bytes += n as u64;
        self.conn.unsent.set(self.conn.unsent.get() + n as u64);
    }

    fn release(&mut self, n: usize) {
        let n = (n as u64).min(self.bytes);
        self.bytes -= n;
        let conn = self.conn;
        conn.unsent.set(conn.unsent.get() - n);
        if conn.unsent.get() < conn.unsent_budget {
            // One at a time: the handler woken wakes the next once it gets
            // through (`Conn::handlers_wait`).
            let next = conn.parked.borrow_mut().pop_front();
            if let Some(next) = next {
                next.wake();
            }
        }
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        self.release(usize::try_from(self.bytes).unwrap_or(usize::MAX));
    }
}

/// One request stream being served.
struct Active(Rc<Conn>);

impl Drop for Active {
    fn drop(&mut self) {
        let conn = &self.0;
        conn.active.set(conn.active.get() - 1);
        if let Some(waker) = conn.idle.take() {
            waker.wake();
        }
    }
}

/// A stream being read: frames are cut out of what has arrived.
struct Reader {
    recv: RecvStream,
    /// What was read and not used yet starts at `at`.
    buf: Vec<u8>,
    at: usize,
    /// The stream's end was read.
    ended: bool,
}

impl Reader {
    fn new(recv: RecvStream) -> Self {
        Self {
            recv,
            buf: Vec::new(),
            at: 0,
            ended: false,
        }
    }

    fn rest(&self) -> &[u8] {
        &self.buf[self.at..]
    }

    fn consume(&mut self, n: usize) {
        self.at += n;
        if self.at == self.buf.len() {
            self.buf.clear();
            self.at = 0;
        }
    }

    fn append(&mut self, bytes: &[u8]) {
        if self.at > 0 {
            self.buf.drain(..self.at);
            self.at = 0;
        }
        self.buf.extend_from_slice(bytes);
    }

    /// Reads more of the stream; `false` at its end.
    async fn fill(&mut self) -> Result<bool, Stop> {
        if self.ended {
            return Ok(false);
        }
        match self.recv.read().await {
            Ok(Some(bytes)) => {
                self.append(&bytes);
                Ok(true)
            }
            Ok(None) => {
                self.ended = true;
                Ok(false)
            }
            Err(_) => Err(Stop::Gone),
        }
    }

    /// Takes what has arrived already, without waiting: after it, `ended`
    /// says whether the stream is known to be over.
    async fn peek(&mut self) -> Result<(), Stop> {
        if self.ended {
            return Ok(());
        }
        let arrived = {
            // Cancel safe: bytes leave the stream only when `read` completes.
            let mut read = pin!(self.recv.read());
            poll_fn(|cx| match read.as_mut().poll(cx) {
                Poll::Ready(read) => Poll::Ready(Some(read)),
                Poll::Pending => Poll::Ready(None),
            })
            .await
        };
        match arrived {
            Some(Ok(Some(bytes))) => self.append(&bytes),
            Some(Ok(None)) => self.ended = true,
            Some(Err(_)) => return Err(Stop::Gone),
            None => {}
        }
        Ok(())
    }

    /// The next frame header; `None` if the stream ends where a frame
    /// would start.
    async fn header(&mut self, on: On) -> Result<Option<Header>, Stop> {
        loop {
            if let Need::Got(header) = Header::read(self.rest(), on)? {
                self.consume(header.size);
                return Ok(Some(header));
            }
            if !self.fill().await? {
                if self.rest().is_empty() {
                    return Ok(None);
                }
                return Err(cut());
            }
        }
    }

    /// The whole payload of a frame, `len` bytes.
    async fn exact(&mut self, len: usize) -> Result<Vec<u8>, Stop> {
        while self.rest().len() < len {
            if !self.fill().await? {
                return Err(cut());
            }
        }
        let payload = self.rest()[..len].to_vec();
        self.consume(len);
        Ok(payload)
    }

    /// Reads past `len` bytes of payload without keeping them.
    async fn skip(&mut self, mut len: u64) -> Result<(), Stop> {
        loop {
            let n = (self.rest().len() as u64).min(len) as usize;
            self.consume(n);
            len -= n as u64;
            if len == 0 {
                return Ok(());
            }
            if !self.fill().await? {
                return Err(cut());
            }
        }
    }

    /// Some of the `left` bytes that remain of a DATA frame: at least one.
    async fn data(&mut self, left: &mut u64) -> Result<Vec<u8>, Stop> {
        while self.rest().is_empty() {
            if !self.fill().await? {
                return Err(cut());
            }
        }
        let n = (self.rest().len() as u64).min(*left) as usize;
        let piece = self.rest()[..n].to_vec();
        self.consume(n);
        *left -= n as u64;
        Ok(piece)
    }
}

/// A stream that ends inside a frame (RFC 9114, section 7.1).
fn cut() -> Stop {
    fatal(Code::FrameError, "a stream ends inside a frame")
}

enum Either<A, B> {
    Left(A),
    Right(B),
}

/// Whichever of the two completes first; the other is dropped.
async fn race<A: Future, B: Future>(a: A, b: B) -> Either<A::Output, B::Output> {
    let (mut a, mut b) = (pin!(a), pin!(b));
    poll_fn(|cx| {
        if let Poll::Ready(value) = a.as_mut().poll(cx) {
            return Poll::Ready(Either::Left(value));
        }
        if let Poll::Ready(value) = b.as_mut().poll(cx) {
            return Poll::Ready(Either::Right(value));
        }
        Poll::Pending
    })
    .await
}

/// Serves one HTTP/3 connection until it ends.
pub(crate) async fn serve<H: Handler>(quic: Connection, cfg: Config, handler: Rc<H>) {
    let conn = Rc::new(Conn {
        quic,
        cfg,
        closed: Cell::new(false),
        critical: Cell::new(0),
        max_push_id: Cell::new(None),
        goaway: Cell::new(None),
        active: Cell::new(0),
        idle: Cell::new(None),
        unsent: Cell::new(0),
        unsent_budget: crate::h2::budget(&cfg),
        parked: RefCell::new(VecDeque::new()),
        qpack: (cfg.qpack_table_size > 0).then(|| Rc::new(Decoder::new(cfg.qpack_table_size))),
        priorities: RefCell::new(Vec::new()),
    });
    // The decoder's stream writer and the requests waiting for insertions
    // end with the connection, however `serve` ends.
    let _qpack = conn.qpack.clone().map(|decoder| {
        let (conn, writer) = (conn.clone(), decoder.clone());
        drop(giong::spawn(async move { writer.write(&conn.quic).await }));
        EndQpack(decoder)
    });
    // The control stream, which stays open for as long as the connection
    // does: closing it is a connection error (section 6.2.1).
    // A client that gives no credit for it (no unidirectional stream, or
    // no bytes on one) would hold the connection without being served:
    // it must allow three (section 6.2), so it is closed after the write
    // timeout.
    let mut out = Vec::with_capacity(16);
    write_varint(&mut out, StreamType::CONTROL);
    Settings::write_frame(
        &mut out,
        cfg.max_head_size as u64,
        u64::from(cfg.qpack_table_size),
    );
    let opened = timeout(cfg.write_timeout, async {
        let mut control = conn.quic.open_uni().await?;
        control.write_all(&out).await?;
        std::io::Result::Ok(control)
    })
    .await;
    let mut control = match opened {
        Ok(Ok(mut control)) => {
            // Ahead of every response: a GOAWAY is not held back by them.
            control.set_priority(i32::MAX);
            control
        }
        Ok(Err(_)) => return,
        Err(_) => {
            conn.closed.set(true);
            conn.quic.close(
                Code::ExcessiveLoad as u32,
                b"no credit for the control stream",
            );
            return;
        }
    };
    drop(giong::spawn(peer_streams(conn.clone())));

    // The lowest request stream not accepted yet: what GOAWAY announces.
    let mut next_id = 0;
    let take = |mut send: SendStream, mut recv: RecvStream, next_id: &mut u64| {
        *next_id = send.id() + 4;
        let delay = conn.cfg.max_queue_delay_us;
        if crate::memlimit::refusing(conn.cfg.memory_exempt)
            || (delay != 0 && !crate::overload::admit(delay))
        {
            // Not processed: the client may send it again (RFC 9114,
            // section 4.1.1).
            send.reset(Code::RequestRejected as u32);
            recv.stop(Code::RequestRejected as u32);
            return;
        }
        conn.active.set(conn.active.get() + 1);
        let active = Active(conn.clone());
        drop(giong::spawn(request(active, send, recv, handler.clone())));
    };
    loop {
        match giong::until_shutdown(conn.quic.accept_bi()).await {
            Some(Ok((send, recv))) => take(send, recv, &mut next_id),
            // The connection is over.
            Some(Err(_)) => return,
            None => break,
        }
    }

    // Shutting down (section 5.2): the requests accepted are finished, the
    // client is told which those are, and later ones are refused in a way
    // that lets it retry them elsewhere. With a `shutdown_linger`, in two
    // steps: a first GOAWAY that refuses nothing stops new requests, and
    // those already on their way, sent before the client heard of it, are
    // still taken for that long (at least a round trip) before the GOAWAY
    // that names the first one refused.
    let linger = cfg.shutdown_linger;
    if !linger.is_zero() {
        if !goaway(&conn, &mut control, LAST_REQUEST_ID).await {
            return;
        }
        let rtt = conn.quic.stats().rtt.min(MAX_LINGER_RTT);
        let deadline = Instant::now() + linger.max(rtt);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match timeout(left, conn.quic.accept_bi()).await {
                Ok(Ok((send, recv))) => take(send, recv, &mut next_id),
                Ok(Err(_)) => return,
                Err(_) => break,
            }
        }
    }
    if !goaway(&conn, &mut control, next_id).await {
        return;
    }
    loop {
        let idle = poll_fn(|cx| {
            if conn.active.get() == 0 {
                Poll::Ready(())
            } else {
                conn.idle.set(Some(cx.waker().clone()));
                Poll::Pending
            }
        });
        match race(idle, conn.quic.accept_bi()).await {
            Either::Left(()) => break,
            Either::Right(Ok((mut send, mut recv))) => {
                send.reset(Code::RequestRejected as u32);
                recv.stop(Code::RequestRejected as u32);
            }
            Either::Right(Err(_)) => return,
        }
    }
    // Closing drops what is still unsent or unacknowledged: the client gets
    // the last responses first. Bounded as a write is, for a client that
    // stops acknowledging.
    let _ = timeout(conn.cfg.write_timeout, conn.quic.flushed()).await;
    if !conn.closed.replace(true) {
        conn.quic.close(Code::NoError as u32, b"");
    }
}

/// Sends GOAWAY with `id` on the control stream. False when the connection
/// is over: the write failed, or took longer than `write_timeout`, which
/// bounds it so that a client that gives no credit cannot hold a shutdown.
async fn goaway(conn: &Conn, control: &mut SendStream, id: u64) -> bool {
    let mut out = Vec::with_capacity(16);
    frame::write_goaway(&mut out, id);
    match timeout(conn.cfg.write_timeout, control.write_all(&out)).await {
        Ok(Ok(())) => true,
        Ok(Err(_)) => false,
        Err(_) => {
            if !conn.closed.replace(true) {
                conn.quic.close(Code::NoError as u32, b"");
            }
            false
        }
    }
}

/// Takes the unidirectional streams the client opens.
async fn peer_streams(conn: Rc<Conn>) {
    while let Ok(recv) = conn.quic.accept_uni().await {
        let conn = conn.clone();
        drop(giong::spawn(async move {
            let mut reader = Reader::new(recv);
            if let Err(Stop::Conn(e)) = peer_stream(&conn, &mut reader).await {
                conn.fail(e);
            }
        }));
    }
}

/// Reads one unidirectional stream of the client for as long as it lasts.
async fn peer_stream(conn: &Conn, r: &mut Reader) -> Result<(), Stop> {
    let kind = loop {
        if let Some((kind, used)) = read_varint(r.rest()) {
            r.consume(used);
            break kind;
        }
        if !r.fill().await? {
            // Closed before saying what it is: nothing was asked.
            return Ok(());
        }
    };
    let critical = |bit: u8| {
        let seen = conn.critical.get();
        if seen & bit != 0 {
            return Err(fatal(
                Code::StreamCreationError,
                "a second control or QPACK stream",
            ));
        }
        conn.critical.set(seen | bit);
        Ok(())
    };
    match StreamType::from_id(kind) {
        StreamType::Control => {
            critical(1)?;
            control_stream(conn, r).await
        }
        StreamType::QpackEncoder => {
            critical(2)?;
            match &conn.qpack {
                Some(decoder) => qpack_stream(r, |buf| decoder.encoder_stream(buf)).await,
                None => qpack_stream(r, qpack::encoder_stream).await,
            }
        }
        StreamType::QpackDecoder => {
            critical(4)?;
            qpack_stream(r, qpack::decoder_stream).await
        }
        // Only a server pushes (section 6.2.2).
        StreamType::Push => Err(fatal(
            Code::StreamCreationError,
            "a push stream opened by a client",
        )),
        // Section 6.2.3: a type we do not know is not an error; we just do
        // not read it.
        StreamType::Unknown(_) => {
            r.recv.stop(Code::StreamCreationError as u32);
            Ok(())
        }
    }
}

/// The end of a control or QPACK stream, which must stay open (sections
/// 6.2.1 of RFC 9114 and 4.2 of RFC 9204).
fn closed_critical() -> Stop {
    fatal(
        Code::ClosedCriticalStream,
        "the control stream or a QPACK stream was closed",
    )
}

/// Reads a QPACK stream of the client: `read` takes whole instructions
/// and says how many bytes they were.
async fn qpack_stream(
    r: &mut Reader,
    mut read: impl FnMut(&[u8]) -> Result<usize, Error>,
) -> Result<(), Stop> {
    loop {
        let used = read(r.rest())?;
        r.consume(used);
        match r.fill().await {
            Ok(true) => {}
            _ => return Err(closed_critical()),
        }
    }
}

/// Reads the client's control stream: SETTINGS first, then what it has to
/// say for the rest of the connection.
async fn control_stream(conn: &Conn, r: &mut Reader) -> Result<(), Stop> {
    let mut first = true;
    let mut unknown = frame::Budget::new(4 * MAX_IDLE_FRAMES);
    loop {
        let header = match r.header(On::Control).await {
            Ok(Some(header)) => header,
            Ok(None) | Err(Stop::Gone) => return Err(closed_critical()),
            Err(stop) => return Err(stop),
        };
        if first && header.kind != kind::SETTINGS {
            return Err(fatal(
                Code::MissingSettings,
                "the control stream does not start with SETTINGS",
            ));
        }
        match header.kind {
            kind::SETTINGS if !first => {
                return Err(fatal(Code::FrameUnexpected, "a second SETTINGS frame"));
            }
            kind::SETTINGS => {
                if header.len > MAX_SETTINGS_FRAME {
                    return Err(fatal(Code::ExcessiveLoad, "a SETTINGS frame too large"));
                }
                let payload = critical_payload(r, header.len as usize).await?;
                // Nothing in them changes what this server sends: it has
                // no dynamic table to fill, and its field sections are
                // small. They are checked all the same.
                Settings::parse(&payload)?;
            }
            // The client is going away: it will open no more requests.
            // The identifier it names may only go down (section 5.2).
            kind::GOAWAY => {
                let id = single_id(r, header.len).await?;
                if conn.goaway.get().is_some_and(|last| id > last) {
                    return Err(fatal(Code::IdError, "the identifier in GOAWAY went up"));
                }
                conn.goaway.set(Some(id));
            }
            kind::MAX_PUSH_ID => {
                let id = single_id(r, header.len).await?;
                if conn.max_push_id.get().is_some_and(|max| id < max) {
                    return Err(fatal(Code::IdError, "MAX_PUSH_ID went down"));
                }
                conn.max_push_id.set(Some(id));
            }
            kind::PRIORITY_UPDATE_REQUEST | kind::PRIORITY_UPDATE_PUSH
                if header.len <= MAX_PRIORITY_UPDATE =>
            {
                // Counted as unknown frames are: each costs a little.
                if !unknown.take() {
                    return Err(fatal(Code::ExcessiveLoad, "too many frames in a second"));
                }
                let payload = critical_payload(r, header.len as usize).await?;
                let Some((id, used)) = frame::read_varint(&payload) else {
                    return Err(fatal(Code::FrameError, "PRIORITY_UPDATE without an ID"));
                };
                let value = &payload[used..];
                if header.kind == kind::PRIORITY_UPDATE_PUSH {
                    // This server never pushes: a push ID it did not allow
                    // is an error, any other names nothing (section 7.2).
                    if conn.max_push_id.get().map_or(true, |max| id > max) {
                        return Err(fatal(
                            Code::IdError,
                            "PRIORITY_UPDATE for a push id that was not allowed",
                        ));
                    }
                } else if id % 4 != 0 {
                    return Err(fatal(
                        Code::IdError,
                        "PRIORITY_UPDATE for a stream that is not a request stream",
                    ));
                } else if let Some(urgency) = priority::urgency(value) {
                    conn.update_priority(id, urgency);
                }
            }
            kind::CANCEL_PUSH => {
                // This server never pushes, so no push id was ever used:
                // one the client did not allow is an error, any other is
                // a push that will never come.
                let id = single_id(r, header.len).await?;
                if conn.max_push_id.get().map_or(true, |max| id > max) {
                    return Err(fatal(
                        Code::IdError,
                        "CANCEL_PUSH for a push id that was not allowed",
                    ));
                }
            }
            _ => {
                if !unknown.take() {
                    return Err(fatal(
                        Code::ExcessiveLoad,
                        "too many unknown frames in a second",
                    ));
                }
                match r.skip(header.len).await {
                    Err(Stop::Gone) => return Err(closed_critical()),
                    other => other?,
                }
            }
        }
        first = false;
    }
}

/// The integer that GOAWAY, MAX_PUSH_ID and CANCEL_PUSH hold.
async fn single_id(r: &mut Reader, len: u64) -> Result<u64, Stop> {
    // A length no control frame of this server's could have is refused for
    // what it asks the server to hold; one that is merely wrong for an
    // integer is a frame error.
    if len > MAX_SETTINGS_FRAME {
        return Err(fatal(Code::ExcessiveLoad, "a control frame too large"));
    }
    if len > 8 {
        return Err(fatal(
            Code::FrameError,
            "a frame that holds one integer has another length",
        ));
    }
    let payload = critical_payload(r, len as usize).await?;
    Ok(frame::parse_single_id(&payload)?)
}

/// The payload of a control frame; the stream going away under it is the
/// loss of a critical stream.
async fn critical_payload(r: &mut Reader, len: usize) -> Result<Vec<u8>, Stop> {
    match r.exact(len).await {
        Err(Stop::Gone) => Err(closed_critical()),
        other => other,
    }
}

/// Serves one request stream.
async fn request<H: Handler>(
    active: Active,
    mut send: SendStream,
    recv: RecvStream,
    handler: Rc<H>,
) {
    let conn = &*active.0;
    let mut r = Reader::new(recv);
    match exchange(conn, &mut send, &mut r, &*handler).await {
        // Answered. What the client still sends of a request that was
        // answered early is not wanted (section 4.1.2).
        Ok(()) => r.recv.stop(Code::NoError as u32),
        Err(Stop::Conn(e)) => conn.fail(e),
        Err(Stop::Stream(code)) => {
            send.reset(code as u32);
            r.recv.stop(code as u32);
        }
        // Nobody may be left to hear it, but if the client still reads,
        // it must not take what was written for a whole response:
        // dropping the stream would end it cleanly.
        Err(Stop::Gone) => send.reset(Code::RequestCancelled as u32),
    }
}

/// Where the body of a request has got to.
#[derive(Default)]
struct BodyState {
    /// Bytes left of the DATA frame being read.
    left: u64,
    /// Body bytes so far.
    received: u64,
    /// The trailers were read: nothing but unknown frames may follow.
    trailers: bool,
    /// The trailer fields are kept, up to this many bytes (a body the
    /// handler streams); `None`: checked, not kept.
    keep: Option<usize>,
    /// The trailer fields kept.
    kept: Option<Trailers>,
    /// Unknown frames and empty DATA frames so far.
    idle: u32,
}

/// The next piece of a request body; `None` at the end of the request.
async fn body_piece(
    qpack: Option<&Decoder>,
    r: &mut Reader,
    st: &mut BodyState,
    max_head: usize,
) -> Result<Option<Vec<u8>>, Stop> {
    loop {
        if st.left > 0 {
            let piece = r.data(&mut st.left).await?;
            st.received += piece.len() as u64;
            return Ok(Some(piece));
        }
        let Some(header) = r.header(On::Request).await? else {
            return Ok(None);
        };
        match header.kind {
            kind::DATA | kind::HEADERS if st.trailers => {
                return Err(fatal(
                    Code::FrameUnexpected,
                    "DATA or HEADERS after the trailers",
                ));
            }
            kind::DATA if header.len > 0 => st.left = header.len,
            kind::HEADERS => {
                st.trailers = true;
                let id = r.recv.id();
                if header.len > max_head as u64 {
                    if let Some(decoder) = qpack {
                        decoder.cancel(id);
                    }
                    return Err(Stop::Stream(Code::ExcessiveLoad));
                }
                let block = r.exact(header.len as usize).await?;
                let mut trailers = TrailerBlock::new(st.keep);
                decode_section(qpack, id, &block, |name, value| trailers.field(name, value))
                    .await?;
                if trailers.error.is_some() {
                    return Err(Stop::Stream(Code::MessageError));
                }
                if st.keep.is_some() {
                    st.kept = Some(trailers.fields);
                }
            }
            _ => {
                st.idle += 1;
                if st.idle > MAX_IDLE_FRAMES {
                    return Err(fatal(
                        Code::ExcessiveLoad,
                        "too many empty or unknown frames on a request stream",
                    ));
                }
                r.skip(header.len).await?;
            }
        }
    }
}

/// Reads the HEADERS frame a request starts with and makes the request of
/// it, with the urgency its `priority` fields give (RFC 9218).
async fn read_head(conn: &Conn, r: &mut Reader) -> Result<(Built, u8), Stop> {
    let max_head = conn.cfg.max_head_size;
    let mut unknown = 0;
    let header = loop {
        let Some(header) = r.header(On::Request).await? else {
            return Err(Stop::Stream(Code::RequestIncomplete));
        };
        match header.kind {
            kind::HEADERS => break header,
            kind::DATA => {
                return Err(fatal(Code::FrameUnexpected, "DATA before HEADERS"));
            }
            _ => {
                unknown += 1;
                if unknown > MAX_IDLE_FRAMES {
                    return Err(fatal(
                        Code::ExcessiveLoad,
                        "too many unknown frames before a request",
                    ));
                }
                r.skip(header.len).await?;
            }
        }
    };
    // An encoded section this large cannot decode to a list under the
    // limit that was announced. Answered at once: the rest of the stream,
    // which a client may announce as a gigabyte, is not read (the stream
    // is stopped once the answer is out).
    let id = r.recv.id();
    if header.len > max_head as u64 {
        if let Some(decoder) = conn.qpack.as_deref() {
            decoder.cancel(id);
        }
        return Ok((Built::Status(431), DEFAULT_URGENCY));
    }
    let block = r.exact(header.len as usize).await?;
    let mut builder = Builder::with_scratch(max_head, Vec::new()).http3();
    decode_section(conn.qpack.as_deref(), id, &block, |name, value| {
        builder.field(name, value)
    })
    .await?;
    // Read for each request: a client that moves (a NAT rebinding, or a
    // new network) is seen where it is now. For a request that came in
    // 0-RTT data the address is not validated yet and may be forged.
    let urgency = builder.urgency();
    Ok((builder.finish(Some(conn.quic.remote_addr())), urgency))
}

/// Decodes a field section of request stream `id`: with the dynamic
/// table if the client is allowed one, waiting for the insertions it
/// needs; with the static table alone otherwise.
async fn decode_section(
    qpack: Option<&Decoder>,
    id: u64,
    block: &[u8],
    field: impl FnMut(&[u8], &[u8]),
) -> Result<(), Error> {
    match qpack {
        Some(decoder) => decoder.decode(id, block, field).await,
        None => qpack::decode(block, field),
    }
}

/// Ends a connection's QPACK decoder when dropped.
struct EndQpack(Rc<Decoder>);

impl Drop for EndQpack {
    fn drop(&mut self) {
        self.0.end();
    }
}

/// A handler's future, on the heap. A panic of the handler becomes the
/// `500` answer, and a panic of the future's destructor is swallowed, so
/// that neither takes the connection's other requests with it.
struct Call<'c, F> {
    future: Option<Pin<Box<F>>>,
    conn: &'c Conn,
    /// The task waits in the connection's queue (`Conn::handlers_wait`),
    /// last polled with `waker`.
    waiting: Option<Waker>,
}

impl<'c, F: Future<Output = Response>> Call<'c, F> {
    fn new(conn: &'c Conn, future: F) -> Self {
        Self {
            future: Some(Box::pin(future)),
            conn,
            waiting: None,
        }
    }

    /// Polls the handler, unless handlers of the connection wait (see
    /// [`Conn::handlers_wait`]): its answer is counted against the
    /// connection's budget (by `respond`) before another handler is polled.
    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<Response> {
        let mut waiting = self.waiting.is_some();
        let wait = self.conn.handlers_wait(cx, &mut waiting);
        if waiting {
            if !self
                .waiting
                .as_ref()
                .is_some_and(|w| w.will_wake(cx.waker()))
            {
                self.waiting = Some(cx.waker().clone());
            }
        } else {
            self.waiting = None;
        }
        if wait {
            return Poll::Pending;
        }
        let Some(future) = self.future.as_mut() else {
            return Poll::Ready(panicked());
        };
        match catching(|| future.as_mut().poll(cx)) {
            Ok(Poll::Pending) => Poll::Pending,
            Ok(Poll::Ready(response)) => {
                self.future = None;
                Poll::Ready(response)
            }
            Err(()) => {
                if let Some(future) = self.future.take() {
                    drop_quietly(future);
                }
                Poll::Ready(panicked())
            }
        }
    }
}

impl<F> Drop for Call<'_, F> {
    fn drop(&mut self) {
        // Dropped while it waits (its stream was reset, or the connection
        // ended): it leaves the queue, and passes its turn on if it had one.
        if let Some(waker) = self.waiting.take() {
            self.conn.leave(&waker);
        }
        if let Some(future) = self.future.take() {
            drop_quietly(future);
        }
    }
}

/// One request and its response.
async fn exchange<H: Handler>(
    conn: &Conn,
    send: &mut SendStream,
    r: &mut Reader,
    handler: &H,
) -> Result<(), Stop> {
    let cfg = &conn.cfg;
    let built = match timeout(cfg.request_timeout, read_head(conn, r)).await {
        Ok(read) => {
            let (built, urgency) = read?;
            conn.prioritize(send, urgency);
            built
        }
        Err(_) => return respond(conn, send, Response::new(408), false).await,
    };
    let mut req = match built {
        // Early data can be replayed (RFC 8470): only the methods meant
        // to be safe get through, marked as early.
        Built::Request(mut req) if r.recv.is_early() => {
            if !matches!(req.method(), "GET" | "HEAD" | "OPTIONS") {
                return respond(conn, send, Response::new(425), false).await;
            }
            req.early_data = true;
            req
        }
        Built::Request(req) => req,
        Built::Status(status) => {
            return respond(conn, send, Response::new(status), false).await;
        }
        // Section 4.1.2: a malformed request is a stream error.
        Built::Malformed(_) => return Err(Stop::Stream(Code::MessageError)),
    };
    let head_only = req.method() == "HEAD";
    let content_length = req.head.content_length;
    let expect_continue = req.head.expect_continue;

    // The head counts against the worker's budget for requests, past its
    // first 4 KiB as over HTTP/1.1, until the request is dropped: QPACK
    // lets a client name a field with one byte, on every stream of every
    // connection.
    let head_counted = req.head.len.saturating_sub(budget::FREE) as u64;
    if head_counted > 0 {
        let limit = cfg.buffered_limit();
        if !req.charge.grow_to(head_counted, limit) {
            budget::note_refused(limit);
            return Err(Stop::Stream(Code::RequestRejected));
        }
    }

    // A request without a body ends with its HEADERS frame, and the end
    // usually arrives with it.
    if r.rest().is_empty() {
        r.peek().await?;
    }
    if r.ended && r.rest().is_empty() {
        if content_length.is_some_and(|cl| cl != 0) {
            return Err(Stop::Stream(Code::MessageError));
        }
        let response = answer(conn, send, handler.call(req)).await?;
        return respond(conn, send, response, head_only).await;
    }

    let Ok(streamed) = catching(|| handler.stream_body(&req)) else {
        return respond(conn, send, panicked(), head_only).await;
    };
    let max_head = cfg.max_head_size;
    let Some(limit) = streamed else {
        // The whole body first, then the handler.
        let max_body = cfg.max_body_size as u64;
        let buffered_limit = cfg.buffered_limit();
        if content_length.is_some_and(|cl| cl > max_body || cl > buffered_limit) {
            return respond(conn, send, Response::new(413), false).await;
        }
        // Refused before its body is read if the worker's budget for
        // requests cannot take it, so that the client can retry.
        if !budget::fits(content_length.unwrap_or(1), buffered_limit) {
            budget::note_refused(buffered_limit);
            return Err(Stop::Stream(Code::RequestRejected));
        }
        if expect_continue {
            interim(conn, send, 100).await?;
        }
        // The head's share, and the body's as it arrives.
        let mut charge = std::mem::replace(&mut req.charge, Charge::none());
        let mut st = BodyState::default();
        let read = async {
            while let Some(piece) = body_piece(conn.qpack.as_deref(), r, &mut st, max_head).await? {
                if content_length.is_some_and(|cl| st.received > cl) {
                    return Err(Stop::Stream(Code::MessageError));
                }
                if st.received > max_body {
                    return Ok(Some(413));
                }
                if !charge.grow_to(head_counted + st.received, buffered_limit) {
                    budget::note_refused(buffered_limit);
                    return Err(Stop::Stream(Code::RequestRejected));
                }
                if let Some(buf) = Rc::get_mut(&mut req.buf) {
                    buf.extend_from_slice(&piece);
                }
            }
            if content_length.is_some_and(|cl| cl != st.received) {
                return Err(Stop::Stream(Code::MessageError));
            }
            Ok(None)
        };
        let refused = match timeout(cfg.request_timeout, read).await {
            Ok(read) => read?,
            Err(_) => Some(408),
        };
        if let Some(status) = refused {
            return respond(conn, send, Response::new(status), false).await;
        }
        let start = req.head.len;
        req.body = BodyBytes::InBuffer(start..req.buf.len());
        req.charge = charge;
        let response = answer(conn, send, handler.call(req)).await?;
        return respond(conn, send, response, head_only).await;
    };

    // The handler reads the body as it arrives.
    if content_length.is_some_and(|cl| cl > limit) {
        return respond(conn, send, Response::new(413), false).await;
    }
    let pipe = Rc::new(Pipe::new(content_length));
    req.body = BodyBytes::Stream(pipe.clone());
    let request_timeout = cfg.request_timeout;
    let min_rate = cfg.min_body_rate;
    let pump = async {
        let mut st = BodyState {
            keep: Some(max_head),
            ..BodyState::default()
        };
        let mut clock = RateClock::default();
        loop {
            let (wait, by_rate) = min_rate.wait(&clock, request_timeout);
            // The wait counts from when the handler has asked for the body:
            // until then a client that sent `expect: 100-continue` waits
            // for the `100 Continue` that asking sends, and the time is the
            // handler's (as over HTTP/1.1). The body is read meanwhile, so
            // that a reset stream is seen at once.
            let asked_at = Cell::new(None);
            let received = {
                let expiry = async {
                    pipe.asked().await;
                    let at = Instant::now();
                    asked_at.set(Some(at));
                    giong::time::sleep_until(at + wait).await;
                };
                let mut next = pin!(body_piece(conn.qpack.as_deref(), r, &mut st, max_head));
                let mut expiry = pin!(expiry);
                poll_fn(|cx| {
                    if let Poll::Ready(got) = next.as_mut().poll(cx) {
                        return Poll::Ready(Ok(got));
                    }
                    expiry.as_mut().poll(cx).map(Err)
                })
                .await
            };
            if min_rate.is_on() {
                let n = match &received {
                    Ok(Ok(Some(piece))) => piece.len(),
                    _ => 0,
                };
                if let Some(at) = asked_at.get() {
                    clock.waited += at.elapsed();
                }
                clock.got += n as u64;
            }
            let piece = match received {
                Ok(Ok(Some(piece))) => piece,
                Ok(Ok(None)) => break,
                Ok(Err(stop)) => {
                    pipe.finish(Err(match stop {
                        Stop::Gone => Failure::Reset,
                        _ => Failure::Malformed,
                    }));
                    return Err(stop);
                }
                Err(_) => {
                    pipe.finish(Err(if by_rate {
                        Failure::TooSlow(min_rate.per_sec)
                    } else {
                        Failure::Cut
                    }));
                    return Err(Stop::Stream(Code::RequestCancelled));
                }
            };
            if content_length.is_some_and(|cl| st.received > cl) {
                pipe.finish(Err(Failure::Malformed));
                return Err(Stop::Stream(Code::MessageError));
            }
            if st.received > limit {
                // The handler learns of it and answers.
                pipe.finish(Err(Failure::TooLarge(limit)));
                return Ok(());
            }
            // Waits until the handler has taken the piece before: a slow
            // handler slows the client down through QUIC's flow control.
            pipe.put(piece).await;
        }
        if content_length.is_some_and(|cl| cl != st.received) {
            pipe.finish(Err(Failure::Malformed));
            return Err(Stop::Stream(Code::MessageError));
        }
        pipe.finish_with(Ok(()), st.kept.take());
        Ok(())
    };
    let answer = async {
        let mut call = Call::new(conn, handler.call(req));
        let mut continued = !expect_continue;
        let response = loop {
            // `100 Continue` goes out when the handler first asks for the
            // body, as over HTTP/1.1.
            let step = {
                let mut stopped = pin!(send.stopped());
                poll_fn(|cx| {
                    if let Poll::Ready(response) = call.poll(cx) {
                        return Poll::Ready(Some(Some(response)));
                    }
                    if !continued && pipe.poll_asked(cx.waker()) {
                        return Poll::Ready(Some(None));
                    }
                    // The client cancelled the request (see `answer`).
                    if stopped.as_mut().poll(cx).is_ready() {
                        return Poll::Ready(None);
                    }
                    Poll::Pending
                })
                .await
            };
            match step {
                Some(Some(response)) => break response,
                None => return Err(Stop::Gone),
                Some(None) => {
                    continued = true;
                    interim(conn, send, 100).await?;
                }
            }
        };
        respond(conn, send, response, head_only).await
    };
    let (mut pump, mut answer) = (pin!(pump), pin!(answer));
    let mut pumping = true;
    let result = poll_fn(|cx| {
        if pumping {
            if let Poll::Ready(end) = pump.as_mut().poll(cx) {
                pumping = false;
                if let Err(stop) = end {
                    return Poll::Ready(Err(stop));
                }
            }
        }
        answer.as_mut().poll(cx)
    })
    .await;
    // The response is out (or the stream is lost): what is left of the
    // body is not read. The first end of a pipe is the one that counts.
    pipe.finish(Err(Failure::Abandoned));
    result
}

/// Runs a handler until it answers, or until the client cancels the
/// request by asking the server to stop sending (`STOP_SENDING`, RFC 9114
/// section 4.1.1): then the handler is dropped at once, as over HTTP/2,
/// so that a client cancelling requests as fast as it sends them (the
/// rapid reset of CVE-2023-44487, carried over to HTTP/3) leaves no work
/// running behind it, and its stream credit comes back.
async fn answer<F: Future<Output = Response>>(
    conn: &Conn,
    send: &mut SendStream,
    future: F,
) -> Result<Response, Stop> {
    let mut call = Call::new(conn, future);
    let mut stopped = pin!(send.stopped());
    poll_fn(|cx| {
        if let Poll::Ready(response) = call.poll(cx) {
            return Poll::Ready(Ok(response));
        }
        // Looked at only while the handler waits: one that answers at once
        // costs nothing more. The connection's end counts as a stop.
        match stopped.as_mut().poll(cx) {
            Poll::Ready(_) => Poll::Ready(Err(Stop::Gone)),
            Poll::Pending => Poll::Pending,
        }
    })
    .await
}

/// Hands `data` to QUIC, each piece of it under the write timeout: a
/// client that takes nothing for that long loses the stream.
async fn write(conn: &Conn, send: &mut SendStream, data: &[u8]) -> Result<(), Stop> {
    write_held(conn, send, data, None).await
}

/// [`write`], for bytes counted in `held`: each piece no longer counts
/// once QUIC has it.
async fn write_held(
    conn: &Conn,
    send: &mut SendStream,
    data: &[u8],
    mut held: Option<&mut Held<'_>>,
) -> Result<(), Stop> {
    for piece in data.chunks(WRITE_PIECE) {
        match timeout(conn.cfg.write_timeout, send.write_all(piece)).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => return Err(Stop::Gone),
            Err(_) => return Err(Stop::Stream(Code::RequestCancelled)),
        }
        if let Some(held) = held.as_deref_mut() {
            held.release(piece.len());
        }
    }
    Ok(())
}

/// Writes an interim response: a HEADERS frame with the status alone.
async fn interim(conn: &Conn, send: &mut SendStream, status: u16) -> Result<(), Stop> {
    let mut block = Vec::with_capacity(8);
    Encoder::begin(&mut block);
    Encoder::status(status, &mut block);
    let mut out = Vec::with_capacity(block.len() + 4);
    Header::write(&mut out, kind::HEADERS, block.len() as u64);
    out.extend_from_slice(&block);
    write(conn, send, &out).await
}

/// The decimal digits of `n`, written at the end of `buf`.
fn decimal(mut n: u64, buf: &mut [u8; 20]) -> &[u8] {
    let mut at = buf.len();
    loop {
        at -= 1;
        buf[at] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            return &buf[at..];
        }
    }
}

/// Appends the HEADERS frame of `resp`, and gives the urgency its own
/// `priority` field names, if any.
fn write_head(out: &mut Vec<u8>, resp: &Response, content_length: Option<u64>) -> Option<u8> {
    let mut urgency = None;
    let mut block = Vec::with_capacity(256);
    Encoder::begin(&mut block);
    Encoder::status(resp.status(), &mut block);
    Encoder::field(b"date", &crate::date::now(), Index::Yes, &mut block);
    if let Some(length) = content_length {
        let mut digits = [0; 20];
        Encoder::field(
            b"content-length",
            decimal(length, &mut digits),
            Index::No,
            &mut block,
        );
    }
    let mut name = Vec::with_capacity(32);
    for (n, v) in resp.header_fields() {
        name.clear();
        name.extend(n.iter().map(u8::to_ascii_lowercase));
        // Fields about one connection have no meaning here (section 4.2).
        if matches!(
            &name[..],
            b"connection"
                | b"keep-alive"
                | b"proxy-connection"
                | b"transfer-encoding"
                | b"upgrade"
                | b"te"
        ) {
            continue;
        }
        let index = if name == b"set-cookie" {
            Index::Never
        } else {
            if name == b"priority" {
                urgency = priority::urgency(v).or(urgency);
            }
            Index::Yes
        };
        Encoder::field(&name, v, index, &mut block);
    }
    Header::write(out, kind::HEADERS, block.len() as u64);
    out.extend_from_slice(&block);
    urgency
}

/// Appends a HEADERS frame of the trailer fields to `out` (RFC 9114,
/// section 4.1).
fn write_trailers(out: &mut Vec<u8>, trailers: &Trailers) {
    let mut block = Vec::with_capacity(128);
    Encoder::begin(&mut block);
    for (name, value) in trailers.iter() {
        let index = if value.len() > 256 {
            Index::No
        } else {
            Index::Yes
        };
        Encoder::field(name.as_bytes(), value, index, &mut block);
    }
    Header::write(out, kind::HEADERS, block.len() as u64);
    out.extend_from_slice(&block);
}

/// Writes `resp` and ends the stream.
async fn respond(
    conn: &Conn,
    send: &mut SendStream,
    mut resp: Response,
    head_only: bool,
) -> Result<(), Stop> {
    let bodiless = matches!(resp.status(), 204 | 304);
    let body = resp.take_body();
    let streaming = body.is_stream();
    let length = (!bodiless && !streaming).then(|| match &body {
        Body::File(file) => file.len(),
        body => body.len() as u64,
    });
    // An owned body counts against the connection's budget from now on,
    // before any other handler is polled (`Call::poll`); a `&'static` one
    // costs nothing, and a file or a stream only for the piece in hand.
    let mut held = Held::new(conn);
    if let Body::Owned(bytes) = &body {
        held.add(bytes.len());
    }
    let mut out = Vec::with_capacity(512);
    // A handler that knows better than the client (RFC 9218, section 8)
    // sets the response's own `priority` field.
    if let Some(urgency) = write_head(&mut out, &resp, length) {
        send.set_priority(priority::quic_priority(urgency));
    }
    if head_only || bodiless || length == Some(0) {
        // A streamed body that is not sent is dropped here, which tells
        // its sender.
        drop(body);
        write(conn, send, &out).await?;
        return send.finish().map_err(|_| Stop::Gone);
    }
    match body {
        Body::Stream(body) => {
            write(conn, send, &out).await?;
            loop {
                match body.next().await {
                    Next::Piece(piece) if piece.is_empty() => {}
                    Next::Piece(piece) => {
                        held.add(piece.len());
                        out.clear();
                        Header::write(&mut out, kind::DATA, piece.len() as u64);
                        if piece.len() <= SMALL_BODY {
                            out.extend_from_slice(&piece);
                            write(conn, send, &out).await?;
                            held.release(piece.len());
                        } else {
                            write(conn, send, &out).await?;
                            write_held(conn, send, &piece, Some(&mut held)).await?;
                        }
                    }
                    Next::End(None) => break,
                    Next::End(Some(trailers)) => {
                        out.clear();
                        write_trailers(&mut out, &trailers);
                        write(conn, send, &out).await?;
                        break;
                    }
                    // The producer gave up: the response is cut, and the
                    // client must be able to tell.
                    Next::Aborted => return Err(Stop::Stream(Code::InternalError)),
                }
            }
        }
        Body::File(file) => {
            // One DATA frame for the whole range, read and written in
            // pieces.
            let (mut at, mut left) = (file.offset(), file.len());
            Header::write(&mut out, kind::DATA, left);
            write(conn, send, &out).await?;
            let mut buf = Vec::new();
            while left > 0 {
                buf.clear();
                buf.reserve(FILE_PIECE.min(left) as usize);
                let (read, filled) = file.file.read_at(buf, at).await;
                buf = filled;
                let n = match read {
                    Ok(n) if n > 0 => (n as u64).min(left),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    // The file is shorter than the length announced, or
                    // cannot be read.
                    _ => return Err(Stop::Stream(Code::InternalError)),
                };
                held.add(n as usize);
                write_held(conn, send, &buf[..n as usize], Some(&mut held)).await?;
                at += n;
                left -= n;
            }
        }
        body => {
            let bytes = body.into_cow();
            Header::write(&mut out, kind::DATA, bytes.len() as u64);
            if bytes.len() <= SMALL_BODY {
                out.extend_from_slice(&bytes);
                write(conn, send, &out).await?;
            } else {
                write(conn, send, &out).await?;
                write_held(conn, send, &bytes, Some(&mut held)).await?;
            }
        }
    }
    send.finish().map_err(|_| Stop::Gone)
}
