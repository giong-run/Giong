//! The quinn-proto engine behind the public API.
//!
//! One endpoint per giong worker: a driver task owns the socket and runs
//! quinn-proto; connection and stream handles reach the state through an
//! `Rc<RefCell<..>>`. Everything stays on the worker that made it, so there
//! is no lock or channel anywhere (quinn on Tokio has a mutex per
//! connection and channels between endpoint and connections). The only
//! atomics are the flags of [`Closable`], which quinn-proto requires to be
//! `Send`; only its own worker touches them.

use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, VecDeque};
use std::future::{poll_fn, Future};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::pin;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Poll, Waker};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use giong::companion::{kept_waker, Kept};
use giong::net::{Heard, HeardFrom, SendOptions, UdpSocket};
use quinn_proto::{
    ConnectionError, ConnectionHandle, DatagramEvent, Dir, EcnCodepoint, EndpointConfig,
    EndpointEvent, Event, ReadError, StreamEvent, StreamId, TransportError, TransportErrorCode,
    WriteError,
};

use crate::common::{
    add_waker, datagrams, made, room_to_receive, sent, wake_all, IfPanics, Line, Past, Refused,
    Tokens, Waiters, ANSWERS_WAITING, SHORT_ANSWER,
};
use crate::config::ClientConfig;
use crate::depth::Depth;
use crate::engine::{quietly, wake, Bound, Driven, Engine, Sid};
use crate::error;
use crate::native::cid::Home;
use crate::native::waiting::{Stage, Waiting, HANDSHAKE_TIMEOUT};
use crate::route::{self, Door, Forwarded, Member};

/// Datagrams quinn-proto may put in one GSO send. quinn uses 10.
const GSO_SEGMENTS: usize = 10;
/// Datagrams handled before the driver runs connections again.
const RECV_BATCH: usize = 64;
/// Connections a server endpoint holds that the application has not taken
/// with `accept` yet, handshakes included. More are refused
/// (CONNECTION_REFUSED), so that a flood of handshakes, or an application
/// that stopped accepting (`max_connections` reached), cannot make the
/// endpoint hold connections without bound. Before that, one of them may
/// have to make room ([`Waiting::gives_way`]).
const MAX_UNACCEPTED: usize = 1024;
/// Past this many connections not yet accepted, a client whose address is
/// not validated gets a Retry (RFC 9000, section 8.1.2) before it costs a
/// connection: a flood of Initials from forged addresses, which never see
/// the Retry, then holds at most this many of the `MAX_UNACCEPTED`.
const RETRY_ABOVE: usize = 64;

pub(crate) struct Shared {
    /// The address it is bound to.
    at: SocketAddr,
    server: Option<Rc<Server>>,
    /// A server endpoint's, to close.
    door: Option<Door>,
    st: RefCell<State>,
    /// The driver has it; here for the tests.
    #[cfg(test)]
    sock: std::rc::Weak<UdpSocket>,
}

/// What makes an endpoint a server.
struct Server {
    config: crate::ServerConfig,
    /// With the grants of `config`, for the endpoint of a new driver as for
    /// that of the first.
    proto: Kept<Arc<quinn_proto::ServerConfig>>,
}

#[derive(Default)]
struct Wakers {
    read: Option<Waker>,
    write: Option<Waker>,
    /// The handles of the stream still held: two for a bidirectional
    /// stream, one for a unidirectional one. The entry goes with the last.
    halves: u8,
    /// The code the peer reset the stream with, for a reader that asks
    /// again: quinn-proto tells it once, and then the end of the stream.
    reset: Option<u64>,
    /// The code the peer stopped the stream with, once `finish` was refused
    /// for it or this side reset it: the reset ends the stream for
    /// quinn-proto.
    stopped: Option<u64>,
    /// The sending half was finished or reset by this side.
    sent: bool,
}

struct Conn {
    /// With the grants of its configuration, whose code the driver runs for
    /// the handshake and for each packet, and drops with the connection.
    c: Kept<quinn_proto::Connection>,
    /// The address it began from. The one its last packet came from may be
    /// forged.
    from: IpAddr,
    /// The last address the peer has answered from, which quinn-proto's
    /// may not be (see [`Conn::sent`]). The first one, until the handshake
    /// is over, may be forged.
    at: SocketAddr,
    /// The PATH_RESPONSEs that had come by then, whatever they answered.
    answers: u64,
    /// quinn-proto took another address for the peer's since the last turn.
    moved: bool,
    /// The peer was told that it is closed.
    said: bool,
    /// When the last of the moves is forgotten that nothing has proven: a
    /// second for each (see [`Conn::comes_from`]).
    unproven: Option<Instant>,
    /// The bytes that came from quinn-proto's address for the peer since it
    /// took that one, and those that went there before anybody had answered
    /// from there (see [`Conn::held`]).
    came: usize,
    went: usize,
    /// Where datagrams came from that did not move the peer there, each
    /// large enough for an answer to a PATH_CHALLENGE in it.
    asked: Vec<SocketAddr>,
    /// The name quinn-proto has for it. It gives the name to a new
    /// connection as soon as this one has drained, which can be before
    /// the last handle to this one is dropped: handles are slots of
    /// `State::conns` instead, which are only reused without handles.
    ch: ConnectionHandle,
    connected: bool,
    lost: Option<ConnectionError>,
    /// Waiting for the handshake, a stream to accept or one to open.
    waiters: Waiters,
    /// Waiting for a unidirectional stream of the peer. Apart from the
    /// others, so that a request does not wake who reads control streams.
    uni_waiters: Waiters,
    streams: HashMap<StreamId, Wakers>,
    /// Live handles (the `Connection` and its streams).
    refs: usize,
    dirty: bool,
    /// In `State::line`.
    in_line: bool,
    /// Server side: handed to `accept` once connected.
    incoming: bool,
    /// Handed to `accept` already (a server endpoint with early data hands
    /// a connection over before its handshake ends).
    handed: bool,
    /// In `State::accepted`, which holds a reference to it, waiting for the
    /// application to accept it.
    queued: bool,
    /// Client: the connection started with 0-RTT keys. Server: the
    /// endpoint accepts early data.
    early: bool,
    /// Server: bidirectional streams the peer opened before the handshake
    /// ended, so in 0-RTT data, taken ahead of `accept_bi` to remember it.
    early_bi: VecDeque<StreamId>,
    /// What its congestion controllers are told (see [`Closable`]).
    told: Arc<Told>,
    /// Server: the peer opened a stream in 0-RTT data.
    saw_early: bool,
    /// Server: when the client must be done with its handshake, until it
    /// is. Then, once the connection is closed and nobody has a handle to
    /// it: when it goes (see [`Conn::lingers`]).
    ends_by: Option<Instant>,
    /// Closed by this side without a hand to hold it: it goes with its
    /// CONNECTION_CLOSE, not after quinn-proto's closing period, in which a
    /// client that opens one after another would pile them up.
    given_up: bool,
    /// The deadline of this connection's live entry in `State::timers`.
    armed: Option<Instant>,
    /// Sending halves neither finished nor reset, of the streams handed out
    /// (but for those of refused early data) and of those waiting in
    /// `early_bi`: quinn-proto counts those among its streams that may have
    /// unacknowledged data, with the finished and reset ones not yet
    /// acknowledged.
    sending: usize,
    /// Waiting for every finished or reset stream to be acknowledged.
    flushed: Waiters,
    /// Server: where its datagrams came from.
    heard: HeardFrom,
    /// Waiting for the acknowledgement of a stream this side reset, which
    /// quinn-proto gives no event for: woken each time the connection is
    /// driven, to look again.
    resets: Waiters,
}

/// Send buffers kept for reuse once their send is done; more are freed.
const SPARE_MAX: usize = 64;

/// Moves a peer may make without an answer from where it went.
const MOVES_UNPROVEN: u32 = 8;
/// How long each counts.
const A_MOVE: Duration = Duration::from_secs(1);
/// quinn-proto keeps as many PATH_CHALLENGEs to answer.
const ASKED_MAX: usize = 16;
/// The size of the datagrams quinn-proto has PATH_RESPONSEs in.
const ANSWER: usize = 1200;

/// quinn-proto's name for the stream a handle knows.
fn qid(s: Sid) -> StreamId {
    StreamId::from(quinn_proto::VarInt::from_u64(s.id).expect("a stream ID quinn-proto gave"))
}

impl Conn {
    /// If quinn-proto's address for the peer is not [`Conn::at`], and a
    /// PATH_RESPONSE has come since that was set: the PATH_CHALLENGEs and
    /// MTU probes sent so far.
    fn moving(&self) -> Option<(u64, u64)> {
        if self.c.remote_address() == self.at {
            return None;
        }
        let s = self.c.stats();
        (s.frame_rx.path_response > self.answers)
            .then_some((s.frame_tx.path_challenge, s.path.sent_plpmtud_probes))
    }

    /// After a datagram to `to` was made, with what [`Conn::moving`] said
    /// before it. quinn-proto takes any source address for the peer's at
    /// once, though anyone can write any on a packet (RFC 9000, 9.3), and
    /// does not say when the peer has answered from there. But until then
    /// it puts a PATH_CHALLENGE into every packet it sends there. The
    /// exceptions are told apart here: an MTU probe, the end of a closed
    /// connection, and the answer to a PATH_CHALLENGE from yet another
    /// address, which goes to that one. There is always room for it: what
    /// comes before it, with an ACK of all 64 ranges, is under 1,130 bytes,
    /// and a packet has 1,184 or more.
    ///
    /// The peer may have moved on by then. quinn-proto sends a
    /// PATH_CHALLENGE to the address it left, too, if the peer had answered
    /// from there, and to no other.
    ///
    /// That a PATH_RESPONSE has come from the peer since the address was
    /// last set proves nothing by itself, since it may answer nothing. It
    /// is asked for all the same: nobody is found to have answered who has
    /// sent no answer, should quinn-proto ever leave out a challenge.
    fn sent(&mut self, before: Option<(u64, u64)>, to: SocketAddr) {
        let Some((challenges, _)) = before else {
            return;
        };
        let answered = if to == self.c.remote_address() {
            before == self.moving() && !self.c.is_closed()
        } else {
            to != self.at && self.c.stats().frame_tx.path_challenge > challenges
        };
        if answered {
            self.at = to;
            self.answers = self.c.stats().frame_rx.path_response;
            self.unproven = self.unproven.and_then(|at| at.checked_sub(A_MOVE));
        }
    }

    /// The bytes the pacer would have let go in the time the connection
    /// `waited` for the socket. It counts from when it was asked last, and
    /// no more than ten datagrams or two milliseconds: a connection it holds
    /// back, and then the socket, would get no further than that each time
    /// there is room.
    fn due(&self, waited: Duration) -> u64 {
        let window = self.c.congestion_state().window();
        let rtt = self.c.rtt().as_nanos().max(1);
        let due = u128::from(window) * 5 / 4 * waited.as_nanos() / rtt;
        due.min(window.into()) as u64
    }

    /// The address quinn-proto is told a datagram from `from` came from, if
    /// it gets it at all. It follows the peer there: it sends a datagram of
    /// at least 1,200 bytes, 1,452 with much to send, to each address the
    /// peer seems to have moved to, for as little as 33 that came from there
    /// (RFC 9000, 8.1, allows three times those), and remembers it until the
    /// peer acknowledges something newer. A client with a connection of its
    /// own could so have any address flooded, or the server's memory filled,
    /// with one small packet after another that names a new source.
    ///
    /// So a peer moves to eight addresses in a row that it does not answer
    /// from, and to one more each second. Past that a datagram from
    /// anywhere but the address it has now or the last it has answered from
    /// is read as if from the one it has. It is no less the peer's, and one
    /// behind something that sends its packets out by several addresses in
    /// turns would lose most of them. It counts for nothing in
    /// [`Conn::held`], and an answer to a PATH_CHALLENGE proves the address
    /// that was asked, wherever it came from (RFC 9000, 8.2.3).
    ///
    /// And one that is elsewhere does not move to a loopback address: what
    /// goes there is for a program on this machine (RFC 9000, 21.5.6).
    ///
    /// Before the end of the handshake nobody moves. quinn-proto reads
    /// nothing from elsewhere then, but counts it, and sends three times as
    /// much to the first address, which nothing has proven.
    fn comes_from(&self, from: SocketAddr, now: Instant) -> Option<SocketAddr> {
        let has = self.c.remote_address();
        if self.c.is_handshaking() || self.c.is_closed() && !self.connected {
            return (from == has).then_some(from);
        }
        let here = |a: SocketAddr| a.ip().to_canonical().is_loopback();
        if here(from) && !here(self.at) {
            return None;
        }
        let moves = from == self.at || self.stays_until().is_none_or(|at| at <= now);
        Some(if moves { from } else { has })
    }

    /// Until when it moves no more than back to [`Conn::at`].
    fn stays_until(&self) -> Option<Instant> {
        self.unproven?.checked_sub((MOVES_UNPROVEN - 1) * A_MOVE)
    }

    /// After a datagram of `size` bytes from `from`, which came while
    /// quinn-proto had the peer at `was`.
    fn followed(&mut self, was: SocketAddr, from: SocketAddr, size: usize, now: Instant) {
        let to = self.c.remote_address();
        if to != was {
            self.moved = true;
            (self.came, self.went) = (0, 0);
            if to != self.at {
                self.unproven = Some(self.unproven.map_or(now, |at| at.max(now)) + A_MOVE);
            }
        }
        if from == to {
            self.came = self.came.saturating_add(size);
        } else if from != self.at && 3 * size >= ANSWER && !self.asked.contains(&from) {
            if self.asked.len() == ASKED_MAX {
                self.asked.remove(0);
            }
            self.asked.push(from);
        }
    }

    /// Where the peer has not answered from yet, nothing more goes once
    /// three times what came from there went there (RFC 9000, 8.1).
    /// quinn-proto has the same limit, but raises it with every datagram
    /// that names the connection, wherever that came from, and has MTU
    /// probes go in spite of it. It is not asked for what may not go: it
    /// would take that for lost.
    fn held(&self) -> bool {
        self.went > 0 && self.went >= self.came.saturating_mul(3)
    }

    /// Whether a datagram of `size` bytes goes to `to`, once [`Conn::sent`]
    /// has seen it. The answer to a PATH_CHALLENGE from elsewhere has 1,200
    /// bytes, for as little as 35 that came from there; it goes if there
    /// were 400, as in the datagram of a client that keeps to RFC 9000
    /// (8.2.1) there are.
    fn may_go(&mut self, to: SocketAddr, size: usize) -> bool {
        if to == self.at {
            return true;
        }
        if to == self.c.remote_address() {
            let goes = !self.held();
            if goes {
                self.went += size;
            }
            return goes;
        }
        let asked = self.asked.iter().position(|&a| a == to);
        asked.is_some_and(|i| self.asked.swap_remove(i) == to)
    }

    /// How long it stays once it is closed and without a handle, to answer
    /// what still comes with its CONNECTION_CLOSE. quinn-proto keeps it for
    /// three probe timeouts (RFC 9000, 10.2), and with it all that it had to
    /// send. But the peer says how long its acknowledgements may take, which
    /// is in the probe timeout: a client that asked for much and closed had
    /// it kept for up to 49 seconds. What comes later gets a stateless
    /// reset.
    fn lingers(&self) -> Duration {
        (6 * self.c.rtt()).clamp(Duration::from_secs(1), Duration::from_secs(5))
    }

    /// The packets quinn-proto waits for an answer to, or once did.
    fn counted(&self) -> u64 {
        self.c.stats().path.sent_packets
    }

    /// Which path it is on, by its congestion controller: each has its own.
    fn path(&self) -> *const () {
        std::ptr::from_ref(self.c.congestion_state()).cast()
    }

    /// Every stream this side finished or reset is acknowledged (or the
    /// connection is over).
    fn is_flushed(&mut self) -> bool {
        self.lost.is_some() || self.c.plain().streams().send_streams() <= self.sending
    }

    /// A stream of the early data the server refused. The TLS session is
    /// asked: quinn-proto lets go of the streams before it says so, and the
    /// driver may panic between the two. A stream that is gone passes for read
    /// to its end and acknowledged.
    fn stale(&self, s: Sid) -> bool {
        let tls = self.c.crypto_session();
        s.early && !tls.is_handshaking() && tls.early_data_accepted() == Some(false)
    }

    /// Server: takes the bidirectional streams that the datagram just
    /// handled opened, when it came before the end of the handshake.
    fn take_early(&mut self, handshaking: bool) {
        // Without 0-RTT keys nothing came in early data.
        if self.incoming && self.early && handshaking && self.c.has_0rtt() {
            while let Some(id) = self.c.plain().streams().accept(Dir::Bi) {
                self.early_bi.push_back(id);
                // quinn-proto counts it from now on, handle or not.
                self.sending += 1;
                self.saw_early = true;
                wake_all(&mut self.waiters);
            }
        }
    }
}

struct Send {
    data: Vec<u8>,
    to: Heard,
    segment: usize,
    ecn: u8,
    /// The local address to send from: the one the peer sent to, on a
    /// wildcard bind (quinn-proto's `Transmit::src_ip`).
    src: Option<IpAddr>,
    /// It does not wait behind the others (see [`Past`]).
    past: bool,
}

struct State {
    /// With the grants of the server's configuration, whose code it runs for
    /// each client that asks and drops with itself; a client's have those of
    /// whoever made the endpoint.
    ep: Kept<quinn_proto::Endpoint>,
    conns: Vec<Option<Conn>>,
    /// The slot in `conns` of the connection quinn-proto knows by each
    /// of its handles.
    slots: Vec<usize>,
    /// Empty slots of `conns`.
    free: Vec<usize>,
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
    /// Incoming connections the application has not taken yet, or took
    /// (0-RTT) before their handshake is done. Those clients' addresses
    /// are not validated yet: a recorded 0-RTT flight replayed from
    /// spoofed addresses would otherwise take connections without a limit.
    unaccepted: Waiting,
    /// How many there may be: [`MAX_UNACCEPTED`].
    places: usize,
    /// New clients that came while this endpoint is closed, for the driver
    /// to pass on to an open one.
    late: Vec<Forwarded>,
    /// There is none: they are refused.
    refuses: bool,
    /// The last of [`Conn::stays_until`]: before that a datagram may have to
    /// be handed to quinn-proto a second time.
    stays: Option<Instant>,
    /// Server: the TLS configuration accepts early data.
    early_data: bool,
    scratch: Vec<u8>,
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
    /// When connections next want `handle_timeout`, earliest first, by
    /// slot. A wake of the driver then costs what the connections it
    /// touches cost, not a look at every connection the endpoint holds:
    /// with 3,000 idle connections on one worker, two scans of them per
    /// wake made a stream round trip 30 times as expensive.
    ///
    /// An entry is live while its connection's `armed` names its
    /// deadline; others are left behind when a deadline moves, and are
    /// skipped when they come up (see [`State::arm`]).
    timers: BinaryHeap<Reverse<(Instant, usize)>>,
}

impl Conn {
    /// The connection is over: whoever waits on it or on one of its
    /// streams is told so. The first reason stays.
    fn lose(&mut self, reason: ConnectionError) {
        if self.lost.is_none() {
            self.lost = Some(reason);
        }
        self.told.closing.store(true, Ordering::Relaxed);
        wake_all(&mut self.waiters);
        wake_all(&mut self.uni_waiters);
        wake_all(&mut self.flushed);
        wake_all(&mut self.resets);
        for w in self.streams.values_mut() {
            if let Some(w) = w.read.take() {
                wake(w);
            }
            if let Some(w) = w.write.take() {
                wake(w);
            }
        }
    }
}

/// Has the peer told of the places its streams left. quinn-proto waits
/// until they are more than an eighth of all, which a peer with most of
/// its streams open for long may never see: at its limit it would wait
/// for good for the few that are free.
pub(crate) fn tell_places(c: &mut quinn_proto::Connection) {
    for dir in [Dir::Bi, Dir::Uni] {
        let max = c.max_concurrent_streams(dir);
        if max >= 8 && c.streams().remote_open_streams(dir) + max / 8 >= max {
            let max = quinn_proto::VarInt::from_u64(max).expect("a limit of ours");
            // With a limit of one any place is worth telling. It takes
            // back none, and the limit is what it was before one closes.
            c.set_max_concurrent_streams(dir, 1u32.into());
            c.set_max_concurrent_streams(dir, max);
        }
    }
}

/// Gives a server connection to `accept`, or closes it when the endpoint is
/// closed and no one will accept it.
fn hand_over(
    conn: &mut Conn,
    i: usize,
    closed: bool,
    accepted: &mut VecDeque<usize>,
    accept_wakers: &mut Waiters,
    now: Instant,
) {
    if closed {
        conn.c.plain().close(now, 0u32.into(), Bytes::new());
        conn.told.closing.store(true, Ordering::Relaxed);
        return;
    }
    conn.handed = true;
    conn.queued = true;
    conn.refs += 1;
    accepted.push_back(i);
    wake_all(accept_wakers);
}

