//! giong's own QUIC engine (`crate::native`) behind the public API: what
//! `proto` does for quinn-proto, for the native connection and endpoint.
//! The default (see `engine`).
//!
//! One endpoint per giong worker: a driver task owns the socket and the
//! endpoint; connection and stream handles reach them through an
//! `Rc<RefCell<..>>`. Nothing leaves the worker that made it: no lock, no
//! channel, and no atomic at all.

use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, VecDeque};
use std::future::{poll_fn, Future};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::pin;
use std::rc::Rc;
use std::sync::Arc;
use std::task::{Poll, Waker};
use std::time::{Duration, Instant};

use bytes::Bytes;
use giong::companion::kept_waker;
use giong::net::{Heard, HeardFrom, SendOptions, UdpSocket};

use crate::common::{
    add_waker, datagrams, made, room_to_receive, sent, wake_all, IfPanics, Line, Past, Refused,
    Tokens, Waiters, ANSWERS_WAITING,
};
use crate::config::{ClientConfig, ServerConfig, TransportConfig};
use crate::depth::Depth;
use crate::engine::{quietly, wake, Bound, Dir, Driven, Engine, Sid};
use crate::error::{self, Why};
use crate::native::conn::{Closed, Connection, Event, Next};
use crate::native::endpoint::{Endpoint, EndpointConfig, Received};
use crate::native::frame::code;
use crate::native::recovery::EcnCodepoint;
use crate::native::stream::{self, StreamId, StreamMap};
use crate::native::token::{ResetKey, TokenKey};
use crate::route::{Door, Forwarded, Member};

/// Datagrams one GSO send may carry.
const GSO_SEGMENTS: usize = 10;
/// Datagrams handled before the driver runs connections again.
const RECV_BATCH: usize = 64;
/// Room for one datagram the engine builds: more than the largest UDP
/// payload it sends (`native::conn::Config::max_mtu`).
const MAX_UDP: usize = 2048;
/// Send buffers kept for reuse once their send is done; more are freed.
const SPARE_MAX: usize = 64;
/// How long none of them may go unused: one for a batch of datagrams is up
/// to 128 KiB, and an endpoint has a few dozen after a megabyte.
const SPARE_FOR: Duration = Duration::from_secs(1);

pub(crate) struct Shared {
    /// The address it is bound to.
    at: SocketAddr,
    server: Option<Rc<ServerConfig>>,
    /// A server endpoint's, to close.
    door: Option<Door>,
    st: RefCell<State>,
    /// The driver has it; here for the tests.
    #[cfg(test)]
    sock: std::rc::Weak<UdpSocket>,
}

/// One stream as the handles of it know it.
#[derive(Default)]
struct StreamWait {
    read: Option<Waker>,
    write: Option<Waker>,
    /// The handles of the stream still held: two for a bidirectional
    /// stream, one for a unidirectional one. The entry goes with the last.
    halves: u8,
    /// The peer's RESET_STREAM code, for a reader that asks again: the
    /// engine lets go of the stream once it was told.
    reset: Option<u64>,
    /// The peer's STOP_SENDING code: the engine may be done with the stream
    /// before its writer looks.
    stopped: Option<u64>,
    /// This side stopped reading it: nothing more is read, whatever the
    /// peer answers.
    ended: bool,
    /// The last place its writer had in `Conn::room`.
    turn: Option<u64>,
}

struct Conn {
    connected: bool,
    /// Why the connection is over, and what to say about it.
    lost: Option<(Why, String)>,
    /// Waiters for the handshake, a stream to accept or one to open.
    waiters: Waiters,
    /// Waiters for a unidirectional stream of the peer. Apart from the
    /// others, so that a request does not wake who reads control streams.
    uni_waiters: Waiters,
    streams: StreamMap<StreamWait>,
    /// Live handles (the `Connection` and its streams).
    refs: usize,
    dirty: bool,
    /// In `State::line`.
    in_line: bool,
    /// Server side: handed to `accept` once connected (or early).
    incoming: bool,
    /// Handed to `accept` already.
    handed: bool,
    /// Closed by this side, and given a turn to say so.
    closing: bool,
    /// In `State::accepted`, which holds a reference to it.
    queued: bool,
    /// Taken by the application with `accept`.
    taken: bool,
    /// Client: the connection started with 0-RTT keys. Server: the
    /// endpoint takes early data.
    early: bool,
    /// Server: the peer opened a stream in 0-RTT data.
    saw_early: bool,
    /// The deadline of this connection's live entry in `State::timers`.
    armed: Option<Instant>,
    /// Waiters for every finished or reset stream to be acknowledged.
    flushed: Waiters,
    /// Writers waiting for room under the connection's send buffer, by turn:
    /// whoever waits longest is woken first, so that one which takes all
    /// the room there is does not keep the others out.
    room: BTreeMap<u64, Waker>,
    /// The turn the next writer to wait gets.
    turn: u64,
    /// Streams the peer opened, not yet taken.
    incoming_bi: VecDeque<u64>,
    incoming_uni: VecDeque<u64>,
    /// Server: the local address the peer's first datagram came to, on a
    /// wildcard bind: the answers leave from it. A client does not move
    /// to another address of the server (RFC 9000, 9), so a datagram that
    /// comes to one is a copy, or its answers are for nobody.
    local: Option<IpAddr>,
    /// Server: where its datagrams came from.
    heard: HeardFrom,
    /// Client: where the tokens the server gives for later connections
    /// (NEW_TOKEN) are kept, and the server's name there.
    tokens: Option<(Arc<Tokens>, Box<str>)>,
    /// Put away with all its handles ([`Shared::park`]): nobody waits on its
    /// streams, and what it has news for wakes this, once.
    away: bool,
    away_waker: Option<Waker>,
}

impl Conn {
    fn new(incoming: bool, early: bool) -> Conn {
        Conn {
            connected: false,
            lost: None,
            waiters: Waiters::default(),
            uni_waiters: Waiters::default(),
            streams: StreamMap::default(),
            refs: usize::from(!incoming),
            dirty: false,
            in_line: false,
            incoming,
            handed: false,
            closing: false,
            queued: false,
            taken: false,
            early,
            saw_early: false,
            armed: None,
            flushed: Waiters::default(),
            room: BTreeMap::new(),
            turn: 0,
            incoming_bi: VecDeque::new(),
            incoming_uni: VecDeque::new(),
            local: None,
            heard: HeardFrom::default(),
            tokens: None,
            away: false,
            away_waker: None,
        }
    }

    /// News for whoever put the connection away, if it is.
    #[inline]
    fn call_back(&mut self) {
        if let Some(w) = self.away_waker.take() {
            wake(w);
        }
    }

    /// The connection is over: whoever waits on it or on one of its
    /// streams is told so. The first reason stays.
    fn lose(&mut self, why: Why, what: String) {
        if self.lost.is_none() {
            self.lost = Some((why, what));
        }
        wake_all(&mut self.waiters);
        wake_all(&mut self.uni_waiters);
        wake_all(&mut self.flushed);
        self.wake_room();
        self.call_back();
        for w in self.streams.values_mut() {
            if let Some(w) = w.read.take() {
                wake(w);
            }
            if let Some(w) = w.write.take() {
                wake(w);
            }
        }
    }

    fn wake_room(&mut self) {
        for w in std::mem::take(&mut self.room).into_values() {
            wake(w);
        }
    }

    fn lost_error(&self) -> Option<io::Error> {
        self.lost
            .as_ref()
            .map(|(why, what)| error::lost_because(*why, what))
    }
}

/// What the end of a connection says, and the fix that goes with it, in
/// the words quinn-proto used (the same API, the same errors).
fn describe(closed: &Closed) -> (Why, String) {
    match closed {
        // Only a connection given up for another client's ends so: one that
        // got no further in time.
        Closed::Local {
            code: code::CONNECTION_REFUSED,
            app: false,
            ..
        } => (Why::TimedOut, "timed out".into()),
        // An error this side found in what the peer sent: what it was, as
        // quinn-proto's TransportError says it.
        Closed::Local {
            code,
            app: false,
            reason,
        } => {
            let mut text = transport_code(*code);
            if !reason.is_empty() {
                text.push_str(": ");
                text.push_str(reason);
            }
            let ours = reason == crate::crypto::PANICKED;
            (if ours { Why::TlsPanicked } else { Why::Other }, text)
        }
        Closed::Local { .. } => (Why::LocallyClosed, "closed".into()),
        Closed::Peer {
            code,
            app: true,
            reason,
        } => {
            let text = if reason.is_empty() {
                format!("closed by peer: {code}")
            } else {
                format!(
                    "closed by peer: {} (code {code})",
                    String::from_utf8_lossy(reason)
                )
            };
            (Why::Other, text)
        }
        Closed::Peer { code, reason, .. } => {
            let mut text = format!("aborted by peer: {}", transport_code(*code));
            if !reason.is_empty() {
                text.push_str(": ");
                text.push_str(&String::from_utf8_lossy(reason));
            }
            (error::refused_by_peer(*code, reason), text)
        }
        Closed::Idle => (Why::TimedOut, "timed out".into()),
        Closed::VersionMismatch(_) => (
            Why::Other,
            "peer doesn't implement any supported version".into(),
        ),
        Closed::Reset => (Why::Other, "reset by peer".into()),
        Closed::PathFailed => (Why::Other, "no viable network path exists".into()),
        #[allow(unreachable_patterns)]
        _ => (Why::Other, "closed".into()),
    }
}

/// A transport error code in words (RFC 9000, section 20.1).
fn transport_code(code: u64) -> String {
    let text = match code {
        0x0 => "the connection is being closed abruptly in the absence of any error",
        0x1 => "the endpoint encountered an internal error and cannot continue with the connection",
        0x2 => "the server refused to accept a new connection",
        0x3 => "received more data than permitted in advertised data limits",
        0x4 => "received a frame for a stream identifier that exceeded the stream limit",
        0x5 => "received a frame for a stream that was not in a state that permitted that frame",
        0x6 => "received a STREAM or RESET_STREAM frame with a different final size",
        0x7 => "received a frame that was badly formatted",
        0x8 => "received transport parameters that were in error",
        0x9 => "the number of connection IDs exceeds the advertised active_connection_id_limit",
        0xa => "detected an error with protocol compliance",
        0xb => "received an invalid Retry Token in a client Initial",
        0xc => "the application caused the connection to be closed during the handshake",
        0xd => "received more data in CRYPTO frames than can be buffered",
        0xe => "key update error",
        0xf => "the endpoint has reached the confidentiality or integrity limit for the AEAD",
        0x10 => "no viable network path exists",
        0x100..=0x1ff => {
            return format!("the cryptographic handshake failed: error {}", code & 0xff)
        }
        _ => "unknown error",
    };
    text.into()
}

struct Send {
    data: Vec<u8>,
    to: Heard,
    /// The size of each datagram in `data` but the last; 0 for one.
    segment: usize,
    ecn: u8,
    src: Option<IpAddr>,
    /// It does not wait behind the others (see [`Past`]).
    past: bool,
}

struct State {
    ep: Endpoint,
    /// By the endpoint's slot.
    conns: Vec<Option<Conn>>,
    dirty: Vec<usize>,
    accepted: VecDeque<usize>,
    /// Every task that waits in `accept`.
    accept_wakers: Waiters,
    driver_waker: Option<Waker>,
    wake: bool,
    /// Connections with early data that the application was given just now.
    /// They are `dirty`, but not among those: the driver lets the tasks that
    /// were woken for one have a turn before it looks at it.
    opened: Vec<usize>,
    /// When the driver has its next turn if nothing wakes it.
    comes: Option<Instant>,
    /// The `Endpoint` handle is gone: no new connections.
    closed: bool,
    /// The task that sends what waits for the socket panicked: the driver is
    /// to do so, too.
    broken: bool,
    /// The driver did, and nobody drives the endpoint any more.
    abandoned: bool,
    /// New clients that came while this endpoint is closed, for the driver
    /// to pass on to an open one.
    late: Vec<Forwarded>,
    /// There is none: they are refused.
    refuses: bool,
    /// Server: early data is taken.
    early_data: bool,
    /// A datagram, copied to be decrypted in place.
    recv: Vec<u8>,
    /// The endpoint's answers (Retry, refusal, stateless reset).
    answer: Vec<u8>,
    sends: Vec<Send>,
    /// What this turn has put there, against [`Depth::at_once`].
    made: usize,
    /// A send did not go at once: a task waits for it, and then sends what
    /// is in `waiting`, in order. Datagrams sent past those that wait look
    /// to the peer as if the others were lost.
    full: bool,
    waiting: VecDeque<Send>,
    past: Past,
    /// The socket had no room for it (see [`sent`]), and there are still
    /// some in line since.
    slow: bool,
    depth: Depth,
    /// Connections that may have something to send, while the socket is
    /// full: built now, it would lie here and count as in flight, and the
    /// windows would grow to hold ever more of it. They are served before any
    /// that comes later.
    line: Line,
    segments: usize,
    spare: Vec<Vec<u8>>,
    /// How many of `spare` nobody took since it was looked at last, and
    /// when that is due again.
    unused: usize,
    shed_at: Option<Instant>,
    /// When connections next want `on_timeout`, earliest first, by slot;
    /// entries whose connection's `armed` no longer names them are left
    /// behind and skipped (as in `proto`).
    timers: BinaryHeap<Reverse<(Instant, usize)>>,
}

/// Where the peer of `conn` is, and where it last answered from.
fn peer(conn: &Connection) -> (Option<SocketAddr>, Option<SocketAddr>) {
    (conn.remote_addr(), conn.validated_addr())
}

impl State {
    fn conn(&mut self, h: usize) -> &mut Conn {
        self.conns[h]
            .as_mut()
            .expect("a handle keeps its connection")
    }

    /// A stream of the early data the server refused. As in `proto`, the
    /// engine is asked, which lets go of the streams before it says so.
    fn stale(&mut self, h: usize, s: Sid) -> bool {
        s.early && self.ep.conn(h).refused_0rtt()
    }

    /// The driver frees the slot of a connection once its last handle is
    /// gone. Here, on an endpoint without one (`abandoned`): the handles that
    /// are left keep the endpoint, and must not keep every other connection
    /// it had.
    fn free_abandoned(&mut self, h: usize) {
        if self.abandoned && self.conns[h].as_ref().is_some_and(|c| c.refs == 0) {
            self.free(h);
        }
    }

    /// Forgets the connection in slot `h`. What goes with it may be the
    /// application's, as its TLS configuration, and panic as it is dropped.
    /// (Its wakers are gone since it was lost.)
    fn free(&mut self, h: usize) {
        self.conns[h] = None;
        quietly(|| self.ep.remove(h));
    }

    /// Has the driver panic in its next turn: every connection is lost, and
    /// the endpoint goes on without them (see [`crate::engine::start`]).
    fn give_up_all(&mut self) {
        self.broken = true;
        self.mark(usize::MAX);
    }

    fn mark(&mut self, h: usize) {
        if let Some(Some(c)) = self.conns.get_mut(h) {
            if !c.dirty {
                c.dirty = true;
                self.dirty.push(h);
            }
        }
        if !self.wake {
            self.wake = true;
            if let Some(w) = self.driver_waker.take() {
                wake(w);
            }
        }
    }

    /// The connection marked last has early data, and the application gets it
    /// now: the driver looks at it a turn later. Until then nobody else does,
    /// whatever marks it.
    fn opens_early(&mut self) {
        self.opened.extend(self.dirty.pop());
    }

    fn put(&mut self, slot: usize, conn: Conn) {
        if self.conns.len() <= slot {
            self.conns.resize_with(slot + 1, || None);
        }
        self.conns[slot] = Some(conn);
    }

    /// A datagram (or a GRO batch of them, `seg` bytes each).
    fn handle(
        &mut self,
        now: Instant,
        from: Heard,
        local: Option<IpAddr>,
        ecn: u8,
        data: &mut [u8],
        seg: Option<usize>,
    ) {
        let seg = seg.unwrap_or(data.len()).max(1);
        let ecn = EcnCodepoint::from_bits(ecn);
        for one in data.chunks_mut(seg) {
            if self.closed && !self.refuses && self.ep.is_new_client(one) {
                self.late.push(Forwarded {
                    data: (&one[..]).into(),
                    from,
                    ecn: ecn.map_or(0, EcnCodepoint::bits),
                    segment: None,
                    local,
                });
                self.mark(usize::MAX);
                continue;
            }
            let answer = &mut self.answer;
            match self.ep.handle(now, from.addr(), one, ecn, answer) {
                Received::Conn(i) => {
                    if let Some(Some(c)) = self.conns.get_mut(i) {
                        if c.incoming {
                            c.heard.add(from, || peer(self.ep.conn(i)));
                        }
                    }
                    self.mark(i);
                }
                Received::New(i) => {
                    let mut c = Conn::new(true, self.early_data);
                    c.local = local;
                    c.heard.add(from, || peer(self.ep.conn(i)));
                    self.put(i, c);
                    self.mark(i);
                    if let Some(i) = self.ep.evicted() {
                        self.mark(i);
                    }
                }
                Received::Answer(_) if self.waiting.len() >= ANSWERS_WAITING => {}
                Received::Answer(n) => {
                    let mut v = self.take_spare();
                    v.clear();
                    v.extend_from_slice(&self.answer[..n]);
                    self.sends.push(Send {
                        data: v,
                        to: from,
                        segment: 0,
                        ecn: 0,
                        src: local,
                        past: false,
                    });
                }
                Received::Dropped => {}
            }
        }
    }

