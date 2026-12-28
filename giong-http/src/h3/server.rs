//! The server side of an HTTP/3 connection (RFC 9114) over giong-quic.
//!
//! QUIC gives every request a stream of its own, with its own flow control,
//! so a connection here is a set of small tasks and no shared state machine:
//! one task per request stream, one for the unidirectional streams the
//! client opens (its control stream and its two QPACK streams), and the task
//! that accepts the requests. Handlers see the same [`Request`] and return the same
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
use std::time::{Duration, Instant};

use giong::time::{sleep_until, timeout, turn_clock, Alarm, Rang};
use giong::JoinHandle;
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
use crate::park::{AnyParking, Parkable, Parking, Reserved, LONGEST_IDLE};
use crate::priority::{self, DEFAULT_URGENCY};
use crate::request::BodyBytes;
use crate::response::{Body, Response};
use crate::server::{catching, drop_quietly, panicked, Handler, SharedConfig, Slot};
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

/// The longest that a slow path holds up either step of a shutdown: the first
/// lasts a round trip where that is longer than `shutdown_linger`, the second
/// as long as the client may take to hear of it ([`hears_within`]).
const MAX_LINGER_RTT: Duration = Duration::from_secs(1);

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
    cfg: Rc<SharedConfig>,
    /// A connection error was sent, or the connection was closed.
    closed: Cell<bool>,
    /// The largest MAX_PUSH_ID the client sent.
    max_push_id: Cell<Option<u64>>,
    /// The identifier in the client's last GOAWAY.
    goaway: Cell<Option<u64>>,
    /// The lowest request stream not accepted yet: what GOAWAY announces.
    next_id: Cell<u64>,
    /// Request streams being served, and who waits for there to be none.
    active: Cell<usize>,
    idle: Cell<Option<Waker>>,
    /// When the last of them ended (or the connection came).
    idle_since: Cell<Instant>,
    /// The client's unidirectional streams, which [`peer_streams`] reads.
    peer: RefCell<PeerStreams>,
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

    /// Request `id` is not read to its end, so it may have a field section
    /// nobody decodes: the client's encoder is told not to wait for its
    /// acknowledgment, or it could never evict what the section refers to
    /// (RFC 9204, section 2.2.2.2). A client that reads none of it while its
    /// requests go on is one that never reads the decoder stream.
    fn unread(&self, id: u64) {
        if let Some(decoder) = &self.qpack {
            decoder.cancel(id);
            if let Err(e) = decoder.unread() {
                self.fail(e);
            }
        }
    }

    /// Handlers wait: the connection holds as many response bytes as it
    /// may, and the client has not taken them yet. A waiting handler is
    /// not polled (so not started either) until the bytes are taken.
    /// `waiting` is the handler's own note that its task is in `parked`.
    #[allow(clippy::disallowed_methods)] // the server's own tasks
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
    #[allow(clippy::disallowed_methods)] // the server's own tasks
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
        conn.idle_since.set(turn_clock());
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
    /// A field section waits for insertions. Given up then, the decoder has
    /// told the encoder already.
    qpack_waiting: bool,
}