impl Conn {
    /// The code the peer stopped a stream of this side with, if it has;
    /// `Err` where the stream is over and nothing of it owed any more.
    fn stopped(&mut self, s: Sid) -> Result<Option<u64>, quinn_proto::ClosedStream> {
        if let Some(code) = self.streams.get(&qid(s)).and_then(|w| w.stopped) {
            return Ok(Some(code));
        }
        let code = self.c.plain().send_stream(qid(s)).stopped()?;
        Ok(code.map(|c| c.into_inner()))
    }

    /// Why nothing more can be sent on a stream that is over.
    fn over(&self, s: Sid) -> io::Error {
        let stopped = self.streams.get(&qid(s)).and_then(|w| w.stopped);
        match (stopped, &self.lost) {
            (Some(code), _) => error::reset(code),
            (None, Some(e)) => error::lost(e),
            (None, None) => error::stream_closed(),
        }
    }
}

impl State {
    fn conn(&mut self, h: usize) -> &mut Conn {
        self.conns[h]
            .as_mut()
            .expect("a handle keeps its connection")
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
    fn free(&mut self, h: usize) {
        quietly(|| self.conns[h] = None);
    }

    /// Has the driver panic in its next turn: every connection is lost, and
    /// the endpoint goes on without them (see [`crate::engine::start`]).
    fn give_up_all(&mut self) {
        self.broken = true;
        self.mark(usize::MAX);
    }

    /// Takes a new connection in; gives its slot.
    fn insert(
        &mut self,
        ch: ConnectionHandle,
        c: Kept<quinn_proto::Connection>,
        incoming: Option<Instant>,
        early: bool,
        told: Arc<Told>,
    ) -> usize {
        let slot = self.free.pop().unwrap_or_else(|| {
            self.conns.push(None);
            self.conns.len() - 1
        });
        if let Some(now) = incoming {
            self.unaccepted.push(slot, now);
        }
        let ends_by = incoming.and_then(|now| now.checked_add(HANDSHAKE_TIMEOUT));
        let incoming = incoming.is_some();
        if self.slots.len() <= ch.0 {
            self.slots.resize(ch.0 + 1, usize::MAX);
        }
        self.slots[ch.0] = slot;
        self.conns[slot] = Some(Conn {
            from: c.remote_address().ip(),
            at: c.remote_address(),
            answers: 0,
            moved: false,
            said: false,
            unproven: None,
            came: 0,
            went: 0,
            asked: Vec::new(),
            c,
            ch,
            connected: false,
            lost: None,
            waiters: Waiters::default(),
            uni_waiters: Waiters::default(),
            streams: HashMap::new(),
            refs: usize::from(!incoming),
            dirty: false,
            in_line: false,
            incoming,
            handed: false,
            queued: false,
            early,
            early_bi: VecDeque::new(),
            told,
            saw_early: false,
            ends_by,
            given_up: false,
            armed: None,
            sending: 0,
            flushed: Waiters::default(),
            heard: HeardFrom::default(),
            resets: Waiters::default(),
        });
        if let Some(c) = &mut self.conns[slot] {
            // The first datagram may hold 0-RTT packets after the Initial.
            c.take_early(true);
        }
        self.mark(slot);
        slot
    }

    /// An answer to a datagram that came from `from`.
    fn out(&mut self, t: &quinn_proto::Transmit, data: &[u8], from: Heard) {
        debug_assert_eq!(t.destination, from.addr());
        if self.waiting.len() >= ANSWERS_WAITING {
            return;
        }
        let mut v = self.spare.pop().unwrap_or_default();
        v.extend_from_slice(data);
        self.sends.push(Send {
            data: v,
            to: from,
            segment: 0,
            ecn: 0,
            src: t.src_ip,
            past: false,
        });
    }

    fn handle(
        &mut self,
        now: Instant,
        from: Heard,
        local: Option<IpAddr>,
        ecn: u8,
        mut data: BytesMut,
        seg: Option<usize>,
    ) {
        let seg = seg.unwrap_or(data.len()).max(1);
        let ecn = EcnCodepoint::from_bits(ecn);
        while !data.is_empty() {
            let mut one = data.split_to(seg.min(data.len()));
            // With early data on, the 1-RTT packets that follow the
            // client's Finished in one datagram are handled apart, after
            // the handshake has ended, so that their streams do not count
            // as opened in 0-RTT data.
            let rest = if self.early_data {
                handshake_end(&one).map(|end| one.split_off(end))
            } else {
                None
            };
            self.handle_one(now, from, local, ecn, one);
            if let Some(rest) = rest {
                self.handle_one(now, from, local, ecn, rest);
            }
        }
    }

    fn handle_one(
        &mut self,
        now: Instant,
        from: Heard,
        local: Option<IpAddr>,
        ecn: Option<EcnCodepoint>,
        one: BytesMut,
    ) {
        {
            self.scratch.clear();
            let size = one.len();
            // Closed: what a new client sends is kept as it came, for an
            // endpoint that is open.
            let ty = one.first().copied().unwrap_or(0);
            let copy = (self.closed && !self.refuses && ty & 0x80 != 0).then(|| one.clone());
            let again = self.stays.is_some_and(|until| now < until);
            let again = again.then(|| one.clone());
            let scratch = &mut self.scratch;
            let handle = |ep: &mut quinn_proto::Endpoint| {
                ep.handle(now, from.addr(), local, ecn, one, scratch)
            };
            let event = self.ep.with(handle);
            let event = match (event, copy) {
                (Some(DatagramEvent::NewConnection(inc)), Some(data)) => {
                    self.ep.with(|ep| ep.ignore(inc));
                    return self.turn_away(data, from, local, ecn);
                }
                // The 0-RTT packets after its Initial: no connection here
                // took them.
                (None, Some(data)) if ty & 0xb0 == 0x90 => {
                    return self.turn_away(data, from, local, ecn);
                }
                (event, _) => event,
            };
            match event {
                Some(DatagramEvent::NewConnection(inc)) => {
                    self.scratch.clear();
                    let pending = self.unaccepted.len();
                    let unproven = pending >= RETRY_ABOVE && !inc.remote_address_validated();
                    // Whose place it gets when there is none: only once its
                    // address is known to be its own.
                    let gives_way = (pending >= self.places && !unproven)
                        .then(|| self.gives_way(now, inc.remote_address()))
                        .flatten();
                    let full = pending >= self.places && !unproven && gives_way.is_none();
                    // A closed endpoint, still draining its connections,
                    // refuses at once rather than leave the client to its
                    // timeout.
                    let scratch = &mut self.scratch;
                    let answer = if self.closed || full {
                        Some(self.ep.with(|ep| ep.refuse(inc, scratch)))
                    } else if unproven {
                        self.ep.with(|ep| match ep.retry(inc, scratch) {
                            Ok(t) => Some(t),
                            Err(e) => {
                                ep.ignore(e.into_incoming());
                                None
                            }
                        })
                    } else {
                        let told = Arc::<Told>::default();
                        // Only the answer to send is kept of a refusal.
                        let accept = |ep: &mut quinn_proto::Endpoint| {
                            ep.accept(inc, now, scratch, None).map_err(|e| e.response)
                        };
                        let accepted = Closable::building_for(&told, || self.ep.with(accept));
                        match accepted {
                            Ok((ch, c)) => {
                                let early = self.early_data;
                                let c = self.ep.beside(c);
                                let i = self.insert(ch, c, Some(now), early, told);
                                let c = self.conn(i);
                                c.heard
                                    .add(from, || (Some(c.c.remote_address()), Some(c.at)));
                                if let Some(old) = gives_way {
                                    self.give_up(old, now, "too many clients at once");
                                }
                                None
                            }
                            Err(response) => response,
                        }
                    };
                    if let Some(t) = answer {
                        let d = std::mem::take(&mut self.scratch);
                        self.out(&t, &d[..t.size], from);
                        self.scratch = d;
                    }
                }
                Some(DatagramEvent::ConnectionEvent(ch, ev)) => {
                    let slot = self.slots.get(ch.0).copied().unwrap_or(usize::MAX);
                    if let Some(Some(c)) = self.conns.get(slot) {
                        if c.ch == ch && c.dirty && c.lost.is_none() && c.c.is_closed() {
                            // It ended with a datagram of this batch, and
                            // has not said why yet. quinn-proto keeps one
                            // reason, the latest: the stateless reset behind
                            // a close would hide the peer's code.
                            self.process_one(slot, now);
                        }
                    }
                    if let Some(Some(c)) = self.conns.get_mut(slot) {
                        let at = c.comes_from(from.addr(), now).filter(|_| c.ch == ch);
                        let ev = match (at, again) {
                            (Some(at), _) if at == from.addr() => Some(ev),
                            // The event has the address it was made with.
                            (Some(at), Some(one)) => {
                                let scratch = &mut self.scratch;
                                let handle = |ep: &mut quinn_proto::Endpoint| {
                                    ep.handle(now, at, local, ecn, one, scratch)
                                };
                                match self.ep.with(handle) {
                                    Some(DatagramEvent::ConnectionEvent(_, ev)) => Some(ev),
                                    _ => None,
                                }
                            }
                            _ => None,
                        };
                        if let Some(ev) = ev {
                            let handshaking = c.c.is_handshaking();
                            let was = c.c.remote_address();
                            let told = c.told.clone();
                            Closable::building_for(&told, || c.c.with(|c| c.handle_event(ev)));
                            c.followed(was, from.addr(), size, now);
                            if c.incoming {
                                c.heard
                                    .add(from, || (Some(c.c.remote_address()), Some(c.at)));
                            }
                            self.stays = self.stays.max(c.stays_until());
                            c.take_early(handshaking);
                            if c.c.is_closed() {
                                // The next datagram may need its place.
                                self.unaccepted.over(slot);
                            }
                            self.mark(slot);
                        }
                    }
                }
                Some(DatagramEvent::Response(t)) => {
                    let d = std::mem::take(&mut self.scratch);
                    self.out(&t, &d[..t.size], from);
                    self.scratch = d;
                }
                None => {}
            }
        }
    }

    /// Has the driver pass on a datagram of a client that this endpoint,
    /// which is closed, has no connection with.
    fn turn_away(
        &mut self,
        data: BytesMut,
        from: Heard,
        local: Option<IpAddr>,
        ecn: Option<EcnCodepoint>,
    ) {
        self.late.push(Forwarded {
            data,
            from,
            ecn: ecn.map_or(0, |e| e as u8),
            segment: None,
            local,
        });
        self.mark(usize::MAX);
    }

    /// The connection that makes room for a client at `from`.
    #[cold]
    fn gives_way(&mut self, now: Instant, from: SocketAddr) -> Option<usize> {
        self.unaccepted.gives_way(now, from.ip(), |i| {
            let c = self.conns[i].as_ref()?;
            // Asked of the connection: what this batch of datagrams did
            // to it is not among its events here yet.
            let stage = if c.lost.is_some() || c.c.is_closed() {
                Stage::Over
            } else if c.c.is_handshaking() {
                Stage::Handshake
            } else {
                Stage::Done
            };
            Some((stage, c.from))
        })
    }

    /// Ends a server connection the application has not taken, or whose
    /// handshake is not done.
    #[cold]
    fn give_up(&mut self, i: usize, now: Instant, why: &'static str) {
        let Some(c) = self.conns[i].as_mut() else {
            return;
        };
        self.unaccepted.remove(i);
        c.ends_by = None;
        c.c.plain()
            .close(now, 0u32.into(), Bytes::from_static(why.as_bytes()));
        // With early data the application may have it.
        c.lose(ConnectionError::TimedOut);
        c.given_up = true;
        self.mark(i);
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
        #[cfg(test)]
        tests::TURNS.with(|n| n.set(n.get() + 1));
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
                // Left behind by a deadline that moved, or by the slot's
                // previous connection.
                continue;
            }
            c.armed = None;
            if c.ends_by.is_some_and(|t| t <= now) {
                if c.c.is_handshaking() || c.c.is_closed() {
                    // A close that went before keeps its reason.
                    self.give_up(i, now, "the handshake took too long");
                    continue;
                }
                // Done, by a datagram that just came.
                c.ends_by = None;
            }
            if c.dirty && (c.moved || c.told.closing.load(Ordering::Relaxed)) {
                // Closed since the last turn: the peer is told first. The
                // timers may be over already, after a turn that was long in
                // coming, and with them the connection. They come up again
                // at once.
                //
                // On a new path since then: what goes out there first sets
                // the timer for lost packets anew. It was set for the old
                // path's, which quinn-proto no longer counts: a debug
                // assertion of its fails when it goes off with none in
                // flight.
                self.process_one(i, now);
                continue;
            }
            #[cfg(test)]
            tests::LOOKS.with(|n| n.set(n.get() + 1));
            if c.c.plain().poll_timeout().is_some_and(|t| t <= now) {
                let told = c.told.clone();
                let path = c.path();
                Closable::building_for(&told, || c.c.with(|c| c.handle_timeout(now)));
                if c.path() != path {
                    // No answer from the new one, so it is back on the one
                    // before: a packet there sets that timer anew, too.
                    c.c.plain().ping();
                    c.moved = true;
                }
                self.mark(i);
            } else {
                // The deadline moved later since it was armed.
                self.arm(i);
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
                    let due = c.due(waited);
                    c.told.due.store(due, Ordering::Relaxed);
                }
                self.process_one(i, now);
                if let Some(c) = &self.conns[i] {
                    c.told.due.store(0, Ordering::Relaxed);
                }
            }
        }
        while let Some(i) = self.dirty.pop() {
            if let Some(c) = self.conns[i].as_ref().filter(|c| !c.in_line) {
                if c.told.rests.load(Ordering::Relaxed) {
                    c.told.burst.store(0, Ordering::Relaxed);
                }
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
        self.timers.peek().map(|&Reverse((at, _))| at)
    }

    /// Puts the deadline of the connection in slot `i` in `timers`, after
    /// anything that may have changed it: everything that touches a
    /// connection marks it, and [`process_one`](Self::process_one) arms
    /// it. A deadline later than the armed one waits for that entry to
    /// come up, which arms the connection again; so a busy connection
    /// leaves an entry behind only when its deadline comes earlier. The
    /// heap is rebuilt from the live entries when those left behind
    /// outnumber them.
    fn arm(&mut self, i: usize) {
        let Some(Some(c)) = self.conns.get_mut(i) else {
            return;
        };
        #[cfg(test)]
        tests::LOOKS.with(|n| n.set(n.get() + 1));
        let at = c.c.plain().poll_timeout().into_iter().chain(c.ends_by);
        let Some(at) = at.min() else {
            return;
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
            for c in self.line.iter().filter_map(|i| self.conns[i].as_ref()) {
                c.told.turned_away.store(true, Ordering::Relaxed);
            }
        }
    }

    fn process_one(&mut self, i: usize, now: Instant) {
        let Some(conn) = self.conns[i].as_mut() else {
            return;
        };
        let ch = conn.ch;
        conn.dirty = false;
        let mut moved = std::mem::take(&mut conn.moved);
        if !conn.flushed.is_empty() && conn.is_flushed() {
            wake_all(&mut conn.flushed);
        }
        if !conn.resets.is_empty() {
            wake_all(&mut conn.resets);
        }
        loop {
            let mut again = false;
            while let Some(ev) = conn.c.plain().poll_endpoint_events() {
                if let Some(cev) = self.ep.plain().handle_event(ch, ev) {
                    let told = conn.told.clone();
                    Closable::building_for(&told, || conn.c.with(|c| c.handle_event(cev)));
                    again = true;
                }
            }
            while let Some(ev) = conn.c.plain().poll() {
                match ev {
                    Event::HandshakeDataReady
                        if conn.incoming && conn.early && conn.c.has_0rtt() =>
                    {
                        // Early data on and taken: the application gets
                        // the connection now, to answer what came in 0-RTT.
                        // Without 0-RTT keys it waits for the handshake,
                        // so that a forged Initial never reaches it.
                        hand_over(
                            conn,
                            i,
                            self.closed,
                            &mut self.accepted,
                            &mut self.accept_wakers,
                            now,
                        );
                    }
                    Event::Connected => {
                        conn.connected = true;
                        conn.ends_by = None;
                        if conn.handed && !conn.queued {
                            // Taken before, in its early data.
                            self.unaccepted.remove(i);
                        }
                        if conn.incoming && !conn.handed {
                            hand_over(
                                conn,
                                i,
                                self.closed,
                                &mut self.accepted,
                                &mut self.accept_wakers,
                                now,
                            );
                        }
                        if !conn.incoming && conn.early && !conn.c.accepted_0rtt() {
                            // The server refused the early data: what was
                            // sent in it is gone, and the stream numbers
                            // start again. quinn-proto forgot the sending
                            // halves too, and `sent` skips the stale handles.
                            conn.sending = 0;
                            for w in conn.streams.values_mut() {
                                if let Some(w) = w.read.take() {
                                    wake(w);
                                }
                                if let Some(w) = w.write.take() {
                                    wake(w);
                                }
                            }
                            conn.streams.clear();
                        }
                        wake_all(&mut conn.waiters);
                    }
                    Event::ConnectionLost { reason } => conn.lose(reason),
                    Event::Stream(StreamEvent::Opened { dir: Dir::Uni }) => {
                        wake_all(&mut conn.uni_waiters)
                    }
                    Event::Stream(StreamEvent::Opened { .. } | StreamEvent::Available { .. }) => {
                        wake_all(&mut conn.waiters)
                    }
                    Event::Stream(StreamEvent::Readable { id }) => {
                        if let Some(w) = conn.streams.get_mut(&id).and_then(|w| w.read.take()) {
                            wake(w);
                        }
                    }
                    Event::Stream(
                        StreamEvent::Writable { id }
                        | StreamEvent::Finished { id }
                        | StreamEvent::Stopped { id, .. },
                    ) => {
                        if let Some(w) = conn.streams.get_mut(&id).and_then(|w| w.write.take()) {
                            wake(w);
                        }
                    }
                    _ => {}
                }
            }
            let drained = conn.c.is_drained();
            tell_places(conn.c.plain());
            // What goes past all that waits, if that is so.
            let sent = conn.told.burst.load(Ordering::Relaxed);
            let waiting = self.waiting.iter().chain(&self.sends);
            let waiting = waiting.filter(|s| !s.past).map(|s| s.to.addr());
            let past = self.past.opens(sent, conn.c.remote_address(), waiting);
            loop {
                // What it has to send waits when the socket is full or this
                // turn has made enough. Not the first datagram on a new path
                // (see `process`), nor the one that says it is closed, as the
                // connection may be gone by then. But quinn-proto makes that
                // one again for all that still comes from the peer: once it
                // is said, only while few wait.
                let busy = self.full || self.made >= self.depth.at_once();
                let few = self.waiting.len() < ANSWERS_WAITING;
                let goodbye = conn.c.is_closed() && (few || !conn.said);
                let sent = conn.told.burst.load(Ordering::Relaxed);
                let past = past && self.past.takes(sent);
                if busy && !moved && !goodbye && !past {
                    if self.slow {
                        conn.told.turned_away.store(true, Ordering::Relaxed);
                    }
                    if !conn.in_line {
                        conn.in_line = true;
                        self.line.push(i, sent, now);
                    }
                    break;
                }
                self.scratch.clear();
                let before = conn.moving();
                let away = conn.c.remote_address() != conn.at;
                if away && before.is_none() && conn.held() {
                    break;
                }
                let mtu = usize::from(conn.c.current_mtu());
                let due = conn.told.due.load(Ordering::Relaxed) as usize / mtu;
                let most = if past {
                    let left = SHORT_ANSWER.saturating_sub(sent) as usize;
                    left.div_ceil(mtu).clamp(1, self.segments)
                } else {
                    self.depth.batch(self.made, mtu, self.segments)
                };
                let segments = match due {
                    _ if away || moved => 1,
                    0 => most,
                    due => due.min(most),
                };
                let counted = moved.then(|| conn.counted());
                let buf = &mut self.scratch;
                match conn.c.with(|c| c.poll_transmit(now, segments, buf)) {
                    Some(t) => {
                        conn.sent(before, t.destination);
                        // Not a PATH_CHALLENGE to the path before, which may
                        // have the same address: it sets no timer.
                        moved = counted.is_some_and(|n| n == conn.counted());
                        if !conn.may_go(t.destination, t.size) {
                            continue;
                        }
                        conn.said |= conn.c.is_closed();
                        // The packets go out from the buffer they were
                        // built in: it is swapped for a spare one rather
                        // than copied (a GSO batch is up to 10 datagrams).
                        let spare = self.spare.pop().unwrap_or_default();
                        let mut v = std::mem::replace(&mut self.scratch, spare);
                        v.truncate(t.size);
                        if past {
                            self.past.took(t.size);
                        } else {
                            self.made += made(t.size);
                        }
                        self.sends.push(Send {
                            data: v,
                            to: conn.heard.answer(t.destination),
                            segment: t.segment_size.unwrap_or(0),
                            ecn: t.ecn.map_or(0, |e| e as u8),
                            src: t.src_ip,
                            past,
                        });
                    }
                    None => break,
                }
            }
            // quinn-proto may end the connection while it builds a packet (a
            // token that leaves no room for the handshake): its events say
            // so, and no timer or datagram would ask for them.
            if !again && conn.c.is_drained() == drained {
                break;
            }
        }
        if conn.queued && conn.lost.is_some() {
            // Lost while waiting to be accepted (idle timeout, the peer
            // closed or reset it): it leaves the accept queue and its place
            // in the bound, so that dead connections neither keep new
            // clients out nor come out of `accept`.
            conn.queued = false;
            conn.refs -= 1;
            self.unaccepted.remove(i);
            if let Some(at) = self.accepted.iter().position(|&h| h == i) {
                self.accepted.remove(at);
            }
        }
        let gone = conn.c.is_drained();
        if (gone || conn.given_up) && conn.refs == 0 {
            if !gone {
                // Told of its end; quinn-proto's endpoint forgets it now.
                self.ep.plain().handle_event(ch, EndpointEvent::drained());
            }
            if conn.incoming {
                self.unaccepted.remove(i);
            }
            self.free(i);
            self.free.push(i);
            return;
        }
        if conn.c.is_closed() {
            if conn.refs == 0 {
                let at = now + conn.lingers();
                conn.ends_by = Some(conn.ends_by.map_or(at, |t| t.min(at)));
            }
            if conn.incoming {
                self.unaccepted.over(i);
            }
        }
        self.arm(i);
    }
}