    /// A turn: of the driver, or of those in line only. What it made is in
    /// `sends`, for the caller to hand to the socket. Returns the next
    /// deadline, and whether that was the last turn.
    fn turn(&mut self, sock: &UdpSocket, now: Instant, driver: bool) -> (Option<Instant>, bool) {
        self.look_at_the_socket(sock, now);
        self.past.turn(&self.depth, sock, self.slow);
        let deadline = if driver {
            self.process(now)
        } else {
            self.made = 0;
            self.serve(now)
        };
        self.hurry(sock);
        let done = self.closed && self.conns.iter().all(Option::is_none);
        (deadline, done)
    }

    /// A turn begins: how much the socket is to hold from now on.
    fn look_at_the_socket(&mut self, sock: &UdpSocket, now: Instant) {
        if !self.slow {
            self.depth.quiet(sock, now);
        } else if !self.full && !self.line.is_empty() {
            self.depth.turn(sock, now, self.line.has_short());
        }
    }

    /// Timers, events and transmits of every connection that needs it.
    /// Returns the next deadline.
    fn process(&mut self, now: Instant) -> Option<Instant> {
        assert!(
            !self.broken,
            "the task that sends for this endpoint panicked"
        );
        self.wake = false;
        self.made = 0;
        while let Some(&Reverse((at, i))) = self.timers.peek() {
            if at > now {
                break;
            }
            self.timers.pop();
            let Some(Some(c)) = self.conns.get_mut(i) else {
                continue;
            };
            if c.armed != Some(at) {
                continue;
            }
            c.armed = None;
            // Asked without waking a connection at rest.
            let due = self.ep.next_timeout(i);
            if c.dirty && !c.closing && self.ep.conn(i).is_closing() {
                // Closed since the last turn: the peer is told first (as in
                // `proto`). Once: a peer that keeps sending makes it dirty
                // every turn, and would never be let go.
                c.closing = true;
                self.process_one(i, now);
                continue;
            }
            match due {
                Some(t) if t <= now => {
                    self.ep.on_timeout(i, now);
                    self.mark(i);
                }
                Some(t) => self.arm(i, t, now),
                None => {}
            }
        }
        self.serve(now)
    }

    /// Events and transmits: of those in line as far as there is room, and of
    /// every other connection that needs it. Returns the next deadline.
    fn serve(&mut self, now: Instant) -> Option<Instant> {
        self.wake = false;
        while !self.full && self.made < self.depth.at_once() {
            let Some((i, waited)) = self.line.pop(now) else {
                break;
            };
            if let Some(Some(c)) = self.conns.get_mut(i) {
                // It may be the slot's connection before that got in line.
                if !std::mem::take(&mut c.in_line) {
                    continue;
                }
                // Not worth it after a turn that had only made enough.
                if self.slow {
                    self.ep.conn(i).waited(waited);
                }
                self.process_one(i, now);
                if self.conns[i].is_some() {
                    self.ep.conn(i).waited(Duration::ZERO);
                }
            }
        }
        while let Some(i) = self.dirty.pop() {
            if self.conns[i].as_ref().is_some_and(|c| !c.in_line) {
                self.ep.conn(i).rest();
            }
            self.process_one(i, now);
        }
        if !self.full {
            // More than went into this turn: another follows at once.
            self.wake |= !self.line.is_empty();
            if self.line.is_empty() {
                self.slow = false;
                self.depth.rest(now);
            }
        }
        let next = self.timers.peek().map(|&Reverse((at, _))| at);
        let next = next.into_iter().chain(self.shed(now));
        next.chain(self.ep.rest_silent(now)).min()
    }

    /// Frees the send buffers nobody took for [`SPARE_FOR`]. Returns when to
    /// look again: not at all with none, or one for a datagram or two, so
    /// that an endpoint at rest is not woken for it. The last one may have
    /// had a whole batch, though, which takes up to 32 KiB.
    fn shed(&mut self, now: Instant) -> Option<Instant> {
        if self.shed_at.is_some_and(|at| at <= now) {
            let used = self.spare.len().saturating_sub(self.unused);
            self.spare.truncate(used);
            self.waiting.shrink_to_fit();
            self.shed_at = None;
        }
        let small = |v: &Vec<u8>| v.capacity() <= 4 * MAX_UDP;
        if self.spare.len() < 2 && self.spare.iter().all(small) {
            self.shed_at = None;
        } else if self.shed_at.is_none() {
            self.unused = self.spare.len();
            self.shed_at = Some(now + SPARE_FOR);
        }
        self.shed_at
    }

    fn take_spare(&mut self) -> Vec<u8> {
        let v = self.spare.pop().unwrap_or_default();
        self.unused = self.unused.min(self.spare.len());
        v
    }

    /// Connection `i` next wants a timeout at `at`.
    fn arm(&mut self, i: usize, at: Instant, now: Instant) {
        let Some(Some(c)) = self.conns.get_mut(i) else {
            return;
        };
        // All that was due was just done. A deadline still in the past
        // would be a fault of the engine's, and must not keep this task
        // from ever waiting: the worker would do nothing else. In line for a
        // full socket, what is due to be sent has its time in the past; it
        // is looked at for the other deadlines.
        let at = if at > now {
            at
        } else {
            now + Duration::from_millis(if c.in_line { 20 } else { 1 })
        };
        if c.armed.is_some_and(|armed| armed <= at) {
            return;
        }
        c.armed = Some(at);
        self.timers.push(Reverse((at, i)));
        if self.timers.len() > 2 * self.conns.len() + 64 {
            self.timers = self
                .conns
                .iter()
                .enumerate()
                .filter_map(|(i, c)| Some(Reverse((c.as_ref()?.armed?, i))))
                .collect();
        }
    }

    fn hand_over(&mut self, i: usize, now: Instant) {
        let closed = self.closed;
        let c = self.conn(i);
        if closed {
            self.ep.conn(i).close(now, 0, "");
            return;
        }
        c.handed = true;
        c.queued = true;
        c.refs += 1;
        self.accepted.push_back(i);
        wake_all(&mut self.accept_wakers);
    }

    fn process_one(&mut self, i: usize, now: Instant) {
        let Some(c) = self.conns[i].as_mut() else {
            return;
        };
        c.dirty = false;
        while let Some(ev) = self.ep.poll_event(i) {
            let c = self.conns[i].as_mut().expect("checked above");
            match ev {
                Event::Connected => {
                    c.connected = true;
                    let hand = c.incoming && !c.handed;
                    if c.taken {
                        // Handed over early: validated now.
                        self.ep.accepted(i);
                    }
                    wake_all(&mut c.waiters);
                    if hand {
                        self.hand_over(i, now);
                    }
                }
                Event::StreamOpened(id) => {
                    // Taken out of the connection's own queue, into the
                    // one of its direction.
                    let conn = self.ep.in_turn(i);
                    let _ = conn.accept_stream();
                    if c.incoming && !c.connected && conn.opened_early(id) {
                        c.saw_early = true;
                    }
                    match id.dir() {
                        stream::Dir::Bi => {
                            c.call_back();
                            c.incoming_bi.push_back(id.0);
                            wake_all(&mut c.waiters);
                        }
                        stream::Dir::Uni => {
                            c.call_back();
                            c.incoming_uni.push_back(id.0);
                            wake_all(&mut c.uni_waiters);
                        }
                    }
                }
                Event::Readable(id) => {
                    c.call_back();
                    if let Some(w) = c.streams.get_mut(&id).and_then(|w| w.read.take()) {
                        wake(w);
                    }
                }
                Event::Writable(id) => {
                    if let Some(w) = c.streams.get_mut(&id).and_then(|w| w.write.take()) {
                        wake(w);
                    }
                }
                Event::StreamReset(id, code) => {
                    c.call_back();
                    // One not taken yet is asked when it is.
                    if let Some(w) = c.streams.get_mut(&id) {
                        w.reset = Some(code);
                        if let Some(w) = w.read.take() {
                            wake(w);
                        }
                    }
                }
                Event::StreamStopped(id, code) => {
                    c.call_back();
                    if let Some(w) = c.streams.get_mut(&id) {
                        w.stopped = Some(code);
                        if let Some(w) = w.write.take() {
                            wake(w);
                        }
                    }
                }
                Event::WriteRoom => c.wake_room(),
                Event::StreamsAvailable => wake_all(&mut c.waiters),
                Event::NewToken(token) => {
                    if let Some((store, name)) = &c.tokens {
                        store.insert(name, token.into());
                    }
                }
                Event::ZeroRttRejected => {
                    // What was sent in early data is gone, and the stream
                    // numbers start again.
                    for w in c.streams.values_mut() {
                        if let Some(w) = w.read.take() {
                            wake(w);
                        }
                        if let Some(w) = w.write.take() {
                            wake(w);
                        }
                    }
                    c.streams.clear();
                    c.wake_room();
                }
                Event::Closed(why) => {
                    let (why, what) = describe(&why);
                    c.lose(why, what);
                }
                Event::Datagrams | Event::CidRetired(_) => {}
                #[allow(unreachable_patterns)]
                _ => {}
            }
        }
        let c = self.conns[i].as_mut().expect("checked above");
        // Server with early data: the application gets the connection
        // as soon as it has 0-RTT keys, to answer what came in them.
        if c.incoming && c.early && !c.handed && c.lost.is_none() && self.ep.in_turn(i).has_0rtt() {
            self.hand_over(i, now);
        }
        let c = self.conns[i].as_mut().expect("checked above");
        if !c.flushed.is_empty() && (c.lost.is_some() || self.ep.in_turn(i).flushed()) {
            wake_all(&mut c.flushed);
        }
        let src = c.local;
        self.transmit(i, now, src);
        let c = self.conns[i].as_mut().expect("checked above");
        if c.queued && c.lost.is_some() {
            // Lost while waiting to be accepted: it leaves the queue, and
            // its place among those not accepted yet.
            c.queued = false;
            c.refs -= 1;
            self.ep.accepted(i);
            if let Some(at) = self.accepted.iter().position(|&h| h == i) {
                self.accepted.remove(at);
            }
        }
        let c = self.conns[i].as_mut().expect("checked above");
        if c.refs == 0 && self.ep.in_turn(i).is_closed() {
            self.free(i);
            return;
        }
        if c.refs == 0 && self.ep.in_turn(i).has_ended() {
            // Bytes in them may be the application's, and panic as they go.
            quietly(|| self.ep.in_turn(i).forget_streams());
        }
        if let Some(at) = self.ep.next_timeout(i) {
            self.arm(i, at, now);
        }
    }

    /// A turn is over, and a short answer may have got in line.
    fn hurry(&mut self, sock: &UdpSocket) {
        if self.line.has_short() {
            self.depth.hurry(sock);
        }
    }

    /// The socket has no room. Those in line hear it now, the others when
    /// they get there.
    fn fill(&mut self) {
        if !std::mem::replace(&mut self.slow, true) {
            for i in self.line.iter() {
                if self.conns[i].is_some() {
                    self.ep.in_turn(i).hold_back();
                }
            }
        }
    }

    /// Whether what the connection has to send, beside the `used` bytes of
    /// the batch it is at, waits: the socket is full, or this turn has made
    /// enough. The one datagram that says it is closed does not, as the
    /// connection may be gone by then.
    /// Nor do datagrams that go `past` all that waits.
    fn waits(&mut self, i: usize, now: Instant, used: usize, past: bool) -> bool {
        if past && self.past.takes(self.ep.conn(i).burst) {
            return false;
        }
        let busy = self.full || self.made + used >= self.depth.at_once();
        if !busy || self.ep.in_turn(i).is_closing() {
            return false;
        }
        if self.slow {
            self.ep.in_turn(i).hold_back();
        }
        if !std::mem::replace(&mut self.conn(i).in_line, true) {
            let sent = self.ep.conn(i).burst;
            self.line.push(i, sent, now);
        }
        true
    }

    /// Whether what the connection has to send now goes past all that waits.
    fn goes_past(&mut self, i: usize) -> bool {
        let sent = self.ep.conn(i).burst;
        if !self.past.takes(sent) {
            return false;
        }
        let Some(to) = self.ep.in_turn(i).remote_addr() else {
            return false;
        };
        let waiting = self.waiting.iter().chain(&self.sends);
        let waiting = waiting.filter(|s| !s.past).map(|s| s.to.addr());
        self.past.opens(sent, to, waiting)
    }

    /// A batch of `bytes` is made.
    fn goes(&mut self, bytes: usize, past: bool) {
        if past {
            self.past.took(bytes);
        } else {
            self.made += made(bytes);
        }
    }

    /// The connection's datagrams, those of one size to one place batched
    /// for a GSO send. Buffers come from `spare` and go back to it once
    /// sent, their bytes left as they are: only what grows a buffer is
    /// zeroed, and a datagram that starts a new batch is copied over
    /// rather than split off into a buffer of its own.
    fn transmit(&mut self, i: usize, now: Instant, src: Option<IpAddr>) {
        let mut batch = self.take_spare();
        // The batch so far: its bytes, destination, ECN bits, datagram size
        // and count; a shorter datagram ends it.
        let mut used = 0;
        let mut head: Option<(SocketAddr, u8, usize)> = None;
        let mut count = 0;
        let mut ended = false;
        let past = self.goes_past(i);
        while !self.waits(i, now, used, past) {
            let at = used;
            if batch.len() < at + MAX_UDP {
                batch.resize(at + MAX_UDP, 0);
            }
            let Some(t) = self.ep.poll_transmit(i, now, &mut batch[at..at + MAX_UDP]) else {
                break;
            };
            let to = match t.to.or_else(|| self.ep.in_turn(i).remote_addr()) {
                Some(to) => to,
                None => continue,
            };
            let ecn = t.ecn.map_or(0, EcnCodepoint::bits);
            let fits = head.is_some_and(|(hto, hecn, size)| {
                !ended && hto == to && hecn == ecn && t.len <= size && count < self.segments
            });
            if head.is_none() || fits {
                let (_, _, size) = *head.get_or_insert((to, ecn, t.len));
                count += 1;
                ended = t.len < size;
                used += t.len;
            } else {
                // Starts a batch of its own, in another buffer.
                let mut next = self.take_spare();
                next.clear();
                next.extend_from_slice(&batch[at..at + t.len]);
                batch.truncate(at);
                let (hto, hecn, size) = head.expect("not the first");
                self.goes(batch.len(), past);
                self.sends.push(Send {
                    data: std::mem::replace(&mut batch, next),
                    to: self.answer_to(i, hto),
                    segment: if count > 1 { size } else { 0 },
                    ecn: hecn,
                    src,
                    past,
                });
                head = Some((to, ecn, t.len));
                count = 1;
                ended = false;
                used = t.len;
            }
        }
        match head {
            Some((to, ecn, size)) => {
                batch.truncate(used);
                self.goes(used, past);
                self.sends.push(Send {
                    data: batch,
                    to: self.answer_to(i, to),
                    segment: if count > 1 { size } else { 0 },
                    ecn,
                    src,
                    past,
                });
            }
            None => self.spare.push(batch),
        }
    }

    fn answer_to(&self, i: usize, to: SocketAddr) -> Heard {
        match &self.conns[i] {
            Some(c) => c.heard.answer(to),
            None => to.into(),
        }
    }

    /// A send's buffer back, for the next batch, unless enough are kept.
    fn give_back(&mut self, v: Vec<u8>) {
        if self.spare.len() < SPARE_MAX {
            self.spare.push(v);
        }
    }
}

/// What woke the driver.
enum Woke {
    Datagram(io::Result<(giong::net::Datagram, Heard)>),
    Forwarded(Forwarded),
    Other,
}

async fn drive((sh, sock, route): Bound<Shared>) {
    // Nobody knows then what state the connections are in: the task that sends
    // makes no more for them.
    let _ends = IfPanics(|| sh.st.borrow_mut().broken = true);
    let (mut member, mut inbox) = match route {
        Some((member, inbox)) => (Some(member), Some(inbox)),
        None => (None, None),
    };
    let mut alarm = giong::time::Alarm::new();
    let mut gave_way = false;
    loop {
        let now = Instant::now();
        let late = std::mem::take(&mut sh.st.borrow_mut().late);
        for mut d in late {
            // As in `proto`.
            let passed = member.as_mut().is_some_and(|m| m.pass_new(&d));
            if !passed {
                let mut st = sh.st.borrow_mut();
                st.refuses = true;
                st.handle(now, d.from, d.local, d.ecn, &mut d.data, d.segment);
                st.refuses = false;
            }
        }
        let (deadline, sends, done) = {
            let mut st = sh.st.borrow_mut();
            let (deadline, done) = st.turn(&sock, now, true);
            st.comes = deadline;
            (deadline, std::mem::take(&mut st.sends), done)
        };
        for s in sends {
            if s.past {
                send_past(&sh, &sock, s);
                continue;
            }
            if sh.st.borrow().full {
                sh.st.borrow_mut().waiting.push_back(s);
                continue;
            }
            send_now(&sh, &sock, s);
        }
        if done {
            return;
        }
        // Those woken for a connection with early data have a turn before the
        // datagram that opens it is made, which has room for a request. Here,
        // where nothing that was read waits to be told; and the socket is read
        // before those of the next have theirs.
        let opened = sh.st.borrow().opened.len();
        gave_way = opened > 0 && !gave_way;
        if gave_way {
            giong::yield_now().await;
            let mut st = sh.st.borrow_mut();
            let st = &mut *st;
            // Not those opened meanwhile.
            st.dirty.extend(st.opened.drain(..opened));
            continue;
        }
        let first = {
            let mut recv = pin!(sock.recv_heard());
            let passed = async {
                match inbox.as_mut() {
                    Some(inbox) => inbox.recv().await,
                    None => std::future::pending().await,
                }
            };
            let mut passed = pin!(passed);
            poll_fn(|cx| {
                if let Poll::Ready(r) = recv.as_mut().poll(cx) {
                    return Poll::Ready(Woke::Datagram(r));
                }
                if let Poll::Ready(Some(datagram)) = passed.as_mut().poll(cx) {
                    return Poll::Ready(Woke::Forwarded(datagram));
                }
                if let Some(at) = deadline {
                    if alarm.poll_deadline(at, cx).is_ready() {
                        return Poll::Ready(Woke::Other);
                    }
                }
                let mut st = sh.st.borrow_mut();
                if st.wake || !st.opened.is_empty() {
                    return Poll::Ready(Woke::Other);
                }
                st.driver_waker = Some(kept_waker(cx.waker()));
                Poll::Pending
            })
            .await
        };
        let now = Instant::now();
        let first = match first {
            Woke::Datagram(r) => r,
            Woke::Forwarded(first) => {
                let mut next = Some(first);
                let mut n = 0;
                while let Some(mut d) = next {
                    sh.st
                        .borrow_mut()
                        .handle(now, d.from, d.local, d.ecn, &mut d.data, d.segment);
                    n += 1;
                    next = match inbox.as_mut() {
                        Some(inbox) if n < RECV_BATCH => inbox.try_recv(),
                        _ => None,
                    };
                }
                continue;
            }
            Woke::Other => continue,
        };
        let mut next = Some(first);
        let mut n = 0;
        while let Some(r) = next {
            if let Ok((dg, from)) = r {
                let (seg, ecn, local) = (dg.segment_size(), dg.ecn(), dg.local_ip());
                match member.as_mut() {
                    Some(member) => {
                        // Handled here, or passed on to the endpoint that
                        // owns its connection (see [`route`]).
                        member.deliver(dg.as_slice(), seg, (from, local), ecn, |data, seg| {
                            here(&sh, now, (from, local), ecn, data, seg);
                        });
                    }
                    None => here(&sh, now, (from, local), ecn, dg.as_slice(), seg),
                }
            }
            n += 1;
            next = if n < RECV_BATCH {
                let mut f = pin!(sock.recv_heard());
                poll_fn(|cx| match f.as_mut().poll(cx) {
                    Poll::Ready(r) => Poll::Ready(Some(r)),
                    Poll::Pending => Poll::Ready(None),
                })
                .await
            } else {
                None
            };
        }
        if let Some(inbox) = inbox.as_mut() {
            for _ in 0..RECV_BATCH {
                let Some(mut d) = inbox.try_recv() else { break };
                sh.st
                    .borrow_mut()
                    .handle(now, d.from, d.local, d.ecn, &mut d.data, d.segment);
            }
        }
    }
}