impl Reader {
    fn new(recv: RecvStream) -> Self {
        Self {
            recv,
            buf: Vec::new(),
            at: 0,
            ended: false,
            qpack_waiting: false,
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

/// A connection to serve.
pub(crate) enum Start {
    New(Connection),
    /// One that was parked.
    Again(Away),
}

/// Serves one HTTP/3 connection until it ends or parks, and holds its place,
/// `slot`, as long.
///
/// Not an `async fn`: its arguments would stay in the task beside what is
/// made of them, 350 bytes more for each connection.
pub(crate) fn serve<H: Handler>(
    start: Start,
    cfg: Rc<SharedConfig>,
    handler: Rc<H>,
    slot: Slot,
) -> impl Future<Output = ()> {
    let (quic, kept) = match start {
        Start::New(quic) => (quic, None),
        Start::Again(away) => {
            let (quic, kept) = away.back();
            (quic, Some(kept))
        }
    };
    let conn = Conn {
        quic,
        closed: Cell::new(false),
        max_push_id: Cell::new(None),
        goaway: Cell::new(None),
        next_id: Cell::new(0),
        active: Cell::new(0),
        idle: Cell::new(None),
        idle_since: Cell::new(turn_clock()),
        peer: RefCell::new(PeerStreams::default()),
        unsent: Cell::new(0),
        unsent_budget: crate::h2::budget(&cfg),
        parked: RefCell::new(VecDeque::new()),
        qpack: (cfg.qpack_table_size > 0).then(|| Rc::new(Decoder::new(cfg.qpack_table_size))),
        cfg,
        priorities: RefCell::new(Vec::new()),
    };
    let (control, patient) = match kept {
        Some(kept) => {
            conn.next_id.set(kept.next_id);
            conn.max_push_id.set(kept.max_push_id);
            conn.goaway.set(kept.goaway);
            conn.peer.replace(kept.peer);
            let soon = conn.cfg.park_after.saturating_mul(BACK_SOON);
            (Some(kept.control), kept.parked_at.elapsed() < soon)
        }
        None => (None, false),
    };
    let conn = Rc::new(conn);
    async move {
        // Given back last, unless the connection parks with it.
        let slot = slot;
        if let Some((reserved, away)) = serve_conn(conn, handler, control, patient, &slot).await {
            let parking = parking(&slot).expect("parks only with a Parking");
            parking.park(reserved, away, slot, None, None);
        }
    }
}

/// Where the connection in `slot` parks, if it may.
fn parking(slot: &Slot) -> Option<Rc<Parking<Away>>> {
    let parking: Rc<dyn AnyParking> = slot.parking()?.clone();
    parking.into_any().downcast().ok()
}

async fn serve_conn<H: Handler>(
    mut conn: Rc<Conn>,
    handler: Rc<H>,
    control: Option<SendStream>,
    patient: bool,
    slot: &Slot,
) -> Option<(Reserved, Away)> {
    // The decoder's stream writer and the requests waiting for insertions
    // end with the connection, however `serve` ends.
    let _qpack = conn.qpack.clone().map(|decoder| {
        let (conn, writer) = (conn.clone(), decoder.clone());
        drop(giong::spawn(async move { writer.write(&conn.quic).await }));
        EndQpack(decoder)
    });
    let mut control = match control {
        Some(control) => control,
        // Boxed, as the shutdown is below: what they need would otherwise be
        // part of the task for as long as the connection is open.
        None => Box::pin(open_control(&conn)).await?,
    };
    let mut peer = giong::spawn(peer_streams(conn.clone()));

    // How long the connection is idle before it parks. One that came back
    // soon after it had parked waits longer: its requests may well come at
    // regular times.
    let wait = match conn.cfg.park_after {
        after if patient => after.saturating_mul(PATIENT_PARK),
        after => after,
    };
    let mut alarm = Alarm::new();
    // Never before the connection has been idle for `wait`; looked at again
    // then, so that a request costs nothing for it.
    let mut look_at = slot.parking().map(|_| turn_clock() + wait);
    // The alarm is set for it, and needs no more until then: this is one
    // task's.
    let mut armed = false;
    let mut shutdown = giong::shutdown_signal();
    loop {
        let next = poll_fn(|cx| {
            if Pin::new(&mut shutdown).poll(cx).is_ready() {
                return Poll::Ready(Woken::Shutdown);
            }
            loop {
                match pin!(conn.quic.accept_bi()).poll(cx) {
                    Poll::Ready(Ok(streams)) => take(&conn, &handler, streams),
                    Poll::Ready(Err(_)) => return Poll::Ready(Woken::Over),
                    Poll::Pending => break,
                }
            }
            let Some(at) = look_at else {
                return Poll::Pending;
            };
            if std::mem::replace(&mut armed, true) && turn_clock() < at {
                return Poll::Pending;
            }
            // Late by up to a quarter of `wait`, with the others that can go
            // then: the worker wakes up, and finds what it needs, once for
            // them all.
            alarm
                .poll_until_within(at, wait / 4, cx)
                .map(|rang| match rang {
                    Rang::Deadline => Woken::Look,
                    Rang::Shutdown => Woken::Shutdown,
                })
        })
        .await;
        match next {
            Woken::Over => return None,
            Woken::Shutdown => break,
            Woken::Look => armed = false,
        }
        let now = turn_clock();
        let since = conn.idle_since.get();
        if conn.active.get() == 0 && since + wait <= now {
            (conn, control) = match rest(conn, control, &mut peer, &handler, slot) {
                Ok(parks) => return Some(parks),
                Err(stays) => stays,
            };
            look_at = Some(now + wait);
        } else {
            look_at = Some(if conn.active.get() == 0 { since } else { now } + wait);
        }
    }
    Box::pin(finish(&conn, control, &handler)).await;
    None
}

/// Why a connection's task goes on.
enum Woken {
    /// The connection is over.
    Over,
    Shutdown,
    /// To see whether the connection is to park.
    Look,
}

/// Opens the control stream, which stays open for as long as the connection
/// does: closing it is a connection error (section 6.2.1). `None` if the
/// connection is over, or was closed: a client that gives no credit for it
/// (no unidirectional stream, or no bytes on one) would hold the connection
/// without being served. It must allow three (section 6.2), so it is closed
/// after the write timeout.
async fn open_control(conn: &Conn) -> Option<SendStream> {
    let opened = timeout(conn.cfg.write_timeout, async {
        let mut out = Vec::with_capacity(16);
        write_varint(&mut out, StreamType::CONTROL);
        Settings::write_frame(
            &mut out,
            conn.cfg.max_head_size as u64,
            u64::from(conn.cfg.qpack_table_size),
        );
        let mut control = conn.quic.open_uni().await?;
        control.write_all(&out).await?;
        std::io::Result::Ok(control)
    });
    match opened.await {
        Ok(Ok(mut control)) => {
            // Ahead of every response: a GOAWAY is not held back by them.
            control.set_priority(i32::MAX);
            Some(control)
        }
        Ok(Err(_)) => None,
        Err(_) => {
            conn.closed.set(true);
            conn.quic.close(
                Code::ExcessiveLoad as u32,
                b"no credit for the control stream",
            );
            None
        }
    }
}

/// Serves a request stream the client opened, in a task of its own.
fn take<H: Handler>(
    conn: &Rc<Conn>,
    handler: &Rc<H>,
    (mut send, mut recv): (SendStream, RecvStream),
) {
    conn.next_id.set(send.id() + 4);
    let delay = conn.cfg.max_queue_delay_us;
    if crate::memlimit::refusing(conn.cfg.memory_exempt)
        || (delay != 0 && !crate::overload::admit())
    {
        // Not processed: the client may send it again (RFC 9114,
        // section 4.1.1).
        send.reset(Code::RequestRejected as u32);
        recv.stop(Code::RequestRejected as u32);
        conn.unread(send.id());
        return;
    }
    conn.active.set(conn.active.get() + 1);
    let active = Active(conn.clone());
    drop(giong::spawn(request(active, send, recv, handler.clone())));
}

/// A connection back within so many times `park_after` of its last park
/// waits `PATIENT_PARK` times as long before the next, as over HTTP/2 (see
/// `h2::server`).
const BACK_SOON: u32 = 8;
const PATIENT_PARK: u32 = 10;

/// What a parked connection keeps ([`Parking`]): the numbers of what is open
/// and what the client has said, for a new task to go on from. Everything
/// else is as in a new connection ([`Conn::at_rest`]).
pub(crate) struct Away {
    quic: giong_quic::Parked,
    parked_at: Instant,
    /// Our control stream.
    control: u64,
    next_id: u64,
    /// The client's control stream, QPACK encoder stream and QPACK decoder
    /// stream: those it opened, which are open still, or the connection were
    /// closed.
    peer: [u64; 3],
    max_push_id: u64,
    goaway: u64,
}

/// For what there is not, in [`Away`]: no stream or push has this number (it
/// is no varint).
const NONE: u64 = u64::MAX;

/// What is made of an [`Away`], but for the connection.
struct Kept {
    parked_at: Instant,
    control: SendStream,
    next_id: u64,
    peer: PeerStreams,
    max_push_id: Option<u64>,
    goaway: Option<u64>,
}

impl Away {
    fn back(self) -> (Connection, Kept) {
        let some = |n: u64| (n != NONE).then_some(n);
        let ids: Vec<u64> = self.peer.iter().copied().filter_map(some).collect();
        let (quic, control, recv) = self.quic.unpark(self.control, &ids);
        let mut critical = 0;
        let mut recv = recv.into_iter();
        let mut open = Vec::with_capacity(ids.len());
        for (at, _) in self.peer.iter().enumerate().filter(|(_, &id)| id != NONE) {
            let kind = match at {
                0 => PeerKind::Control(Control {
                    settled: true,
                    ..Control::new()
                }),
                1 => PeerKind::QpackEncoder,
                _ => PeerKind::QpackDecoder,
            };
            critical |= 1 << at;
            open.push(PeerStream {
                r: Reader::new(recv.next().expect("one for each number")),
                kind,
            });
        }
        let kept = Kept {
            parked_at: self.parked_at,
            control,
            next_id: self.next_id,
            peer: PeerStreams { open, critical },
            max_push_id: some(self.max_push_id),
            goaway: some(self.goaway),
        };
        (quic, kept)
    }
}

impl Parkable for Away {
    const COMES_BACK: bool = true;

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
    ) -> std::io::Result<(Self, Vec<u8>)> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
}

impl Conn {
    /// Whether an [`Away`] holds all there is to the connection, of which no
    /// request is open and which has no QPACK table (neither is looked at):
    /// the client's streams are between two frames, and it said nothing of
    /// requests to come.
    fn at_rest(&self) -> bool {
        // An urgency for a request that has ended is of no more use.
        let next = self.next_id.get();
        let mut priorities = self.priorities.borrow_mut();
        priorities.retain(|&(id, _)| id >= next);
        let open = &self.peer.borrow().open;
        priorities.is_empty() && open.iter().all(PeerStream::at_rest)
    }
}

impl PeerStream {
    fn at_rest(&self) -> bool {
        self.r.rest().is_empty()
            && match &self.kind {
                PeerKind::Unsaid => false,
                PeerKind::Control(c) => c.settled && c.frame.is_none() && c.unknown.full(),
                PeerKind::QpackEncoder | PeerKind::QpackDecoder => true,
            }
    }
}

/// An idle connection's time to park has come: it parks if it is at rest.
/// Its streams are polled once more, with the waker of its place, by the task
/// that ends then: the one that read the client's streams, `peer`, is over.
///
/// Out of line, so that the connection's task keeps no room for it.
#[cold]
#[inline(never)]
fn rest<H: Handler>(
    conn: Rc<Conn>,
    control: SendStream,
    peer: &mut JoinHandle<()>,
    handler: &Rc<H>,
    slot: &Slot,
) -> Result<(Reserved, Away), (Rc<Conn>, SendStream)> {
    let Some(parking) = parking(slot).filter(|_| conn.at_rest()) else {
        return Err((conn, control));
    };
    peer.abort();
    // QUIC has its own idle timeout, and wakes the connection for it.
    let (reserved, waker) = parking.reserve(turn_clock() + LONGEST_IDLE);
    let mut cx = Context::from_waker(&waker);
    // What it finds wrong closes the connection, as the next poll says.
    let _ = poll_peer_streams(&conn, &mut cx);
    let news = match pin!(conn.quic.accept_bi()).poll(&mut cx) {
        Poll::Ready(Ok(streams)) => {
            take(&conn, handler, streams);
            true
        }
        Poll::Ready(Err(_)) => true,
        Poll::Pending => false,
    };
    let conn = if news || !conn.at_rest() {
        Err(conn)
    } else {
        Rc::try_unwrap(conn)
    };
    match conn {
        Ok(conn) => Ok((reserved, conn.away(control, &waker))),
        Err(conn) => {
            parking.unreserve(reserved);
            *peer = giong::spawn(peer_streams(conn.clone()));
            Err((conn, control))
        }
    }
}

impl Conn {
    fn away(self, control: SendStream, waker: &Waker) -> Away {
        let mut peer = [NONE; 3];
        let open = self.peer.into_inner().open;
        for stream in &open {
            let at = match stream.kind {
                PeerKind::Control(_) | PeerKind::Unsaid => 0,
                PeerKind::QpackEncoder => 1,
                PeerKind::QpackDecoder => 2,
            };
            peer[at] = stream.r.recv.id();
        }
        let id = control.id();
        let recv = open.into_iter().map(|stream| stream.r.recv);
        Away {
            quic: self.quic.park(control, recv, waker),
            parked_at: Instant::now(),
            control: id,
            next_id: self.next_id.get(),
            peer,
            max_push_id: self.max_push_id.get().unwrap_or(NONE),
            goaway: self.goaway.get().unwrap_or(NONE),
        }
    }
}

/// Shuts a connection down (section 5.2): the requests accepted are
/// finished, the client is told which those are, and later ones are refused
/// in a way that lets it retry them elsewhere. With a `shutdown_linger`, in
/// two steps: a first GOAWAY that refuses nothing stops new requests, and
/// those already on their way, sent before the client heard of it, are
/// still taken for that long (at least a round trip) before the GOAWAY that
/// names the first one refused, `Conn::next_id`.
///
/// The connection is closed once the last response has arrived and the client
/// has had the time to hear of that GOAWAY.
async fn finish<H: Handler>(conn: &Rc<Conn>, mut control: SendStream, handler: &Rc<H>) {
    let linger = conn.cfg.shutdown_linger;
    if !linger.is_zero() {
        if !goaway(conn, &mut control, LAST_REQUEST_ID).await {
            return;
        }
        let rtt = conn.quic.stats().rtt.min(MAX_LINGER_RTT);
        let deadline = Instant::now() + linger.max(rtt);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match timeout(left, conn.quic.accept_bi()).await {
                Ok(Ok(streams)) => take(conn, handler, streams),
                Ok(Err(_)) => return,
                Err(_) => break,
            }
        }
    }
    if !goaway(conn, &mut control, conn.next_id.get()).await {
        return;
    }
    let heard = Instant::now() + hears_within(conn.quic.stats().rtt);
    let idle = poll_fn(|cx| {
        if conn.active.get() == 0 {
            Poll::Ready(())
        } else {
            conn.idle.set(Some(cx.waker().clone()));
            Poll::Pending
        }
    });
    if !refuse_until(conn, idle).await {
        return;
    }
    // Closing drops what is still unsent or unacknowledged: the client gets
    // the last responses first. Bounded as a write is, for a client that
    // stops acknowledging. No request is refused meanwhile: a refusal is
    // acknowledged too, and a client that goes on asking would hold the
    // shutdown for all of that time.
    let _ = timeout(conn.cfg.write_timeout, conn.quic.flushed()).await;
    // And it hears which of its last requests it may send again. Nothing
    // says when a stream that goes on is acknowledged, so this takes a time
    // that is long enough.
    if !refuse_until(conn, sleep_until(heard)).await {
        return;
    }
    if !conn.closed.replace(true) {
        conn.quic.close(Code::NoError as u32, b"");
    }
}

/// Refuses every request that arrives until `over` is done. False when the
/// connection ended first: a client closes it that has nothing left to ask.
async fn refuse_until(conn: &Conn, over: impl Future<Output = ()>) -> bool {
    let mut over = pin!(over);
    loop {
        match race(over.as_mut(), conn.quic.accept_bi()).await {
            Either::Left(()) => return true,
            Either::Right(Ok((mut send, mut recv))) => {
                send.reset(Code::RequestRejected as u32);
                recv.stop(Code::RequestRejected as u32);
            }
            Either::Right(Err(_)) => return false,
        }
    }
}

/// How long a client with the round-trip time `rtt` may take to hear what was
/// just sent to it, once lost on the way included. The probe that finds the
/// loss goes out after `rtt`, four times its variation and the 25 ms that an
/// acknowledgement may wait (RFC 9002, section 6.2.1); quinn-proto sends a
/// PING and the lost data a round trip later, which is half of one on its way.
/// The variation is half of `rtt` on a new connection. After a handshake that
/// took long for its size it stays above that while `rtt` falls, but not above
/// twice `rtt`: ten round trips are enough for all of it.
pub(super) fn hears_within(rtt: Duration) -> Duration {
    (rtt * 10 + Duration::from_millis(50)).min(MAX_LINGER_RTT)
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

/// Takes the unidirectional streams the client opens, and reads all of them
/// for as long as the connection lasts. One task for the three it has: what
/// waits for more costs a task of its own the most memory.
async fn peer_streams(conn: Rc<Conn>) {
    poll_fn(|cx| poll_peer_streams(&conn, cx)).await
}

/// Ready once the connection is over.
fn poll_peer_streams(conn: &Conn, cx: &mut Context<'_>) -> Poll<()> {
    let PeerStreams { open, critical } = &mut *conn.peer.borrow_mut();
    // giong-quic keeps the waker of a wait that is dropped.
    loop {
        match pin!(conn.quic.accept_uni()).poll(cx) {
            Poll::Ready(Ok(recv)) => open.push(PeerStream {
                r: Reader::new(recv),
                kind: PeerKind::Unsaid,
            }),
            // The connection is over.
            Poll::Ready(Err(_)) => return Poll::Ready(()),
            Poll::Pending => break,
        }
    }
    open.retain_mut(|stream| match stream.poll(conn, critical, cx) {
        Poll::Pending => true,
        Poll::Ready(result) => {
            if let Err(Stop::Conn(e)) = result {
                conn.fail(e);
            }
            false
        }
    });
    Poll::Pending
}

/// The unidirectional streams of the client that are open.
#[derive(Default)]
struct PeerStreams {
    open: Vec<PeerStream>,
    /// Which of the critical streams there are or were, by the bits of
    /// [`PeerKind`].
    critical: u8,
}

/// One unidirectional stream of the client.
struct PeerStream {
    r: Reader,
    kind: PeerKind,
}

enum PeerKind {
    /// It has not said yet what it is.
    Unsaid,
    Control(Control),
    QpackEncoder,
    QpackDecoder,
}

impl PeerKind {
    /// The critical streams' bits, in [`PeerStreams::critical`].
    const CONTROL: u8 = 1;
    const QPACK_ENCODER: u8 = 2;
    const QPACK_DECODER: u8 = 4;
}

impl PeerStream {
    /// Reads the stream; ready when there is no more of it to read.
    fn poll(
        &mut self,
        conn: &Conn,
        critical: &mut u8,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), Stop>> {
        loop {
            if !self.advance(conn, critical)? {
                return Poll::Ready(Ok(()));
            }
            // Cancel safe: bytes leave the stream only when `fill` completes.
            let more = match pin!(self.r.fill()).poll(cx) {
                Poll::Ready(more) => more,
                Poll::Pending => return Poll::Pending,
            };
            if !matches!(more, Ok(true)) {
                return Poll::Ready(self.over(more.is_err()));
            }
        }
    }

    /// Acts on what was read; false if the stream is not to be read on.
    fn advance(&mut self, conn: &Conn, critical: &mut u8) -> Result<bool, Stop> {
        let r = &mut self.r;
        if let PeerKind::Unsaid = self.kind {
            let Some((id, used)) = read_varint(r.rest()) else {
                return Ok(true);
            };
            r.consume(used);
            let (bit, kind) = match StreamType::from_id(id) {
                StreamType::Control => (PeerKind::CONTROL, PeerKind::Control(Control::new())),
                StreamType::QpackEncoder => (PeerKind::QPACK_ENCODER, PeerKind::QpackEncoder),
                StreamType::QpackDecoder => (PeerKind::QPACK_DECODER, PeerKind::QpackDecoder),
                // Only a server pushes (section 6.2.2).
                StreamType::Push => {
                    return Err(fatal(
                        Code::StreamCreationError,
                        "a push stream opened by a client",
                    ));
                }
                // Section 6.2.3: a type we do not know is not an error; we
                // just do not read it.
                StreamType::Unknown(_) => {
                    r.recv.stop(Code::StreamCreationError as u32);
                    return Ok(false);
                }
            };
            if *critical & bit != 0 {
                return Err(fatal(
                    Code::StreamCreationError,
                    "a second control or QPACK stream",
                ));
            }
            *critical |= bit;
            self.kind = kind;
        }
        // Whole instructions: each says how many bytes they were.
        let used = match &mut self.kind {
            PeerKind::Unsaid => unreachable!("it was just read"),
            PeerKind::Control(control) => {
                while control.step(conn, r)? {}
                0
            }
            PeerKind::QpackEncoder => match &conn.qpack {
                Some(decoder) => decoder.encoder_stream(r.rest())?,
                None => qpack::encoder_stream(r.rest())?,
            },
            PeerKind::QpackDecoder => qpack::decoder_stream(r.rest())?,
        };
        r.consume(used);
        Ok(true)
    }

    /// The stream ended, or was reset (`gone`).
    fn over(&self, gone: bool) -> Result<(), Stop> {
        match &self.kind {
            // Closed before saying what it is: nothing was asked.
            PeerKind::Unsaid => Ok(()),
            PeerKind::Control(c) if !gone && (c.frame.is_some() || !self.r.rest().is_empty()) => {
                Err(cut())
            }
            _ => Err(closed_critical()),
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

/// The client's control stream: SETTINGS first, then what it has to say for
/// the rest of the connection.
struct Control {
    /// SETTINGS came.
    settled: bool,
    /// The frame being read.
    frame: Option<Header>,
    unknown: frame::Budget,
}

impl Control {
    fn new() -> Self {
        Control {
            settled: false,
            frame: None,
            unknown: frame::Budget::new(4 * MAX_IDLE_FRAMES),
        }
    }

    /// Reads a frame header, or what a frame holds; false if more of the
    /// stream has to come first.
    fn step(&mut self, conn: &Conn, r: &mut Reader) -> Result<bool, Stop> {
        let Some(frame) = &mut self.frame else {
            let Need::Got(header) = Header::read(r.rest(), On::Control)? else {
                return Ok(false);
            };
            r.consume(header.size);
            self.check(&header)?;
            self.frame = Some(header);
            return Ok(true);
        };
        if !is_read(frame) {
            // Read past, without keeping it.
            let n = (r.rest().len() as u64).min(frame.len) as usize;
            r.consume(n);
            frame.len -= n as u64;
            if frame.len > 0 {
                return Ok(false);
            }
        } else {
            let len = frame.len as usize;
            let Some(payload) = r.rest().get(..len) else {
                return Ok(false);
            };
            on_control_frame(conn, frame.kind, payload)?;
            r.consume(len);
        }
        self.frame = None;
        Ok(true)
    }

    /// Whether a frame may come now, and is no larger than its kind may be.
    fn check(&mut self, header: &Header) -> Result<(), Stop> {
        if !self.settled && header.kind != kind::SETTINGS {
            return Err(fatal(
                Code::MissingSettings,
                "the control stream does not start with SETTINGS",
            ));
        }
        match header.kind {
            kind::SETTINGS if self.settled => {
                return Err(fatal(Code::FrameUnexpected, "a second SETTINGS frame"));
            }
            kind::SETTINGS => {
                if header.len > MAX_SETTINGS_FRAME {
                    return Err(fatal(Code::ExcessiveLoad, "a SETTINGS frame too large"));
                }
                self.settled = true;
            }
            kind::GOAWAY | kind::MAX_PUSH_ID | kind::CANCEL_PUSH => {
                // A length no control frame of this server's could have is
                // refused for what it asks the server to hold; one that is
                // merely wrong for an integer is a frame error.
                if header.len > MAX_SETTINGS_FRAME {
                    return Err(fatal(Code::ExcessiveLoad, "a control frame too large"));
                }
                if header.len > 8 {
                    return Err(fatal(
                        Code::FrameError,
                        "a frame that holds one integer has another length",
                    ));
                }
            }
            // Each costs a little.
            _ => {
                if !self.unknown.take() {
                    return Err(fatal(
                        Code::ExcessiveLoad,
                        "too many unknown frames in a second",
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Whether the server reads what such a frame on the control stream holds:
/// the kinds it knows.
fn is_read(header: &Header) -> bool {
    match header.kind {
        kind::SETTINGS | kind::GOAWAY | kind::MAX_PUSH_ID | kind::CANCEL_PUSH => true,
        kind::PRIORITY_UPDATE_REQUEST | kind::PRIORITY_UPDATE_PUSH => {
            header.len <= MAX_PRIORITY_UPDATE
        }
        _ => false,
    }
}

/// Acts on a whole frame of the client's control stream.
fn on_control_frame(conn: &Conn, kind: u64, payload: &[u8]) -> Result<(), Stop> {
    match kind {
        // Nothing in them changes what this server sends: it has no dynamic
        // table to fill, and its field sections are small. They are checked
        // all the same.
        kind::SETTINGS => {
            Settings::parse(payload)?;
        }
        // The client is going away: it will open no more requests. The
        // identifier it names may only go down (section 5.2).
        kind::GOAWAY => {
            let id = frame::parse_single_id(payload)?;
            if conn.goaway.get().is_some_and(|last| id > last) {
                return Err(fatal(Code::IdError, "the identifier in GOAWAY went up"));
            }
            conn.goaway.set(Some(id));
        }
        kind::MAX_PUSH_ID => {
            let id = frame::parse_single_id(payload)?;
            if conn.max_push_id.get().is_some_and(|max| id < max) {
                return Err(fatal(Code::IdError, "MAX_PUSH_ID went down"));
            }
            conn.max_push_id.set(Some(id));
        }
        // This server never pushes, so no push id was ever used: one the
        // client did not allow is an error, any other is a push that will
        // never come.
        kind::CANCEL_PUSH => {
            let id = frame::parse_single_id(payload)?;
            if conn.max_push_id.get().map_or(true, |max| id > max) {
                return Err(fatal(
                    Code::IdError,
                    "CANCEL_PUSH for a push id that was not allowed",
                ));
            }
        }
        kind::PRIORITY_UPDATE_REQUEST | kind::PRIORITY_UPDATE_PUSH => {
            let Some((id, used)) = read_varint(payload) else {
                return Err(fatal(Code::FrameError, "PRIORITY_UPDATE without an ID"));
            };
            if kind == kind::PRIORITY_UPDATE_PUSH {
                // This server never pushes: a push ID it did not allow is an
                // error, any other names nothing (section 7.2).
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
            } else if let Some(urgency) = priority::urgency(&payload[used..]) {
                conn.update_priority(id, urgency);
            }
        }
        _ => unreachable!("only the kinds that `is_read` names"),
    }
    Ok(())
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
    let ended = exchange(conn, &mut send, &mut r, &*handler).await;
    if !(r.qpack_waiting || r.ended && r.rest().is_empty()) {
        conn.unread(r.recv.id());
    }
    match ended {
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
                if header.len > max_head as u64 {
                    return Err(Stop::Stream(Code::ExcessiveLoad));
                }
                let block = r.exact(header.len as usize).await?;
                let mut trailers = TrailerBlock::new(max_head, st.keep.is_some());
                decode_section(qpack, r, &block, |name, value| trailers.field(name, value)).await?;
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
    if header.len > max_head as u64 {
        return Ok((Built::Status(431), DEFAULT_URGENCY));
    }
    let block = r.exact(header.len as usize).await?;
    let mut builder = Builder::with_scratch(max_head, Vec::new()).http3();
    decode_section(conn.qpack.as_deref(), r, &block, |name, value| {
        builder.field(name, value)
    })
    .await?;
    // Read for each request: a client that moves (a NAT rebinding, or a
    // new network) is seen at its new address once it has answered from
    // there. For a request that came in 0-RTT data the address is not
    // validated yet and may be forged.
    let urgency = builder.urgency();
    Ok((builder.finish(Some(conn.quic.remote_addr())), urgency))
}

/// Decodes a field section of the request `r` reads: with the dynamic
/// table if the client is allowed one, waiting for the insertions it
/// needs; with the static table alone otherwise.
async fn decode_section(
    qpack: Option<&Decoder>,
    r: &mut Reader,
    block: &[u8],
    field: impl FnMut(&[u8], &[u8]),
) -> Result<(), Error> {
    match qpack {
        Some(decoder) => {
            r.qpack_waiting = true;
            let decoded = decoder.decode(r.recv.id(), block, field).await;
            r.qpack_waiting = false;
            decoded
        }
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
    #[allow(clippy::disallowed_methods)] // the server's own tasks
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