/// What woke the driver.
enum Woke {
    Datagram(io::Result<(giong::net::Datagram, Heard)>),
    Forwarded(Forwarded),
    Other,
}

/// The driver task of one endpoint. A server endpoint has a `route`: its
/// place among the endpoints of the other workers on the same address,
/// and where the datagrams they pass on arrive.
async fn drive((sh, sock, route): Bound<Shared>) {
    // Nobody knows then what state the connections are in: the task that sends
    // makes no more for them.
    let _ends = IfPanics(|| sh.st.borrow_mut().broken = true);
    let (mut member, mut inbox) = match route {
        Some((member, inbox)) => (Some(member), Some(inbox)),
        None => (None, None),
    };
    // The next deadline of the connections. It moves on almost every turn
    // (acknowledgement and loss timers); an alarm stays armed from one wait
    // to the next and only retargets its entry, where a new sleep per wait
    // inserted a timer and removed it again.
    let mut alarm = giong::time::Alarm::new();
    let mut gave_way = false;
    loop {
        let now = Instant::now();
        let late = std::mem::take(&mut sh.st.borrow_mut().late);
        for d in late {
            // It named this endpoint (a client that got a Retry here), or
            // another one took this for open and passed it on.
            let passed = member.as_mut().is_some_and(|m| m.pass_new(&d));
            if !passed {
                let mut st = sh.st.borrow_mut();
                st.refuses = true;
                st.handle(now, d.from, d.local, d.ecn, d.data, d.segment);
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
        // Wait for a datagram, one that another worker passes on, the
        // next deadline, or a handle's call.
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
                // Without a deadline an armed alarm may still go off at
                // its old one: a spare turn, nothing more.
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
                // What the other workers passed on, a batch at most.
                let mut next = Some(first);
                let mut n = 0;
                while let Some(d) = next {
                    sh.st
                        .borrow_mut()
                        .handle(now, d.from, d.local, d.ecn, d.data, d.segment);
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
                            let data = BytesMut::from(data);
                            let mut st = sh.st.borrow_mut();
                            st.handle(now, from, local, ecn, data, seg);
                        });
                    }
                    None => {
                        let data = BytesMut::from(dg.as_slice());
                        drop(dg);
                        sh.st.borrow_mut().handle(now, from, local, ecn, data, seg);
                    }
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
        // What other workers passed on gets a batch every round too: the
        // wait above looks at it only when the socket has nothing, so
        // under load the connections that moved here would starve.
        if let Some(inbox) = inbox.as_mut() {
            for _ in 0..RECV_BATCH {
                let Some(d) = inbox.try_recv() else { break };
                sh.st
                    .borrow_mut()
                    .handle(now, d.from, d.local, d.ecn, d.data, d.segment);
            }
        }
    }
}

impl quinn_proto::TokenStore for Tokens {
    fn insert(&self, server_name: &str, token: Bytes) {
        Tokens::insert(self, server_name, token);
    }

