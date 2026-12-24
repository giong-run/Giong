//! giong's own QUIC engine (`crate::native`) behind the public API: what
//! `proto` does for quinn-proto, for the native connection and endpoint.
//! Chosen with the `unstable-native-quic` feature and
//! `GIONG_QUIC_ENGINE=native` (see `engine`).
//!
//! One endpoint per giong worker: a driver task owns the socket and the
//! endpoint; connection and stream handles reach them through an
//! `Rc<RefCell<..>>`. Nothing leaves the worker that made it: no lock, no
//! channel, and no atomic at all.

use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, VecDeque};
use std::future::{poll_fn, Future};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::pin;
use std::rc::Rc;
use std::sync::Arc;
use std::task::{Poll, Waker};
use std::time::Instant;

use bytes::Bytes;
use giong::net::{SendOptions, UdpSocket};

use crate::config::{ClientConfig, ServerConfig, TransportConfig};
use crate::engine::{Dir, Sid};
use crate::error::{self, Why};
use crate::native::conn::{Closed, Event};
use crate::native::endpoint::{Endpoint, EndpointConfig, Received};
use crate::native::recovery::EcnCodepoint;
use crate::native::stream::{self, Initiator, StreamId};
use crate::native::token::{ResetKey, TokenKey};
use crate::route::{Door, Forwarded, Inbox, Member};

/// Datagrams one GSO send may carry.
const GSO_SEGMENTS: usize = 10;
/// Datagrams handled before the driver runs connections again.
const RECV_BATCH: usize = 64;
/// Room for one datagram the engine builds: more than the largest UDP
/// payload it sends (`native::conn::Config::max_mtu`).
const MAX_UDP: usize = 2048;
/// Send buffers kept for reuse once their send is done; more are freed.
const SPARE_MAX: usize = 64;

pub(crate) struct Shared {
    sock: UdpSocket,
    /// A server endpoint's, to close.
    door: Option<Door>,
    st: RefCell<State>,
}

/// One stream as the handles of it know it.
#[derive(Default)]
struct StreamWait {
    read: Option<Waker>,
    write: Option<Waker>,
    /// The handles of the stream still held: two for a bidirectional
    /// stream, one for a unidirectional one. The entry goes with the last.
    halves: u8,
    /// The peer's RESET_STREAM code: the stream itself may be gone by the
    /// time the reader looks.
    reset: Option<u64>,
    /// The peer's STOP_SENDING code, likewise.
    stopped: Option<u64>,
}

struct Conn {
    connected: bool,
    /// Why the connection is over, and what to say about it.
    lost: Option<(Why, String)>,
    /// Waiting for the handshake, a stream to accept or one to open.
    waiters: Vec<Waker>,
    /// Waiting for a unidirectional stream of the peer. Apart from the
    /// others, so that a request does not wake who reads control streams.
    uni_waiters: Vec<Waker>,
    streams: HashMap<u64, StreamWait>,
    /// Live handles (the `Connection` and its streams).
    refs: usize,
    dirty: bool,
    /// Server side: handed to `accept` once connected (or early).
    incoming: bool,
    /// Handed to `accept` already.
    handed: bool,
    /// In `State::accepted`, which holds a reference to it.
    queued: bool,
    /// Taken by the application with `accept`.
    taken: bool,
    /// Client: the connection started with 0-RTT keys. Server: the
    /// endpoint takes early data.
    early: bool,
    /// Bumped when the server refuses the client's early data: the
    /// streams opened in it are gone and their numbers given out again.
    epoch: u32,
    /// Server: the peer opened a stream in 0-RTT data.
    saw_early: bool,
    /// The deadline of this connection's live entry in `State::timers`.
    armed: Option<Instant>,
    /// Waiting for every finished or reset stream to be acknowledged.
    flushed: Vec<Waker>,
    /// Writers waiting for room under the connection's send buffer.
    room: Vec<Waker>,
    /// Streams the peer opened, not yet taken.
    incoming_bi: VecDeque<u64>,
    incoming_uni: VecDeque<u64>,
    /// The local address the peer's datagrams came to, on a wildcard
    /// bind: the answers leave from it.
    local: Option<IpAddr>,
    /// Client: where the tokens the server gives for later connections
    /// (NEW_TOKEN) are kept, and the server's name there.
    tokens: Option<(Arc<quinn_proto::TokenMemoryCache>, Box<str>)>,
}