/// Handles datagrams here: copied first, since they are decrypted in
/// place and giong's receive buffers are read-only.
fn here(
    sh: &Shared,
    now: Instant,
    (from, local): (Heard, Option<IpAddr>),
    ecn: u8,
    data: &[u8],
    seg: Option<usize>,
) {
    let mut st = sh.st.borrow_mut();
    let mut buf = std::mem::take(&mut st.recv);
    buf.clear();
    buf.extend_from_slice(data);
    st.handle(now, from, local, ecn, &mut buf, seg);
    st.recv = buf;
}

/// Sends a batch past those that wait for room in the socket.
fn send_past(sh: &Rc<Shared>, sock: &Rc<UdpSocket>, s: Send) {
    let mut send = Box::pin(send(sh.clone(), sock.clone(), s));
    let mut cx = std::task::Context::from_waker(Waker::noop());
    let opened = sh.st.borrow().depth.opens(sock);
    let waits = send.as_mut().poll(&mut cx).is_pending();
    if opened {
        sh.st.borrow().depth.is_full_again(sock);
    }
    if waits {
        sh.st.borrow_mut().past.waits(true);
        let sh = sh.clone();
        giong::budget::outside(|| {
            giong::spawn(async move {
                send.await;
                sh.st.borrow_mut().past.waits(false);
            })
        });
    }
}

/// Sends one batch, or has it wait in a task of its own.
fn send_now(sh: &Rc<Shared>, sock: &Rc<UdpSocket>, s: Send) {
    sh.st.borrow_mut().past.waits_next(Some(s.to.addr()));
    let mut send = Box::pin(send(sh.clone(), sock.clone(), s));
    let mut cx = std::task::Context::from_waker(Waker::noop());
    if send.as_mut().poll(&mut cx).is_pending() {
        let mut st = sh.st.borrow_mut();
        st.full = true;
        st.depth.refused(sock, Instant::now());
        drop(st);
        // It sends for all connections: while a tenant's other operations hold
        // each of its I/O slots, that does not wait for one.
        giong::budget::outside(|| giong::spawn(send_waiting(sh.clone(), sock.clone(), send)));
    }
}

/// Ends the send that did not go at once and sends what waited behind it. Then
/// those in line have their turn, here: the driver's would come one pass of
/// the worker later, and so on for as long as there is a line. The timers are
/// for the driver, which first reads what has come: an acknowledgement that
/// is there may be what one of them waits for.
async fn send_waiting(sh: Rc<Shared>, sock: Rc<UdpSocket>, first: impl Future<Output = ()>) {
    // Nobody else sends what waits.
    let _ends = IfPanics(|| sh.st.borrow_mut().give_up_all());
    let full = |sure: bool| {
        let mut st = sh.st.borrow_mut();
        if !sure {
            st.depth.refused(&sock, Instant::now());
            return None;
        }
        st.fill();
        st.depth.waits(&sock, Instant::now())
    };
    sent(first, full).await;
    loop {
        let next = sh.st.borrow_mut().waiting.pop_front();
        if let Some(next) = next {
            sh.st.borrow_mut().past.waits_next(Some(next.to.addr()));
            sent(send(sh.clone(), sock.clone(), next), full).await;
            continue;
        }
        let mut st = sh.st.borrow_mut();
        st.full = false;
        st.past.waits_next(None);
        if st.broken || st.line.is_empty() {
            return;
        }
        let (deadline, done) = st.turn(&sock, Instant::now(), false);
        let sends = std::mem::take(&mut st.sends);
        let (past, sends): (Vec<_>, Vec<_>) = sends.into_iter().partition(|s| s.past);
        st.waiting.extend(sends);
        st.full = true;
        // What the driver has to come for: not those in line.
        st.wake = false;
        let before = |at| st.comes.is_none_or(|comes| at < comes);
        if done || deadline.is_some_and(before) {
            st.mark(usize::MAX);
        }
        drop(st);
        past.into_iter().for_each(|s| send_past(&sh, &sock, s));
    }
}

/// Sends one batch, then gives its buffer back to the spare ones.
async fn send(sh: Rc<Shared>, sock: Rc<UdpSocket>, s: Send) {
    let to = s.to.addr();
    let mut options = SendOptions::new()
        .segment_size(s.segment)
        .ecn(s.ecn)
        .answers(s.to);
    if let Some(src) = s.src {
        options = options.source(src);
    }
    #[cfg(test)]
    crate::common::slow::room(&sock, s.data.len()).await;
    let (sent, v) = sock.send_to_with(s.data, to, &options).await;
    if s.segment > 0 && s.segment < v.len() {
        if let Some(refused) = Refused::of(&sent) {
            let options = options.segment_size(0);
            if refused.one_by_one(&sock, &v, s.segment, to, &options).await {
                sh.st.borrow_mut().segments = 1;
            }
        }
    }
    let mut st = sh.st.borrow_mut();
    if s.past {
        st.depth.tell(v.len());
    } else {
        st.depth.took(&sock, v.len(), datagrams(v.len(), s.segment));
    }
    st.give_back(v);
}

/// The settings the QUIC interop runner's test cases need and the API does
/// not offer, from the environment (see `giong-quic/interop`). Only in a
/// build with `--cfg giong_quic_interop`, which `interop/run.sh` makes: a
/// variable that is in no manual must not change how a program's
/// connections behave, or be looked up for each of them.
#[cfg(giong_quic_interop)]
pub(crate) mod interop {
    /// `GIONG_QUIC_KEY_UPDATE_AFTER=<packets>`: a key update after that
    /// many 1-RTT packets.
    pub(crate) fn key_update_after() -> Option<u64> {
        let packets = std::env::var("GIONG_QUIC_KEY_UPDATE_AFTER").ok()?;
        packets.parse().ok()
    }

    /// `GIONG_QUIC_RETRY=always`: a server sends every client a Retry
    /// first.
    pub(crate) fn always_retries() -> bool {
        std::env::var_os("GIONG_QUIC_RETRY").is_some_and(|v| v == "always")
    }
}

/// Binds an endpoint, for [`drive`] to drive.
pub(crate) fn bind(addr: SocketAddr, server: Option<&ServerConfig>) -> io::Result<Bound<Shared>> {
    if let Some(config) = server {
        config.check()?;
    }
    let sock = UdpSocket::bind(addr)?;
    room_to_receive(&sock);
    let _ = sock.set_gro(true);
    // No datagram is cut in two on the way (RFC 9000, 14): a probe of the
    // path's MTU that arrived in pieces would prove nothing.
    let _ = sock.set_dont_fragment(true);
    if let Err(e) = sock.set_recv_ecn(true) {
        if !cfg!(windows) {
            return Err(e);
        }
    }
    if addr.ip().is_unspecified() {
        let _ = sock.set_recv_local_addr(true);
    }
    let at = sock.local_addr()?;
    Ok(on(Rc::new(sock), at, server.cloned().map(Rc::new)))
}

/// An endpoint on `sock`, which no other reads from any more.
fn on(sock: Rc<UdpSocket>, at: SocketAddr, server: Option<Rc<ServerConfig>>) -> Bound<Shared> {
    let segments = if sock.gso_supported() {
        GSO_SEGMENTS
    } else {
        1
    };
    let worker = giong::worker_id() as u16;
    let of = server.as_deref();
    let transport = of.map_or_else(TransportConfig::default, |c| c.transport.clone());
    let route = of.map(|c| Member::join(at, worker, &c.token_key));
    let mut config = EndpointConfig::new(transport.to_native(), None, worker);
    if let Some((member, _)) = &route {
        config.home = member.home();
    }
    if let Some(c) = of {
        config.server = Some(c.endpoint_tls());
        let key = c.reset_key.at(at);
        config.reset_key = Arc::new(ResetKey::new(&key));
        let mut key = [0; 32];
        key.copy_from_slice(&c.token_key[..32]);
        config.token_key = Arc::new(TokenKey::new(&key));
        config.token_log = c.token_log.clone();
    }
    #[cfg(giong_quic_interop)]
    if interop::always_retries() {
        config.retry_above = 0;
    }
    let sh = Rc::new(Shared {
        at,
        door: route.as_ref().map(|(member, _)| member.door()),
        st: RefCell::new(State {
            ep: Endpoint::new(config),
            conns: Vec::new(),
            dirty: Vec::new(),
            accepted: VecDeque::new(),
            accept_wakers: Waiters::default(),
            driver_waker: None,
            comes: None,
            wake: false,
            opened: Vec::new(),
            closed: false,
            broken: false,
            abandoned: false,
            late: Vec::new(),
            refuses: false,
            early_data: of.is_some_and(|c| c.early_data),
            recv: Vec::with_capacity(65_536),
            answer: vec![0; MAX_UDP],
            sends: Vec::new(),
            made: 0,
            full: false,
            slow: false,
            depth: Depth::new(&sock, route.as_ref().map(|(member, _)| member.pool())),
            waiting: VecDeque::new(),
            past: Past::default(),
            line: Line::default(),
            segments,
            spare: Vec::new(),
            unused: 0,
            shed_at: None,
            timers: BinaryHeap::new(),
        }),
        server,
        #[cfg(test)]
        sock: Rc::downgrade(&sock),
    });
    (sh, sock, route)
}

impl Driven for Shared {
    fn drive(bound: Bound<Self>) -> impl Future<Output = ()> {
        drive(bound)
    }

    fn give_up(&self, sock: &UdpSocket) {
        let mut st = self.st.borrow_mut();
        st.depth.leave(sock);
        st.closed = true;
        st.abandoned = true;
        let st = &mut *st;
        for c in st.conns.iter_mut().flatten() {
            c.lose(Why::DriverPanicked, error::DRIVER_PANICKED.into());
            // Nobody accepts from this endpoint any more.
            c.refs -= usize::from(std::mem::take(&mut c.queued));
        }
        st.accepted.clear();
        wake_all(&mut st.accept_wakers);
        // Nor sends for it: neither what waits for the socket, nor what was
        // to be made once that has room. And the buffers are large.
        st.waiting = VecDeque::new();
        st.line = Line::default();
        st.sends = Vec::new();
        st.spare = Vec::new();
        st.recv = Vec::new();
        for h in 0..st.conns.len() {
            st.free_abandoned(h);
        }
    }

    fn again(&self, sock: Rc<UdpSocket>) -> Bound<Self> {
        on(sock, self.at, self.server.clone())
    }

    fn engine(sh: Rc<Self>) -> Engine {
        Engine::Native(sh)
    }
}

/// What a stream write takes its bytes from.
trait Source {
    fn done(&self) -> bool;
    /// Up to `max` of the bytes still to write.
    fn take(&mut self, max: usize) -> Bytes;
}

struct Slice<'a> {
    data: &'a [u8],
    off: usize,
}

impl Source for Slice<'_> {
    fn done(&self) -> bool {
        self.off == self.data.len()
    }

    fn take(&mut self, max: usize) -> Bytes {
        let n = max.min(self.data.len() - self.off);
        let b = Bytes::copy_from_slice(&self.data[self.off..self.off + n]);
        self.off += n;
        b
    }
}

impl Source for Bytes {
    fn done(&self) -> bool {
        self.is_empty()
    }

    fn take(&mut self, max: usize) -> Bytes {
        let n = max.min(self.len());
        self.split_to(n)
    }
}