    fn take(&self, server_name: &str) -> Option<Bytes> {
        Tokens::take(self, server_name)
    }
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

/// Sends one transmit, or has it wait.
///
/// Polled once here: a send the socket has room for completes in that poll
/// (giong sends a datagram at once when it can), which spares a task per
/// datagram batch. One that has to wait goes on in a task of its own; that
/// task's first poll registers its waker, so the no-op one used here is never
/// needed.
fn send_now(sh: &Rc<Shared>, sock: &Rc<UdpSocket>, s: Send) {
    sh.st.borrow_mut().past.waits_next(Some(s.to.addr()));
    let mut send = Box::pin(send(sh.clone(), sock.clone(), s));
    let mut cx = std::task::Context::from_waker(Waker::noop());
    if send.as_mut().poll(&mut cx).is_pending() {
        #[cfg(test)]
        tests::SPAWNED_SENDS.with(|n| n.set(n.get() + 1));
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

/// Sends one transmit, then gives its buffer back to the spare ones.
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
    let (sent, mut v) = sock.send_to_with(s.data, to, &options).await;
    if s.segment > 0 && s.segment < v.len() {
        if let Some(refused) = Refused::of(&sent) {
            let options = options.segment_size(0);
            if refused.one_by_one(&sock, &v, s.segment, to, &options).await {
                sh.st.borrow_mut().segments = 1;
            }
        }
    }
    // Other send errors are losses, which QUIC recovers from.
    let mut st = sh.st.borrow_mut();
    if s.past {
        st.depth.tell(v.len());
    } else {
        st.depth.took(&sock, v.len(), datagrams(v.len(), s.segment));
    }
    v.clear();
    if st.spare.len() < SPARE_MAX {
        st.spare.push(v);
    }
}

/// Binds an endpoint, for [`drive`] to drive.
pub(crate) fn bind(
    addr: SocketAddr,
    server: Option<&crate::ServerConfig>,
) -> io::Result<Bound<Shared>> {
    let config = server.map(|s| s.to_proto()).transpose()?;
    let sock = UdpSocket::bind(addr)?;
    // GRO needs 64 KiB receive buffers; without them datagrams come one by
    // one, which is correct, only slower.
    room_to_receive(&sock);
    let _ = sock.set_gro(true);
    // No datagram is cut in two on the way (RFC 9000, 14): a probe of the
    // path's MTU that arrived in pieces would prove nothing.
    let _ = sock.set_dont_fragment(true);
    // Windows before 11 and Server 2022 has no ECN: QUIC works without it,
    // and its ECN validation (RFC 9000, section 13.4.2) sees that none comes.
    if let Err(e) = sock.set_recv_ecn(true) {
        if !cfg!(windows) {
            return Err(e);
        }
    }
    // On a wildcard bind, each datagram's local address, so that the answer
    // leaves from the address the peer sent to: on a machine with several
    // addresses the route may pick another, which the peer drops.
    // Where the platform cannot report it, the route picks the source, as
    // before: the bind itself must not fail for that.
    if addr.ip().is_unspecified() {
        let _ = sock.set_recv_local_addr(true);
    }
    let server = server.zip(config).map(|(config, proto)| {
        Rc::new(Server {
            config: config.clone(),
            proto,
        })
    });
    let at = sock.local_addr()?;
    Ok(on(Rc::new(sock), at, server))
}

/// An endpoint on `sock`, which no other reads from any more.
fn on(sock: Rc<UdpSocket>, at: SocketAddr, server: Option<Rc<Server>>) -> Bound<Shared> {
    let segments = if sock.gso_supported() {
        GSO_SEGMENTS
    } else {
        1
    };
    // Connection IDs name this endpoint, so that another one that gets one
    // of its packets knows where it belongs.
    let worker = giong::worker_id() as u16;
    let (mut endpoint, route) = match &server {
        Some(s) => {
            let key = s.config.reset_key.at(at);
            let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &key);
            let member = Member::join(at, worker, &s.config.token_key);
            (EndpointConfig::new(Arc::new(key)), Some(member))
        }
        None => (EndpointConfig::default(), None),
    };
    let home = match &route {
        Some((member, _)) => member.home(),
        None => Home { worker, place: 0 },
    };
    endpoint.cid_generator(move || Box::new(route::HomeCids::new(home)));
    let new = |config| quinn_proto::Endpoint::new(Arc::new(endpoint), config, true, None);
    let ep = match &server {
        Some(s) => s.proto.beside(new(Some(Arc::clone(&s.proto)))),
        None => Kept::new(new(None)),
    };
    let sh = Rc::new(Shared {
        at,
        door: route.as_ref().map(|(member, _)| member.door()),
        st: RefCell::new(State {
            ep,
            conns: Vec::new(),
            slots: Vec::new(),
            free: Vec::new(),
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
            unaccepted: Waiting::default(),
            places: MAX_UNACCEPTED,
            late: Vec::new(),
            refuses: false,
            stays: None,
            early_data: server.as_ref().is_some_and(|s| s.config.early_data),
            scratch: Vec::with_capacity(65_536),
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
        let now = Instant::now();
        for c in st.conns.iter_mut().flatten() {
            c.lose(ConnectionError::TransportError(TransportError {
                code: TransportErrorCode::INTERNAL_ERROR,
                frame: None,
                reason: error::DRIVER_PANICKED.into(),
            }));
            // Or quinn-proto would take a stream's bytes until its window
            // was full. It writes a `tracing` event, and the subscriber is the
            // application's.
            quietly(|| c.c.plain().close(now, 0u32.into(), Bytes::new()));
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
        st.scratch = Vec::new();
        for h in 0..st.conns.len() {
            st.free_abandoned(h);
        }
    }

    fn again(&self, sock: Rc<UdpSocket>) -> Bound<Self> {
        on(sock, self.at, self.server.clone())
    }

    fn engine(sh: Rc<Self>) -> Engine {
        Engine::Quinn(sh)
    }
}

/// What a stream write takes its bytes from: a borrowed slice, which
/// quinn-proto copies into the stream's send buffer, or owned [`Bytes`],
/// which it keeps as they are.
trait Source {
    /// Everything was handed to the stream.
    fn done(&self) -> bool;
    /// Hands what the stream takes now; a partial write leaves the rest.
    fn write_to(&mut self, stream: &mut quinn_proto::SendStream<'_>) -> Result<(), WriteError>;
}

struct Slice<'a> {
    data: &'a [u8],
    off: usize,
}

impl Source for Slice<'_> {
    fn done(&self) -> bool {
        self.off == self.data.len()
    }

    fn write_to(&mut self, stream: &mut quinn_proto::SendStream<'_>) -> Result<(), WriteError> {
        self.off += stream.write(&self.data[self.off..])?;
        Ok(())
    }
}

impl Source for Bytes {
    fn done(&self) -> bool {
        self.is_empty()
    }

    fn write_to(&mut self, stream: &mut quinn_proto::SendStream<'_>) -> Result<(), WriteError> {
        // A partial write advances `self` past what was taken.
        stream.write_chunks(std::slice::from_mut(self)).map(drop)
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
        // Connections no one will accept now are closed, instead of being
        // held until their peers time out.
        let now = Instant::now();
        while let Some(h) = st.accepted.pop_front() {
            st.unaccepted.remove(h);
            let c = st.conn(h);
            c.queued = false;
            c.refs -= 1;
            if c.lost.is_none() {
                c.c.plain().close(now, 0u32.into(), Bytes::new());
                c.told.closing.store(true, Ordering::Relaxed);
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
                if c.connected {
                    st.unaccepted.remove(h);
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

    /// Connects; with `early`, returns at once when the client has 0-RTT
    /// keys for the server (a ticket from an earlier connection).
    pub(crate) async fn connect(
        self: &Rc<Self>,
        config: &ClientConfig,
        to: SocketAddr,
        name: &str,
        early: bool,
    ) -> io::Result<usize> {
        let h = {
            // Gone before the handshake is waited for.
            let mut cfg = config.to_proto()?;
            let mut st = self.st.borrow_mut();
            let told = Arc::<Told>::default();
            let connect = |cfg: &mut quinn_proto::ClientConfig| {
                let connect = || st.ep.plain().connect(Instant::now(), cfg.clone(), to, name);
                Closable::building_for(&told, connect)
            };
            let (ch, c) = cfg.with(connect).map_err(error::connect)?;
            let early = early && c.has_0rtt();
            let c = cfg.beside(c);
            let h = st.insert(ch, c, None, early, told);
            if early {
                st.opens_early();
                return Ok(h);
            }
            h
        };
        // Releases the connection if the handshake fails or the caller
        // gives up on it (drops the future), so that it is closed and
        // forgotten instead of staying in the table without an owner.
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
            // A handshake that finished is a connection, even if the peer
            // closed it before this task ran (a server that closes right
            // after accepting): the caller gets it, and its first use
            // reports the close, as `handshake` does.
            if c.connected {
                return Poll::Ready(Ok(()));
            }
            if let Some(e) = &c.lost {
                return Poll::Ready(Err(error::connect_lost(e)));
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

    /// Connections this endpoint still holds (open, closing or draining).
    pub(crate) fn connections(&self) -> usize {
        self.st.borrow().conns.iter().flatten().count()
    }

    pub(crate) fn remote_addr(&self, h: usize) -> SocketAddr {
        self.st.borrow_mut().conn(h).at
    }

    /// STREAM frames that came on connection `h`.
    #[cfg(test)]
    pub(crate) fn stream_frames(&self, h: usize) -> u64 {
        self.st.borrow_mut().conn(h).c.stats().frame_rx.stream
    }

    pub(crate) fn stats(&self, h: usize) -> crate::ConnectionStats {
        let stats = self.st.borrow_mut().conn(h).c.stats();
        crate::ConnectionStats {
            rtt: stats.path.rtt,
            congestion_window: stats.path.cwnd,
            congestion_events: stats.path.congestion_events,
            sent_packets: stats.path.sent_packets,
            lost_packets: stats.path.lost_packets,
            lost_bytes: stats.path.lost_bytes,
            sent_datagrams: stats.udp_tx.datagrams,
            sent_bytes: stats.udp_tx.bytes,
            received_datagrams: stats.udp_rx.datagrams,
            received_bytes: stats.udp_rx.bytes,
            mtu: stats.path.current_mtu,
        }
    }

    /// Waits for the end of the handshake. `true` if the server took the
    /// early data this client sent (client), or if the peer opened a
    /// request stream in early data (server).
    pub(crate) async fn handshake(self: &Rc<Self>, h: usize) -> io::Result<bool> {
        poll_fn(|cx| {
            let mut st = self.st.borrow_mut();
            let c = st.conn(h);
            if c.connected {
                let took = if c.incoming {
                    c.saw_early
                } else {
                    c.early && c.c.accepted_0rtt()
                };
                return Poll::Ready(Ok(took));
            }
            if let Some(e) = &c.lost {
                return Poll::Ready(Err(error::lost(e)));
            }
            add_waker(&mut c.waiters, cx.waker());
            Poll::Pending
        })
        .await
    }

    pub(crate) async fn stream(self: &Rc<Self>, h: usize, open: bool, dir: Dir) -> io::Result<Sid> {
        poll_fn(|cx| {
            let mut st = self.st.borrow_mut();
            let c = st.conn(h);
            // What came before the peer closed or went silent is still to
            // be had: it may have been acknowledged.
            match &c.lost {
                Some(e) if open || *e == ConnectionError::LocallyClosed => {
                    return Poll::Ready(Err(error::lost(e)));
                }
                _ => {}
            }
            let (id, early, counted) = if open {
                // Opened before the handshake ends: its bytes go in 0-RTT.
                (
                    c.c.plain().streams().open(dir),
                    !c.incoming && c.early && !c.connected,
                    false,
                )
            } else if dir == Dir::Bi && !c.early_bi.is_empty() {
                // Counted in `sending` when `take_early` took it.
                (c.early_bi.pop_front(), true, true)
            } else {
                (c.c.plain().streams().accept(dir), false, false)
            };
            match id {
                Some(id) => {
                    let halves = if dir == Dir::Bi { 2 } else { 1 };
                    c.streams.insert(
                        id,
                        Wakers {
                            halves,
                            ..Wakers::default()
                        },
                    );
                    // One handle per half.
                    c.refs += if dir == Dir::Bi { 2 } else { 1 };
                    if (open || dir == Dir::Bi) && !counted {
                        c.sending += 1;
                    }
                    let sid = Sid {
                        id: quinn_proto::VarInt::from(id).into_inner(),
                        early,
                    };
                    st.mark(h);
                    Poll::Ready(Ok(sid))
                }
                None => {
                    if let Some(e) = &c.lost {
                        return Poll::Ready(Err(error::lost(e)));
                    }
                    let list = if !open && dir == Dir::Uni {
                        &mut c.uni_waiters
                    } else {
                        &mut c.waiters
                    };
                    add_waker(list, cx.waker());
                    Poll::Pending
                }
            }
        })
        .await
    }

    pub(crate) async fn read(self: &Rc<Self>, h: usize, s: Sid) -> io::Result<Option<Bytes>> {
        let id = qid(s);
        poll_fn(|cx| {
            let mut st = self.st.borrow_mut();
            let c = st.conn(h);
            if c.stale(s) {
                return Poll::Ready(Err(error::early_rejected()));
            }
            if let Some(code) = c.streams.get(&id).and_then(|w| w.reset) {
                return Poll::Ready(Err(error::reset(code)));
            }
            let mut rs = c.c.plain().recv_stream(id);
            let mut chunks = match rs.read(true) {
                Ok(chunks) => chunks,
                Err(_) => return Poll::Ready(Ok(None)),
            };
            let res = chunks.next(usize::MAX);
            let transmit = chunks.finalize().should_transmit();
            let out = match res {
                Ok(Some(chunk)) => Poll::Ready(Ok(Some(chunk.bytes))),
                Ok(None) => Poll::Ready(Ok(None)),
                Err(ReadError::Reset(code)) => {
                    let code = code.into_inner();
                    if let Some(w) = c.streams.get_mut(&id) {
                        w.reset = Some(code);
                    }
                    Poll::Ready(Err(error::reset(code)))
                }
                Err(ReadError::Blocked) => match &c.lost {
                    Some(e) => Poll::Ready(Err(error::lost(e))),
                    None => {
                        c.streams.entry(id).or_default().read = Some(kept_waker(cx.waker()));
                        Poll::Pending
                    }
                },
            };
            if transmit {
                st.mark(h);
            }
            out
        })
        .await
    }

    pub(crate) async fn write(self: &Rc<Self>, h: usize, s: Sid, data: &[u8]) -> io::Result<()> {
        self.write_from(h, s, Slice { data, off: 0 }).await
    }

    /// [`write`](Self::write) for owned bytes: quinn-proto keeps `data`
    /// (a reference count) in the stream's send buffer instead of a copy.
    pub(crate) async fn write_chunk(
        self: &Rc<Self>,
        h: usize,
        s: Sid,
        data: Bytes,
    ) -> io::Result<()> {
        self.write_from(h, s, data).await
    }

    async fn write_from(self: &Rc<Self>, h: usize, s: Sid, mut src: impl Source) -> io::Result<()> {
        let id = qid(s);
        poll_fn(|cx| {
            let mut st = self.st.borrow_mut();
            let c = st.conn(h);
            if c.stale(s) {
                return Poll::Ready(Err(error::early_rejected()));
            }
            let mut wrote = false;
            let out = loop {
                if src.done() {
                    break Poll::Ready(Ok(()));
                }
                match src.write_to(&mut c.c.plain().send_stream(id)) {
                    Ok(()) => wrote = true,
                    // quinn-proto looks at the connection's limit, and at
                    // its end, before it looks at a stop of the peer's or
                    // at an end this side gave the stream. No room will wake
                    // the writer of one that has ended.
                    Err(WriteError::Blocked) => match (c.stopped(s), &c.lost) {
                        (Ok(Some(code)), _) => break Poll::Ready(Err(error::reset(code))),
                        (_, Some(e)) => break Poll::Ready(Err(error::lost(e))),
                        (_, None) if c.streams.get(&id).is_some_and(|w| w.sent) => {
                            break Poll::Ready(Err(error::stream_closed()));
                        }
                        (_, None) => {
                            c.streams.entry(id).or_default().write = Some(kept_waker(cx.waker()));
                            break Poll::Pending;
                        }
                    },
                    Err(WriteError::Stopped(code)) => {
                        break Poll::Ready(Err(error::reset(code.into_inner())))
                    }
                    Err(WriteError::ClosedStream) => break Poll::Ready(Err(c.over(s))),
                }
            };
            if wrote {
                st.mark(h);
            }
            out
        })
        .await
    }

    /// `reset`: this side reset the stream, whose acknowledgement ends the
    /// wait, too.
    pub(crate) async fn stopped(self: &Rc<Self>, h: usize, s: Sid, reset: bool) -> io::Result<u64> {
        poll_fn(|cx| {
            let mut st = self.st.borrow_mut();
            let c = st.conn(h);
            if c.stale(s) {
                return Poll::Ready(Err(error::early_rejected()));
            }
            match c.stopped(s) {
                Ok(Some(code)) => Poll::Ready(Ok(code)),
                Ok(None) => match &c.lost {
                    Some(e) => Poll::Ready(Err(error::lost(e))),
                    None => {
                        // `StreamEvent::Stopped` wakes the writer, but says
                        // nothing of a stream that was reset.
                        c.streams.entry(qid(s)).or_default().write = Some(kept_waker(cx.waker()));
                        if reset {
                            add_waker(&mut c.resets, cx.waker());
                        }
                        Poll::Pending
                    }
                },
                Err(_) => Poll::Ready(Err(c.over(s))),
            }
        })
        .await
    }

    /// `reset`: this side reset the stream, and the acknowledgement of the
    /// reset is waited for.
    pub(crate) async fn acknowledged(
        self: &Rc<Self>,
        h: usize,
        s: Sid,
        reset: bool,
    ) -> io::Result<()> {
        poll_fn(|cx| {
            let mut st = self.st.borrow_mut();
            let c = st.conn(h);
            if c.stale(s) {
                return Poll::Ready(Err(error::early_rejected()));
            }
            // The peer's stop does not end the wait for a reset, and one that
            // `finish` was refused for is kept after the stream is over.
            let owed = if reset {
                c.c.plain().send_stream(qid(s)).stopped().map(|_| None)
            } else {
                c.stopped(s)
            };
            match (owed, &c.lost) {
                (Ok(Some(code)), _) => Poll::Ready(Err(error::reset(code))),
                // A finished stream is let go once all of it is acknowledged,
                // which the end of the connection does not take back.
                (Err(_), _) => Poll::Ready(Ok(())),
                (Ok(_), Some(e)) => Poll::Ready(Err(error::lost(e))),
                (Ok(_), None) => {
                    if reset {
                        add_waker(&mut c.resets, cx.waker());
                    } else {
                        // `StreamEvent::Finished` wakes the writer.
                        c.streams.entry(qid(s)).or_default().write = Some(kept_waker(cx.waker()));
                    }
                    Poll::Pending
                }
            }
        })
        .await
    }

    pub(crate) fn finish(&self, h: usize, s: Sid) -> io::Result<()> {
        let mut st = self.st.borrow_mut();
        let c = st.conn(h);
        if c.stale(s) {
            return Err(error::early_rejected());
        }
        let mut send = c.c.plain().send_stream(qid(s));
        let r = match send.finish() {
            Ok(()) => Ok(()),
            // The peer asked to stop sending: its code, as `write` gives it.
            // The stream is over with the reset that is owed for it
            // (RFC 9000, section 3.5) and not before: the peer would never
            // get its place back.
            Err(quinn_proto::FinishError::Stopped(code)) => {
                let _ = send.reset(code);
                let code = code.into_inner();
                c.streams.entry(qid(s)).or_default().stopped = Some(code);
                Err(error::reset(code))
            }
            Err(quinn_proto::FinishError::ClosedStream) => Err(c.over(s)),
        };
        st.mark(h);
        r
    }

    pub(crate) fn set_priority(&self, h: usize, s: Sid, priority: i32) {
        let mut st = self.st.borrow_mut();
        let c = st.conn(h);
        if !c.stale(s) {
            let _ = c.c.plain().send_stream(qid(s)).set_priority(priority);
        }
    }

    /// The priority of stream `id` by its number: false when the stream has
    /// no sending side here (a unidirectional stream the peer opened, or
    /// one not opened yet), or is over.
    pub(crate) fn set_priority_of(&self, h: usize, id: u64, priority: i32) -> bool {
        let Ok(id) = quinn_proto::VarInt::from_u64(id) else {
            return false;
        };
        let id = StreamId::from(id);
        let mut st = self.st.borrow_mut();
        let c = st.conn(h);
        // quinn-proto panics on a stream with no sending side.
        if id.dir() == Dir::Uni && id.initiator() != c.c.side() {
            return false;
        }
        c.c.plain().send_stream(id).set_priority(priority).is_ok()
    }

    /// A sending half was finished or reset: it no longer counts among
    /// those still being written. One from rejected early data no longer
    /// counted (see `stale`).
    pub(crate) fn sent(&self, h: usize, s: Sid) {
        let mut st = self.st.borrow_mut();
        let c = st.conn(h);
        if !c.stale(s) {
            c.sending -= 1;
            if let Some(w) = c.streams.get_mut(&qid(s)) {
                w.sent = true;
            }
        }
    }

    pub(crate) async fn flushed(self: &Rc<Self>, h: usize) {
        poll_fn(|cx| {
            let mut st = self.st.borrow_mut();
            let c = st.conn(h);
            if c.is_flushed() {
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
        let c = st.conn(h);
        if !c.stale(s) {
            let stopped = c.stopped(s).ok().flatten();
            let _ = c.c.plain().send_stream(qid(s)).reset(code.into());
            if let Some(w) = c.streams.get_mut(&qid(s)) {
                w.stopped = stopped;
            }
        }
        st.mark(h);
    }

    pub(crate) fn stop(&self, h: usize, s: Sid, code: u32) {
        let mut st = self.st.borrow_mut();
        let c = st.conn(h);
        if !c.stale(s) {
            let mut rs = c.c.plain().recv_stream(qid(s));
            // A stream the peer has reset is over once the reset is asked
            // for. `stop` ends it too, but gives the peer its unread bytes
            // back to send a second time, past the connection's window, and
            // says that another stream may be opened only once the next
            // packet comes, which a peer that waits for it may not send.
            if !matches!(rs.received_reset(), Ok(Some(_))) {
                let _ = rs.stop(code.into());
            }
            // The same goes for one the peer has finished: quinn-proto lets
            // go of it, but gives its place back only with the next packet
            // or read. The limit it has, set again, makes it look.
            let dir = qid(s).dir();
            let places = c.c.max_concurrent_streams(dir).try_into();
            let places = places.expect("a limit it was given");
            c.c.plain().set_max_concurrent_streams(dir, places);
        }
        st.mark(h);
    }

    pub(crate) fn close_conn(&self, h: usize, code: u32, reason: &[u8]) {
        let mut st = self.st.borrow_mut();
        let c = st.conn(h);
        c.c.plain()
            .close(Instant::now(), code.into(), Bytes::copy_from_slice(reason));
        // quinn-proto has no event for a close of our own: the tasks that
        // wait on this connection's streams would wait for ever.
        c.lose(ConnectionError::LocallyClosed);
        st.mark(h);
    }

    /// A handle (connection or stream) is gone. The last one closes the
    /// connection if it is still open.
    pub(crate) fn release(&self, h: usize) {
        let mut st = self.st.borrow_mut();
        let c = st.conn(h);
        c.refs -= 1;
        if c.refs == 0 && c.lost.is_none() {
            c.c.plain().close(Instant::now(), 0u32.into(), Bytes::new());
            // Like any close, not held back by congestion control.
            c.told.closing.store(true, Ordering::Relaxed);
        }
        st.mark(h);
        st.free_abandoned(h);
    }

    /// One half of a stream is dropped: its waker goes, and the entry
    /// with the last half, so that the other half is still woken.
    pub(crate) fn forget_stream(&self, h: usize, s: Sid, write: bool) {
        if let Some(Some(c)) = self.st.borrow_mut().conns.get_mut(h) {
            if !c.stale(s) {
                if let Some(w) = c.streams.get_mut(&qid(s)) {
                    if write {
                        w.write = None;
                    } else {
                        w.read = None;
                    }
                    w.halves = w.halves.saturating_sub(1);
                    if w.halves == 0 {
                        c.streams.remove(&qid(s));
                    }
                }
            }
        }
    }
}

/// What the driver tells a connection's congestion controllers.
#[derive(Default)]
struct Told {
    /// The connection is over.
    closing: AtomicBool,
    /// It had more to send, which waits for a full socket.
    turned_away: AtomicBool,
    /// What it may send now, whatever the pacer says (see [`Conn::due`]).
    due: AtomicU64,
    /// Told by them: the peer has everything there was to send, and the
    /// bytes sent since it was found so last while not in line.
    rests: AtomicBool,
    burst: AtomicU64,
}

thread_local! {
    /// What the connection is told whose call into quinn-proto is running
    /// on this thread, for the controllers [`Closable`] builds during it.
    static CURRENT: RefCell<Option<Arc<Told>>> = const { RefCell::new(None) };
}

/// Builds quinn-proto's default congestion controller (CUBIC) and tells it
/// two things that quinn-proto does not know.
///
/// The connection is over: the congestion window is lifted. quinn-proto
/// holds a CONNECTION_CLOSE back like data when the connection still has
/// stream data or frames to send and its window is full, and it stops the
/// timers that would free the window: the close is then never sent and the
/// peer waits for its idle timeout. Seen when a server closed a connection
/// right after writing a large response.
///
/// The socket is full: the window does not grow for what is acknowledged
/// while that, and not the window, holds the connection back (RFC 9002,
/// 7.8). quinn-proto takes a connection for limited by its window that was
/// not asked for all it has. The window grew to all that was ever sent, and
/// flooded the path as soon as the socket was no longer its narrowest place.
pub(crate) struct Closable(Arc<quinn_proto::congestion::CubicConfig>);

impl Closable {
    pub(crate) fn factory() -> Arc<Self> {
        Arc::new(Closable(Arc::default()))
    }

    /// Runs a call into quinn-proto for the connection that is told `told`:
    /// every controller built during it (the first one, and the new ones of
    /// a path change or of its revert) shares that, so that it reaches
    /// whichever controller the connection ends with. quinn-proto builds
    /// controllers only inside such calls, on the endpoint's thread.
    fn building_for<R>(told: &Arc<Told>, call: impl FnOnce() -> R) -> R {
        CURRENT.with(|c| *c.borrow_mut() = Some(told.clone()));
        let r = call();
        CURRENT.with(|c| *c.borrow_mut() = None);
        r
    }
}

impl quinn_proto::congestion::ControllerFactory for Closable {
    fn build(
        self: Arc<Self>,
        now: Instant,
        current_mtu: u16,
    ) -> Box<dyn quinn_proto::congestion::Controller> {
        // Outside a call of `building_for` (none is known) the controller
        // is told nothing.
        let told = CURRENT.with(|c| c.borrow().clone()).unwrap_or_default();
        Box::new(ClosableController {
            inner: self.0.clone().build(now, current_mtu),
            told,
            mtu: current_mtu.into(),
            in_flight: 0,
            full: false,
            filled: None,
            sent: None,
            held: None,
        })
    }
}

struct ClosableController {
    inner: Box<dyn quinn_proto::congestion::Controller>,
    told: Arc<Told>,
    mtu: u64,
    /// As of the last ACK, and what was sent since.
    in_flight: u64,
    /// That fills the window.
    full: bool,
    /// When the last packet went that filled it.
    filled: Option<Instant>,
    /// When the last packet went, and the last one before the socket held
    /// the connection back.
    sent: Option<Instant>,
    held: Option<Instant>,
}

impl ClosableController {
    /// Nothing went since it was told, so that was after the last packet.
    fn listen(&mut self) {
        if self.told.turned_away.load(Ordering::Relaxed) {
            self.told.turned_away.store(false, Ordering::Relaxed);
            self.held = self.sent;
        }
    }

    fn now_in_flight(&mut self, bytes: u64) {
        self.in_flight = bytes;
        // Three for the one that does not fit any more: an MTU probe may be
        // in flight too, and the controller is not told of it.
        self.full = bytes + 3 * self.mtu >= self.inner.window();
    }
}

impl quinn_proto::congestion::Controller for ClosableController {
    fn on_sent(&mut self, now: Instant, bytes: u64, last_packet_number: u64) {
        self.listen();
        self.sent = Some(now);
        self.told.rests.store(false, Ordering::Relaxed);
        let burst = self.told.burst.load(Ordering::Relaxed);
        self.told.burst.store(burst + bytes, Ordering::Relaxed);
        let due = self.told.due.load(Ordering::Relaxed);
        self.told
            .due
            .store(due.saturating_sub(bytes), Ordering::Relaxed);
        self.now_in_flight(self.in_flight + bytes);
        if self.full {
            self.filled = Some(now);
        }
        self.inner.on_sent(now, bytes, last_packet_number);
    }

    fn on_ack(
        &mut self,
        now: Instant,
        sent: Instant,
        bytes: u64,
        app_limited: bool,
        rtt: &quinn_proto::RttEstimator,
    ) {
        self.listen();
        // The socket had no room for what came after that packet, and the
        // window had, both while the packet was in flight and now.
        let held = self.held >= Some(sent) && self.filled < Some(sent) && !self.full;
        self.inner
            .on_ack(now, sent, bytes, app_limited || held, rtt);
    }

    fn on_end_acks(
        &mut self,
        now: Instant,
        in_flight: u64,
        app_limited: bool,
        largest_packet_num_acked: Option<u64>,
    ) {
        self.now_in_flight(in_flight);
        let rests = in_flight == 0 && app_limited;
        self.told.rests.store(rests, Ordering::Relaxed);
        self.inner
            .on_end_acks(now, in_flight, app_limited, largest_packet_num_acked);
    }

    fn on_congestion_event(
        &mut self,
        now: Instant,
        sent: Instant,
        is_persistent_congestion: bool,
        lost_bytes: u64,
    ) {
        self.inner
            .on_congestion_event(now, sent, is_persistent_congestion, lost_bytes);
    }

    fn on_mtu_update(&mut self, new_mtu: u16) {
        self.mtu = new_mtu.into();
        self.inner.on_mtu_update(new_mtu);
    }

    fn window(&self) -> u64 {
        let window = self.inner.window();
        // quinn-proto does not pace a window of more than 4 GiB. There has
        // to be room in this one all the same for the batch it builds, which
        // it tells of when that is done.
        let due = self.told.due.load(Ordering::Relaxed);
        let batch = due.min(GSO_SEGMENTS as u64 * self.mtu);
        let unpaced = due >= self.mtu && self.in_flight + batch + 3 * self.mtu < window;
        if unpaced || self.told.closing.load(Ordering::Relaxed) {
            u64::MAX / 2
        } else {
            window
        }
    }

    fn metrics(&self) -> quinn_proto::congestion::ControllerMetrics {
        self.inner.metrics()
    }

    fn clone_box(&self) -> Box<dyn quinn_proto::congestion::Controller> {
        Box::new(ClosableController {
            inner: self.inner.clone_box(),
            told: self.told.clone(),
            ..*self
        })
    }

    fn initial_window(&self) -> u64 {
        self.inner.initial_window()
    }

    fn into_any(self: Box<Self>) -> Box<dyn std::any::Any> {
        self
    }
}

/// Where the last long-header Handshake packet of a datagram ends, when
/// short-header (1-RTT) packets follow it (RFC 9000, sections 12.2 and
/// 17.2). `None` when there is no such boundary or the datagram cannot be
/// read; quinn-proto then gets it whole.
fn handshake_end(d: &[u8]) -> Option<usize> {
    fn varint(d: &[u8], at: &mut usize) -> Option<u64> {
        let first = *d.get(*at)?;
        let len = 1usize << (first >> 6);
        let bytes = d.get(*at..*at + len)?;
        let mut v = u64::from(first & 0x3f);
        for b in &bytes[1..] {
            v = v << 8 | u64::from(*b);
        }
        *at += len;
        Some(v)
    }
    let mut at = 0;
    let mut end = None;
    while at < d.len() {
        let first = d[at];
        if first & 0x80 == 0 {
            // A short header runs to the end of the datagram.
            return end.filter(|&e| e == at);
        }
        let version = u32::from_be_bytes(d.get(at + 1..at + 5)?.try_into().ok()?);
        if version != 1 {
            return None;
        }
        let ty = (first >> 4) & 0x03;
        let mut p = at + 5;
        let dcid = usize::from(*d.get(p)?);
        p += 1 + dcid;
        let scid = usize::from(*d.get(p)?);
        p += 1 + scid;
        if ty == 0 {
            let token = usize::try_from(varint(d, &mut p)?).ok()?;
            p = p.checked_add(token)?;
        }
        if ty == 3 {
            // Retry: no length, and nothing follows it.
            return None;
        }
        let len = usize::try_from(varint(d, &mut p)?).ok()?;
        at = p.checked_add(len)?;
        if at > d.len() {
            return None;
        }
        if ty == 2 {
            end = Some(at);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{
        datagrams, made, send, send_now, send_past, send_waiting, Depth, Line, Past, Send, Waker,
        ANSWERS_WAITING,
    };
    use super::{handshake_end, Arc, Bytes, Future, Ordering, Rc, Shared, SocketAddr};
    use crate::common::{slow, MADE_AT_ONCE};
    use crate::crypto::forger::{Forger, Frames};
    use quinn_proto::crypto::rustls::QuicClientConfig;
    use std::cell::Cell;
    use std::time::{Duration, Instant};

    /// Driver turns of both endpoints for one stream round trip, at most.
    const TURNS_A_ROUND_TRIP: u64 = 4;

    thread_local! {
        /// How many times the drivers of this thread asked a connection
        /// for its next deadline.
        pub(super) static LOOKS: Cell<u64> = const { Cell::new(0) };
        /// How many times the drivers of this thread ran their connections.
        pub(super) static TURNS: Cell<u64> = const { Cell::new(0) };
        /// Sends that could not complete at once and went on in a task.
        pub(super) static SPAWNED_SENDS: Cell<u64> = const { Cell::new(0) };
    }

    /// TLS configurations of a server and a client that trusts it.
    fn tls() -> (rustls::ServerConfig, rustls::ClientConfig) {
        let provider = Arc::new(crate::config::ring_provider());
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let der = cert.cert.der().clone();
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der());
        let mut server_tls = rustls::ServerConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![der.clone()], key.into())
            .unwrap();
        server_tls.alpn_protocols = vec![b"t".to_vec()];
        let mut roots = rustls::RootCertStore::empty();
        roots.add(der).unwrap();
        let mut client_tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        client_tls.alpn_protocols = vec![b"t".to_vec()];
        (server_tls, client_tls)
    }

    /// An endpoint on this engine, whichever the process chose: a client's
    /// without a configuration.
    fn endpoint(server: Option<&crate::ServerConfig>) -> crate::Endpoint {
        let bound = super::bind("127.0.0.1:0".parse().unwrap(), server).unwrap();
        crate::Endpoint::around(crate::engine::start(bound))
    }

    /// An echo server on this worker: its address.
    fn echo_server(server_tls: rustls::ServerConfig) -> std::net::SocketAddr {
        let server = endpoint(Some(&crate::ServerConfig::new(server_tls).unwrap()));
        let addr = server.local_addr().unwrap();
        giong::spawn(async move {
            while let Some(conn) = server.accept().await {
                giong::spawn(async move {
                    while let Ok((mut send, mut recv)) = conn.accept_bi().await {
                        let data = recv.read_to_end(64).await.unwrap();
                        send.write_all(&data).await.unwrap();
                        send.finish().unwrap();
                    }
                });
            }
        });
        addr
    }

    #[test]
    fn a_busy_connection_costs_no_look_at_the_idle_ones() {
        let (server_tls, client_tls) = tls();
        giong::Builder::new()
            .recv_buffers(64, giong::net::GRO_RECV_BUFFER)
            .block_on(async move {
                let addr = echo_server(server_tls);
                let client = endpoint(None);
                let config = crate::ClientConfig::new(client_tls).unwrap();
                let mut idle = Vec::new();
                for _ in 0..100 {
                    idle.push(client.connect(addr, "localhost", &config).await.unwrap());
                }
                let busy = client.connect(addr, "localhost", &config).await.unwrap();
                giong::time::sleep(Duration::from_millis(100)).await;
                let before = LOOKS.with(Cell::get);
                for _ in 0..100 {
                    let (mut send, mut recv) = busy.open_bi().await.unwrap();
                    send.write_all(b"ping").await.unwrap();
                    send.finish().unwrap();
                    assert_eq!(recv.read_to_end(64).await.unwrap(), b"ping");
                }
                // Both endpoints, 101 connections each: looking at all of
                // them at every wake of the drivers was over 400 looks a
                // round trip.
                let looks = (LOOKS.with(Cell::get) - before) / 100;
                assert!(
                    (1..40).contains(&looks),
                    "{looks} looks at deadlines a round trip"
                );
                drop(idle);
            })
            .unwrap();
    }

    /// Who waits for a handshake does not hold a copy of the configuration.
    #[test]
    fn a_connect_does_not_keep_the_configuration() {
        giong::block_on(async {
            let (sh, ..) = super::bind("127.0.0.1:0".parse().unwrap(), None).unwrap();
            let config = crate::ClientConfig::new(tls().1).unwrap();
            let to = "127.0.0.1:9".parse().unwrap();
            let connect = sh.connect(&config, to, "localhost", false);
            let size = std::mem::size_of_val(&connect);
            assert!(size < 200, "{size}");
        });
    }

    #[test]
    fn a_round_trip_costs_few_driver_turns_and_sends_at_once() {
        let (server_tls, client_tls) = tls();
        giong::Builder::new()
            .recv_buffers(64, giong::net::GRO_RECV_BUFFER)
            .block_on(async move {
                let addr = echo_server(server_tls);
                let client = endpoint(None);
                let config = crate::ClientConfig::new(client_tls).unwrap();
                let conn = client.connect(addr, "localhost", &config).await.unwrap();
                giong::time::sleep(Duration::from_millis(100)).await;
                let turns = TURNS.with(Cell::get);
                let spawned = SPAWNED_SENDS.with(Cell::get);
                for _ in 0..100 {
                    let (mut send, mut recv) = conn.open_bi().await.unwrap();
                    send.write_all(b"ping").await.unwrap();
                    send.finish().unwrap();
                    assert_eq!(recv.read_to_end(64).await.unwrap(), b"ping");
                }
                // Both endpoints' drivers: two turns each (the datagram
                // in, the stream's answer out).
                let turns = (TURNS.with(Cell::get) - turns) / 100;
                assert!(
                    (1..=TURNS_A_ROUND_TRIP).contains(&turns),
                    "{turns} driver turns a round trip"
                );
                // A socket with room takes every send in the driver's own
                // turn: none needs a task of its own.
                let spawned = SPAWNED_SENDS.with(Cell::get) - spawned;
                assert!(
                    spawned < 10,
                    "{spawned} of about 400 sends went on in a task"
                );
            })
            .unwrap();
    }

    fn long(ty: u8, payload: usize) -> Vec<u8> {
        let mut p = vec![0xc0 | ty << 4, 0, 0, 0, 1, 4, 1, 2, 3, 4, 0];
        if ty == 0 {
            p.push(0);
        }
        p.extend_from_slice(&[0x40 | (payload >> 8) as u8, payload as u8]);
        p.extend(std::iter::repeat_n(0, payload));
        p
    }

    /// A server on this worker with `places`, and a client's configuration
    /// for it; the idle timeout does not end what either leaves.
    fn server_with(places: usize) -> (Rc<Shared>, crate::ClientConfig) {
        let (server_tls, client_tls) = tls();
        let patient = crate::TransportConfig::default().idle_timeout(Duration::from_secs(600));
        let sc = crate::ServerConfig::new(server_tls).unwrap();
        let sc = sc.transport(patient.clone()).early_data(true);
        let cc = crate::ClientConfig::new(client_tls).unwrap();
        let sh = server_at("127.0.0.1:0".parse().unwrap(), &sc);
        sh.st.borrow_mut().places = places;
        (sh, cc.transport(patient).early_data(true))
    }

    fn server_at(addr: SocketAddr, sc: &crate::ServerConfig) -> Rc<Shared> {
        let bound = super::bind(addr, Some(sc)).unwrap();
        let sh = bound.0.clone();
        giong::spawn(super::drive(bound));
        sh
    }

    /// A burst to many clients at once leaves a few buffers behind, not all
    /// that it took.
    #[test]
    fn a_burst_leaves_few_spare_buffers() {
        giong::block_on(async {
            let (sh, _) = server_with(1);
            let to = sh.local_addr().unwrap();
            let sock = Rc::new(super::UdpSocket::bind("127.0.0.1:0").unwrap());
            for _ in 0..2 * super::SPARE_MAX {
                let one = super::Send {
                    data: vec![0; 1200],
                    to: to.into(),
                    segment: 0,
                    ecn: 0,
                    src: None,
                    past: false,
                };
                super::send(sh.clone(), sock.clone(), one).await;
            }
            assert_eq!(sh.st.borrow().spare.len(), super::SPARE_MAX);
        });
    }

    /// A client without a socket: its packets are given to the server by
    /// hand, as from any address and at any moment.
    struct Peer {
        ep: quinn_proto::Endpoint,
        c: quinn_proto::Connection,
        ch: quinn_proto::ConnectionHandle,
        from: SocketAddr,
        /// Frames its next packet has in place of quinn-proto's.
        frames: Frames,
        /// The time for it, if its clock stands still.
        still: Option<Instant>,
    }

    impl Peer {
        fn new(sh: &Shared, cc: &crate::ClientConfig, from: &str) -> Peer {
            let config = Arc::new(quinn_proto::EndpointConfig::default());
            let mut ep = quinn_proto::Endpoint::new(config, None, true, None);
            let (now, to) = (Instant::now(), sh.local_addr().unwrap());
            let frames = Frames::default();
            let tls = QuicClientConfig::try_from(Arc::clone(&cc.tls)).unwrap();
            let tls = Forger(Arc::new(tls), frames.clone());
            let mut config = quinn_proto::ClientConfig::new(Arc::new(tls));
            let mut transport = cc.transport.to_proto();
            // It may send without an answer.
            let mut window = quinn_proto::congestion::CubicConfig::default();
            window.initial_window(1 << 30);
            transport.congestion_controller_factory(Arc::new(window));
            config.transport_config(Arc::new(transport));
            config.token_store(cc.tokens.clone());
            let (ch, c) = ep.connect(now, config, to, "localhost").unwrap();
            let from = from.parse().unwrap();
            Peer {
                ep,
                c,
                ch,
                from,
                frames,
                still: None,
            }
        }

        fn now(&self) -> Instant {
            self.still.unwrap_or_else(Instant::now)
        }

        /// What it has to send, a datagram each.
        fn flight(&mut self) -> Vec<bytes::BytesMut> {
            let (mut flight, mut buf) = (Vec::new(), Vec::new());
            while let Some(t) = self.c.poll_transmit(self.now(), 1, &mut buf) {
                flight.push(bytes::BytesMut::from(&buf[..t.size]));
                buf.clear();
            }
            flight
        }

        /// Its flight reaches `sh`.
        fn send(&mut self, sh: &Shared) {
            for datagram in self.flight() {
                let mut st = sh.st.borrow_mut();
                st.handle(self.now(), self.from.into(), None, 0, datagram, None);
            }
        }

        /// A datagram of the server's reaches it.
        fn receive(&mut self, sh: &Shared, data: &[u8]) {
            use quinn_proto::DatagramEvent::ConnectionEvent;
            let (now, server) = (self.now(), sh.local_addr().unwrap());
            let mut out = Vec::new();
            if let Some(ConnectionEvent(ch, ev)) =
                self.ep
                    .handle(now, server, None, None, data.into(), &mut out)
            {
                assert_eq!(ch, self.ch);
                self.c.handle_event(ev);
            }
            while let Some(ev) = self.c.poll_endpoint_events() {
                if let Some(ev) = self.ep.handle_event(self.ch, ev) {
                    self.c.handle_event(ev);
                }
            }
            while self.c.poll().is_some() {}
        }

        /// Its first flight, and what the server answers with; the server
        /// sees the end of the handshake with the next flight.
        fn starts(&mut self, sh: &Shared) {
            self.send(sh);
            self.is_answered(sh, self.now());
            assert!(!self.c.is_handshaking());
        }

        /// What the server sends to its address reaches it; timers of the
        /// server's due by `now` go off before.
        fn is_answered(&mut self, sh: &Shared, now: Instant) {
            sh.st.borrow_mut().process(now);
            let sends = std::mem::take(&mut sh.st.borrow_mut().sends);
            let from = self.from;
            for s in sends.iter().filter(|s| s.to.addr() == from) {
                let size = if s.segment > 0 {
                    s.segment
                } else {
                    s.data.len()
                };
                s.data.chunks(size).for_each(|d| self.receive(sh, d));
            }
        }
    }

    /// A client at `203.0.113.66:1` whose connection is up and quiet, with
    /// a stream to write to. Its clock stands still: after three PTOs
    /// quinn-proto goes back to the address before, and it paces by the
    /// round-trip time, which would be that of a machine with much to do.
    fn settled(sh: &Shared, cc: &crate::ClientConfig) -> (Peer, quinn_proto::StreamId) {
        let mut peer = Peer::new(sh, cc, "203.0.113.66:1");
        peer.still = Some(Instant::now());
        peer.starts(sh);
        for _ in 0..3 {
            peer.send(sh);
            peer.is_answered(sh, peer.now());
        }
        assert_eq!(sh.remote_addr(0), peer.from);
        let id = peer.c.streams().open(quinn_proto::Dir::Uni).unwrap();
        (peer, id)
    }

    impl Peer {
        /// It writes 300 bytes, which reach `sh` as from `from`.
        fn says(&mut self, sh: &Shared, id: quinn_proto::StreamId, from: SocketAddr) {
            self.c.send_stream(id).write(&[7; 300]).unwrap();
            let own = std::mem::replace(&mut self.from, from);
            self.send(sh);
            self.from = own;
        }

        /// A packet with a PATH_CHALLENGE, which is answered to `from` and
        /// moves nothing, and the answer to one it never got.
        fn probes(&mut self, sh: &Shared, id: quinn_proto::StreamId, from: SocketAddr) {
            let frames = [[0x1a, 1, 2, 3, 4, 5, 6, 7, 8], [0x1b; 9]].concat();
            *self.frames.lock().unwrap() = Some(frames);
            self.says(sh, id, from);
            self.frames.lock().unwrap().take();
        }

        /// A packet of about 30 bytes and `size` that moves nothing, only
        /// asks for an answer to `from`.
        fn asks(&mut self, sh: &Shared, id: quinn_proto::StreamId, from: SocketAddr, size: usize) {
            let mut frames = vec![0x1a, 1, 2, 3, 4, 5, 6, 7, 8];
            frames.resize(size.max(9), 0);
            *self.frames.lock().unwrap() = Some(frames);
            self.c.send_stream(id).write(&vec![7; size]).unwrap();
            let own = std::mem::replace(&mut self.from, from);
            self.send(sh);
            self.from = own;
            self.frames.lock().unwrap().take();
        }
    }

    /// The server's turn at `now`: how many datagrams it sent to each of
    /// `to`. None of them arrives.
    fn unheard<const N: usize>(sh: &Shared, now: Instant, to: [SocketAddr; N]) -> [usize; N] {
        let mut st = sh.st.borrow_mut();
        st.process(now);
        let sends = std::mem::take(&mut st.sends);
        to.map(|to| sends.iter().filter(|s| s.to.addr() == to).count())
    }

    /// The packets of a client come from another address: that is the
    /// client's once it has answered from there, not before, whatever the
    /// server has sent there (an MTU probe has no PATH_CHALLENGE).
    #[test]
    fn an_address_nobody_has_answered_from_is_not_the_peers() {
        giong::block_on(async {
            let (sh, cc) = server_with(4);
            let (mut peer, id) = settled(&sh, &cc);
            let (home, next) = (peer.from, "203.0.113.67:2".parse().unwrap());
            let now = peer.now();
            let mut sent = 0;
            // Within the client's congestion window: it gets no ACK.
            for _ in 0..10 {
                peer.says(&sh, id, next);
                sent += unheard(&sh, now, [next])[0];
                assert_eq!(sh.remote_addr(0), home, "after {sent} datagrams");
            }
            assert!(sent > 2, "{sent}");
            peer.from = next;
            for _ in 0..5 {
                peer.says(&sh, id, next);
                peer.is_answered(&sh, now);
            }
            assert_eq!(sh.remote_addr(0), next);
        });
    }

    /// The client has answered from its new address, and one more packet
    /// comes from the old one, where nobody is any more, before the server
    /// sends anything. quinn-proto goes back to the new one by itself after
    /// a while, and does not ask there again.
    #[test]
    fn a_packet_from_the_old_address_does_not_undo_the_answer_from_the_new_one() {
        giong::block_on(async {
            let (sh, cc) = server_with(4);
            let (mut peer, id) = settled(&sh, &cc);
            let (home, next) = (peer.from, "203.0.113.67:2".parse().unwrap());
            let now = peer.now();
            peer.from = next;
            peer.says(&sh, id, next);
            peer.is_answered(&sh, now);
            peer.says(&sh, id, next);
            peer.says(&sh, id, home);
            let taken = || sh.st.borrow_mut().conn(0).c.remote_address();
            assert_eq!((taken(), sh.remote_addr(0)), (home, home));
            for tenths in 0..100 {
                unheard(&sh, now + Duration::from_millis(100 * tenths), [home]);
            }
            assert_eq!(taken(), next);
            for secs in 10..20 {
                let now = now + Duration::from_secs(secs);
                peer.still = Some(now);
                peer.c.handle_timeout(now);
                peer.says(&sh, id, next);
                peer.is_answered(&sh, now);
            }
            assert_eq!(sh.remote_addr(0), next);
        });
    }

    /// While the socket is full nothing is made but the first datagram on a
    /// new path (see `process`) and the one that says a connection is
    /// closed, and few answers to strangers are kept. Who has waited for it
    /// goes before who comes now, and a turn makes no more than
    /// [`MADE_AT_ONCE`].
    #[test]
    fn connections_wait_in_line_for_a_full_socket() {
        const N: usize = 20;
        giong::block_on(async {
            let (sh, cc) = server_with(N);
            let at: Vec<SocketAddr> = (0..N)
                .map(|n| {
                    let mut peer = Peer::new(&sh, &cc, &format!("203.0.113.66:{}", n + 1));
                    peer.starts(&sh);
                    for _ in 0..3 {
                        peer.send(&sh);
                        peer.is_answered(&sh, peer.now());
                    }
                    peer.from
                })
                .collect();
            // Later, so that the pacer lets the window go at once.
            let now = Instant::now() + Duration::from_secs(1);
            let mut st = sh.st.borrow_mut();
            let turn = |st: &mut super::State| {
                st.process(now);
                std::mem::take(&mut st.sends)
            };
            // The timers due until then.
            turn(&mut st);

            // Short answers go past what waits, but not past their own.
            for h in 1..4 {
                let c = st.conn(h);
                let id = c.c.plain().streams().open(quinn_proto::Dir::Uni).unwrap();
                c.c.plain().send_stream(id).write(&[7; 100]).unwrap();
                c.told.burst.store([0, 0, 0, 1 << 20][h], Ordering::Relaxed);
            }
            // Of a longer one only the first: two datagrams here.
            let c = st.conn(4);
            let id = c.c.plain().streams().open(quinn_proto::Dir::Uni).unwrap();
            c.c.plain().send_stream(id).write(&[7; 5_000]).unwrap();
            let mtu = usize::from(c.c.current_mtu());
            let sent = super::SHORT_ANSWER - mtu as u64 - 1;
            c.told.burst.store(sent, Ordering::Relaxed);
            (st.full, st.slow, st.past) = (true, true, super::Past::of(50_000));
            st.waiting.push_back(super::Send {
                data: Vec::new(),
                to: at[2].into(),
                segment: 0,
                ecn: 0,
                src: None,
                past: false,
            });
            (1..5).for_each(|h| st.mark(h));
            let mut sends = turn(&mut st);
            sends.sort_by_key(|s| s.to.addr());
            let first = sends[1..].iter().map(|s| s.data.len()).sum::<usize>();
            assert!(first <= 2 * mtu, "{first}");
            let mut sends: Vec<_> = sends.iter().map(|s| (s.to.addr(), s.past)).collect();
            sends.dedup();
            assert_eq!(sends, [(at[1], true), (at[4], true)]);
            assert_eq!(st.line.iter().count(), 3);
            st.waiting.clear();
            (st.full, st.slow, st.past) = (false, false, super::Past::default());
            let mut to: Vec<_> = turn(&mut st).iter().map(|s| s.to).collect();
            to.dedup();
            assert_eq!(to.len(), 3);
            st.conn(3).told.burst.store(0, Ordering::Relaxed);
            for h in 0..N {
                let c = st.conn(h).c.plain();
                let id = c.streams().open(quinn_proto::Dir::Uni).unwrap();
                c.send_stream(id).write(&[7; 100_000]).unwrap();
            }
            st.full = true;
            let told = &st.conn(N - 1).told;
            told.burst.store(1 << 20, Ordering::Relaxed);
            told.rests.store(false, Ordering::Relaxed);
            st.conn(N - 2).moved = true;
            st.mark(N - 2);
            st.mark(N - 1);
            let sends = turn(&mut st);
            let sends: Vec<_> = sends.iter().map(|s| (s.to.addr(), s.segment)).collect();
            assert_eq!(sends, [(at[N - 2], 0)]);

            st.full = false;
            (0..N - 2).for_each(|h| st.mark(h));
            let sends = turn(&mut st);
            let mut served: Vec<_> = sends.iter().map(|s| s.to.addr()).collect();
            served.dedup();
            // The first in line has sent more than the second.
            assert_eq!(served[..2], [at[N - 2], at[N - 1]]);
            let bytes: usize = sends.iter().map(|s| made(s.data.len())).sum();
            let most = MADE_AT_ONCE + 20_000;
            assert!((MADE_AT_ONCE..most).contains(&bytes), "{bytes}");
            assert!(served.len() < N && st.wake, "{served:?}");
            // The rest in turns that follow at once.
            for _ in 0..N {
                served.extend(turn(&mut st).iter().map(|s| s.to.addr()));
            }
            at.iter().for_each(|a| assert!(served.contains(a), "{a}"));
            assert!(st.line.is_empty() && !st.wake);

            st.full = true;
            let c = st.conn(0);
            c.c.plain().close(now, 0u32.into(), Bytes::new());
            c.told.closing.store(true, Ordering::Relaxed);
            st.mark(0);
            let sends: Vec<_> = turn(&mut st).iter().map(|s| s.to.addr()).collect();
            assert_eq!(sends, [at[0]]);
            for _ in 0..2 * ANSWERS_WAITING {
                // Of a version there is not.
                let mut d = [0x8a; 1200];
                d[5] = 8;
                d[14] = 8;
                st.handle(now, at[0].into(), None, 0, d[..].into(), None);
                let answers = std::mem::take(&mut st.sends);
                st.waiting.extend(answers);
            }
            assert_eq!(st.waiting.len(), ANSWERS_WAITING);
        });
    }

    /// However many wait for a full socket, a connection that closes says
    /// so: it may be gone when there is room.
    #[test]
    fn a_full_socket_keeps_no_goodbye_back() {
        giong::block_on(async {
            let (sh, cc) = server_with(1);
            let (mut peer, id) = settled(&sh, &cc);
            let now = peer.now();
            let mut st = sh.st.borrow_mut();
            st.process(now);
            st.sends.clear();
            st.full = true;
            let place = |n| super::Send {
                data: Vec::new(),
                to: SocketAddr::from(([203, 0, 113, 1], n)).into(),
                segment: 0,
                ecn: 0,
                src: None,
                past: false,
            };
            st.waiting = (1..=ANSWERS_WAITING as u16).map(place).collect();
            drop(st);
            sh.close_conn(0, 0, b"");
            for told in [1, 0, 0] {
                let mut st = sh.st.borrow_mut();
                st.process(now);
                let sends = std::mem::take(&mut st.sends);
                let to: Vec<_> = sends.iter().map(|s| s.to.addr()).collect();
                assert_eq!(to, vec![peer.from; told]);
                drop(st);
                peer.says(&sh, id, peer.from);
            }
        });
    }

    /// What comes for a closed connection has quinn-proto say once more that
    /// it is closed. A peer that goes on sending while the socket is full
    /// does not fill the memory with that.
    #[test]
    fn a_closed_connection_leaves_little_to_a_full_socket() {
        giong::block_on(async {
            let (sh, cc) = server_with(1);
            let (mut peer, id) = settled(&sh, &cc);
            let now = peer.now();
            sh.st.borrow_mut().process(now);
            sh.close_conn(0, 0, b"");
            let mut st = sh.st.borrow_mut();
            st.sends.clear();
            st.full = true;
            let place = |n| super::Send {
                data: Vec::new(),
                to: SocketAddr::from(([203, 0, 113, 1], n)).into(),
                segment: 0,
                ecn: 0,
                src: None,
                past: false,
            };
            st.waiting = (3..ANSWERS_WAITING as u16).map(place).collect();
            drop(st);
            for _ in 0..10 {
                peer.says(&sh, id, peer.from);
                let mut st = sh.st.borrow_mut();
                st.process(now);
                let sends = std::mem::take(&mut st.sends);
                st.waiting.extend(sends);
            }
            let mut st = sh.st.borrow_mut();
            assert_eq!(st.waiting.len(), ANSWERS_WAITING);
            // It is told once more when there is room.
            st.waiting.clear();
            st.full = false;
            st.process(now);
            let to: Vec<_> = st.sends.iter().map(|s| s.to.addr()).collect();
            assert_eq!(to, [peer.from]);
        });
    }

    /// A turn that has made enough says nothing about the socket. Only one
    /// that is full holds the windows back, also of those already in line.
    #[test]
    fn a_long_turn_does_not_hold_a_window_back() {
        giong::block_on(async {
            let (sh, cc) = server_with(1);
            let (peer, _) = settled(&sh, &cc);
            let told = |st: &mut super::State| {
                let told = &st.conn(0).told.turned_away;
                told.swap(false, Ordering::Relaxed)
            };
            {
                let mut st = sh.st.borrow_mut();
                st.made = MADE_AT_ONCE;
                st.process_one(0, peer.now());
                assert!(st.conn(0).in_line && !told(&mut st));
                st.fill();
                assert!(told(&mut st));
                st.process_one(0, peer.now());
                assert!(told(&mut st));
                // Room again: those in line go on at once, and nothing is left
                // of the socket that was full.
                (st.full, st.wake) = (true, false);
            }
            let sock = Rc::new(super::UdpSocket::bind("127.0.0.1:0").unwrap());
            super::send_waiting(sh.clone(), sock, std::future::ready(())).await;
            let mut st = sh.st.borrow_mut();
            assert!(st.line.is_empty() && !st.full);
            st.made = MADE_AT_ONCE;
            st.process_one(0, peer.now());
            assert!(!told(&mut st));
        });
    }

    /// Once there is room again those in line have their turn, whatever else
    /// the worker does until the driver comes. That one is woken for a
    /// deadline before the one it knows of, or if it was the last turn.
    #[test]
    fn who_is_in_line_does_not_wait_for_the_driver() {
        giong::block_on(async {
            let (sh, cc) = server_with(1);
            // Its answers come back to the test's own socket.
            let to = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            to.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let (peer, _) = settled(&sh, &cc);
            // The driver has a turn, and knows of its idle timeout.
            giong::time::sleep(Duration::from_millis(5)).await;
            assert!(sh.st.borrow().comes.is_some());
            // The connection's clock, which stands still: its deadlines are
            // after it, however long the turn above was in coming.
            let now = peer.now();
            let late = now + Duration::from_secs(3_600);
            for (comes, wakes) in [(Some(now), false), (Some(late), true), (None, true)] {
                {
                    let mut st = sh.st.borrow_mut();
                    st.full = true;
                    st.process_one(0, peer.now());
                    assert!(st.conn(0).in_line);
                    // It is sent as if a turn had made it.
                    let data = vec![7; 100];
                    let to = to.local_addr().unwrap().into();
                    let (segment, ecn, src) = (0, 0, None);
                    st.sends.push(super::Send {
                        data,
                        to,
                        segment,
                        ecn,
                        src,
                        past: false,
                    });
                    (st.comes, st.wake) = (comes, false);
                }
                super::send_waiting(sh.clone(), sh.sock(), std::future::ready(())).await;
                assert_eq!(to.recv(&mut [0; 200]).unwrap(), 100);
                let st = sh.st.borrow();
                assert!(st.line.is_empty() && !st.full);
                assert_eq!(st.wake, wakes, "{comes:?}");
            }
            let last = server_with(1).0;
            {
                let mut st = last.st.borrow_mut();
                (st.closed, st.full, st.comes) = (true, true, Some(now));
                st.line.push(0, 0, now);
            }
            super::send_waiting(last.clone(), last.sock(), std::future::ready(())).await;
            assert!(last.st.borrow().wake);
        });
    }

    /// The timers are for the driver, which reads first what has come.
    #[test]
    fn who_is_in_line_leaves_the_timers_alone() {
        giong::block_on(async {
            // Before every deadline that the connection has by itself.
            let past = Instant::now();
            let (sh, cc) = server_with(1);
            let (peer, _) = settled(&sh, &cc);
            let now = peer.now();
            {
                let mut st = sh.st.borrow_mut();
                (st.full, st.wake, st.comes) = (true, false, Some(now));
                st.conn(0).armed = Some(past);
                st.timers.push(std::cmp::Reverse((past, 0)));
                // Of a connection that has ended.
                st.line.push(99, 0, now);
            }
            super::send_waiting(sh.clone(), sh.sock(), std::future::ready(())).await;
            let mut st = sh.st.borrow_mut();
            assert!(st.line.is_empty() && st.wake);
            assert_eq!(st.timers.peek(), Some(&std::cmp::Reverse((past, 0))));
            st.process(now);
            assert_ne!(st.timers.peek(), Some(&std::cmp::Reverse((past, 0))));
        });
    }

    /// So it is while there are more in line than one turn is for.
    #[test]
    fn the_driver_hears_of_a_deadline_while_others_are_in_line() {
        giong::block_on(async {
            let (sh, cc) = server_with(1);
            let _peer = settled(&sh, &cc);
            slow::socket(Some(sh.local_addr().unwrap().port()));
            slow::keeps(20_000, Duration::from_secs(60));
            let (now, woken) = (Instant::now(), Arc::<slow::Woken>::default());
            {
                let mut st = sh.st.borrow_mut();
                let c = st.conn(0).c.plain();
                let id = c.streams().open(quinn_proto::Dir::Uni).unwrap();
                c.send_stream(id).write(&[7; 100_000]).unwrap();
                st.mark(0);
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
            assert!(woken.0.load(Ordering::Relaxed));
            slow::socket(None);
        });
    }

    /// What is acknowledged grows the window if it was full, even when the
    /// socket was too, and not when only the socket held the connection
    /// back.
    #[test]
    fn a_window_that_a_full_socket_leaves_unused_does_not_grow() {
        giong::block_on(async {
            let (sh, cc) = server_with(1);
            let (mut peer, _) = settled(&sh, &cc);
            let window = || sh.st.borrow_mut().conn(0).c.stats().path.cwnd;
            let mut acknowledged = |moved: bool| {
                // The pacer lets the window go at once.
                let now = peer.now() + Duration::from_secs(1);
                peer.still = Some(now);
                sh.st.borrow_mut().conn(0).moved = moved;
                sh.st.borrow_mut().mark(0);
                peer.is_answered(&sh, now);
                sh.st.borrow_mut().full = true;
                sh.st.borrow_mut().fill();
                sh.st.borrow_mut().mark(0);
                peer.is_answered(&sh, now);
                peer.still = Some(now + Duration::from_millis(30));
                peer.c.handle_timeout(peer.now());
                peer.send(&sh);
                window()
            };
            {
                let mut st = sh.st.borrow_mut();
                let c = st.conn(0).c.plain();
                let id = c.streams().open(quinn_proto::Dir::Uni).unwrap();
                c.send_stream(id).write(&[7; 100_000]).unwrap();
            }
            let before = window();
            let grown = acknowledged(false);
            assert!(grown > before, "{before} and {grown}");
            // One datagram goes, and the socket is full.
            assert_eq!(acknowledged(true), grown);
        });
    }

    /// A flight that filled the window grows it by all that is acknowledged
    /// of it, though the socket is full before the second ACK comes.
    #[test]
    fn a_full_window_grows_for_each_ack_while_the_socket_is_full() {
        giong::block_on(async {
            let (sh, cc) = server_with(1);
            let (mut peer, _) = settled(&sh, &cc);
            let window = || sh.st.borrow_mut().conn(0).c.stats().path.cwnd;
            peer.still = Some(peer.now() + Duration::from_secs(1));
            {
                let mut st = sh.st.borrow_mut();
                let c = st.conn(0).c.plain();
                let id = c.streams().open(quinn_proto::Dir::Uni).unwrap();
                c.send_stream(id).write(&[7; 100_000]).unwrap();
                st.mark(0);
                st.process(peer.now());
                st.full = true;
                st.fill();
            }
            let sends = std::mem::take(&mut sh.st.borrow_mut().sends);
            let (before, mut acks) = (window(), 0);
            for s in &sends {
                let size = if s.segment > 0 {
                    s.segment
                } else {
                    s.data.len()
                };
                for d in s.data.chunks(size) {
                    let first = peer.c.stats().frame_tx.acks;
                    peer.receive(&sh, d);
                    peer.send(&sh);
                    acks += peer.c.stats().frame_tx.acks - first;
                    sh.st.borrow_mut().process(peer.now());
                }
            }
            let sent: usize = sends.iter().map(|s| s.data.len()).sum();
            let grown = window() - before;
            assert!(
                acks > 2 && grown * 10 > sent as u64 * 7,
                "{acks}: {grown} of {sent}"
            );
        });
    }

    /// What stays in the socket, whatever the interface takes, does not hold
    /// the other connections up for as long as its buffer is small.
    #[test]
    fn a_batch_that_waits_for_long_gets_the_socket_more_room() {
        giong::block_on(async {
            let (sh, cc) = server_with(1);
            let (peer, _) = settled(&sh, &cc);
            {
                let mut st = sh.st.borrow_mut();
                let c = st.conn(0).c.plain();
                let id = c.streams().open(quinn_proto::Dir::Uni).unwrap();
                c.send_stream(id).write(&[7; 100_000]).unwrap();
                st.mark(0);
            }
            slow::socket(Some(sh.local_addr().unwrap().port()));
            slow::keeps(20_000, Duration::from_secs(60));
            slow::says(15_000);
            let first = {
                let mut st = sh.st.borrow_mut();
                st.depth = Depth::less(20_000, Instant::now());
                st.process(peer.now());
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
            let (sh, _cc) = server_with(1);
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
            let (sh, cc) = server_with(1);
            let _peer = settled(&sh, &cc);
            let now = Instant::now();
            slow::socket(Some(sh.local_addr().unwrap().port()));
            sh.st.borrow_mut().depth = Depth::less(20_000, now);
            slow::resize(&sh.sock(), 20_000);
            let push = |sent| {
                let mut st = sh.st.borrow_mut();
                (st.slow, st.full) = (true, true);
                st.line.push(0, sent, now);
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
            let (sh, cc) = server_with(1);
            let (peer, _) = settled(&sh, &cc);
            {
                let mut st = sh.st.borrow_mut();
                let c = st.conn(0).c.plain();
                let id = c.streams().open(quinn_proto::Dir::Uni).unwrap();
                c.send_stream(id).write(&[7; 100_000]).unwrap();
                st.mark(0);
            }
            slow::socket(Some(sh.local_addr().unwrap().port()));
            // The peer has not said yet what it has of the last round.
            let now = peer.now();
            let mut sends = {
                let mut st = sh.st.borrow_mut();
                st.depth = Depth::less(20_000, now);
                st.process(now);
                std::mem::take(&mut st.sends)
            };
            let made: usize = sends.iter().map(|s| s.data.len()).sum();
            let mtu = usize::from(sh.st.borrow_mut().conn(0).c.current_mtu());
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

    /// The time in line counts for the pacer: it would have let that much go.
    #[test]
    fn who_has_waited_in_line_is_not_paced_for_it() {
        giong::block_on(async {
            let (sh, cc) = server_with(1);
            let (mut peer, _) = settled(&sh, &cc);
            let ms = Duration::from_millis(1);
            {
                let mut st = sh.st.borrow_mut();
                let c = st.conn(0).c.plain();
                let id = c.streams().open(quinn_proto::Dir::Uni).unwrap();
                c.send_stream(id).write(&[7; 2_000_000]).unwrap();
                st.mark(0);
            }
            // Some round trips of 100 ms, for a window of many datagrams.
            let path = || sh.st.borrow_mut().conn(0).c.stats().path;
            while path().cwnd < 100_000 {
                peer.is_answered(&sh, peer.now());
                peer.still = Some(peer.now() + 100 * ms);
                peer.c.handle_timeout(peer.now());
                peer.send(&sh);
            }
            let path = path();
            let mut st = sh.st.borrow_mut();
            let mut sent = |now, full| {
                st.full = full;
                st.slow |= full;
                st.mark(0);
                st.process(now);
                let sends = std::mem::take(&mut st.sends);
                sends.iter().map(|s| s.data.len()).sum::<usize>()
            };
            let now = peer.now();
            let burst = sent(now, false);
            assert!(burst > 5_000 && sent(now, false) == 0, "{burst}");
            assert_eq!(sent(now + 20 * ms, true), 0);
            let waited = sent(now + 40 * ms, false);
            let rate = path.cwnd as f64 * 1.25 / path.rtt.as_secs_f64();
            let due = (rate * 0.02) as usize;
            assert!(waited > due && waited < due + 20_000, "{waited} for {due}");
            // And no more: the pacer is asked again.
            assert_eq!(sent(now + 40 * ms, false), 0);
            // After a long wait, what the window has room for.
            assert_eq!(sent(now + 50 * ms, true), 0);
            let turns = std::iter::repeat_with(|| sent(now + 140 * ms, false));
            let rest: usize = turns.take_while(|n| *n > 0).sum();
            let (all, window) = (burst + waited + rest, path.cwnd as usize);
            assert!(all <= window && all + 20_000 > window, "{all} of {window}");
        });
    }

    /// What a connection has sent counts until the peer has all there was, and
    /// not less while it stands in line.
    #[test]
    fn a_connection_at_rest_has_sent_nothing() {
        giong::block_on(async {
            let (sh, cc) = server_with(1);
            let (mut peer, _) = settled(&sh, &cc);
            let burst = || {
                sh.st
                    .borrow_mut()
                    .conn(0)
                    .told
                    .burst
                    .load(Ordering::Relaxed)
            };
            let turn = |full, write: usize| {
                let mut st = sh.st.borrow_mut();
                st.full = full;
                if write > 0 {
                    let c = st.conn(0).c.plain();
                    let id = c.streams().open(quinn_proto::Dir::Uni).unwrap();
                    c.send_stream(id).write(&vec![7; write]).unwrap();
                    st.mark(0);
                }
            };
            let acknowledges = |peer: &mut Peer| {
                peer.still = Some(peer.now() + Duration::from_millis(30));
                peer.c.handle_timeout(peer.now());
                peer.send(&sh);
                sh.st.borrow_mut().process(peer.now());
            };
            turn(false, 5_000);
            peer.is_answered(&sh, peer.now());
            turn(true, 1);
            sh.st.borrow_mut().process(peer.now());
            assert!(sh.st.borrow_mut().conn(0).in_line);
            acknowledges(&mut peer);
            assert!(burst() > 5_000, "{}", burst());
            turn(false, 0);
            peer.is_answered(&sh, peer.now());
            acknowledges(&mut peer);
            assert_eq!(burst(), 0);
            // All but the last datagram has come, and is acknowledged.
            turn(false, 5_000);
            sh.st.borrow_mut().process(peer.now());
            let sends = std::mem::take(&mut sh.st.borrow_mut().sends);
            let datagrams = sends.iter().flat_map(|s| {
                let size = if s.segment > 0 {
                    s.segment
                } else {
                    s.data.len()
                };
                s.data.chunks(size)
            });
            let datagrams: Vec<_> = datagrams.collect();
            let (_, came) = datagrams.split_last().unwrap();
            assert!(!came.is_empty());
            came.iter().for_each(|d| peer.receive(&sh, d));
            acknowledges(&mut peer);
            assert!(burst() > 5_000, "{}", burst());
        });
    }

    /// A stream that is stopped after the peer has ended it gives its place
    /// back at once: a peer that waits for it with nothing under way sends
    /// nothing that would have quinn-proto look.
    #[test]
    fn a_stopped_stream_gives_its_place_back() {
        giong::block_on(async {
            let (server_tls, client_tls) = tls();
            let one = crate::TransportConfig::default().max_streams(1, 1);
            let sc = crate::ServerConfig::new(server_tls).unwrap().transport(one);
            let cc = crate::ClientConfig::new(client_tls).unwrap();
            let sh = server_at("127.0.0.1:0".parse().unwrap(), &sc);
            let mut peer = Peer::new(&sh, &cc, "203.0.113.66:1");
            peer.starts(&sh);
            let now = Instant::now();
            let id = peer.c.streams().open(quinn_proto::Dir::Uni).unwrap();
            peer.c.send_stream(id).write(b"unread").unwrap();
            peer.c.send_stream(id).finish().unwrap();
            for _ in 0..4 {
                peer.send(&sh);
                peer.is_answered(&sh, now);
            }
            let s = crate::engine::Sid {
                id: id.into(),
                early: false,
            };
            sh.stop(0, s, 0);
            peer.is_answered(&sh, now);
            assert!(peer.c.streams().open(quinn_proto::Dir::Uni).is_some());
        });
    }

    /// The server comes to a move late, and nothing it sends is answered.
    /// quinn-proto then has no packet of the path it is on in flight, and
    /// the timer for one is still set, which it asserts never happens. Nor
    /// does it with a socket that is full all the time.
    #[test]
    fn a_move_leaves_no_timer_behind() {
        // The round-trip time, and with it the timers, is that of before.
        let next = "203.0.113.66:2".parse().unwrap();
        for (back, answers, full, late) in
            (0..32).map(|n| (n & 1 > 0, n & 2 > 0, n & 4 > 0, n >> 3))
        {
            giong::block_on(async {
                let (sh, cc) = server_with(4);
                let (mut peer, id) = settled(&sh, &cc);
                // All that the server sent so far is acknowledged.
                for _ in 0..10 {
                    let now = peer.now() + Duration::from_millis(30);
                    peer.still = Some(now);
                    peer.is_answered(&sh, now);
                    peer.c.handle_timeout(now);
                    peer.send(&sh);
                }
                let (home, now) = (peer.from, peer.now());
                if answers {
                    let mut st = sh.st.borrow_mut();
                    let down = st
                        .conn(0)
                        .c
                        .plain()
                        .streams()
                        .open(quinn_proto::Dir::Uni)
                        .unwrap();
                    let _ = st.conn(0).c.plain().send_stream(down).write(&[7; 5000]);
                    st.mark(0);
                    st.process(now);
                }
                peer.says(&sh, id, next);
                if back {
                    peer.says(&sh, id, home);
                }
                sh.st.borrow_mut().full = full;
                let late = now + Duration::from_millis([1, 20, 100, 400][late]);
                for n in 0..600 {
                    unheard(&sh, late + n * Duration::from_millis(10), [home]);
                }
                assert_eq!(sh.remote_addr(0), home);
            });
        }
    }

    /// While the server waits for an answer from the forged address, the
    /// client asks for one at its own: that datagram has no PATH_CHALLENGE,
    /// and says nothing about the forged address.
    #[test]
    fn an_answer_to_the_client_does_not_prove_the_address_it_forged() {
        giong::block_on(async {
            let (sh, cc) = server_with(4);
            let (mut peer, id) = settled(&sh, &cc);
            let (home, forged) = (peer.from, "203.0.113.67:2".parse().unwrap());
            let now = peer.now();
            // Three times what came is all that goes to the forged address.
            for _ in 0..4 {
                peer.says(&sh, id, forged);
                peer.probes(&sh, id, home);
                assert!(unheard(&sh, now, [home])[0] > 0);
                assert_eq!(sh.remote_addr(0), home);
            }
        });
    }

    /// A client that has a connection sends as from one address after
    /// another, none of which answers. Each gets one datagram of 1,200 bytes
    /// at most, and only a few get one.
    #[test]
    fn a_client_cannot_have_one_address_after_another_flooded() {
        giong::block_on(async {
            let (sh, cc) = server_with(4);
            let (mut peer, id) = settled(&sh, &cc);
            let (home, now) = (peer.from, peer.now());
            let forged = |i: u16| SocketAddr::from(([198, 51, (i >> 8) as u8, i as u8], 443));
            let taken = || sh.st.borrow_mut().conn(0).c.remote_address();
            let mut to = std::collections::HashMap::new();
            for i in 0..1000 {
                peer.says(&sh, id, forged(i));
                // It may come home at any time.
                if i % 3 == 0 {
                    peer.says(&sh, id, home);
                    assert_eq!(taken(), home);
                }
                let mut st = sh.st.borrow_mut();
                st.process(now);
                for s in std::mem::take(&mut st.sends) {
                    *to.entry(s.to.addr()).or_insert(0) += s.data.len();
                }
            }
            assert!(to.remove(&home).is_some());
            let bytes: usize = to.values().sum();
            assert!(
                to.len() <= 8 && bytes <= 8 * 1200,
                "{bytes} bytes to {} addresses",
                to.len()
            );
            assert_eq!(sh.remote_addr(0), home);
            // Later it is followed again.
            let next = forged(1000);
            peer.still = Some(now + Duration::from_secs(1));
            peer.says(&sh, id, next);
            assert_eq!(taken(), next);
        });
    }

    /// Nor with packets that move nothing: each asks for an answer of 1,200
    /// bytes. The client knows the numbers of the server's packets, and
    /// acknowledges those it never gets.
    #[test]
    fn an_answer_elsewhere_is_three_times_the_question_at_most() {
        for (size, due) in [(9, 0), (300, 0), (360, 0), (400, 1200), (1100, 1200)] {
            giong::block_on(async {
                let (sh, cc) = server_with(4);
                let (mut peer, id) = settled(&sh, &cc);
                let (home, start) = (peer.from, peer.now());
                for i in 0..200u8 {
                    let now = start + Duration::from_millis(1) * u32::from(i);
                    peer.still = Some(now);
                    peer.c.handle_timeout(now);
                    peer.c.ping();
                    peer.send(&sh);
                    // Up to three before the server's turn.
                    let elsewhere = |n| SocketAddr::from(([198, 51, n, i], 443));
                    for n in 0..=i % 3 {
                        peer.asks(&sh, id, elsewhere(n), size);
                    }
                    let mut st = sh.st.borrow_mut();
                    st.process(now);
                    let sends = std::mem::take(&mut st.sends);
                    drop(st);
                    for n in 0..=i % 3 {
                        let to = sends.iter().filter(|s| s.to.addr() == elsewhere(n));
                        let bytes: usize = to.map(|s| s.data.len()).sum();
                        assert_eq!(bytes, due, "the answer to {size} bytes and a header");
                    }
                    sends.iter().for_each(|s| peer.receive(&sh, &s.data));
                }
                assert_eq!(sh.remote_addr(0), home);
            });
        }
    }

    /// What the server sends to `to` within ten seconds of `now`, where
    /// nothing answers.
    fn bytes_to(sh: &Shared, now: Instant, to: SocketAddr) -> usize {
        let mut st = sh.st.borrow_mut();
        for tenths in 0..100 {
            st.process(now + Duration::from_millis(100 * tenths));
        }
        let sends = std::mem::take(&mut st.sends);
        let to = sends.iter().filter(|s| s.to.addr() == to);
        to.map(|s| s.data.len()).sum()
    }

    /// A client's first packet names an address it cannot be reached at, and
    /// more comes for the connection from where it is. That is not read, and
    /// lets the server send no more to the first address, also once the
    /// connection is closed.
    #[test]
    fn what_comes_from_elsewhere_buys_a_new_address_nothing() {
        giong::block_on(async {
            let (sh, cc) = server_with(4);
            let mut peer = Peer::new(&sh, &cc, "198.51.100.7:443");
            let (forged, now) = (peer.from, Instant::now());
            peer.still = Some(now);
            let flight = peer.flight();
            let got: usize = flight.iter().map(|d| d.len()).sum();
            let home = "203.0.113.66:1".parse().unwrap();
            for from in [[forged; 1].as_slice(), &[home; 20]].concat() {
                for d in &flight {
                    let mut st = sh.st.borrow_mut();
                    st.handle(now, from.into(), None, 0, d.clone(), None);
                }
            }
            let sent = bytes_to(&sh, now, forged);
            // quinn-proto sends one datagram more than it may.
            assert!(sent <= 3 * got + 1200, "{sent} bytes for {got}");
            let mut st = sh.st.borrow_mut();
            let c = st.conn(0);
            c.c.plain().close(now, 0u32.into(), bytes::Bytes::new());
            assert!(!c.c.is_handshaking());
            assert_eq!(c.comes_from(forged, now), Some(forged));
            assert_eq!(c.comes_from(home, now), None);
        });
    }

    /// The same with a client that has a connection and names another
    /// address, from which nothing answers, then sends from its own what
    /// cannot be read.
    #[test]
    fn what_comes_from_home_buys_the_next_address_nothing() {
        giong::block_on(async {
            let (sh, cc) = server_with(4);
            let (mut peer, id) = settled(&sh, &cc);
            let (home, now) = (peer.from, peer.now());
            let forged: SocketAddr = "198.51.100.7:443".parse().unwrap();
            peer.c.send_stream(id).write(&[7; 30]).unwrap();
            let flight = peer.flight();
            let got: usize = flight.iter().map(|d| d.len()).sum();
            let mut st = sh.st.borrow_mut();
            let c = st.conn(0).c.plain();
            let down = c.streams().open(quinn_proto::Dir::Uni).unwrap();
            c.send_stream(down).write(&[1; 300_000]).unwrap();
            for d in &flight {
                st.handle(now, forged.into(), None, 0, d.clone(), None);
            }
            for _ in 0..20 {
                let mut d = flight[0].clone();
                d.resize(1200, 7);
                st.handle(now, home.into(), None, 0, d, None);
            }
            drop(st);
            let sent = bytes_to(&sh, now, forged);
            assert!((1200..=3 * got + 1200).contains(&sent), "{sent} for {got}");
        });
    }

    /// A client moves, and `late` datagrams it had sent before come behind
    /// the first one from its new address, `size` bytes each: it is asked
    /// there at once, and what the server has for it goes on.
    #[test]
    fn old_packets_do_not_hold_up_a_client_that_moves() {
        const WAY: Duration = Duration::from_millis(20);
        for (late, size) in [(0, 0), (1, 500), (1, 1100), (3, 1100), (10, 1100), (12, 1)] {
            giong::block_on(async {
                let (sh, cc) = server_with(4);
                let (mut peer, id) = settled(&sh, &cc);
                let (home, next) = (peer.from, "203.0.113.77:1".parse().unwrap());
                let mut before = Vec::new();
                for _ in 0..late {
                    peer.c.send_stream(id).write(&vec![7; size]).unwrap();
                    before.extend(peer.flight());
                }
                peer.c.send_stream(id).write(&[7; 30]).unwrap();
                let first = peer.flight();
                peer.from = next;
                let start = peer.now();
                let mut st = sh.st.borrow_mut();
                let c = st.conn(0).c.plain();
                let down = c.streams().open(quinn_proto::Dir::Uni).unwrap();
                c.send_stream(down).write(&[1; 100_000]).unwrap();
                for d in first {
                    st.handle(start, next.into(), None, 0, d, None);
                }
                for d in before {
                    st.handle(start, home.into(), None, 0, d, None);
                }
                drop(st);
                // What is on its way, and when it arrives.
                let mut up = std::collections::VecDeque::new();
                let mut downward = std::collections::VecDeque::new();
                let (mut proven, mut bytes) = (None, 0);
                for ms in 0..1000 {
                    let now = start + Duration::from_millis(ms);
                    let mut st = sh.st.borrow_mut();
                    while up.front().is_some_and(|&(at, _)| at <= now) {
                        let d = up.pop_front().unwrap().1;
                        st.handle(now, next.into(), None, 0, d, None);
                    }
                    st.process(now);
                    for s in std::mem::take(&mut st.sends) {
                        if s.to.addr() == next {
                            let size = if s.segment > 0 {
                                s.segment
                            } else {
                                s.data.len()
                            };
                            let datagrams = s.data.chunks(size);
                            downward.extend(datagrams.map(|d| (now + WAY, d.to_vec())));
                        }
                    }
                    drop(st);
                    if proven.is_none() && sh.remote_addr(0) == next {
                        proven = Some(ms);
                    }
                    peer.still = Some(now);
                    while downward.front().is_some_and(|&(at, _)| at <= now) {
                        let d = downward.pop_front().unwrap().1;
                        bytes += d.len();
                        peer.receive(&sh, &d);
                    }
                    peer.c.handle_timeout(now);
                    up.extend(peer.flight().into_iter().map(|d| (now + WAY, d)));
                }
                assert!(
                    proven.is_some_and(|ms| ms <= 50) && bytes >= 100_000,
                    "{late} of {size}: proven after {proven:?} ms, {bytes} bytes in a second"
                );
            });
        }
    }

    /// The answer from one address and the first packet from the next come
    /// to the server together.
    #[test]
    fn a_client_that_moves_as_soon_as_it_has_answered_is_followed() {
        giong::block_on(async {
            let (sh, cc) = server_with(4);
            let (mut peer, id) = settled(&sh, &cc);
            for i in 0..100 {
                let now = peer.now() + Duration::from_millis(30);
                peer.still = Some(now);
                peer.c.handle_timeout(now);
                peer.from = SocketAddr::from(([198, 51, 100, i], 443));
                let from = peer.from;
                peer.says(&sh, id, from);
                assert_eq!(sh.st.borrow_mut().conn(0).c.remote_address(), from);
                peer.is_answered(&sh, now);
                peer.send(&sh);
            }
            assert!(!peer.c.is_closed());
        });
    }

    /// A client behind something that sends its packets out by several
    /// addresses in turns: all of them are read, wherever the server has the
    /// client, also the answer that proves the address it was asked at.
    #[test]
    fn what_comes_by_many_addresses_in_turns_is_read() {
        for by in [2, 4, 16] {
            giong::block_on(async {
                let (sh, cc) = server_with(4);
                let (mut peer, id) = settled(&sh, &cc);
                let (home, now) = (peer.from, peer.now());
                let by = |i: u16| SocketAddr::from(([203, 0, 113, 66], 1 + i % by));
                let read = || sh.st.borrow_mut().conn(0).c.stats().frame_rx.stream;
                let before = read();
                for i in 0..100 {
                    peer.says(&sh, id, by(i));
                    unheard(&sh, now, [home]);
                }
                assert_eq!(read() - before, 100);
                // A second later it moves once more. It hears the server there,
                // and its answer goes out by yet another address.
                let (next, now) = (by(1), now + Duration::from_secs(1));
                peer.still = Some(now);
                unheard(&sh, now, [home]);
                peer.says(&sh, id, next);
                peer.from = next;
                peer.is_answered(&sh, now);
                assert_eq!(sh.remote_addr(0), home);
                peer.from = "203.0.113.66:99".parse().unwrap();
                peer.send(&sh);
                unheard(&sh, now, [home]);
                assert_eq!(sh.remote_addr(0), next);
            });
        }
    }

    /// What goes to a loopback address is for a program on this machine.
    #[test]
    fn a_client_from_elsewhere_is_not_followed_to_this_machine() {
        giong::block_on(async {
            let (sh, cc) = server_with(4);
            let (mut peer, id) = settled(&sh, &cc);
            let home = peer.from;
            let taken = || sh.st.borrow_mut().conn(0).c.remote_address();
            for here in ["127.0.0.1:53", "[::ffff:127.0.0.1]:53", "[::1]:53"] {
                peer.says(&sh, id, here.parse().unwrap());
                assert_eq!(taken(), home, "{here}");
            }
            // One that is on this machine may.
            sh.st.borrow_mut().conn(0).at = "127.0.0.1:443".parse().unwrap();
            let here = "127.0.0.2:53".parse().unwrap();
            peer.says(&sh, id, here);
            assert_eq!(taken(), here);
        });
    }

    /// One that answers from where it goes may go on for good.
    #[test]
    fn a_client_that_answers_is_followed_everywhere() {
        giong::block_on(async {
            let (sh, cc) = server_with(4);
            let (mut peer, id) = settled(&sh, &cc);
            let now = peer.now();
            for i in 0..100 {
                peer.from = SocketAddr::from(([198, 51, 100, i], 443));
                for _ in 0..3 {
                    let from = peer.from;
                    peer.says(&sh, id, from);
                    peer.is_answered(&sh, now);
                }
                assert_eq!(sh.remote_addr(0), peer.from);
            }
        });
    }

    /// The server closes the connection while it waits for an answer from
    /// the forged address, where the end of it then goes without a
    /// PATH_CHALLENGE. The client has sent the answer to one it never got.
    #[test]
    fn the_end_of_a_connection_does_not_prove_an_address() {
        giong::block_on(async {
            let (sh, cc) = server_with(4);
            let (mut peer, id) = settled(&sh, &cc);
            let (home, forged) = (peer.from, "203.0.113.67:2".parse().unwrap());
            let now = peer.now();
            peer.probes(&sh, id, home);
            unheard(&sh, now, [home]);
            peer.says(&sh, id, forged);
            sh.close_conn(0, 0, b"");
            assert_eq!(unheard(&sh, now, [forged]), [1]);
            assert_eq!(sh.remote_addr(0), home);
        });
    }

    /// A client that resumes sends its 0-RTT data as from elsewhere: until
    /// the handshake is over a connection has the address it began from.
    #[test]
    fn early_data_from_elsewhere_moves_nothing() {
        giong::block_on(async {
            let (sh, cc) = server_with(4);
            let _first = gets_a_place(&sh, &cc).await;
            assert!(sh.accept().await.is_some());
            let mut peer = resumes(&sh, &cc, "203.0.113.66:1", 0).await;
            let (home, forged) = (peer.from, "203.0.113.67:2".parse().unwrap());
            peer.send(&sh);
            let h = sh.st.borrow().conns.iter().flatten().count() - 1;
            let id = peer.c.streams().open(quinn_proto::Dir::Uni).unwrap();
            // From its own address the server reads what it says.
            for (from, read) in [(forged, 0), (home, 1), (forged, 1)] {
                peer.says(&sh, id, from);
                sh.st.borrow_mut().process(Instant::now());
                let got = sh.st.borrow_mut().conn(h).c.stats().frame_rx.stream;
                assert_eq!((got, sh.remote_addr(h)), (read, home), "from {from}");
            }
        });
    }

    /// Whatever a client with two addresses of its own does with packets
    /// from there and from three it cannot be reached at (one of them its
    /// own IP address with another port), the server takes none of the
    /// three for its address. And it takes the one the client settles at.
    ///
    /// GIONG_ADDRESS_RUNS=5000 runs more, in which time goes by and the
    /// server sends data. It needs a build without quinn-proto's debug
    /// assertions: they do not hold when the timer of a connection that
    /// moved with data in flight goes off.
    #[test]
    fn no_order_of_packets_proves_an_address_that_cannot_answer() {
        let runs = std::env::var("GIONG_ADDRESS_RUNS")
            .ok()
            .map(|n| n.parse().unwrap());
        for seed in 1..=runs.unwrap_or(40) {
            giong::block_on(async { forges(seed, runs.is_some()) });
        }
    }

    fn forges(seed: u64, whole: bool) {
        /// Enough for the client's pacer, not for a timer of the server's.
        const PACED: Duration = Duration::from_micros(200);
        let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        let mut below = |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 33) % n
        };
        let at = |s: &str| s.parse::<SocketAddr>().unwrap();
        let (sh, cc) = server_with(4);
        let (mut peer, id) = settled(&sh, &cc);
        let own = [peer.from, at("198.51.100.7:4")];
        let forged = [
            at("203.0.113.66:9"),
            at("203.0.113.67:2"),
            at("[2001:db8::1]:3"),
        ];
        let any = [own[0], own[1], forged[0], forged[1], forged[2]];
        let down = sh
            .st
            .borrow_mut()
            .conn(0)
            .c
            .plain()
            .streams()
            .open(quinn_proto::Dir::Uni)
            .unwrap();
        let (mut held, mut addresses) = (Vec::new(), 0);
        for step in 0..120 {
            let from = any[below(5) as usize];
            match below(8) {
                0..=2 => peer.says(&sh, id, from),
                3 => peer.probes(&sh, id, from),
                4 if whole => {
                    let size = [40, 40, 1100, 30_000][below(4) as usize];
                    let mut st = sh.st.borrow_mut();
                    let _ = st.conn(0).c.plain().send_stream(down).write(&vec![1; size]);
                    st.mark(0);
                }
                4 | 5 => {
                    let ms = Duration::from_millis(1 << below(11));
                    let now = peer.now() + if whole { ms } else { PACED };
                    peer.c.handle_timeout(now);
                    peer.still = Some(now);
                }
                // What the server sent to the client's addresses reaches it,
                // late, in another order and not all of it.
                _ => {
                    while !held.is_empty() && below(12) > 0 {
                        let datagram: Vec<u8> = held.swap_remove(below(held.len() as u64) as usize);
                        peer.receive(&sh, &datagram);
                    }
                }
            }
            let mut st = sh.st.borrow_mut();
            st.process(peer.now());
            for s in std::mem::take(&mut st.sends) {
                if own.contains(&s.to.addr()) {
                    let size = if s.segment > 0 {
                        s.segment
                    } else {
                        s.data.len()
                    };
                    held.extend(s.data.chunks(size).map(<[u8]>::to_vec));
                }
            }
            drop(st);
            let now_at = sh.remote_addr(0);
            assert!(own.contains(&now_at), "seed {seed}, step {step}: {now_at}");
            addresses |= 1 << u32::from(now_at == own[1]);
        }
        held.iter().for_each(|datagram| peer.receive(&sh, datagram));
        peer.from = own[1];
        // As after a few seconds.
        sh.st.borrow_mut().conn(0).unproven = None;
        // The client may have to find out first that all it had in flight is
        // lost.
        for _ in 0..if whole { 200 } else { 8 } {
            peer.says(&sh, id, own[1]);
            let ack = Duration::from_millis(30);
            let now = peer.now() + if whole { ack } else { PACED };
            peer.still = Some(now);
            peer.c.handle_timeout(now);
            peer.is_answered(&sh, now);
        }
        assert_eq!(
            sh.remote_addr(0),
            own[1],
            "seed {seed}, before: {addresses:b}"
        );
    }

    /// A server had much to send, and nobody has a hand on the connection
    /// any more when either side closes it. What it keeps for a client that
    /// takes long to answer is gone after five seconds.
    #[test]
    fn a_closed_connection_does_not_stay_as_long_as_the_client_says() {
        for by_the_client in [false, true] {
            giong::block_on(async {
                let (sh, cc) = server_with(4);
                let (mut peer, id) = settled(&sh, &cc);
                // Its answers take 20 seconds.
                let down = {
                    let mut st = sh.st.borrow_mut();
                    st.conn(0)
                        .c
                        .plain()
                        .streams()
                        .open(quinn_proto::Dir::Uni)
                        .unwrap()
                };
                for _ in 0..12 {
                    let mut st = sh.st.borrow_mut();
                    st.conn(0)
                        .c
                        .plain()
                        .send_stream(down)
                        .write(&[1; 3000])
                        .unwrap();
                    st.mark(0);
                    drop(st);
                    peer.is_answered(&sh, peer.now());
                    peer.still = Some(peer.now() + Duration::from_secs(20));
                    peer.says(&sh, id, peer.from);
                }
                let now = peer.now();
                assert!(sh.st.borrow_mut().conn(0).c.rtt() > Duration::from_secs(5));
                let h = sh.accept().await.unwrap();
                sh.st.borrow_mut().process(now);
                let nothing = bytes::Bytes::new();
                if by_the_client {
                    peer.c.close(now, 7u32.into(), nothing);
                    peer.send(&sh);
                } else {
                    // As `release` does, by this clock.
                    sh.st
                        .borrow_mut()
                        .conn(h)
                        .c
                        .with(|c| c.close(now, 7u32.into(), nothing));
                }
                sh.release(h);
                let held = |ms| {
                    let mut st = sh.st.borrow_mut();
                    st.process(now + Duration::from_millis(ms));
                    st.conns.iter().flatten().count()
                };
                assert_eq!([0, 4900, 5100, 5200].map(held), [1, 1, 0, 0]);
                assert_eq!(sh.st.borrow().ep.open_connections(), 0);
            });
        }
    }

    /// The first flight of a client that sends nothing more reaches `sh`.
    fn first_flight(sh: &Shared, cc: &crate::ClientConfig, from: &str) {
        Peer::new(sh, cc, from).send(sh);
    }

    /// A client that has a ticket, of the connection `h` that the server
    /// just took, and sends in 0-RTT.
    async fn resumes(sh: &Shared, cc: &crate::ClientConfig, from: &str, h: usize) -> Peer {
        let mut peer = Peer::new(sh, cc, from);
        while !(peer.c.has_0rtt() && sh.st.borrow_mut().conn(h).connected) {
            giong::time::sleep(Duration::from_millis(1)).await;
            if !peer.c.has_0rtt() {
                peer = Peer::new(sh, cc, from);
            }
        }
        peer
    }

    /// A client over the network gets one of the server's places, which are
    /// all taken.
    async fn gets_a_place(sh: &Rc<Shared>, cc: &crate::ClientConfig) -> crate::Connection {
        let client = endpoint(None);
        let to = sh.local_addr().unwrap();
        let conn = client.connect(to, "localhost", cc).await.unwrap();
        let st = sh.st.borrow();
        assert!(st.unaccepted.len() <= st.places);
        assert!(st.conns.iter().flatten().count() <= st.places);
        assert!(st.ep.open_connections() <= st.places);
        conn
    }

    /// A token goes in every Initial packet of the client, beside its
    /// handshake. In a Retry, which anyone who sees the client's first
    /// packet can make, one that leaves no room ends the attempt at once.
    /// One that a server gave for the next connection is not used then.
    #[test]
    fn a_token_too_long_to_send_does_not_hang_a_connect() {
        use crate::native::packet;
        giong::block_on(async {
            let (sh, cc) = server_with(4);
            let client = endpoint(None);
            let long = Duration::from_secs(10);
            for len in [1143, 1200] {
                let wire = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
                let to = wire.local_addr().unwrap();
                std::thread::spawn(move || {
                    let mut buf = [0; 2048];
                    let (n, from) = wire.recv_from(&mut buf).unwrap();
                    let h = packet::parse(&buf[..n], 8).unwrap();
                    let (mut retry, token) = ([0; 2048], vec![7; len]);
                    let n = packet::write_retry(&mut retry, h.scid, &[9; 8], h.dcid, &token);
                    wire.send_to(&retry[..n.unwrap()], from).unwrap();
                });
                let r = giong::time::timeout(long, client.connect(to, "localhost", &cc)).await;
                let e = r.expect("still waits").err().expect("no connection");
                assert!(e.to_string().contains("packet space"), "{len}: {e}");
            }
            for len in [512, 513, 1200] {
                quinn_proto::TokenStore::insert(&*cc.tokens, "localhost", vec![7; len].into());
                let to = sh.local_addr().unwrap();
                let r = giong::time::timeout(long, client.connect(to, "localhost", &cc)).await;
                r.expect("still waits").expect("a connection");
            }
        });
    }

    /// Clients that never finish their handshakes hold every place. One
    /// from elsewhere gets one all the same, and who lost it leaves
    /// nothing behind.
    #[test]
    fn unfinished_handshakes_give_way_to_a_client_from_elsewhere() {
        giong::block_on(async {
            let (sh, cc) = server_with(4);
            for port in 1..=6 {
                first_flight(&sh, &cc, &format!("203.0.113.66:{port}"));
            }
            assert_eq!(sh.st.borrow().unaccepted.len(), 4);
            let _conn = gets_a_place(&sh, &cc).await;
            assert!(sh.accept().await.is_some());
            let st = sh.st.borrow();
            assert_eq!(st.unaccepted.len(), 3);
            assert_eq!(st.conns.iter().flatten().count(), 4);
        });
    }

    /// Clients that close in their first packet: each connection is over
    /// but waits for its idle timeout. None of them needs its place.
    #[test]
    fn connections_that_failed_at_once_give_way() {
        giong::block_on(async {
            let (sh, cc) = server_with(4);
            for port in 1..=6 {
                let mut peer = Peer::new(&sh, &cc, &format!("127.0.0.1:{port}"));
                peer.c
                    .close(Instant::now(), 0u32.into(), Default::default());
                peer.send(&sh);
            }
            let held = sh.st.borrow().unaccepted.len();
            assert_eq!(held, 4, "not what this test is about");
            let _conn = gets_a_place(&sh, &cc).await;
        });
    }

    /// Clients that finish their handshakes while the application takes no
    /// connection: the last of them makes room.
    #[test]
    fn connections_no_one_takes_give_way() {
        giong::block_on(async {
            let (sh, cc) = server_with(4);
            let mut first = None;
            for port in 1..=4 {
                let mut peer = Peer::new(&sh, &cc, &format!("203.0.113.66:{port}"));
                peer.starts(&sh);
                peer.send(&sh);
                sh.st.borrow_mut().process(Instant::now());
                first = first.or(sh.st.borrow().accepted.back().copied());
            }
            assert_eq!(sh.st.borrow().accepted.len(), 4);
            let _conn = gets_a_place(&sh, &cc).await;
            // Who waited longest is still the next.
            assert_eq!(sh.accept().await, first);
            assert_eq!(sh.st.borrow().unaccepted.len(), 3);
        });
    }

    /// With early data the application has a connection before its
    /// handshake is done. It counts until then, and gives way as others do.
    #[test]
    fn early_connections_that_go_no_further_give_way() {
        giong::block_on(async {
            let (sh, cc) = server_with(4);
            let client = endpoint(None);
            let to = sh.local_addr().unwrap();
            let mut taken = Vec::new();
            for port in 1..=4 {
                // A connection, for its ticket, and one that uses it.
                let _conn = client.connect(to, "localhost", &cc).await.unwrap();
                let h = sh.accept().await.unwrap();
                taken.push(h);
                let from = format!("203.0.113.66:{port}");
                resumes(&sh, &cc, &from, h).await.send(&sh);
                taken.push(sh.accept().await.unwrap());
                assert_eq!(sh.st.borrow().unaccepted.len(), port);
            }
            let _conn = client.connect(to, "localhost", &cc).await.unwrap();
            // The oldest of them ended, for the application too.
            let mut st = sh.st.borrow_mut();
            assert!(st.conn(taken[1]).lost.is_some());
            assert!(st.conn(taken[3]).lost.is_none());
        });
    }

    /// What it costs a full server to turn a client away: ns for each
    /// Initial of one whose address is known to be its own.
    ///
    /// `cargo test --release -p giong-quic --lib -- --ignored --nocapture
    /// turning_a_client_away`
    #[test]
    #[ignore = "a measurement"]
    fn turning_a_client_away() {
        const ASKS: u32 = 2000;
        /// It gets a Retry and answers it: what it sends then.
        fn proven(sh: &Shared, peer: &mut Peer) -> Vec<bytes::BytesMut> {
            sh.st.borrow_mut().sends.clear();
            peer.send(sh);
            let retry = sh.st.borrow_mut().sends.pop().expect("a Retry");
            peer.receive(sh, &retry.data);
            peer.flight()
        }
        let one = |_| "203.0.113.66:1".to_string();
        let of_a_24 = |i| format!("203.0.113.{}:{}", i % 256, i + 1);
        let of_many_16 = |i| format!("{}.{}.0.1:1", 20 + i / 256, i % 256);
        type Client = fn(usize) -> String;
        let cases: [(&str, Client); 3] = [
            ("one address", one),
            ("256 addresses of a /24", of_a_24),
            ("1024 networks (/16)", of_many_16),
        ];
        giong::block_on(async {
            for (name, client) in cases {
                let (sh, cc) = server_with(super::MAX_UNACCEPTED);
                let start = Instant::now();
                for i in 0..super::MAX_UNACCEPTED {
                    let mut peer = Peer::new(&sh, &cc, &client(i));
                    if i < super::RETRY_ABOVE {
                        peer.send(&sh);
                        continue;
                    }
                    for d in proven(&sh, &mut peer) {
                        let mut st = sh.st.borrow_mut();
                        st.handle(start, peer.from.into(), None, 0, d, None);
                    }
                }
                let mut peer = Peer::new(&sh, &cc, &client(0));
                let ask = proven(&sh, &mut peer).swap_remove(0);
                let mut st = sh.st.borrow_mut();
                let full = st.unaccepted.len();
                assert_eq!(full, super::MAX_UNACCEPTED);
                // Without looking for one that gives way, then with it.
                for (how, closed) in [("refused at once", true), ("looked", false)] {
                    (st.closed, st.refuses) = (closed, closed);
                    st.places = if closed { usize::MAX } else { full };
                    for round in 1..=5 {
                        let begin = Instant::now();
                        for _ in 0..ASKS {
                            let now = start + begin.elapsed();
                            st.handle(now, peer.from.into(), None, 0, ask.clone(), None);
                            assert_eq!(st.sends.len(), 1);
                            st.sends.clear();
                        }
                        let ns = begin.elapsed().as_nanos() / u128::from(ASKS);
                        println!("{name},{how},{round},{ns}");
                    }
                }
                assert_eq!(st.unaccepted.len(), full);
            }
        });
    }

    /// All that a new client sends to a closed endpoint is passed on: its
    /// 0-RTT packets too, which come after its Initial.
    #[test]
    fn a_closed_endpoint_passes_on_a_whole_first_flight() {
        giong::block_on(async {
            let (sh, cc) = server_with(4);
            let client = endpoint(None);
            let to = sh.local_addr().unwrap();
            let _conn = client.connect(to, "localhost", &cc).await.unwrap();
            let h = sh.accept().await.unwrap();
            let mut peer = resumes(&sh, &cc, "203.0.113.66:1", h).await;
            let id = peer.c.streams().open(quinn_proto::Dir::Uni).unwrap();
            let sent = peer.c.send_stream(id).write(&[7; 4000]).unwrap();
            assert_eq!(sent, 4000);
            let flight = peer.flight();
            // Datagrams that begin with a 0-RTT packet are among them.
            assert!(flight.iter().any(|d| d[0] & 0xb0 == 0x90));
            let mut st = sh.st.borrow_mut();
            st.closed = true;
            for d in &flight {
                st.handle(Instant::now(), peer.from.into(), None, 0, d.clone(), None);
            }
            let late: Vec<_> = st.late.iter().map(|d| d.data.clone()).collect();
            assert!(late == flight, "{} of {}", late.len(), flight.len());
        });
    }

    /// A handshake that a datagram of the same receive finished is done.
    #[test]
    fn a_handshake_just_finished_does_not_give_way() {
        giong::block_on(async {
            let (sh, cc) = server_with(2);
            let mut done = Peer::new(&sh, &cc, "203.0.113.66:1");
            done.starts(&sh);
            first_flight(&sh, &cc, "203.0.113.66:2");
            done.send(&sh);
            first_flight(&sh, &cc, "198.51.100.1:1");
            let mut st = sh.st.borrow_mut();
            st.process(Instant::now());
            assert_eq!(st.unaccepted.len(), 2);
            assert_eq!(st.accepted.len(), 1);
            drop(st);
            // Nor does it end when its time is over.
            let (sh, cc) = server_with(1);
            let mut late = Peer::new(&sh, &cc, "203.0.113.66:1");
            late.starts(&sh);
            late.send(&sh);
            let mut st = sh.st.borrow_mut();
            st.process(Instant::now() + crate::native::waiting::HANDSHAKE_TIMEOUT);
            assert_eq!(st.accepted.len(), 1);
        });
    }

    /// A client whose address is not known to be its own costs no one their
    /// place, even one from elsewhere: it gets a Retry.
    #[test]
    fn a_forged_address_takes_no_place() {
        giong::block_on(async {
            let (sh, cc) = server_with(super::RETRY_ABOVE);
            for port in 1..=super::RETRY_ABOVE {
                first_flight(&sh, &cc, &format!("203.0.113.66:{port}"));
            }
            let held = |sh: &Shared| {
                let st = sh.st.borrow();
                let held = st.conns.iter().flatten();
                held.map(|c| (c.ch.0, c.c.is_closed())).collect::<Vec<_>>()
            };
            let before = held(&sh);
            assert_eq!(before.len(), super::RETRY_ABOVE);
            sh.st.borrow_mut().sends.clear();
            first_flight(&sh, &cc, "198.51.100.1:1");
            assert_eq!(held(&sh), before);
            {
                let st = sh.st.borrow();
                assert!(!st.sends.is_empty());
                for s in &st.sends {
                    assert_eq!(s.to.addr(), "198.51.100.1:1".parse().unwrap());
                    assert_eq!(s.data[0] & 0xb0, 0xb0, "not a Retry");
                }
            }
            // One that answers it gets a place.
            let _conn = gets_a_place(&sh, &cc).await;
            assert_ne!(held(&sh), before);
        });
    }

    /// Who holds how many places goes by the addresses the clients proved,
    /// not by those they put on their last packets.
    #[test]
    fn a_forged_address_does_not_hide_who_holds_the_places() {
        giong::block_on(async {
            let (sh, cc) = server_with(2);
            let mut peers = Vec::new();
            for port in [1, 2] {
                let mut peer = Peer::new(&sh, &cc, &format!("203.0.113.66:{port}"));
                peer.starts(&sh);
                peer.send(&sh);
                sh.st.borrow_mut().process(Instant::now());
                peers.push(peer);
            }
            assert_eq!(sh.st.borrow().accepted.len(), 2);
            // No turn of the driver's after these: what a connection has in
            // flight when it moves trips a debug assertion of quinn-proto's
            // once its probe timeout comes.
            for (mut peer, forged) in peers.into_iter().zip(["20.0.0.1:1", "21.0.0.1:1"]) {
                peer.from = forged.parse().unwrap();
                peer.c.ping();
                peer.send(&sh);
            }
            first_flight(&sh, &cc, "198.51.100.1:1");
            assert!(goes_on(&sh, "198.51.100.1:1"));
        });
    }

    /// Whether the connection of the client at `from` goes on.
    fn goes_on(sh: &Shared, from: &str) -> bool {
        let (st, from) = (sh.st.borrow(), from.parse().unwrap());
        let mut conns = st.conns.iter().flatten().map(|c| &c.c);
        conns.any(|c| c.remote_address() == from && !c.is_closed())
    }

    /// A connection that is over goes before a handshake that is not, also
    /// when the places were counted a moment before it ended.
    #[test]
    fn one_that_just_ended_goes_before_a_handshake() {
        giong::block_on(async {
            let (sh, cc) = server_with(2);
            first_flight(&sh, &cc, "203.0.113.66:1");
            let mut ends = Peer::new(&sh, &cc, "203.0.113.66:2");
            ends.send(&sh);
            // Refused: the places are counted.
            first_flight(&sh, &cc, "203.0.113.66:3");
            ends.c
                .close(Instant::now(), 0u32.into(), Default::default());
            ends.send(&sh);
            assert!(!goes_on(&sh, "203.0.113.66:2"));
            first_flight(&sh, &cc, "198.51.100.1:1");
            assert!(goes_on(&sh, "198.51.100.1:1"));
            assert!(goes_on(&sh, "203.0.113.66:1"));
        });
    }

    /// The same for one that the application had in its early data, and
    /// closed.
    #[test]
    fn one_the_application_closed_goes_before_a_handshake() {
        giong::block_on(async {
            let (sh, cc) = server_with(2);
            let client = endpoint(None);
            let to = sh.local_addr().unwrap();
            let _conn = client.connect(to, "localhost", &cc).await.unwrap();
            let h = sh.accept().await.unwrap();
            let mut early = resumes(&sh, &cc, "203.0.113.66:2", h).await;
            first_flight(&sh, &cc, "203.0.113.66:1");
            early.send(&sh);
            let taken = sh.accept().await.unwrap();
            assert_eq!(sh.st.borrow().unaccepted.len(), 2);
            first_flight(&sh, &cc, "203.0.113.66:3");
            sh.close_conn(taken, 0, b"");
            sh.st.borrow_mut().process(Instant::now());
            first_flight(&sh, &cc, "198.51.100.1:1");
            assert!(goes_on(&sh, "198.51.100.1:1"));
            assert!(goes_on(&sh, "203.0.113.66:1"));
        });
    }

    /// The end of a handshake needs no packet of the client's, nor another
    /// deadline of the connection's, to be seen in time.
    #[test]
    fn a_silent_handshake_ends_on_time() {
        giong::block_on(async {
            let (sh, cc) = server_with(4);
            let start = Instant::now();
            first_flight(&sh, &cc, "203.0.113.66:1");
            let mut st = sh.st.borrow_mut();
            let mut now = Instant::now();
            // The driver's turns, each when the one before asked for it.
            loop {
                let next = st.process(now);
                if st.unaccepted.len() == 0 {
                    break;
                }
                now = next.expect("a deadline");
            }
            let took = now - start;
            let limit = crate::native::waiting::HANDSHAKE_TIMEOUT;
            assert!(took >= limit, "{took:?}");
            assert!(took < limit + Duration::from_secs(1), "{took:?}");
        });
    }

    /// Without an idle timeout, or with a client that keeps it from ending
    /// (every packet starts it again), a handshake still has an end.
    #[test]
    fn a_handshake_ends_whatever_the_client_does() {
        giong::block_on(async {
            let (sh, cc) = server_with(4);
            first_flight(&sh, &cc, "203.0.113.66:1");
            let client = endpoint(None);
            let to = sh.local_addr().unwrap();
            let _conn = client.connect(to, "localhost", &cc).await.unwrap();
            assert!(sh.accept().await.is_some());
            let mut st = sh.st.borrow_mut();
            let end = Instant::now() + crate::native::waiting::HANDSHAKE_TIMEOUT;
            st.process(end - Duration::from_secs(2));
            assert_eq!(st.unaccepted.len(), 1);
            st.process(end);
            assert_eq!(st.unaccepted.len(), 0);
            // The one that finished its own is there, and stays.
            assert_eq!(st.conns.iter().flatten().count(), 1);
            assert_eq!(st.ep.open_connections(), 1);
        });
    }

    #[test]
    fn the_boundary_after_a_handshake_packet_is_found() {
        let mut d = long(0, 30);
        d.extend(long(2, 50));
        let end = d.len();
        d.extend_from_slice(&[0x40, 1, 2, 3, 4, 9, 9, 9]);
        assert_eq!(handshake_end(&d), Some(end));
        // Nothing to split: no 1-RTT packet, or no Handshake packet before it.
        assert_eq!(handshake_end(&d[..end]), None);
        let mut zero_rtt = long(0, 30);
        zero_rtt.extend(long(1, 40));
        zero_rtt.extend_from_slice(&[0x40, 1, 2]);
        assert_eq!(handshake_end(&zero_rtt), None);
        // A length past the end, or another version.
        assert_eq!(handshake_end(&d[..end - 1]), None);
        let mut other = d.clone();
        other[4] = 2;
        assert_eq!(handshake_end(&other), None);
        assert_eq!(handshake_end(&[]), None);
    }

    mod strangers {
        use super::super::*;
        use crate::native::conn::tests::strangers::{self, Sent};

        impl strangers::Server for Rc<Shared> {
            fn hears(&self, now: Instant, from: SocketAddr, data: &[u8]) -> Sent {
                let mut st = self.st.borrow_mut();
                st.handle(now, from.into(), None, 0, data.into(), None);
                goes_out(&mut st)
            }

            fn turns(&self, now: Instant) -> (Sent, Option<Instant>) {
                let mut st = self.st.borrow_mut();
                let next = st.process(now);
                let some = st.conns.iter().any(Option::is_some);
                (goes_out(&mut st), next.filter(|_| some))
            }

            fn takes(&self, write: usize) -> Option<usize> {
                let h = strangers::at_once(self.accept())??;
                let mut st = self.st.borrow_mut();
                let c = st.conn(h).c.plain();
                if let Some(id) = c.streams().open(Dir::Uni).filter(|_| write > 0) {
                    let _ = c.send_stream(id).write(&vec![3; write]);
                }
                st.mark(h);
                Some(h)
            }

            fn drops(&self, now: Instant, h: usize) {
                let mut st = self.st.borrow_mut();
                let c = st.conn(h);
                c.refs -= 1;
                if c.lost.is_none() {
                    c.c.plain().close(now, 0u32.into(), Bytes::new());
                    c.told.closing.store(true, Ordering::Relaxed);
                }
                st.mark(h);
            }

            fn holds(&self) -> [usize; 2] {
                let st = self.st.borrow();
                [st.unaccepted.len(), st.conns.iter().flatten().count()]
            }

            fn late(&self, now: Instant) -> Option<(Instant, String)> {
                let mut st = self.st.borrow_mut();
                let conns = st.conns.iter_mut().flatten().map(|c| c.c.plain());
                let due = conns.filter_map(|c| Some((c.poll_timeout()?, &*c)));
                let first = due.min_by_key(|&(at, _)| at)?;
                (first.0 <= now).then(|| (first.0, format!("{:?}", first.1)))
            }

            fn audit(&self) -> Result<(), String> {
                let st = self.st.borrow();
                // One that has drained may have handles still.
                let held = st.conns.iter().flatten();
                let held = held.filter(|c| !c.c.is_drained());
                let known = st.ep.open_connections();
                match held.count() {
                    held if held == known => Ok(()),
                    held => Err(format!("{known} connections, {held} held")),
                }
            }
        }

        fn goes_out(st: &mut State) -> Sent {
            let mut out = Vec::new();
            for s in std::mem::take(&mut st.sends) {
                let size = if s.segment > 0 { s.segment } else { 1 << 16 };
                out.extend(s.data.chunks(size).map(|d| (s.to.addr(), d.to_vec())));
            }
            out
        }

        /// As in `drive.rs`.
        #[test]
        fn strangers_get_no_more_than_they_should() {
            strangers::play(true, |sc| {
                let sh = super::server_at("127.0.0.1:0".parse().unwrap(), sc);
                sh.st.borrow_mut().places = strangers::PLACES;
                sh
            });
        }
    }
}