impl Conn {
    fn new(incoming: bool, early: bool) -> Conn {
        Conn {
            connected: false,
            lost: None,
            waiters: Vec::new(),
            uni_waiters: Vec::new(),
            streams: HashMap::new(),
            refs: usize::from(!incoming),
            dirty: false,
            incoming,
            handed: false,
            queued: false,
            taken: false,
            early,
            epoch: 0,
            saw_early: false,
            armed: None,
            flushed: Vec::new(),
            room: Vec::new(),
            incoming_bi: VecDeque::new(),
            incoming_uni: VecDeque::new(),
            local: None,
            tokens: None,
        }
    }

    fn stale(&self, s: Sid) -> bool {
        s.epoch != self.epoch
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
        wake_all(&mut self.room);
        for w in self.streams.values_mut() {
            if let Some(w) = w.read.take() {
                w.wake();
            }
            if let Some(w) = w.write.take() {
                w.wake();
            }
        }
    }

    fn lost_error(&self) -> Option<io::Error> {
        self.lost
            .as_ref()
            .map(|(why, what)| error::lost_because(*why, what))
    }

    /// The stream's entry, for an event about it: kept for the streams
    /// with handles and those the peer opened that wait to be taken;
    /// others are of no one's interest.
    fn entry(&mut self, id: StreamId, side: Initiator) -> Option<&mut StreamWait> {
        let waiting = id.initiator() != side
            && match id.dir() {
                stream::Dir::Bi => self.incoming_bi.contains(&id.0),
                stream::Dir::Uni => self.incoming_uni.contains(&id.0),
            };
        if waiting {
            return Some(self.streams.entry(id.0).or_default());
        }
        self.streams.get_mut(&id.0)
    }
}