impl Shared {
    pub(crate) fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.at)
    }

    pub(crate) fn close(&self) {
        // Its socket still gets clients that would open a connection.
        if let Some(door) = &self.door {
            door.close();
        }
        let mut st = self.st.borrow_mut();
        st.closed = true;
        st.ep.close();
        let now = Instant::now();
        while let Some(h) = st.accepted.pop_front() {
            let c = st.conn(h);
            c.queued = false;
            c.refs -= 1;
            if c.lost.is_none() {
                st.ep.conn(h).close(now, 0, "");
            }
            st.mark(h);
        }
        wake_all(&mut st.accept_wakers);
        st.mark(usize::MAX);
    }

    #[cfg(test)]
    pub(crate) fn sock(&self) -> Rc<UdpSocket> {
        self.sock.upgrade().unwrap()
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn depth(&self) -> std::cell::RefMut<'_, Depth> {
        std::cell::RefMut::map(self.st.borrow_mut(), |st| &mut st.depth)
    }

    #[cfg(test)]
    pub(crate) fn break_driver(&self) {
        self.st.borrow_mut().give_up_all();
    }

    /// A turn as the task has that sends for a full socket. The connection
    /// that had slot `h` before was in line.
    #[cfg(test)]
    pub(crate) fn turn_in_line(&self, h: usize) {
        let sock = self.sock();
        let mut st = self.st.borrow_mut();
        st.line.push(h, 0, Instant::now());
        st.turn(&sock, Instant::now(), false);
        st.wake = false;
    }

    /// Has the driver panic once it has read what comes next, and before it
    /// tells anybody of that.
    #[cfg(test)]
    pub(crate) fn break_driver_reading(&self) {
        self.st.borrow_mut().broken = true;
    }

    pub(crate) async fn accept(self: &Rc<Self>) -> Option<usize> {
        poll_fn(|cx| {
            let mut st = self.st.borrow_mut();
            if let Some(h) = st.accepted.pop_front() {
                let c = st.conn(h);
                c.queued = false;
                c.taken = true;
                if c.connected {
                    st.ep.accepted(h);
                }
                return Poll::Ready(Some(h));
            }
            if st.closed {
                return Poll::Ready(None);
            }
            add_waker(&mut st.accept_wakers, cx.waker());
            Poll::Pending
        })
        .await
    }

    pub(crate) async fn connect(
        self: &Rc<Self>,
        config: &ClientConfig,
        to: SocketAddr,
        name: &str,
        early: bool,
    ) -> io::Result<usize> {
        config.check()?;
        if to.port() == 0 || to.ip().is_unspecified() {
            return Err(error::connect(format!("invalid remote address: {to}")));
        }
        let server_name = rustls::pki_types::ServerName::try_from(name.to_string())
            .map_err(|_| error::connect(format!("invalid server name: {name}")))?;
        let h = {
            let mut st = self.st.borrow_mut();
            let h = st
                .ep
                .connect_with(
                    Instant::now(),
                    config.tls.clone(),
                    config.transport.to_native(),
                    server_name,
                    to,
                )
                .map_err(|e| error::connect(e.reason))?;
            // A token from an earlier connection to this server validates
            // our address with the first packet.
            if let Some(token) = config.tokens.take(name) {
                st.ep.conn(h).set_token(token.to_vec());
            }
            let early = early && st.ep.conn(h).has_0rtt();
            let mut conn = Conn::new(false, early);
            conn.tokens = Some((config.tokens.clone(), name.into()));
            st.put(h, conn);
            st.mark(h);
            if early {
                st.opens_early();
                return Ok(h);
            }
            h
        };
        struct Attempt<'a>(&'a Shared, usize, bool);
        impl Drop for Attempt<'_> {
            fn drop(&mut self) {
                if !self.2 {
                    self.0.release(self.1);
                }
            }
        }
        let mut attempt = Attempt(self, h, false);
        poll_fn(|cx| {
            let mut st = self.st.borrow_mut();
            let c = st.conn(h);
            if c.connected {
                return Poll::Ready(Ok(()));
            }
            if let Some((why, what)) = &c.lost {
                return Poll::Ready(Err(error::connect_failed(*why, what)));
            }
            add_waker(&mut c.waiters, cx.waker());
            Poll::Pending
        })
        .await?;
        attempt.2 = true;
        Ok(h)
    }

    /// Batches of datagrams that wait for a full socket.
    #[cfg(test)]
    pub(crate) fn waiting(&self) -> usize {
        self.st.borrow().waiting.len()
    }

    pub(crate) fn connections(&self) -> usize {
        self.st.borrow().conns.iter().flatten().count()
    }

    pub(crate) fn remote_addr(&self, h: usize) -> SocketAddr {
        self.st
            .borrow_mut()
            .ep
            .conn(h)
            .validated_addr()
            .unwrap_or_else(|| SocketAddr::from(([0, 0, 0, 0], 0)))
    }

    pub(crate) fn stats(&self, h: usize) -> crate::ConnectionStats {
        let s = self.st.borrow_mut().ep.conn(h).stats();
        crate::ConnectionStats {
            rtt: s.rtt,
            congestion_window: s.congestion_window,
            congestion_events: s.congestion_events,
            sent_packets: s.sent_packets,
            lost_packets: s.lost_packets,
            lost_bytes: s.lost_bytes,
            sent_datagrams: s.sent_datagrams,
            sent_bytes: s.sent_bytes,
            received_datagrams: s.received_datagrams,
            received_bytes: s.received_bytes,
            mtu: u16::try_from(s.mtu).unwrap_or(u16::MAX),
        }
    }

    pub(crate) async fn handshake(self: &Rc<Self>, h: usize) -> io::Result<bool> {
        poll_fn(|cx| {
            let mut st = self.st.borrow_mut();
            let st = &mut *st;
            let c = st.conns[h].as_mut().expect("a handle keeps its connection");
            if c.connected {
                let took = if c.incoming {
                    c.saw_early
                } else {
                    c.early && st.ep.conn(h).accepted_0rtt()
                };
                return Poll::Ready(Ok(took));
            }
            if let Some(e) = c.lost_error() {
                return Poll::Ready(Err(e));
            }
            add_waker(&mut c.waiters, cx.waker());
            Poll::Pending
        })
        .await
    }

    pub(crate) async fn stream(self: &Rc<Self>, h: usize, open: bool, dir: Dir) -> io::Result<Sid> {
        poll_fn(|cx| {
            let mut st = self.st.borrow_mut();
            let st = &mut *st;
            let c = st.conns[h].as_mut().expect("a handle keeps its connection");
            // What came before the peer closed or went silent is still to
            // be had: it may have been acknowledged.
            let closed_here = matches!(c.lost, Some((Why::LocallyClosed, _)));
            if open || closed_here {
                if let Some(e) = c.lost_error() {
                    return Poll::Ready(Err(e));
                }
            }
            let conn = st.ep.conn(h);
            let (id, early) = if open {
                let dir = match dir {
                    Dir::Bi => stream::Dir::Bi,
                    Dir::Uni => stream::Dir::Uni,
                };
                let early = !c.incoming && c.early && !c.connected;
                (conn.open(dir).map(|id| id.0), early)
            } else {
                let id = match dir {
                    Dir::Bi => c.incoming_bi.pop_front(),
                    Dir::Uni => c.incoming_uni.pop_front(),
                };
                (id, id.is_some_and(|id| conn.opened_early(StreamId(id))))
            };
            match id {
                Some(id) => {
                    let halves = if dir == Dir::Bi { 2 } else { 1 };
                    c.streams.entry(StreamId(id)).or_default().halves = halves;
                    c.refs += usize::from(halves);
                    let sid = Sid { id, early };
                    // Nothing to send for it yet: no turn of the driver's.
                    Poll::Ready(Ok(sid))
                }
                None => {
                    if let Some(e) = c.lost_error() {
                        return Poll::Ready(Err(e));
                    }
                    let list = if !open && dir == Dir::Uni {
                        &mut c.uni_waiters
                    } else {
                        &mut c.waiters
                    };
                    add_waker(list, cx.waker());
                    if conn.tells_of_limits() {
                        st.mark(h);
                    }
                    Poll::Pending
                }
            }
        })
        .await
    }

    pub(crate) async fn read(self: &Rc<Self>, h: usize, s: Sid) -> io::Result<Option<Bytes>> {
        let id = StreamId(s.id);
        poll_fn(|cx| {
            let mut st = self.st.borrow_mut();
            if st.stale(h, s) {
                return Poll::Ready(Err(error::early_rejected()));
            }
            let st_ref = &mut *st;
            let c = st_ref.conns[h]
                .as_mut()
                .expect("a handle keeps its connection");
            if c.streams.get(&id).is_some_and(|w| w.ended) {
                // The peer's answer to the stop is a reset, not news.
                return Poll::Ready(Ok(None));
            }
            let conn = st_ref.ep.conn(h);
            match conn.read_next(id, true) {
                Next::Chunk(chunk) => {
                    st.mark(h);
                    return Poll::Ready(Ok(Some(chunk)));
                }
                Next::Reset(code) => {
                    c.streams.entry(id).or_default().reset = Some(code);
                    st.mark(h);
                    return Poll::Ready(Err(error::reset(code)));
                }
                Next::End | Next::Gone => {
                    if let Some(code) = c.streams.get(&id).and_then(|w| w.reset) {
                        return Poll::Ready(Err(error::reset(code)));
                    }
                    // Its end may have made room for another stream.
                    st.mark(h);
                    return Poll::Ready(Ok(None));
                }
                Next::Wait => {}
            }
            if let Some(e) = c.lost_error() {
                return Poll::Ready(Err(e));
            }
            c.streams.entry(id).or_default().read = Some(kept_waker(cx.waker()));
            Poll::Pending
        })
        .await
    }

    pub(crate) async fn write(self: &Rc<Self>, h: usize, s: Sid, data: &[u8]) -> io::Result<()> {
        self.write_from(h, s, Slice { data, off: 0 }).await
    }

    pub(crate) async fn write_chunk(
        self: &Rc<Self>,
        h: usize,
        s: Sid,
        data: Bytes,
    ) -> io::Result<()> {
        self.write_from(h, s, data).await
    }

    async fn write_from(self: &Rc<Self>, h: usize, s: Sid, mut src: impl Source) -> io::Result<()> {
        let id = StreamId(s.id);
        // Its place among the writers that wait for room.
        let mut turn = None;
        poll_fn(|cx| {
            let mut st = self.st.borrow_mut();
            if st.stale(h, s) {
                return Poll::Ready(Err(error::early_rejected()));
            }
            let st_ref = &mut *st;
            let c = st_ref.conns[h]
                .as_mut()
                .expect("a handle keeps its connection");
            if src.done() {
                return Poll::Ready(Ok(()));
            }
            let conn = st_ref.ep.conn(h);
            let stopped = match conn.sending(id) {
                Some(half) => half.stop_requested,
                None => c.streams.get(&id).and_then(|w| w.stopped),
            };
            if let Some(code) = stopped {
                return Poll::Ready(Err(error::reset(code)));
            }
            if let Some(e) = c.lost_error() {
                return Poll::Ready(Err(e));
            }
            let mut wrote = false;
            let out = loop {
                if src.done() {
                    break Poll::Ready(Ok(()));
                }
                // As with quinn-proto, a stream takes no more than the
                // peer lets it send: a writer the peer does not read from
                // waits, and sees that it does.
                let Some(credit) = conn.stream_credit(id) else {
                    // Finished, reset or gone.
                    break Poll::Ready(Err(error::stream_closed()));
                };
                let credit = usize::try_from(credit).unwrap_or(usize::MAX);
                if credit == 0 {
                    conn.wants_credit(id);
                    c.streams.entry(id).or_default().write = Some(kept_waker(cx.waker()));
                    break Poll::Pending;
                }
                let room = usize::try_from(conn.write_room()).unwrap_or(usize::MAX);
                if room == 0 {
                    // Told, too, when the peer asks this stream to stop.
                    conn.want_room();
                    let w = c.streams.entry(id).or_default();
                    // The last in line, unless it got none this time. A write
                    // given up and tried again goes on in the same place.
                    let tried = w.turn.filter(|at| c.room.contains_key(at));
                    let at = match turn.or(tried) {
                        Some(at) if !wrote => at,
                        _ => {
                            c.turn += 1;
                            c.turn
                        }
                    };
                    turn = Some(at);
                    w.turn = turn;
                    let waker = kept_waker(cx.waker());
                    w.write = Some(waker.clone());
                    c.room.insert(at, waker);
                    break Poll::Pending;
                }
                let room = room.min(credit);
                if !conn.write(id, src.take(room)) {
                    // Finished, reset or gone.
                    break Poll::Ready(Err(error::stream_closed()));
                }
                wrote = true;
            };
            if wrote || conn.tells_of_limits() {
                st.mark(h);
            }
            out
        })
        .await
    }

    pub(crate) async fn stopped(self: &Rc<Self>, h: usize, s: Sid) -> io::Result<u64> {
        let id = StreamId(s.id);
        poll_fn(|cx| {
            let mut st = self.st.borrow_mut();
            let st = &mut *st;
            if st.stale(h, s) {
                return Poll::Ready(Err(error::early_rejected()));
            }
            let c = st.conns[h].as_mut().expect("a handle keeps its connection");
            let conn = st.ep.conn(h);
            let stopped = c.streams.get(&id).and_then(|w| w.stopped);
            if let Some(code) = stopped.or_else(|| conn.stop_requested(id)) {
                return Poll::Ready(Ok(code));
            }
            if let Some(e) = c.lost_error() {
                return Poll::Ready(Err(e));
            }
            if conn.send_done(id) {
                return Poll::Ready(Err(error::stream_closed()));
            }
            c.streams.entry(id).or_default().write = Some(kept_waker(cx.waker()));
            Poll::Pending
        })
        .await
    }

    pub(crate) async fn acknowledged(
        self: &Rc<Self>,
        h: usize,
        s: Sid,
        was_reset: bool,
    ) -> io::Result<()> {
        let id = StreamId(s.id);
        poll_fn(|cx| {
            let mut st = self.st.borrow_mut();
            let st = &mut *st;
            if st.stale(h, s) {
                return Poll::Ready(Err(error::early_rejected()));
            }
            let c = st.conns[h].as_mut().expect("a handle keeps its connection");
            let conn = st.ep.conn(h);
            let stopped = c.streams.get(&id).and_then(|w| w.stopped);
            let stopped = stopped.or_else(|| conn.stop_requested(id));
            if let (Some(code), false) = (stopped, was_reset) {
                return Poll::Ready(Err(error::reset(code)));
            }
            // Its bytes and FIN, or its reset, acknowledged: that stays so.
            if conn.send_done(id) {
                return Poll::Ready(Ok(()));
            }
            if let Some(e) = c.lost_error() {
                return Poll::Ready(Err(e));
            }
            c.streams.entry(id).or_default().write = Some(kept_waker(cx.waker()));
            Poll::Pending
        })
        .await
    }

    pub(crate) fn finish(&self, h: usize, s: Sid) -> io::Result<()> {
        let id = StreamId(s.id);
        let mut st = self.st.borrow_mut();
        if st.stale(h, s) {
            return Err(error::early_rejected());
        }
        let st_ref = &mut *st;
        let c = st_ref.conns[h]
            .as_mut()
            .expect("a handle keeps its connection");
        let conn = st_ref.ep.conn(h);
        let stopped = match conn.sending(id) {
            Some(half) => half.stop_requested,
            None => c.streams.get(&id).and_then(|w| w.stopped),
        };
        // Also after a stop: the engine then knows the stream is let go of.
        let finished = conn.finish(id);
        let r = if let Some(code) = stopped {
            Err(error::reset(code))
        } else if finished {
            Ok(())
        } else {
            Err(error::stream_closed())
        };
        st.mark(h);
        r
    }

    pub(crate) fn set_priority(&self, h: usize, s: Sid, priority: i32) {
        let mut st = self.st.borrow_mut();
        if !st.stale(h, s) {
            st.ep.conn(h).set_priority(StreamId(s.id), priority);
        }
    }

    pub(crate) fn set_priority_of(&self, h: usize, id: u64, priority: i32) -> bool {
        let mut st = self.st.borrow_mut();
        st.ep.conn(h).set_priority(StreamId(id), priority)
    }

    /// The native engine knows itself which streams are still written.
    pub(crate) fn sent(&self, _h: usize, _s: Sid) {}

    pub(crate) async fn flushed(self: &Rc<Self>, h: usize) {
        poll_fn(|cx| {
            let mut st = self.st.borrow_mut();
            let st = &mut *st;
            let c = st.conns[h].as_mut().expect("a handle keeps its connection");
            if c.lost.is_some() || st.ep.conn(h).flushed() {
                Poll::Ready(())
            } else {
                add_waker(&mut c.flushed, cx.waker());
                Poll::Pending
            }
        })
        .await
    }

    pub(crate) fn reset(&self, h: usize, s: Sid, code: u32) {
        let mut st = self.st.borrow_mut();
        if !st.stale(h, s) {
            st.ep.conn(h).reset(StreamId(s.id), code.into());
        }
        st.mark(h);
    }

    pub(crate) fn stop(&self, h: usize, s: Sid, code: u32) {
        let mut st = self.st.borrow_mut();
        if !st.stale(h, s) {
            if let Some(w) = st.conn(h).streams.get_mut(&StreamId(s.id)) {
                w.ended = true;
            }
            st.ep.conn(h).stop(StreamId(s.id), code.into());
        }
        st.mark(h);
    }

    pub(crate) fn close_conn(&self, h: usize, code: u32, reason: &[u8]) {
        let mut st = self.st.borrow_mut();
        st.ep.conn(h).close(Instant::now(), code.into(), reason);
        // No event comes for a close of our own: the tasks that wait on
        // this connection's streams are told here.
        st.conn(h).lose(Why::LocallyClosed, "closed".into());
        st.mark(h);
    }

    pub(crate) fn release(&self, h: usize) {
        let mut st = self.st.borrow_mut();
        let c = st.conn(h);
        c.refs -= 1;
        if c.refs == 0 && c.lost.is_none() {
            st.ep.conn(h).close(Instant::now(), 0, "");
        }
        st.mark(h);
        st.free_abandoned(h);
    }

    /// Puts connection `h` away with its handles, whose waits it forgets:
    /// `waker` is woken once there is something to read or to accept, or the
    /// connection is over. Each of those waits was just polled and found
    /// nothing, in this turn.
    pub(crate) fn park(&self, h: usize, waker: &Waker) {
        let mut st = self.st.borrow_mut();
        let c = st.conn(h);
        c.away = true;
        c.away_waker = Some(kept_waker(waker));
        c.streams = StreamMap::default();
        c.waiters = Waiters::default();
        c.uni_waiters = Waiters::default();
        c.flushed = Waiters::default();
        c.room = BTreeMap::new();
        // Empty, but for the room they have: a small block each, that would
        // keep a page of what is freed around it.
        c.incoming_bi.shrink_to_fit();
        c.incoming_uni.shrink_to_fit();
    }

    /// Takes connection `h` up again, with one handle on each of `streams`.
    pub(crate) fn unpark(&self, h: usize, streams: impl Iterator<Item = u64>) {
        let mut st = self.st.borrow_mut();
        let c = st.conn(h);
        c.away = false;
        c.away_waker = None;
        // The engine has what came for them meanwhile.
        c.streams.reserve(streams.size_hint().0);
        for id in streams {
            c.streams.entry(StreamId(id)).or_default().halves = 1;
        }
    }

    /// Drops the handles connection `h` was put away with: it closes.
    pub(crate) fn abandon(&self, h: usize) {
        self.unpark(h, std::iter::empty());
        self.st.borrow_mut().conn(h).refs = 1;
        self.release(h);
    }

    pub(crate) fn forget_stream(&self, h: usize, s: Sid, write: bool) {
        let mut st = self.st.borrow_mut();
        if !st.stale(h, s) {
            if let Some(Some(c)) = st.conns.get_mut(h) {
                let id = StreamId(s.id);
                if let Some(w) = c.streams.get_mut(&id) {
                    if write {
                        w.write = None;
                        if let Some(at) = w.turn.take() {
                            c.room.remove(&at);
                        }
                    } else {
                        w.read = None;
                    }
                    w.halves = w.halves.saturating_sub(1);
                    if w.halves == 0 {
                        stream::remove_stream(&mut c.streams, id);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::common::panics::Panics;
    use crate::common::{slow, MADE_AT_ONCE};
    use crate::native::conn::tests::strangers;
    use crate::native::packet;
    use crate::{ClientConfig, TransportConfig};

    /// An endpoint, and a task that drives it.
    fn bind(addr: SocketAddr, server: Option<&ServerConfig>) -> io::Result<Rc<Shared>> {
        let bound = super::bind(addr, server)?;
        let sh = bound.0.clone();
        giong::spawn(drive(bound));
        Ok(sh)
    }

    #[test]
    fn an_error_found_here_is_named_and_a_close_by_the_application_is_not() {
        let found = Closed::Local {
            code: 0xa,
            app: false,
            reason: "reserved header bits set".into(),
        };
        assert_eq!(
            describe(&found),
            (
                Why::Other,
                "detected an error with protocol compliance: reserved header bits set".into()
            )
        );
        let closed = Closed::Local {
            code: 0,
            app: true,
            reason: String::new(),
        };
        assert_eq!(describe(&closed), (Why::LocallyClosed, "closed".into()));
    }

    /// Over UDP, end to end: the tokens a server gives are kept with the
    /// client's configuration, the next connection made with it brings one
    /// along, and the server takes it.
    #[test]
    fn a_second_connection_brings_a_token_the_server_takes() {
        giong::block_on(async {
            let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
            let pem = cert.cert.pem();
            let server =
                ServerConfig::from_pem(pem.as_bytes(), cert.key_pair.serialize_pem().as_bytes())
                    .unwrap()
                    .alpn(&[b"t"]);
            let client = ClientConfig::with_root_pem(pem.as_bytes())
                .unwrap()
                .alpn(&[b"t"]);
            let listener = bind("127.0.0.1:0".parse().unwrap(), Some(&server)).unwrap();
            let to = listener.local_addr().unwrap();
            let accepting = listener.clone();
            giong::spawn(async move { while accepting.accept().await.is_some() {} });
            let ep = bind("127.0.0.1:0".parse().unwrap(), None).unwrap();
            let kept = |config: &ClientConfig| {
                let mut tokens = Vec::new();
                tokens.extend(config.tokens.take("localhost"));
                tokens.extend(config.tokens.take("localhost"));
                for t in &tokens {
                    config.tokens.insert("localhost", t.clone());
                }
                tokens
            };
            let settle = |config: ClientConfig, want: usize| async move {
                for _ in 0..2000 {
                    if kept(&config).len() >= want {
                        return;
                    }
                    giong::time::sleep(Duration::from_millis(5)).await;
                }
                panic!("no tokens from the server");
            };

            assert!(kept(&client).is_empty());
            ep.connect(&client, to, "localhost", false).await.unwrap();
            settle(client.clone(), 2).await;
            let first = kept(&client);
            assert_eq!(server.token_log.taken(), 0);
            // A clone of the configuration shares what was kept.
            ep.connect(&client.clone(), to, "localhost", false)
                .await
                .unwrap();
            assert_eq!(server.token_log.taken(), 1, "the server took the token");
            // The connection used one up, and brought two more.
            for _ in 0..2000 {
                let now = kept(&client);
                if now.len() == 2 && now.iter().all(|t| !first.contains(t)) {
                    return;
                }
                giong::time::sleep(Duration::from_millis(5)).await;
            }
            panic!("the second connection's tokens did not come");
        });
    }

    /// How long a wait that must end may take, and one that must not end
    /// is watched.
    const LONG: Duration = Duration::from_secs(3);
    const PAUSE: Duration = Duration::from_millis(300);

    fn plain_configs() -> (ServerConfig, ClientConfig) {
        configs(TransportConfig::default(), TransportConfig::default())
    }

    /// A server and a client of it over UDP, connected: the two endpoints
    /// and the connection in each.
    async fn native_pair() -> (Rc<Shared>, usize, Rc<Shared>, usize) {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let pem = cert.cert.pem();
        let server =
            ServerConfig::from_pem(pem.as_bytes(), cert.key_pair.serialize_pem().as_bytes())
                .unwrap()
                .alpn(&[b"t"]);
        let client = ClientConfig::with_root_pem(pem.as_bytes())
            .unwrap()
            .alpn(&[b"t"]);
        let listener = bind("0.0.0.0:0".parse().unwrap(), Some(&server)).unwrap();
        let to = SocketAddr::from(([127, 0, 0, 1], listener.local_addr().unwrap().port()));
        let ep = bind("127.0.0.1:0".parse().unwrap(), None).unwrap();
        let c = ep.connect(&client, to, "localhost", false).await.unwrap();
        let s = listener.accept().await.unwrap();
        // The handshake confirmed and the spare IDs there.
        giong::time::sleep(Duration::from_millis(100)).await;
        (listener, s, ep, c)
    }

    /// While the socket is full nothing is made but the datagram that says a
    /// connection is closed, and few answers to strangers are kept. Who has
    /// waited for it goes before who comes now, and a turn makes no more
    /// than [`MADE_AT_ONCE`].
    #[test]
    fn connections_wait_in_line_for_a_full_socket() {
        const N: usize = 20;
        giong::block_on(async {
            let (server, client) = plain_configs();
            let any = || "127.0.0.1:0".parse().unwrap();
            let listener = bind(any(), Some(&server)).unwrap();
            let to = listener.local_addr().unwrap();
            let mut all = Vec::new();
            for _ in 0..N {
                let ep = bind(any(), None).unwrap();
                let c = ep.connect(&client, to, "localhost", false).await;
                let s = listener.accept().await.unwrap();
                all.push((s, ep.local_addr().unwrap(), ep, c.unwrap()));
            }
            giong::time::sleep(Duration::from_millis(100)).await;
            // From here on nothing waits: the driver does not come between, nor
            // does the time, once the timers due until then have fired.
            let now = Instant::now() + Duration::from_secs(1);
            let turn = || {
                let mut st = listener.st.borrow_mut();
                st.process(now);
                std::mem::take(&mut st.sends)
            };
            turn();
            // Short answers go past what waits, but not past their own.
            for (s, ..) in all.iter().take(3).skip(1) {
                let id = listener.stream(*s, true, Dir::Uni).await.unwrap();
                listener.write(*s, id, &[7; 100]).await.unwrap();
            }
            {
                let mut st = listener.st.borrow_mut();
                (st.full, st.slow, st.past) = (true, true, Past::of(50_000));
                st.waiting.push_back(Send {
                    data: Vec::new(),
                    to: all[2].1.into(),
                    segment: 0,
                    ecn: 0,
                    src: None,
                    past: false,
                });
            }
            let sends: Vec<_> = turn().iter().map(|s| (s.to.addr(), s.past)).collect();
            assert_eq!(sends, [(all[1].1, true)]);
            {
                let mut st = listener.st.borrow_mut();
                assert_eq!(st.line.iter().count(), 1);
                st.waiting.clear();
                (st.full, st.slow, st.past) = (false, false, Past::default());
            }
            assert_eq!(turn().len(), 1);

            let id = listener.stream(all[1].0, true, Dir::Uni).await.unwrap();
            listener.write(all[1].0, id, &[7; 100]).await.unwrap();
            assert_eq!(turn().len(), 1);
            listener.st.borrow_mut().ep.conn(all[1].0).burst = 1 << 20;
            listener.st.borrow_mut().full = true;
            for (n, (s, ..)) in all.iter().enumerate() {
                if n == 2 {
                    assert!(turn().is_empty());
                    listener.st.borrow_mut().full = false;
                }
                let id = listener.stream(*s, true, Dir::Uni).await.unwrap();
                listener.write(*s, id, &[7; 100_000]).await.unwrap();
            }
            let sends = turn();
            let mut served: Vec<_> = sends.iter().map(|s| s.to.addr()).collect();
            served.dedup();
            // The first in line has sent more than the second.
            assert_eq!(served[..2], [all[0].1, all[1].1]);
            let bytes: usize = sends.iter().map(|s| made(s.data.len())).sum();
            let most = MADE_AT_ONCE + 20_000;
            assert!((MADE_AT_ONCE..most).contains(&bytes), "{bytes}");
            assert!(served.len() < N && listener.st.borrow().wake, "{served:?}");
            // The rest in turns that follow at once.
            for _ in 0..N {
                served.extend(turn().iter().map(|s| s.to.addr()));
            }
            all.iter()
                .for_each(|(_, a, ..)| assert!(served.contains(a), "{a}"));
            assert!(listener.st.borrow().line.is_empty());

            listener.st.borrow_mut().full = true;
            listener.close_conn(all[0].0, 0, b"");
            let sends: Vec<_> = turn().iter().map(|s| s.to.addr()).collect();
            assert_eq!(sends, [all[0].1]);
            let mut st = listener.st.borrow_mut();
            // Timers that are over are not looked at every millisecond.
            let late = now + Duration::from_secs(2);
            let next = st.process(late).expect("a deadline") - late;
            assert!(st.sends.is_empty() && next > Duration::from_millis(10));
            for _ in 0..2 * ANSWERS_WAITING {
                // Of a version there is not.
                let mut d = [0x8a; 1200];
                d[5] = 8;
                d[14] = 8;
                st.handle(Instant::now(), to.into(), None, 0, &mut d, None);
                let answers = std::mem::take(&mut st.sends);
                st.waiting.extend(answers);
            }
            assert_eq!(st.waiting.len(), ANSWERS_WAITING);
        });
    }

    /// A turn of `from` at `now`, and what it sends reaches `to`.
    fn passes(from: &Shared, to: &Shared, now: Instant) {
        let sends = {
            let mut st = from.st.borrow_mut();
            st.process(now);
            std::mem::take(&mut st.sends)
        };
        let (at, home) = (listener_at(from), Some([127, 0, 0, 1].into()));
        for mut s in sends {
            let segment = (s.segment > 0).then_some(s.segment);
            let mut st = to.st.borrow_mut();
            st.handle(now, at.into(), home, 0, &mut s.data, segment);
        }
    }

    /// It opens a stream and writes `bytes`.
    fn writes(sh: &Shared, i: usize, bytes: usize) {
        let mut st = sh.st.borrow_mut();
        let conn = st.ep.conn(i);
        let id = conn.open(stream::Dir::Uni).unwrap();
        assert!(conn.write(id, vec![7; bytes].into()));
        st.mark(i);
    }

    /// What stays in the socket, whatever the interface takes, does not hold
    /// the other connections up for as long as its buffer is small.
    #[test]
    fn a_batch_that_waits_for_long_gets_the_socket_more_room() {
        giong::block_on(async {
            let (sh, s, _ep, _c) = native_pair().await;
            writes(&sh, s, 100_000);
            slow::socket(Some(sh.local_addr().unwrap().port()));
            slow::keeps(20_000, Duration::from_secs(60));
            slow::says(15_000);
            let first = {
                let mut st = sh.st.borrow_mut();
                st.depth = Depth::less(20_000, Instant::now());
                st.process(Instant::now());
                st.sends.swap_remove(0)
            };
            // One that comes after another waits from when it is refused.
            let next = Send {
                data: first.data.clone(),
                ..first
            };
            sh.st.borrow_mut().waiting.push_back(next);
            {
                let mut waits = Box::pin(send_waiting(sh.clone(), sh.sock(), async {}));
                let mut cx = std::task::Context::from_waker(Waker::noop());
                assert!(waits.as_mut().poll(&mut cx).is_pending());
                assert!(sh.st.borrow().depth.is_waiting());
            }
            sh.st.borrow_mut().depth = Depth::less(20_000, Instant::now());
            send_now(&sh, &sh.sock(), first);
            assert!(sh.st.borrow().depth.is_waiting());
            let long = Instant::now() + Duration::from_secs(20);
            while slow::holds() == 20_000 {
                assert!(Instant::now() < long);
                giong::time::sleep(Duration::from_millis(5)).await;
            }
            assert_eq!((slow::held_most(), slow::holds()), (2 << 20, 1 << 20));
            slow::socket(None);
        });
    }

    /// A batch that goes past the others leaves the socket no larger than it
    /// was, and says nothing of the one that waits. Once that has gone too, so
    /// much may go past the next.
    #[test]
    fn what_goes_past_the_others_changes_nothing_for_them() {
        giong::block_on(async {
            let (sh, _s, _ep, _c) = native_pair().await;
            let to: SocketAddr = "127.0.0.1:9".parse().unwrap();
            let batch = |past| Send {
                data: vec![7; 100],
                to: to.into(),
                segment: 0,
                ecn: 0,
                src: None,
                past,
            };
            let sock = sh.sock();
            slow::socket(Some(sh.local_addr().unwrap().port()));
            {
                let mut st = sh.st.borrow_mut();
                st.depth = Depth::less(100_000, Instant::now());
                slow::stands(100_000, 120_000);
                st.depth.waits(&sock, Instant::now());
            }
            send_past(&sh, &sock, batch(true));
            assert_eq!((slow::held_most(), slow::holds()), (200_000, 100_000));
            slow::stands(100_000, 50_000);
            send(sh.clone(), sock.clone(), batch(true)).await;
            assert!(sh.st.borrow().depth.is_waiting());
            send(sh.clone(), sock.clone(), batch(false)).await;
            assert!(!sh.st.borrow().depth.is_waiting());

            sh.st.borrow_mut().past = Past::of(50_000);
            sh.st.borrow_mut().past.waits_next(Some(to));
            let opens = || sh.st.borrow().past.opens(0, to, [].into_iter());
            assert!(!opens());
            send_waiting(sh.clone(), sock, async {}).await;
            assert!(opens());
            slow::socket(None);
        });
    }

    /// A short answer does not wait for all that a full socket holds: that
    /// one is to hold more at once, and not less when it has gone.
    #[test]
    fn a_short_answer_in_line_gets_room_in_a_full_socket() {
        giong::block_on(async {
            let (sh, s, _ep, _c) = native_pair().await;
            let now = Instant::now();
            slow::socket(Some(sh.local_addr().unwrap().port()));
            sh.st.borrow_mut().depth = Depth::less(20_000, now);
            slow::resize(&sh.sock(), 20_000);
            let push = |sent| {
                let mut st = sh.st.borrow_mut();
                (st.slow, st.full) = (true, true);
                st.line.push(s, sent, now);
                st.mark(usize::MAX);
            };
            push(10 << 20);
            giong::time::sleep(Duration::from_millis(20)).await;
            assert_eq!(slow::holds(), 20_000);
            push(100_000);
            let long = Instant::now() + Duration::from_secs(20);
            while slow::holds() == 20_000 {
                assert!(Instant::now() < long);
                giong::time::sleep(Duration::from_millis(1)).await;
            }
            assert_eq!(slow::holds(), 80_000);
            sh.st.borrow_mut().line = Line::default();
            push(10 << 20);
            giong::time::sleep(Duration::from_millis(20)).await;
            assert_eq!(slow::holds(), 80_000);
            sh.st.borrow_mut().full = false;
            slow::socket(None);
        });
    }

    /// While the socket is to hold less, a turn makes less than a quarter of
    /// that. A batch that waited for room says whether the socket had run
    /// empty, one that did not says nothing.
    #[test]
    fn a_turn_makes_little_for_a_socket_that_is_to_hold_little() {
        giong::block_on(async {
            let (sh, s, _ep, _c) = native_pair().await;
            writes(&sh, s, 100_000);
            slow::socket(Some(sh.local_addr().unwrap().port()));
            let now = Instant::now();
            let mut sends = {
                let mut st = sh.st.borrow_mut();
                st.depth = Depth::less(20_000, now);
                st.process(now);
                std::mem::take(&mut st.sends)
            };
            let made: usize = sends.iter().map(|s| s.data.len()).sum();
            let mtu = sh.st.borrow_mut().ep.conn(s).stats().mtu;
            assert!((2_400..2_550 + mtu).contains(&made), "{made}");
            let batch = sends.swap_remove(0);
            // Each one behind it is too small to say anything, should it have
            // to wait, too.
            sh.st.borrow_mut().segments = 1;
            let counts = batch.data.len() + 1_280 * datagrams(batch.data.len(), batch.segment);
            for (waited, holds, empty) in [
                (false, counts, false),
                (true, counts + 1, false),
                (true, counts, true),
            ] {
                let again = Send {
                    data: batch.data.clone(),
                    to: sh.local_addr().unwrap().into(),
                    ..batch
                };
                let ms = Duration::from_millis(1);
                sh.st.borrow_mut().depth = Depth::less(20_000, now);
                slow::keeps(20_000, if waited { 200 * ms } else { Duration::ZERO });
                slow::says(if waited { 20_000 } else { holds });
                send_now(&sh, &sh.sock(), again);
                assert_eq!(sh.st.borrow().full, waited);
                slow::says(holds);
                // The worker has something else to do until there is room, and
                // long since.
                std::thread::sleep(if waited { 210 * ms } else { Duration::ZERO });
                while sh.st.borrow().full {
                    giong::time::sleep(ms).await;
                }
                let mut st = sh.st.borrow_mut();
                assert_eq!(st.depth.was_empty(), empty, "{waited} {holds}");
            }
            slow::socket(None);
            // It has its own buffer again a second after somebody waited.
            let mut st = sh.st.borrow_mut();
            for (secs, slow, own) in [(0, false, false), (2, true, false), (2, false, true)] {
                st.slow = slow;
                st.line = Line::default();
                st.look_at_the_socket(&sh.sock(), now + Duration::from_secs(secs));
                assert_eq!(st.depth.at_once() == MADE_AT_ONCE, own, "{secs} {slow}");
            }
        });
    }

    /// The time in line counts for the pacer: it would have let that much
    /// go, but not more than the window has room for.
    #[test]
    fn who_has_waited_in_line_is_not_paced_for_it() {
        giong::block_on(async {
            let (listener, s, ep, _c) = native_pair().await;
            // From here on nothing waits: the drivers do not come between.
            let (mut now, ms) = (Instant::now(), Duration::from_millis(1));
            writes(&listener, s, 1_000_000);
            // Some round trips of 100 ms, for a window of many datagrams.
            let path = || listener.st.borrow_mut().ep.conn(s).stats();
            while path().congestion_window < 100_000 {
                passes(&listener, &ep, now);
                now += 100 * ms;
                passes(&ep, &listener, now);
            }
            let path = path();
            let mut st = listener.st.borrow_mut();
            let mut sent = |now, full| {
                st.full = full;
                st.slow |= full;
                st.mark(s);
                st.process(now);
                let sends = std::mem::take(&mut st.sends);
                sends.iter().map(|s| s.data.len()).sum::<usize>()
            };
            let burst = sent(now, false);
            assert!(burst > 5_000 && sent(now, false) == 0, "{burst}");
            assert_eq!(sent(now + 20 * ms, true), 0);
            let waited = sent(now + 40 * ms, false);
            let window = path.congestion_window as usize;
            let rate = window as f64 * 1.25 / path.rtt.as_secs_f64();
            let due = (rate * 0.02) as usize;
            assert!(waited > due && waited < due + 20_000, "{waited} for {due}");
            assert_eq!(sent(now + 40 * ms, false), 0);
            assert_eq!(sent(now + 50 * ms, true), 0);
            let turns = std::iter::repeat_with(|| sent(now + 140 * ms, false));
            let rest: usize = turns.take_while(|n| *n > 0).sum();
            let all = burst + waited + rest;
            assert!(all <= window && all + 20_000 > window, "{all} of {window}");
        });
    }

    /// What a connection has sent counts until the peer has all there was, and
    /// not less while it stands in line.
    #[test]
    fn a_connection_at_rest_has_sent_nothing() {
        giong::block_on(async {
            let (listener, s, ep, _c) = native_pair().await;
            let mut now = Instant::now();
            let burst = || listener.st.borrow_mut().ep.conn(s).burst;
            let mut acknowledged = || {
                now += Duration::from_millis(30);
                passes(&ep, &listener, now);
                passes(&listener, &ep, now);
                now
            };
            writes(&listener, s, 5_000);
            passes(&listener, &ep, Instant::now());
            listener.st.borrow_mut().full = true;
            writes(&listener, s, 1);
            passes(&listener, &ep, Instant::now());
            assert!(listener.st.borrow().conns[s].as_ref().unwrap().in_line);
            acknowledged();
            assert!(burst() > 5_000, "{}", burst());
            listener.st.borrow_mut().full = false;
            // It sends the byte, and hears that this has come.
            acknowledged();
            acknowledged();
            assert_eq!(burst(), 0);
        });
    }

    /// A turn that has made enough says nothing about the socket. Only one
    /// that is full holds the windows back, also of those already in line.
    #[test]
    fn a_long_turn_does_not_hold_a_window_back() {
        giong::block_on(async {
            let (listener, s, _ep, _c) = native_pair().await;
            let told = |st: &mut State| std::mem::take(&mut st.ep.conn(s).held_back) > 0;
            {
                let mut st = listener.st.borrow_mut();
                st.made = MADE_AT_ONCE;
                st.process_one(s, Instant::now());
                assert!(st.conn(s).in_line && !told(&mut st));
                st.fill();
                assert!(told(&mut st));
                st.process_one(s, Instant::now());
                assert!(told(&mut st));
                // Room again: those in line go on at once, and nothing is left
                // of the socket that was full.
                (st.full, st.wake) = (true, false);
            }
            let sock = Rc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
            send_waiting(listener.clone(), sock, std::future::ready(())).await;
            let mut st = listener.st.borrow_mut();
            assert!(st.line.is_empty() && !st.full);
            st.made = MADE_AT_ONCE;
            st.process_one(s, Instant::now());
            assert!(!told(&mut st));
        });
    }

    /// Once there is room again those in line have their turn, whatever else
    /// the worker does until the driver comes. That one is woken for a
    /// deadline before the one it knows of, or if it was the last turn.
    #[test]
    fn who_is_in_line_does_not_wait_for_the_driver() {
        giong::block_on(async {
            let (listener, s, ep, c) = native_pair().await;
            // Its idle timeout.
            assert!(listener.st.borrow().comes.is_some());
            let now = Instant::now();
            let late = now + Duration::from_secs(3_600);
            for (comes, wakes) in [(Some(now), false), (Some(late), true), (None, true)] {
                {
                    let mut st = listener.st.borrow_mut();
                    st.full = true;
                }
                writes(&listener, s, 100);
                {
                    let mut st = listener.st.borrow_mut();
                    st.process(now);
                    assert!(st.conn(s).in_line && !st.wake);
                    st.comes = comes;
                }
                let got = || ep.st.borrow_mut().ep.conn(c).stats().received_datagrams;
                let before = got();
                send_waiting(listener.clone(), listener.sock(), std::future::ready(())).await;
                {
                    let st = listener.st.borrow();
                    assert!(st.line.is_empty() && !st.full);
                    assert_eq!(st.wake, wakes, "{comes:?}");
                }
                let long = Instant::now() + LONG;
                while got() == before {
                    assert!(Instant::now() < long);
                    giong::time::sleep(Duration::from_millis(1)).await;
                }
            }
            let last = bind("127.0.0.1:0".parse().unwrap(), None).unwrap();
            {
                let mut st = last.st.borrow_mut();
                (st.closed, st.full, st.comes) = (true, true, Some(now));
                st.line.push(0, 0, now);
            }
            send_waiting(last.clone(), last.sock(), std::future::ready(())).await;
            assert!(last.st.borrow().wake);
        });
    }

    /// The timers are for the driver, which reads first what has come.
    #[test]
    fn who_is_in_line_leaves_the_timers_alone() {
        giong::block_on(async {
            // Before every deadline that the connection has by itself.
            let past = Instant::now();
            let (listener, s, _ep, _c) = native_pair().await;
            let now = Instant::now();
            {
                let mut st = listener.st.borrow_mut();
                (st.full, st.wake, st.comes) = (true, false, Some(now));
                st.conn(s).armed = Some(past);
                st.timers.push(Reverse((past, s)));
                // Of a connection that has ended.
                st.line.push(99, 0, now);
            }
            send_waiting(listener.clone(), listener.sock(), std::future::ready(())).await;
            let mut st = listener.st.borrow_mut();
            assert!(st.line.is_empty() && st.wake);
            assert_eq!(st.timers.peek(), Some(&Reverse((past, s))));
            st.process(now);
            assert_ne!(st.timers.peek(), Some(&Reverse((past, s))));
        });
    }

    /// So it is while there are more in line than one turn is for.
    #[test]
    fn the_driver_hears_of_a_deadline_while_others_are_in_line() {
        giong::block_on(async {
            let (sh, s, _ep, _c) = native_pair().await;
            writes(&sh, s, 100_000);
            slow::socket(Some(sh.local_addr().unwrap().port()));
            slow::keeps(20_000, Duration::from_secs(60));
            let (now, woken) = (Instant::now(), Arc::<slow::Woken>::default());
            {
                let mut st = sh.st.borrow_mut();
                st.depth = Depth::least(now);
                st.fill();
                st.process(now);
                st.comes = Some(now + Duration::from_secs(3_600));
                st.driver_waker = Some(woken.clone().into());
            }
            let mut waits = Box::pin(send_waiting(sh.clone(), sh.sock(), async {}));
            let mut cx = std::task::Context::from_waker(Waker::noop());
            assert!(waits.as_mut().poll(&mut cx).is_pending());
            assert!(!sh.st.borrow().line.is_empty());
            assert!(woken.0.load(std::sync::atomic::Ordering::Relaxed));
            slow::socket(None);
        });
    }

    /// The last send buffer goes, too, if it had a whole batch and nobody
    /// takes it. One for a datagram stays, and wakes nobody.
    #[test]
    fn the_last_buffer_does_not_stay_if_it_is_large() {
        giong::block_on(async {
            let ep = bind("127.0.0.1:0".parse().unwrap(), None).unwrap();
            let mut st = ep.st.borrow_mut();
            st.spare = vec![Vec::with_capacity(16 * MAX_UDP)];
            st.waiting.reserve(64);
            let at = st.shed(Instant::now()).expect("a look at it later");
            assert!(st.shed(at).is_none() && st.spare.is_empty());
            assert_eq!(st.waiting.capacity(), 0);
            st.spare = vec![Vec::with_capacity(2 * MAX_UDP)];
            assert!(st.shed(at).is_none() && st.spare.len() == 1);
        });
    }

    /// Polls `f` once, and says whether that leaves the driver a frame to
    /// send that tells the peer of a limit. Then sends it.
    async fn tells(ep: &Rc<Shared>, c: usize, f: impl Future<Output = ()>) -> bool {
        let mut f = std::pin::pin!(f);
        poll_fn(|cx| {
            assert!(f.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        let mut st = ep.st.borrow_mut();
        let due = st.ep.conn(c).tells_of_limits();
        assert!(!due || st.dirty.contains(&c), "nobody sends it");
        while st
            .ep
            .poll_transmit(c, Instant::now(), &mut [0; MAX_UDP])
            .is_some()
        {}
        due
    }

    /// A writer and a task that opens streams are held by the peer's limits
    /// here, before the connection sees it: the peer is told all the same
    /// (RFC 9000, 4.1 and 4.6), each time once.
    #[test]
    fn who_waits_for_the_peers_limits_has_it_told() {
        giong::block_on(async {
            let (_listener, _s, ep, c) = native_pair().await;
            let s = ep.stream(c, true, Dir::Uni).await.unwrap();
            let all = vec![0; 1 << 20];
            // As much as the stream takes: nobody waits.
            ep.write(c, s, &all).await.unwrap();
            assert!(!ep.st.borrow_mut().ep.conn(c).tells_of_limits());
            // All of it acknowledged: the congestion window has room.
            while ep.st.borrow_mut().ep.conn(c).write_room() < 8 << 20 {
                giong::time::sleep(Duration::from_millis(5)).await;
            }
            for first in [true, false] {
                let write = async { ep.write(c, s, b"x").await.unwrap() };
                assert_eq!(tells(&ep, c, write).await, first);
            }
            for _ in 1..100 {
                ep.stream(c, true, Dir::Uni).await.unwrap();
            }
            assert!(!ep.st.borrow_mut().ep.conn(c).tells_of_limits());
            for first in [true, false] {
                let open = async {
                    ep.stream(c, true, Dir::Uni).await.unwrap();
                };
                assert_eq!(tells(&ep, c, open).await, first);
            }
        });
    }

    /// Garbage sent to a connection's ID at another address of the server
    /// does not change where the server's packets leave from.
    #[test]
    fn a_forged_datagram_does_not_move_the_source_address() {
        giong::block_on(async {
            let (listener, s, _ep, _c) = native_pair().await;
            let mut st = listener.st.borrow_mut();
            assert_eq!(st.conn(s).local, Some([127, 0, 0, 1].into()));
            let mut garbage = [0x5a; 60];
            garbage[1..9].copy_from_slice(st.ep.conn(s).local_cid());
            let opened = st.ep.conn(s).stats().received_datagrams;
            st.handle(
                Instant::now(),
                "203.0.113.66:9999".parse::<SocketAddr>().unwrap().into(),
                Some([192, 0, 2, 1].into()),
                0,
                &mut garbage,
                None,
            );
            assert_eq!(st.ep.conn(s).stats().received_datagrams, opened + 1);
            assert_eq!(st.conn(s).local, Some([127, 0, 0, 1].into()));
        });
    }

    /// The address a request is taken to come from is one the client was
    /// shown to have: not that of its last datagram, which it may forge.
    #[test]
    fn a_forged_source_is_not_the_address_of_a_request() {
        giong::block_on(async {
            let (listener, s, ep, c) = native_pair().await;
            let honest = ep.local_addr().unwrap();
            assert_eq!(listener.remote_addr(s), honest);
            // The client's request, from a forged address.
            let mut buf = vec![0; MAX_UDP];
            let n = {
                let mut st = ep.st.borrow_mut();
                let conn = st.ep.conn(c);
                let id = conn.open(stream::Dir::Bi).unwrap();
                assert!(conn.write(id, Bytes::from_static(b"GET /admin")));
                assert!(conn.finish(id));
                let now = Instant::now();
                st.ep.poll_transmit(c, now, &mut buf).unwrap().len
            };
            let forged = "203.0.113.66:9999".parse::<SocketAddr>().unwrap();
            let now = Instant::now();
            {
                let mut st = listener.st.borrow_mut();
                st.handle(now, forged.into(), None, 0, &mut buf[..n], None);
                st.process(now);
            }
            // What giong-http's server does with a request.
            let request = listener.stream(s, false, Dir::Bi).await.unwrap();
            let read = listener.read(s, request).await.unwrap();
            assert_eq!(read.as_deref(), Some(&b"GET /admin"[..]));
            assert_eq!(listener.remote_addr(s), honest);
        });
    }

    /// The client of a download, which has only ACKs to send. Someone on
    /// the path sends a copy of its newest one to another address of the
    /// server's, ahead of the original: the server's packets go on leaving
    /// from the address the client connected to, the only one it takes
    /// them from.
    #[test]
    fn a_copy_sent_to_another_address_does_not_move_the_source_address() {
        for spoofed in [true, false] {
            giong::block_on(async {
                let (listener, s, ep, c) = native_pair().await;
                let client = ep.local_addr().unwrap();
                let home = Some([127, 0, 0, 1].into());
                let mut out = listener.stream(s, true, Dir::Uni).await.unwrap();
                listener.write(s, out, b"first").await.unwrap();
                let in_ = ep.stream(c, false, Dir::Uni).await.unwrap();
                assert!(ep.read(c, in_).await.unwrap().is_some());
                giong::time::sleep(PAUSE).await;
                // More of it, by hand: the client acknowledges it.
                let mut buf = vec![0; MAX_UDP];
                let now = Instant::now();
                {
                    let mut st = listener.st.borrow_mut();
                    let mut cl = ep.st.borrow_mut();
                    for _ in 0..2 {
                        let id = StreamId(out.id);
                        assert!(st.ep.conn(s).write(id, Bytes::from_static(b"second")));
                        let n = st.ep.poll_transmit(s, now, &mut buf).unwrap().len;
                        cl.handle(
                            now,
                            listener_at(&listener).into(),
                            None,
                            0,
                            &mut buf[..n],
                            None,
                        );
                    }
                    let n = cl.ep.poll_transmit(c, now, &mut buf).unwrap().len;
                    let mut copy = buf[..n].to_vec();
                    let from = if spoofed {
                        client
                    } else {
                        "127.0.0.1:9".parse().unwrap()
                    };
                    let other = Some([127, 0, 0, 2].into());
                    st.handle(now, from.into(), other, 0, &mut copy, None);
                    st.handle(now, client.into(), home, 0, &mut buf[..n], None);
                }
                assert!(ep.read(c, in_).await.unwrap().is_some());
                // The rest of the download.
                out.early = false;
                listener.write(s, out, b"third").await.unwrap();
                let r = giong::time::timeout(LONG, ep.read(c, in_)).await;
                assert!(
                    matches!(&r, Ok(Ok(Some(b))) if b[..] == b"third"[..]),
                    "spoofed {spoofed}: the client hears nothing more: {r:?}; the server sends \
                     from {:?}",
                    listener.st.borrow_mut().conn(s).local
                );
            });
        }
    }

    fn listener_at(listener: &Shared) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], listener.local_addr().unwrap().port()))
    }

    /// A closed connection goes when its time is up, whatever its peer
    /// still sends to it.
    #[test]
    fn a_closed_connection_goes_though_its_peer_keeps_sending() {
        giong::block_on(async {
            let (listener, s, ep, _c) = native_pair().await;
            let client = ep.local_addr().unwrap();
            listener.release(s);
            // Three probe timeouts are well under a second here. The peer
            // sends on, a datagram each millisecond.
            let mut st = listener.st.borrow_mut();
            let start = Instant::now();
            let mut datagram = [0x5a; 60];
            datagram[1..9].copy_from_slice(st.ep.conn(s).local_cid());
            for ms in 1..=20_000 {
                let now = start + Duration::from_millis(ms);
                st.handle(now, client.into(), None, 0, &mut datagram, None);
                st.process(now);
                if st.conns[s].is_none() {
                    return;
                }
            }
            let due = st.ep.conn(s).next_timeout().unwrap();
            panic!(
                "closed 20 s ago, due to go after {:?}, and still there",
                due - start
            );
        });
    }

    /// Two streams of one connection, its send buffer full: a small
    /// response gets its turn while a large one goes on.
    #[test]
    fn a_small_write_does_not_wait_for_a_large_one_to_end() {
        for native in [false, true] {
            giong::block_on(async {
                const K: u32 = 1024;
                let (sc, cc) = configs(
                    TransportConfig::default().windows(64 * K, 64 * K),
                    TransportConfig::default().windows(1024 * K, 1024 * K),
                );
                let [server, client] = connected(native, &sc, &cc).await;
                let written = Rc::new(std::cell::Cell::new(0));
                let so_far = written.clone();
                let mut large = server.open_uni().await.unwrap();
                giong::spawn(async move {
                    // As a handler with a body in memory writes it.
                    for _ in 0..4096 {
                        large.write_all(&[1; 16 * K as usize]).await.unwrap();
                        so_far.set(so_far.get() + 16 * K);
                    }
                });
                let mut r = client.accept_uni().await.unwrap();
                giong::spawn(async move { while let Ok(Some(_)) = r.read().await {} });
                while written.get() < 1024 * K {
                    giong::time::sleep(Duration::from_millis(1)).await;
                }
                let before = written.get();
                let mut small = server.open_uni().await.unwrap();
                small.write_all(&[2; 100]).await.unwrap();
                let waited = written.get() - before;
                assert!(
                    waited <= 8 * 1024 * K,
                    "{}: 100 bytes waited for {} KiB of another stream",
                    engine(native),
                    waited / K
                );
            });
        }
    }

    /// The client has the whole answer and then wants no more of it, while
    /// its own half stays open (an upload): the server is told that all of
    /// it was acknowledged, not that the stream was stopped.
    #[test]
    fn an_answer_acknowledged_in_full_stays_so_when_the_client_stops_the_stream() {
        for native in [false, true] {
            giong::block_on(async {
                let (sc, cc) = plain_configs();
                let [server, client] = connected(native, &sc, &cc).await;
                let (mut upload, mut answer) = client.open_bi().await.unwrap();
                upload.write_all(b"upload").await.unwrap();
                let (mut out, _in) = server.accept_bi().await.unwrap();
                out.write_all(b"head").await.unwrap();
                assert_eq!(answer.read().await.unwrap().as_deref(), Some(&b"head"[..]));
                let crate::Engine::Quinn(sh) = &client.sh else {
                    unreachable!("the client is quinn-proto's");
                };
                let frames = || sh.stream_frames(client.h);
                let before = frames();
                out.write_all(b"rest").await.unwrap();
                out.finish().unwrap();
                // It is all there, unread; its ACK goes with the
                // STOP_SENDING, or before it.
                while frames() == before {
                    giong::time::sleep(Duration::from_millis(1)).await;
                }
                answer.stop(0);
                giong::time::sleep(PAUSE).await;
                let r = giong::time::timeout(LONG, out.acknowledged()).await;
                assert!(matches!(r, Ok(Ok(()))), "{}: {r:?}", engine(native));
            });
        }
    }

    /// The kernel picks a client's source address for each datagram: the
    /// one it first had may be gone (Wi-Fi to cable, a VPN).
    #[test]
    fn a_client_does_not_hold_on_to_its_first_address() {
        giong::block_on(async {
            let (server, client) = plain_configs();
            let listener = bind("127.0.0.1:0".parse().unwrap(), Some(&server)).unwrap();
            let to = listener.local_addr().unwrap();
            // As giong-http's client binds.
            let ep = bind("0.0.0.0:0".parse().unwrap(), None).unwrap();
            let h = ep.connect(&client, to, "localhost", false).await.unwrap();
            assert_eq!(ep.st.borrow_mut().conn(h).local, None);
        });
    }

    /// A connection its client closed while it waited to be accepted no
    /// longer keeps others out.
    #[test]
    fn a_connection_lost_in_the_queue_gives_its_place_back() {
        giong::block_on(async {
            let (server, client) = plain_configs();
            let any = || "127.0.0.1:0".parse().unwrap();
            let listener = bind(any(), Some(&server)).unwrap();
            let to = listener.local_addr().unwrap();
            let ep = bind(any(), None).unwrap();
            let h = ep.connect(&client, to, "localhost", false).await.unwrap();
            giong::time::sleep(Duration::from_millis(10)).await;
            assert_eq!(listener.st.borrow().ep.unaccepted(), 1);
            ep.close_conn(h, 0, b"");
            giong::time::sleep(Duration::from_millis(10)).await;
            let st = listener.st.borrow();
            assert!(st.accepted.is_empty(), "the close came");
            assert_eq!(st.ep.unaccepted(), 0);
        });
    }

    /// A client that never finishes its handshake gives its place to the
    /// next one, is told, and leaves nothing behind.
    #[test]
    fn an_unfinished_handshake_gives_way_and_is_gone() {
        giong::block_on(async {
            let (server, client) = plain_configs();
            let any = || "127.0.0.1:0".parse().unwrap();
            let listener = bind(any(), Some(&server)).unwrap();
            listener.st.borrow_mut().ep.bound(2);
            let to = listener.local_addr().unwrap();
            // A client elsewhere sends two first flights, and nothing more.
            let config = EndpointConfig::new(TransportConfig::default().to_native(), None, 0);
            let mut half = Endpoint::new(config);
            let now = Instant::now();
            let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
            let elsewhere: SocketAddr = "203.0.113.66:6666".parse().unwrap();
            let mut buf = vec![0; MAX_UDP];
            for name in [&name, &name] {
                let c = half.connect(now, Arc::clone(&client.tls), name.clone(), to);
                let c = c.unwrap();
                while let Some(t) = half.poll_transmit(c, now, &mut buf) {
                    let mut st = listener.st.borrow_mut();
                    st.handle(now, elsewhere.into(), None, 0, &mut buf[..t.len], None);
                }
            }
            assert_eq!(listener.st.borrow().ep.unaccepted(), 2);
            let ep = bind(any(), None).unwrap();
            let h = ep.connect(&client, to, "localhost", false).await.unwrap();
            assert!(ep.st.borrow_mut().ep.conn(h).is_established());
            giong::time::sleep(Duration::from_millis(10)).await;
            assert_eq!(listener.st.borrow().ep.slots().count(), 2);
        });
    }

    /// With early data the application has a connection before its
    /// handshake is done. It counts until then, and gives way as others do.
    #[test]
    fn early_connections_that_go_no_further_give_way() {
        giong::block_on(async {
            let patient = || TransportConfig::default().idle_timeout(Duration::from_secs(600));
            let (sc, cc) = configs(patient(), patient());
            let (sc, cc) = (sc.early_data(true), cc.early_data(true));
            let any = || "127.0.0.1:0".parse().unwrap();
            let listener = bind(any(), Some(&sc)).unwrap();
            listener.st.borrow_mut().ep.bound(4);
            let to = listener.local_addr().unwrap();
            let ep = bind(any(), None).unwrap();
            let config = EndpointConfig::new(patient().to_native(), None, 0);
            let mut half = Endpoint::new(config);
            let mut buf = vec![0; MAX_UDP];
            let mut taken = Vec::new();
            for port in 1..=4 {
                // A connection, for its ticket, and one that uses it.
                ep.connect(&cc, to, "localhost", false).await.unwrap();
                taken.push(listener.accept().await.unwrap());
                let c = loop {
                    let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
                    let c = half.connect(Instant::now(), Arc::clone(&cc.tls), name, to);
                    let c = c.unwrap();
                    if half.conn(c).has_0rtt() {
                        break c;
                    }
                    half.remove(c);
                    giong::time::sleep(Duration::from_millis(1)).await;
                };
                let from = SocketAddr::from(([203, 0, 113, 66], port));
                let now = Instant::now();
                while let Some(t) = half.poll_transmit(c, now, &mut buf) {
                    let mut st = listener.st.borrow_mut();
                    st.handle(now, from.into(), None, 0, &mut buf[..t.len], None);
                }
                taken.push(listener.accept().await.unwrap());
                assert_eq!(listener.st.borrow().ep.unaccepted(), usize::from(port));
            }
            ep.connect(&cc, to, "localhost", false).await.unwrap();
            // The oldest of them ended, for the application too.
            assert!(listener.st.borrow_mut().conn(taken[1]).lost.is_some());
            assert!(listener.st.borrow_mut().conn(taken[3]).lost.is_none());
            let e = listener.stream(taken[1], false, Dir::Bi).await;
            // In the words quinn-proto has for it.
            let e = e.err().map(|e| e.to_string()).unwrap_or_default();
            assert!(e.contains("lost: timed out"), "{e}");
        });
    }

    /// A closed endpoint passes a new client's packets on with the ECN bits
    /// they came with.
    #[test]
    fn a_closed_endpoint_passes_on_the_ecn_bits() {
        giong::block_on(async {
            let (server, client) = plain_configs();
            let listener = bind("127.0.0.1:0".parse().unwrap(), Some(&server)).unwrap();
            let to = listener.local_addr().unwrap();
            let config = EndpointConfig::new(TransportConfig::default().to_native(), None, 0);
            let mut new = Endpoint::new(config);
            let now = Instant::now();
            let name = "localhost".try_into().unwrap();
            let c = new.connect(now, Arc::clone(&client.tls), name, to).unwrap();
            let mut buf = vec![0; MAX_UDP];
            let n = new.poll_transmit(c, now, &mut buf).unwrap().len;
            let from: SocketAddr = "203.0.113.66:6666".parse().unwrap();
            let mut st = listener.st.borrow_mut();
            st.closed = true;
            for ecn in 0..4 {
                st.handle(now, from.into(), None, ecn, &mut buf[..n], None);
            }
            let passed: Vec<_> = st.late.iter().map(|d| d.ecn).collect();
            assert_eq!(passed, [0b00, 0b01, 0b10, 0b11]);
        });
    }

    /// Two tasks that wait on one connection and are polled in turn (each
    /// in a `select!` with a timer) are two waiters, however often.
    #[test]
    fn tasks_that_poll_in_turn_do_not_pile_up() {
        use std::future::Future;

        /// Woken or not.
        #[derive(Default)]
        struct Task(std::sync::atomic::AtomicBool);
        impl std::task::Wake for Task {
            fn wake(self: Arc<Self>) {
                self.0.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }
        giong::block_on(async {
            let (server, client) = plain_configs();
            let any = || "127.0.0.1:0".parse().unwrap();
            let listener = bind(any(), Some(&server)).unwrap();
            let to = listener.local_addr().unwrap();
            let ep = bind(any(), None).unwrap();
            let h = ep.connect(&client, to, "localhost", false).await.unwrap();
            let tasks = [Arc::<Task>::default(), Arc::default()].map(Waker::from);
            for _ in 0..100 {
                for task in &tasks {
                    let mut cx = std::task::Context::from_waker(task);
                    let mut wait = pin!(ep.stream(h, false, Dir::Bi));
                    assert!(wait.as_mut().poll(&mut cx).is_pending());
                }
            }
            let waiters = ep.st.borrow_mut().conn(h).waiters.len();
            assert!(waiters <= 8, "{waiters} waiters");
        });
    }

    /// A connection that is over and that nobody holds does not keep what it
    /// had to send for as long as its peer makes the closing period last.
    #[test]
    fn a_closed_connection_keeps_nothing_it_had_to_send() {
        use crate::native::conn::tests::attacks::held;

        const MIB: u32 = 1 << 20;
        giong::block_on(async {
            let wide = || TransportConfig::default().windows(8 * MIB, 8 * MIB);
            let (sc, cc) = configs(wide(), wide());
            let s = endpoint(true, Some(&sc)).unwrap();
            let c = endpoint(true, None).unwrap();
            let to = s.local_addr().unwrap();
            let client = c.connect(to, "localhost", &cc).await.unwrap();
            let server = s.accept().await.unwrap();
            let before = held();
            let mut answer = server.open_uni().await.unwrap();
            let body = Bytes::from(vec![7; 4 * MIB as usize]);
            answer.write_chunk(body).await.unwrap();
            answer.finish().unwrap();
            drop((answer, server));
            giong::yield_now().await;
            giong::yield_now().await;
            let kept = held() - before;
            assert!(kept < i64::from(MIB), "{kept} bytes kept");
            drop(client);
        });
    }

    /// An endpoint of the public API on the engine named, so that one test
    /// compares both in one process.
    fn endpoint(native: bool, server: Option<&ServerConfig>) -> io::Result<crate::Endpoint> {
        use crate::engine::start;
        let at = "127.0.0.1:0".parse().unwrap();
        let sh = if native {
            start(super::bind(at, server)?)
        } else {
            start(crate::proto::bind(at, server)?)
        };
        Ok(crate::Endpoint::around(sh))
    }

    fn engine(native: bool) -> &'static str {
        if native {
            "native"
        } else {
            "quinn-proto"
        }
    }

    fn configs(server: TransportConfig, client: TransportConfig) -> (ServerConfig, ClientConfig) {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let pem = cert.cert.pem();
        let key = cert.key_pair.serialize_pem();
        (
            ServerConfig::from_pem(pem.as_bytes(), key.as_bytes())
                .unwrap()
                .alpn(&[b"t"])
                .transport(server),
            ClientConfig::with_root_pem(pem.as_bytes())
                .unwrap()
                .alpn(&[b"t"])
                .transport(client),
        )
    }

    async fn connected(
        native: bool,
        server: &ServerConfig,
        client: &ClientConfig,
    ) -> [crate::Connection; 2] {
        let s = endpoint(native, Some(server)).unwrap();
        // The client is always quinn-proto's: what is tested is the server.
        let c = endpoint(false, None).unwrap();
        let conn = c
            .connect(s.local_addr().unwrap(), "localhost", client)
            .await
            .unwrap();
        let taken = giong::time::timeout(LONG, s.accept()).await;
        let taken = taken.unwrap_or_else(|_| panic!("{}: nothing to accept", engine(native)));
        [taken.unwrap(), conn]
    }

    /// A server may give tokens of any length (NEW_TOKEN), and the next
    /// connection's Initial packets must carry the handshake too: one that
    /// leaves no room for it is not used.
    #[test]
    fn a_token_too_long_to_send_does_not_stop_the_next_connection() {
        for native in [false, true] {
            giong::block_on(async {
                let t = || TransportConfig::default().idle_timeout(Duration::from_secs(2));
                let (sc, cc) = configs(t(), t());
                for len in [512, 1150, 1400] {
                    cc.tokens.insert("localhost", vec![7; len].into());
                    let s = endpoint(native, Some(&sc)).unwrap();
                    let c = endpoint(native, None).unwrap();
                    let to = s.local_addr().unwrap();
                    let r = giong::time::timeout(LONG, c.connect(to, "localhost", &cc)).await;
                    let r = r.map(|r| r.map(drop).map_err(|e| e.to_string()));
                    let what = engine(native);
                    assert!(matches!(r, Ok(Ok(()))), "{what}, {len} bytes: {r:?}");
                    while cc.tokens.take("localhost").is_some() {}
                }
            });
        }
    }

    /// The same token in a Retry, which anyone who sees the client's first
    /// packet can make: the attempt fails, at once and with the reason. At
    /// 1,143 bytes there is room for a frame, but not for the handshake.
    #[test]
    fn a_retry_with_a_token_too_long_to_send_ends_the_attempt() {
        for (native, len) in [(false, 1200), (false, 1143), (true, 1200), (true, 1143)] {
            giong::block_on(async {
                let wire = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
                let to = wire.local_addr().unwrap();
                std::thread::spawn(move || {
                    let mut buf = [0; 2048];
                    let (n, from) = wire.recv_from(&mut buf).unwrap();
                    let h = packet::parse(&buf[..n], 8).unwrap();
                    let mut retry = [0; 2048];
                    let n = packet::write_retry(&mut retry, h.scid, &[9; 8], h.dcid, &vec![7; len]);
                    wire.send_to(&retry[..n.unwrap()], from).unwrap();
                });
                let (_, cc) = plain_configs();
                let c = endpoint(native, None).unwrap();
                let r = giong::time::timeout(LONG, c.connect(to, "localhost", &cc)).await;
                let r = r.map(|r| r.map(drop).map_err(|e| e.to_string()));
                let Ok(Err(e)) = r else {
                    panic!("{}, {len} bytes: {r:?}", engine(native));
                };
                assert!(
                    e.contains(": Initial token leaves insufficient packet space."),
                    "{e}"
                );
            });
        }
    }

    /// The client reads nothing: the connection's credit (128 KiB) is used
    /// up and the server's send buffer (64 KiB) is full. A response that
    /// waits for room in it goes on once the client cancels the others.
    #[test]
    fn cancelled_streams_make_room_for_a_waiting_writer() {
        for native in [false, true] {
            giong::block_on(async {
                const K: u32 = 1024;
                let (sc, cc) = configs(
                    TransportConfig::default().windows(64 * K, 64 * K),
                    TransportConfig::default().windows(128 * K, 128 * K),
                );
                let [server, client] = connected(native, &sc, &cc).await;
                let mut full = Vec::new();
                for _ in 0..2 {
                    let mut out = server.open_uni().await.unwrap();
                    full.push(giong::spawn(async move {
                        let r = out.write_all(&[1; 96 * K as usize]).await;
                        // Held open, as by a handler with more to send.
                        giong::time::sleep(Duration::from_secs(10)).await;
                        r
                    }));
                }
                let mut unread = Vec::new();
                for _ in 0..2 {
                    unread.push(client.accept_uni().await.unwrap());
                }
                giong::time::sleep(PAUSE).await;
                let mut third = server.open_uni().await.unwrap();
                let mut waiting = giong::spawn(async move { third.write_all(&[3; 1000]).await });
                let early = giong::time::timeout(PAUSE, &mut waiting).await;
                assert!(early.is_err(), "the buffer is full");
                for r in &mut unread {
                    r.stop(9);
                }
                let r = giong::time::timeout(LONG, waiting).await;
                assert!(
                    matches!(r, Ok(Ok(Ok(())))),
                    "{}: the third writer still waits {LONG:?} after the others were \
                     cancelled: {r:?}",
                    engine(native)
                );
            });
        }
    }

    /// A writer that waits for room in the send buffer is told when the
    /// peer stops its own stream.
    #[test]
    fn a_writer_waiting_for_room_hears_its_stream_was_stopped() {
        for native in [false, true] {
            giong::block_on(async {
                const K: u32 = 1024;
                let (sc, cc) = configs(
                    TransportConfig::default().windows(64 * K, 64 * K),
                    TransportConfig::default().windows(1024 * K, 1024 * K),
                );
                let [server, client] = connected(native, &sc, &cc).await;
                // The client takes 1 MiB, unread, of two streams; the rest of
                // the second fills the buffer of 64 KiB. Stopping it gives
                // back more than an eighth of the window (MAX_DATA).
                let mut a = server.open_uni().await.unwrap();
                a.write_all(&[1; 700 * K as usize]).await.unwrap();
                let mut b = server.open_uni().await.unwrap();
                let mut waiting =
                    giong::spawn(async move { b.write_all(&[2; 512 * K as usize]).await });
                let _a = client.accept_uni().await.unwrap();
                let mut b = client.accept_uni().await.unwrap();
                let early = giong::time::timeout(PAUSE, &mut waiting).await;
                assert!(early.is_err(), "credit and buffer are used up");
                b.stop(9);
                let r = giong::time::timeout(LONG, waiting).await;
                assert!(
                    matches!(&r, Ok(Ok(Err(e))) if crate::reset_code(e) == Some(9)),
                    "{}: STOP_SENDING did not reach the writer: {r:?}",
                    engine(native)
                );
            });
        }
    }

    /// A write given up and tried again, while the send buffer is full, keeps
    /// its place in the line for room: it does not take one more each time.
    #[test]
    fn a_write_tried_again_and_again_waits_in_one_place() {
        giong::block_on(async {
            const K: usize = 1024;
            let small = || TransportConfig::default().windows(64 * K as u32, 64 * K as u32);
            let (sc, cc) = configs(small(), small());
            let listener = bind("127.0.0.1:0".parse().unwrap(), Some(&sc)).unwrap();
            let to = listener.local_addr().unwrap();
            let ep = bind("127.0.0.1:0".parse().unwrap(), None).unwrap();
            let c = ep.connect(&cc, to, "localhost", false).await.unwrap();
            let full = ep.stream(c, true, Dir::Uni).await.unwrap();
            ep.write(c, full, &vec![0; 64 * K]).await.unwrap();
            let other = ep.stream(c, true, Dir::Uni).await.unwrap();
            // Without a turn of the driver's in between.
            for _ in 0..1000 {
                let mut write = pin!(ep.write(c, other, b"x"));
                assert!(poll_fn(|cx| Poll::Ready(write.as_mut().poll(cx).is_pending())).await);
            }
            assert_eq!(ep.st.borrow_mut().conn(c).room.len(), 1);
            ep.write(c, other, b"x").await.unwrap();
        });
    }

    /// A stream given up while its writer waits for room leaves nothing in
    /// the line: a peer that never lets the buffer empty and asks each new
    /// stream to stop would have it grow for good.
    #[test]
    fn a_stream_given_up_leaves_the_line_for_room() {
        giong::block_on(async {
            const K: usize = 1024;
            let small = || TransportConfig::default().windows(64 * K as u32, 64 * K as u32);
            let (sc, cc) = configs(small(), small());
            let listener = bind("127.0.0.1:0".parse().unwrap(), Some(&sc)).unwrap();
            let to = listener.local_addr().unwrap();
            let ep = bind("127.0.0.1:0".parse().unwrap(), None).unwrap();
            let c = ep.connect(&cc, to, "localhost", false).await.unwrap();
            let full = ep.stream(c, true, Dir::Uni).await.unwrap();
            ep.write(c, full, &vec![0; 64 * K]).await.unwrap();
            for _ in 0..50 {
                let s = ep.stream(c, true, Dir::Uni).await.unwrap();
                {
                    let mut write = pin!(ep.write(c, s, b"x"));
                    assert!(poll_fn(|cx| Poll::Ready(write.as_mut().poll(cx).is_pending())).await);
                }
                assert_eq!(ep.st.borrow_mut().conn(c).room.len(), 1);
                ep.forget_stream(c, s, true);
            }
            assert_eq!(ep.st.borrow_mut().conn(c).room.len(), 0);
        });
    }

    /// Two servers that take early data, and a client's configuration for
    /// both. Each has a session cache of its own: a ticket of the first means
    /// nothing to the second.
    fn early_servers() -> ([crate::Endpoint; 2], ClientConfig) {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let pem = cert.cert.pem();
        let key = cert.key_pair.serialize_pem();
        let server = || {
            let c = ServerConfig::from_pem(pem.as_bytes(), key.as_bytes()).unwrap();
            endpoint(false, Some(&c.alpn(&[b"t"]).early_data(true))).unwrap()
        };
        let client = ClientConfig::with_root_pem(pem.as_bytes()).unwrap();
        let client = client.alpn(&[b"t"]).early_data(true);
        ([server(), server()], client)
    }

    /// The task that sends for a full socket has turns of its own. It leaves a
    /// connection with early data that was opened just now to the driver,
    /// which comes for it though that task had a turn.
    #[test]
    fn who_sends_for_a_full_socket_leaves_an_early_connection_to_the_driver() {
        for native in [false, true] {
            giong::block_on(async {
                let ([first, _second], cc) = early_servers();
                let c = endpoint(native, None).unwrap();
                // Never answers.
                let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
                let conn = loop {
                    let to = first.local_addr().unwrap();
                    let conn = c.connect(to, "localhost", &cc).await.unwrap();
                    giong::time::sleep(PAUSE).await;
                    conn.close(0, b"");
                    let to = silent.local_addr().unwrap();
                    let early = c.connect_early(to, "localhost", &cc);
                    // Or the server's ticket had not come yet.
                    if let Ok(conn) = giong::time::timeout(PAUSE, early).await {
                        break conn.unwrap();
                    }
                };
                let mut s = conn.open_uni().await.unwrap();
                assert!(s.is_early());
                s.write_all(b"early").await.unwrap();
                s.finish().unwrap();
                match &c.engine() {
                    Engine::Native(sh) => sh.turn_in_line(conn.h),
                    Engine::Quinn(sh) => sh.turn_in_line(conn.h),
                }
                assert_eq!(conn.stats().sent_datagrams, 0, "{}", engine(native));
                for _ in 0..100 {
                    giong::yield_now().await;
                }
                let stats = conn.stats();
                assert!(stats.sent_datagrams > 0, "{}", engine(native));
                assert_eq!(stats.sent_bytes, 1200 * stats.sent_datagrams);
            });
        }
    }

    /// A client writes more early data than its send buffer holds and waits
    /// for room; the server refuses the early data, and the writer is told.
    /// So are others whose wakers panic, which costs the connection nothing.
    #[test]
    fn a_writer_waiting_for_room_hears_its_early_data_was_refused() {
        for native in [false, true] {
            giong::block_on(async {
                const K: u32 = 1024;
                let ([first, second], cc) = early_servers();
                let little = TransportConfig::default().windows(64 * K, 64 * K);
                let cc = cc.transport(little);
                let c = endpoint(native, None).unwrap();
                let to = first.local_addr().unwrap();
                let conn = c.connect(to, "localhost", &cc).await.unwrap();
                giong::time::sleep(PAUSE).await;
                conn.close(0, b"");
                let to = second.local_addr().unwrap();
                let conn = c.connect_early(to, "localhost", &cc).await.unwrap();
                let mut s = conn.open_uni().await.unwrap();
                assert!(s.is_early());
                let much = vec![1; 512 * K as usize];
                let (mut t, mut r) = conn.open_bi().await.unwrap();
                let read = Panics::wait(pin!(r.read()));
                let stopped = Panics::wait(pin!(t.stopped()));
                let (mut t, _r) = conn.open_bi().await.unwrap();
                let room = Panics::wait(pin!(t.write_all(&much)));
                // In a task of its own: only the driver wakes it.
                let write = giong::spawn(async move { s.write_all(&much).await });
                let r = giong::time::timeout(LONG, write).await;
                assert!(
                    matches!(&r, Ok(Ok(Err(e))) if e.to_string().contains("GIONG-E3605")),
                    "{}: the refusal did not reach the writer: {r:?}",
                    engine(native)
                );
                for panics in [read, stopped, room] {
                    panics.called().await;
                }
                conn.open_uni().await.unwrap();
            });
        }
    }

    /// The server refuses the early data in the turn in which the driver
    /// panics. The engine has let go of the streams by then, as of those that
    /// are over, and the driver has told nobody why. Whoever waits may ask
    /// before the endpoint is given up.
    #[test]
    fn early_data_refused_as_the_driver_panics_does_not_pass_for_received() {
        /// The driver panics as the engine lets go of the bytes, and not
        /// after it has read all that came.
        struct Owner;
        impl AsRef<[u8]> for Owner {
            fn as_ref(&self) -> &[u8] {
                b"an order"
            }
        }
        impl Drop for Owner {
            fn drop(&mut self) {
                panic!("the owner of the early data panics, as the test asks");
            }
        }
        /// Asks in every turn, and not only when it is woken.
        async fn asks<F: Future>(wait: F) -> F::Output {
            let mut wait = pin!(wait);
            loop {
                let now = poll_fn(|cx| Poll::Ready(wait.as_mut().poll(cx))).await;
                if let Poll::Ready(told) = now {
                    return told;
                }
                giong::yield_now().await;
            }
        }
        async fn refused(native: bool, owned: bool, woken: bool) {
            let ([first, second], cc) = early_servers();
            let c = endpoint(native, None).unwrap();
            loop {
                let to = first.local_addr().unwrap();
                let _with_ticket = c.connect(to, "localhost", &cc).await.unwrap();
                giong::time::sleep(PAUSE).await;
                let to = second.local_addr().unwrap();
                let conn = c.connect_early(to, "localhost", &cc).await.unwrap();
                let (mut send, mut recv) = conn.open_bi().await.unwrap();
                if !send.is_early() {
                    // The first server's ticket had not come yet.
                    continue;
                }
                let order = if owned {
                    Bytes::from_owner(Owner)
                } else {
                    Bytes::from_static(b"an order")
                };
                send.write_chunk(order).await.unwrap();
                send.finish().unwrap();
                let read = async move { recv.read_to_end(64).await.map(drop) };
                let got = async move { send.acknowledged().await };
                let (read, got) = if woken {
                    (giong::spawn(read), giong::spawn(got))
                } else {
                    (giong::spawn(asks(read)), giong::spawn(asks(got)))
                };
                while conn.stats().sent_packets == 0 {
                    giong::yield_now().await;
                }
                match &c.engine() {
                    _ if owned => {}
                    Engine::Native(sh) => sh.break_driver_reading(),
                    Engine::Quinn(sh) => sh.break_driver_reading(),
                }
                let told = [read.await.unwrap(), got.await.unwrap()];
                let told = told.map(|r| r.expect_err(engine(native)).to_string());
                conn.handshake().await.expect_err("the driver panicked");
                // Or it did so before the server's answer was there.
                if told.iter().all(|e| e.contains("GIONG-E3605")) {
                    break;
                }
            }
        }
        for native in [false, true] {
            for (owned, woken) in [(false, true), (false, false), (true, true)] {
                giong::block_on(async {
                    let refused = refused(native, owned, woken);
                    let r = giong::time::timeout(10 * LONG, refused).await;
                    r.unwrap_or_else(|_| panic!("{}: nobody is told", engine(native)));
                });
            }
        }
    }

    /// `size` bytes each way on a stream of its own.
    async fn echo(client: &crate::Connection, server: &Rc<crate::Connection>, size: usize) {
        let taken = server.clone();
        let answer = giong::spawn(async move {
            let (mut send, mut recv) = taken.accept_bi().await.unwrap();
            let got = recv.read_to_end(size).await.unwrap();
            send.write_all(&got).await.unwrap();
            send.finish().unwrap();
        });
        let (mut send, mut recv) = client.open_bi().await.unwrap();
        send.write_all(&vec![7; size]).await.unwrap();
        send.finish().unwrap();
        assert_eq!(recv.read_to_end(size).await.unwrap().len(), size);
        answer.await.unwrap();
    }

    /// Two endpoints and their connection, once they are quiet, hold no
    /// more for what they carried.
    #[test]
    fn a_transfer_leaves_nothing_behind_in_the_driver() {
        use crate::native::conn::tests::attacks::held;
        giong::block_on(async {
            let (sc, cc) = plain_configs();
            let s = endpoint(true, Some(&sc)).unwrap();
            let c = endpoint(true, None).unwrap();
            let to = s.local_addr().unwrap();
            let client = c.connect(to, "localhost", &cc).await.unwrap();
            let server = Rc::new(s.accept().await.unwrap());
            // Past the packets that bring the keys of the next phase.
            for _ in 0..40 {
                echo(&client, &server, 100).await;
            }
            giong::time::sleep(PAUSE).await;
            let before = held();
            echo(&client, &server, 4 << 20).await;
            let mut more = 0;
            for _ in 0..300 {
                giong::time::sleep(Duration::from_millis(100)).await;
                more = held() - before;
                if more < 32 * 1024 {
                    return;
                }
            }
            panic!("{more} bytes more than before");
        });
    }

    impl strangers::Server for Rc<Shared> {
        fn hears(&self, now: Instant, from: SocketAddr, data: &[u8]) -> strangers::Sent {
            let mut st = self.st.borrow_mut();
            st.handle(now, from.into(), None, 0, &mut data.to_vec(), None);
            goes_out(&mut st)
        }

        fn turns(&self, now: Instant) -> (strangers::Sent, Option<Instant>) {
            let mut st = self.st.borrow_mut();
            let next = st.process(now);
            (
                goes_out(&mut st),
                next.filter(|_| st.ep.slots().count() > 0),
            )
        }

        fn takes(&self, write: usize) -> Option<usize> {
            let h = strangers::at_once(self.accept())??;
            let mut st = self.st.borrow_mut();
            let conn = st.ep.conn(h);
            if let Some(id) = conn.open(stream::Dir::Uni).filter(|_| write > 0) {
                conn.write(id, vec![3; write].into());
            }
            st.mark(h);
            Some(h)
        }

        fn drops(&self, now: Instant, h: usize) {
            let mut st = self.st.borrow_mut();
            st.ep.conn(h).close(now, 0, "");
            st.conn(h).refs -= 1;
            st.mark(h);
        }

        fn holds(&self) -> [usize; 2] {
            let st = self.st.borrow();
            [st.ep.unaccepted(), st.ep.slots().count()]
        }

        fn late(&self, now: Instant) -> Option<(Instant, String)> {
            let ep = &mut self.st.borrow_mut().ep;
            let slots: Vec<_> = ep.slots().collect();
            let due = slots.into_iter().map(|i| (ep.conn(i).next_timeout(), i));
            let first = due.filter_map(|(at, i)| Some((at?, i))).min()?;
            (first.0 <= now).then(|| (first.0, ep.conn(first.1).describe()))
        }

        fn audit(&self) -> Result<(), String> {
            let ep = &mut self.st.borrow_mut().ep;
            ep.audit()?;
            for i in ep.slots().collect::<Vec<_>>() {
                ep.conn(i).audit()?;
            }
            if ep.slots().count() == 0 {
                ep.audit_empty()?;
            }
            Ok(())
        }
    }

    fn goes_out(st: &mut State) -> strangers::Sent {
        let mut out = Vec::new();
        for s in std::mem::take(&mut st.sends) {
            let size = if s.segment > 0 { s.segment } else { MAX_UDP };
            out.extend(s.data.chunks(size).map(|d| (s.to.addr(), d.to_vec())));
        }
        out
    }

    /// What the server does for clients it does not know yet, and what they
    /// can have it do.
    #[test]
    fn strangers_get_no_more_than_they_should() {
        strangers::play(false, |sc| {
            let sh = bind("127.0.0.1:0".parse().unwrap(), Some(sc)).unwrap();
            sh.st.borrow_mut().ep.bound(strangers::PLACES);
            sh
        });
    }

    /// Over UDP, end to end: a connection nobody uses is put away, with keys
    /// of ours or of the application's own TLS configuration, and either
    /// side brings it back. A configuration of ours makes the keys so that
    /// they can be put away too, in a process that chose this engine.
    #[test]
    fn a_silent_connection_is_put_away_and_either_side_brings_it_back() {
        let native = crate::engine::native().unwrap();
        if !native {
            let name = "a_silent_connection_is_put_away_and_either_side_brings_it_back";
            let name = format!("{}::{name}", module_path!().split_once("::").unwrap().1);
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([&name, "--exact", "--nocapture"])
                .env("GIONG_QUIC_ENGINE", "native")
                .output()
                .unwrap();
            let said = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success() && said.contains("1 passed"), "{said}");
        }
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let (pem, key) = (cert.cert.pem(), cert.key_pair.serialize_pem());
        let ours = ServerConfig::from_pem(pem.as_bytes(), key.as_bytes())
            .unwrap()
            .alpn(&[b"t"]);
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der());
        let provider = crate::config::ring_provider();
        let mut tls = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert.cert.der().clone()], key.into())
            .unwrap();
        tls.alpn_protocols = vec![b"t".to_vec()];
        let theirs = ServerConfig::new(tls).unwrap();
        let client = ClientConfig::with_root_pem(pem.as_bytes())
            .unwrap()
            .alpn(&[b"t"]);

        giong::block_on(async {
            for (server, away) in [(ours, native), (theirs, false)] {
                let at_rest = |shared: Rc<Shared>, h: usize| async move {
                    for _ in 0..2000 {
                        if shared.st.borrow().ep.is_resting(h) {
                            return;
                        }
                        giong::time::sleep(Duration::from_millis(5)).await;
                    }
                    panic!("never put away");
                };
                let listener = bind("127.0.0.1:0".parse().unwrap(), Some(&server)).unwrap();
                let to = listener.local_addr().unwrap();
                let ep = bind("127.0.0.1:0".parse().unwrap(), None).unwrap();
                // Each with a stream the client opened.
                let mut conns = Vec::new();
                for _ in 0..3 {
                    let c = ep.connect(&client, to, "localhost", false).await.unwrap();
                    let s = listener.accept().await.unwrap();
                    listener.handshake(s).await.unwrap();
                    let up = ep.stream(c, true, Dir::Bi).await.unwrap();
                    ep.write(c, up, b"hello").await.unwrap();
                    let down = listener.stream(s, false, Dir::Bi).await.unwrap();
                    let read = listener.read(s, down).await.unwrap();
                    assert_eq!(read.as_deref(), Some(&b"hello"[..]));
                    conns.push((c, up, s, down));
                }
                // A task waits on the second, which rests all the same.
                let (_, _, s, down) = conns[1];
                let reading = listener.clone();
                let reader = giong::spawn(async move { reading.read(s, down).await });
                for &(_, _, s, _) in &conns {
                    at_rest(listener.clone(), s).await;
                    assert_eq!(listener.st.borrow().ep.keys_away(s), away);
                }

                // A timer from before its last datagram is over without it.
                {
                    let mut st = listener.st.borrow_mut();
                    let (_, _, s, _) = conns[0];
                    let (now, ends) = (Instant::now(), st.ep.next_timeout(s).unwrap());
                    st.conn(s).armed = Some(now);
                    st.timers.push(Reverse((now, s)));
                    st.process(now);
                    assert!(st.ep.is_resting(s), "woken for nothing");
                    assert_eq!(st.conn(s).armed, Some(ends));
                }

                // The application writes to a connection at rest.
                let (c, up, s, down) = conns[0];
                listener.write(s, down, b"news").await.unwrap();
                let read = ep.read(c, up).await.unwrap();
                assert_eq!(read.as_deref(), Some(&b"news"[..]));

                // The peer's bytes wake one, and the task that waits.
                let (c, up, ..) = conns[1];
                ep.write(c, up, b"again").await.unwrap();
                let read = reader.await.unwrap().unwrap();
                assert_eq!(read.as_deref(), Some(&b"again"[..]));

                // The application closes it, and the client hears of it.
                let (c, up, s, _) = conns[2];
                listener.close_conn(s, 7, b"bye");
                let ended = giong::time::timeout(Duration::from_secs(5), ep.read(c, up));
                let e = ended.await.expect("the close was sent").unwrap_err();
                assert!(e.to_string().contains("bye"), "{e}");
            }
        });
    }
}