/// What the end of a connection says, and the fix that goes with it, in
/// the words quinn-proto used (the same API, the same errors).
fn describe(closed: &Closed) -> (Why, String) {
    match closed {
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
            (Why::Other, text)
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
            (error::refused_by_peer(*code, Why::Other), text)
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

fn add_waker(list: &mut Vec<Waker>, w: &Waker) {
    if !list.last().is_some_and(|last| last.will_wake(w)) {
        list.push(w.clone());
    }
}

fn wake_all(w: &mut Vec<Waker>) {
    for w in w.drain(..) {
        w.wake();
    }
}

struct Send {
    data: Vec<u8>,
    to: SocketAddr,
    /// The size of each datagram in `data` but the last; 0 for one.
    segment: usize,
    ecn: u8,
    src: Option<IpAddr>,
}

struct State {
    ep: Endpoint,
    /// By the endpoint's slot.
    conns: Vec<Option<Conn>>,
    dirty: Vec<usize>,
    accepted: VecDeque<usize>,
    accept_waker: Option<Waker>,
    driver_waker: Option<Waker>,
    wake: bool,
    /// The `Endpoint` handle is gone: no new connections.
    closed: bool,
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
    segments: usize,
    spare: Vec<Vec<u8>>,
    /// When connections next want `on_timeout`, earliest first, by slot;
    /// entries whose connection's `armed` no longer names them are left
    /// behind and skipped (as in `proto`).
    timers: BinaryHeap<Reverse<(Instant, usize)>>,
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
                w.wake();
            }
        }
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
        from: SocketAddr,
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
                    ecn: ecn.map_or(0, |e| e as u8),
                    segment: None,
                    local,
                });
                self.mark(usize::MAX);
                continue;
            }
            match self.ep.handle(now, from, one, ecn, &mut self.answer) {
                Received::Conn(i) => {
                    if let Some(Some(c)) = self.conns.get_mut(i) {
                        c.local = local;
                    }
                    self.mark(i);
                }
                Received::New(i) => {
                    let mut c = Conn::new(true, self.early_data);
                    c.local = local;
                    self.put(i, c);
                    self.mark(i);
                }
                Received::Answer(n) => {
                    let mut v = self.spare.pop().unwrap_or_default();
                    v.clear();
                    v.extend_from_slice(&self.answer[..n]);
                    self.sends.push(Send {
                        data: v,
                        to: from,
                        segment: 0,
                        ecn: 0,
                        src: local,
                    });
                }
                Received::Dropped => {}
            }
        }
    }

    /// Timers, events and transmits of every connection that needs it.
    /// Returns the next deadline.
    fn process(&mut self, now: Instant) -> Option<Instant> {
        self.wake = false;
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
            if c.dirty && self.ep.conn(i).is_closing() {
                // Closed since the last turn: the peer is told first (as in
                // `proto`).
                self.process_one(i, now);
                continue;
            }
            match due {
                Some(t) if t <= now => {
                    self.ep.conn(i).on_timeout(now);
                    self.mark(i);
                }
                Some(t) => self.arm(i, t),
                None => {}
            }
        }
        self.wake = false;
        while let Some(i) = self.dirty.pop() {
            self.process_one(i, now);
        }
        let timer = self.timers.peek().map(|&Reverse((at, _))| at);
        match (timer, self.ep.rest_silent(now)) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Connection `i` next wants a timeout at `at`.
    fn arm(&mut self, i: usize, at: Instant) {
        let Some(Some(c)) = self.conns.get_mut(i) else {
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
        if let Some(w) = self.accept_waker.take() {
            w.wake();
        }
    }

    fn process_one(&mut self, i: usize, now: Instant) {
        let Some(c) = self.conns[i].as_mut() else {
            return;
        };
        c.dirty = false;
        let side = if c.incoming {
            Initiator::Server
        } else {
            Initiator::Client
        };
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
                            c.incoming_bi.push_back(id.0);
                            wake_all(&mut c.waiters);
                        }
                        stream::Dir::Uni => {
                            c.incoming_uni.push_back(id.0);
                            wake_all(&mut c.uni_waiters);
                        }
                    }
                }
                Event::Readable(id) => {
                    if let Some(w) = c.streams.get_mut(&id.0).and_then(|w| w.read.take()) {
                        w.wake();
                    }
                }
                Event::Writable(id) => {
                    if let Some(w) = c.streams.get_mut(&id.0).and_then(|w| w.write.take()) {
                        w.wake();
                    }
                }
                Event::StreamReset(id, code) => {
                    if let Some(w) = c.entry(id, side) {
                        w.reset = Some(code);
                        if let Some(w) = w.read.take() {
                            w.wake();
                        }
                    }
                }
                Event::StreamStopped(id, code) => {
                    if let Some(w) = c.entry(id, side) {
                        w.stopped = Some(code);
                        if let Some(w) = w.write.take() {
                            w.wake();
                        }
                    }
                }
                Event::WriteRoom => wake_all(&mut c.room),
                Event::StreamsAvailable => wake_all(&mut c.waiters),
                Event::NewToken(token) => {
                    if let Some((store, name)) = &c.tokens {
                        quinn_proto::TokenStore::insert(&**store, name, token.into());
                    }
                }
                Event::ZeroRttRejected => {
                    // What was sent in early data is gone, and the stream
                    // numbers start again.
                    c.epoch += 1;
                    for w in c.streams.values_mut() {
                        if let Some(w) = w.read.take() {
                            w.wake();
                        }
                        if let Some(w) = w.write.take() {
                            w.wake();
                        }
                    }
                    c.streams.clear();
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
            // Lost while waiting to be accepted: it leaves the queue.
            c.queued = false;
            c.refs -= 1;
            if let Some(at) = self.accepted.iter().position(|&h| h == i) {
                self.accepted.remove(at);
            }
        }
        let c = self.conns[i].as_mut().expect("checked above");
        if c.refs == 0 && self.ep.in_turn(i).is_closed() {
            self.conns[i] = None;
            self.ep.remove(i);
            return;
        }
        if let Some(at) = self.ep.next_timeout(i) {
            self.arm(i, at);
        }
    }

    /// The connection's datagrams, those of one size to one place batched
    /// for a GSO send. Buffers come from `spare` and go back to it once
    /// sent, their bytes left as they are: only what grows a buffer is
    /// zeroed, and a datagram that starts a new batch is copied over
    /// rather than split off into a buffer of its own.
    fn transmit(&mut self, i: usize, now: Instant, src: Option<IpAddr>) {
        let mut batch = self.spare.pop().unwrap_or_default();
        // The batch so far: its bytes, destination, ECN bits, datagram size
        // and count; a shorter datagram ends it.
        let mut used = 0;
        let mut head: Option<(SocketAddr, u8, usize)> = None;
        let mut count = 0;
        let mut ended = false;
        loop {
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
                let mut next = self.spare.pop().unwrap_or_default();
                next.clear();
                next.extend_from_slice(&batch[at..at + t.len]);
                batch.truncate(at);
                let (hto, hecn, size) = head.expect("not the first");
                self.sends.push(Send {
                    data: std::mem::replace(&mut batch, next),
                    to: hto,
                    segment: if count > 1 { size } else { 0 },
                    ecn: hecn,
                    src,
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
                self.sends.push(Send {
                    data: batch,
                    to,
                    segment: if count > 1 { size } else { 0 },
                    ecn,
                    src,
                });
            }
            None => self.spare.push(batch),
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
    Datagram(io::Result<(giong::net::Datagram, SocketAddr)>),
    Forwarded(Forwarded),
    Other,
}

async fn drive(sh: Rc<Shared>, route: Option<(Member, Inbox)>) {
    let (mut member, mut inbox) = match route {
        Some((member, inbox)) => (Some(member), Some(inbox)),
        None => (None, None),
    };
    let mut alarm = giong::time::Alarm::new();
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
            let deadline = st.process(now);
            let done = st.closed && st.conns.iter().all(Option::is_none);
            (deadline, std::mem::take(&mut st.sends), done)
        };
        for s in sends {
            let mut send = Box::pin(send(sh.clone(), s));
            let mut cx = std::task::Context::from_waker(Waker::noop());
            if send.as_mut().poll(&mut cx).is_pending() {
                giong::spawn(send);
            }
        }
        if done {
            return;
        }
        let first = {
            let mut recv = pin!(sh.sock.recv_from());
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
                if st.wake {
                    return Poll::Ready(Woke::Other);
                }
                st.driver_waker = Some(cx.waker().clone());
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
                let mut f = pin!(sh.sock.recv_from());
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
    (from, local): (SocketAddr, Option<IpAddr>),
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

/// Sends one batch, then gives its buffer back to the spare ones.
async fn send(sh: Rc<Shared>, s: Send) {
    let mut options = SendOptions::new().segment_size(s.segment).ecn(s.ecn);
    if let Some(src) = s.src {
        options = options.source(src);
    }
    let (sent, v) = sh.sock.send_to_with(s.data, s.to, &options).await;
    if s.segment > 0 && s.segment < v.len() && crate::proto::gso_refused(&sent) {
        // As in `proto`: the route may refuse segmentation offload; if one
        // datagram alone goes, every send is one datagram from now on.
        let options = options.segment_size(0);
        let mut ones = v.chunks(s.segment);
        let first = ones.next().unwrap_or_default().to_vec();
        let (alone, _) = sh.sock.send_to_with(first, s.to, &options).await;
        if alone.is_ok() {
            sh.st.borrow_mut().segments = 1;
            for one in ones {
                let _ = sh.sock.send_to_with(one.to_vec(), s.to, &options).await;
            }
        }
    }
    sh.st.borrow_mut().give_back(v);
}

/// A number from the environment, for the settings the QUIC interop
/// runner's test cases need and the API does not offer (see
/// `giong-quic/interop`): `GIONG_QUIC_KEY_UPDATE_AFTER=<packets>` starts a
/// key update after that many 1-RTT packets, `GIONG_QUIC_RETRY=always` has
/// a server send every client a Retry first. The native engine only.
pub(crate) fn env_number(name: &str) -> Option<u64> {
    std::env::var(name).ok()?.parse().ok()
}

pub(crate) fn bind(addr: SocketAddr, server: Option<&ServerConfig>) -> io::Result<Rc<Shared>> {
    if let Some(config) = server {
        // The same checks, and refusals, as with quinn-proto.
        config.to_proto()?;
    }
    let sock = UdpSocket::bind(addr)?;
    let _ = sock.set_gro(true);
    if let Err(e) = sock.set_recv_ecn(true) {
        if !cfg!(windows) {
            return Err(e);
        }
    }
    if addr.ip().is_unspecified() {
        let _ = sock.set_recv_local_addr(true);
    }
    let segments = if sock.gso_supported() {
        GSO_SEGMENTS
    } else {
        1
    };
    let worker = giong::worker_id() as u16;
    let transport = server.map_or_else(TransportConfig::default, |c| c.transport.clone());
    let route = match server {
        Some(c) => Some(Member::join(sock.local_addr()?, worker, &c.token_key)),
        None => None,
    };
    let mut config =
        EndpointConfig::new(transport.to_native(), server.map(|c| c.tls.clone()), worker);
    if let Some((member, _)) = &route {
        config.home = member.home();
    }
    if let Some(c) = server {
        let key = c.reset_key.at(sock.local_addr()?);
        config.reset_key = Arc::new(ResetKey::new(&key));
        let mut key = [0; 32];
        key.copy_from_slice(&c.token_key[..32]);
        config.token_key = Arc::new(TokenKey::new(&key));
        config.token_log = c.token_log.clone();
    }
    if std::env::var_os("GIONG_QUIC_RETRY").is_some_and(|v| v == "always") {
        config.retry_above = 0;
    }
    let sh = Rc::new(Shared {
        sock,
        door: route.as_ref().map(|(member, _)| member.door()),
        st: RefCell::new(State {
            ep: Endpoint::new(config),
            conns: Vec::new(),
            dirty: Vec::new(),
            accepted: VecDeque::new(),
            accept_waker: None,
            driver_waker: None,
            wake: false,
            closed: false,
            late: Vec::new(),
            refuses: false,
            early_data: server.is_some_and(|c| c.early_data),
            recv: Vec::with_capacity(65_536),
            answer: vec![0; MAX_UDP],
            sends: Vec::new(),
            segments,
            spare: Vec::new(),
            timers: BinaryHeap::new(),
        }),
    });
    giong::spawn(drive(sh.clone(), route));
    Ok(sh)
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
        self.sock.local_addr()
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
        if let Some(w) = st.accept_waker.take() {
            w.wake();
        }
        st.mark(usize::MAX);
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
            st.accept_waker = Some(cx.waker().clone());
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
        if config.tls.alpn_protocols.is_empty() {
            return Err(crate::config::no_alpn_client());
        }
        let server_name = rustls::pki_types::ServerName::try_from(name.to_string())
            .map_err(|e| error::connect(format!("invalid server name {name:?}: {e}")))?;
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
            if let Some(token) = quinn_proto::TokenStore::take(&*config.tokens, name) {
                st.ep.conn(h).set_token(token.to_vec());
            }
            let early = early && st.ep.conn(h).has_0rtt();
            let mut conn = Conn::new(false, early);
            conn.tokens = Some((config.tokens.clone(), name.into()));
            st.put(h, conn);
            st.mark(h);
            if early {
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

    pub(crate) fn connections(&self) -> usize {
        self.st.borrow().conns.iter().flatten().count()
    }

    pub(crate) fn remote_addr(&self, h: usize) -> SocketAddr {
        self.st
            .borrow_mut()
            .ep
            .conn(h)
            .remote_addr()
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
            if let Some(e) = c.lost_error() {
                return Poll::Ready(Err(e));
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
                    // A stream the peer opened may have its reset or stop
                    // recorded already.
                    c.streams.entry(id).or_default().halves = halves;
                    c.refs += usize::from(halves);
                    let sid = Sid {
                        id,
                        epoch: c.epoch,
                        early,
                    };
                    st.mark(h);
                    Poll::Ready(Ok(sid))
                }
                None => {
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
        let id = StreamId(s.id);
        poll_fn(|cx| {
            let mut st = self.st.borrow_mut();
            let st_ref = &mut *st;
            let c = st_ref.conns[h]
                .as_mut()
                .expect("a handle keeps its connection");
            if c.stale(s) {
                return Poll::Ready(Err(error::early_rejected()));
            }
            let conn = st_ref.ep.conn(h);
            if let Some(chunk) = conn.read_chunk(id) {
                st.mark(h);
                return Poll::Ready(Ok(Some(chunk)));
            }
            let recorded = c.streams.get(&s.id).and_then(|w| w.reset);
            if let Some(code) = recorded.or_else(|| conn.recv_reset(id)) {
                return Poll::Ready(Err(error::reset(code)));
            }
            if conn.is_finished(id) {
                return Poll::Ready(Ok(None));
            }
            if let Some(e) = c.lost_error() {
                return Poll::Ready(Err(e));
            }
            c.streams.entry(s.id).or_default().read = Some(cx.waker().clone());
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
        poll_fn(|cx| {
            let mut st = self.st.borrow_mut();
            let st_ref = &mut *st;
            let c = st_ref.conns[h]
                .as_mut()
                .expect("a handle keeps its connection");
            if c.stale(s) {
                return Poll::Ready(Err(error::early_rejected()));
            }
            let conn = st_ref.ep.conn(h);
            let stopped = c.streams.get(&s.id).and_then(|w| w.stopped);
            if let Some(code) = stopped.or_else(|| conn.stop_requested(id)) {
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
                    break Poll::Ready(Err(error::lost_because(
                        Why::LocallyClosed,
                        "the stream is closed",
                    )));
                };
                let credit = usize::try_from(credit).unwrap_or(usize::MAX);
                if credit == 0 {
                    c.streams.entry(s.id).or_default().write = Some(cx.waker().clone());
                    break Poll::Pending;
                }
                let room = usize::try_from(conn.write_room()).unwrap_or(usize::MAX);
                if room == 0 {
                    conn.want_room();
                    add_waker(&mut c.room, cx.waker());
                    break Poll::Pending;
                }
                let room = room.min(credit);
                if !conn.write(id, src.take(room)) {
                    // Finished, reset or gone.
                    break Poll::Ready(Err(error::lost_because(
                        Why::LocallyClosed,
                        "the stream is closed",
                    )));
                }
                wrote = true;
            };
            if wrote {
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
            let c = st.conns[h].as_mut().expect("a handle keeps its connection");
            if c.stale(s) {
                return Poll::Ready(Err(error::early_rejected()));
            }
            let conn = st.ep.conn(h);
            let stopped = c.streams.get(&s.id).and_then(|w| w.stopped);
            if let Some(code) = stopped.or_else(|| conn.stop_requested(id)) {
                return Poll::Ready(Ok(code));
            }
            if let Some(e) = c.lost_error() {
                return Poll::Ready(Err(e));
            }
            if conn.send_done(id) {
                return Poll::Ready(Err(error::lost_because(
                    Why::LocallyClosed,
                    "the stream is closed",
                )));
            }
            c.streams.entry(s.id).or_default().write = Some(cx.waker().clone());
            Poll::Pending
        })
        .await
    }

    pub(crate) async fn acknowledged(
        self: &Rc<Self>,
        h: usize,
        s: Sid,
        _reset: bool,
    ) -> io::Result<()> {
        let id = StreamId(s.id);
        poll_fn(|cx| {
            let mut st = self.st.borrow_mut();
            let st = &mut *st;
            let c = st.conns[h].as_mut().expect("a handle keeps its connection");
            if c.stale(s) {
                return Poll::Ready(Err(error::early_rejected()));
            }
            let conn = st.ep.conn(h);
            let stopped = c.streams.get(&s.id).and_then(|w| w.stopped);
            if let Some(code) = stopped.or_else(|| conn.stop_requested(id)) {
                return Poll::Ready(Err(error::reset(code)));
            }
            if let Some(e) = c.lost_error() {
                return Poll::Ready(Err(e));
            }
            // Its bytes and FIN, or its reset, acknowledged.
            if conn.send_done(id) {
                return Poll::Ready(Ok(()));
            }
            c.streams.entry(s.id).or_default().write = Some(cx.waker().clone());
            Poll::Pending
        })
        .await
    }

    pub(crate) fn finish(&self, h: usize, s: Sid) -> io::Result<()> {
        let id = StreamId(s.id);
        let mut st = self.st.borrow_mut();
        let st_ref = &mut *st;
        let c = st_ref.conns[h]
            .as_mut()
            .expect("a handle keeps its connection");
        if c.stale(s) {
            return Err(error::early_rejected());
        }
        let conn = st_ref.ep.conn(h);
        let stopped = c.streams.get(&s.id).and_then(|w| w.stopped);
        let r = if let Some(code) = stopped.or_else(|| conn.stop_requested(id)) {
            Err(error::reset(code))
        } else if conn.finish(id) {
            Ok(())
        } else {
            Err(error::lost_because(
                Why::LocallyClosed,
                "the stream is closed",
            ))
        };
        st.mark(h);
        r
    }

    pub(crate) fn set_priority(&self, h: usize, s: Sid, priority: i32) {
        let mut st = self.st.borrow_mut();
        if !st.conn(h).stale(s) {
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
        if !st.conn(h).stale(s) {
            st.ep.conn(h).reset(StreamId(s.id), code.into());
        }
        st.mark(h);
    }

    pub(crate) fn stop(&self, h: usize, s: Sid, code: u32) {
        let mut st = self.st.borrow_mut();
        if !st.conn(h).stale(s) {
            st.ep.conn(h).stop(StreamId(s.id), code.into());
        }
        st.mark(h);
    }

    pub(crate) fn close_conn(&self, h: usize, code: u32, reason: &[u8]) {
        let mut st = self.st.borrow_mut();
        st.ep.conn(h).close(
            Instant::now(),
            code.into(),
            &String::from_utf8_lossy(reason),
        );
        // No event comes for a close of our own: the tasks that wait on
        // this connection's streams are told here.
        st.conn(h)
            .lose(Why::LocallyClosed, "closed by this side".into());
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
    }

    pub(crate) fn forget_stream(&self, h: usize, s: Sid, write: bool) {
        if let Some(Some(c)) = self.st.borrow_mut().conns.get_mut(h) {
            if !c.stale(s) {
                if let Some(w) = c.streams.get_mut(&s.id) {
                    if write {
                        w.write = None;
                    } else {
                        w.read = None;
                    }
                    w.halves = w.halves.saturating_sub(1);
                    if w.halves == 0 {
                        c.streams.remove(&s.id);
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
    use crate::ClientConfig;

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
                tokens.extend(quinn_proto::TokenStore::take(&*config.tokens, "localhost"));
                tokens.extend(quinn_proto::TokenStore::take(&*config.tokens, "localhost"));
                for t in &tokens {
                    quinn_proto::TokenStore::insert(&*config.tokens, "localhost", t.clone());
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

    /// Over UDP, end to end: a connection nobody uses is put away, with keys
    /// of ours or of the application's own TLS configuration, and either
    /// side brings it back.
    #[test]
    fn a_silent_connection_is_put_away_and_either_side_brings_it_back() {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let (pem, key) = (cert.cert.pem(), cert.key_pair.serialize_pem());
        let ours = ServerConfig::from_pem(pem.as_bytes(), key.as_bytes())
            .unwrap()
            .alpn(&[b"t"]);
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der());
        let provider = rustls::crypto::ring::default_provider();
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
            for server in [ours, theirs] {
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
