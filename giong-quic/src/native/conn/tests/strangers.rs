//! Many clients at a server that knows none of them yet, honest and
//! hostile, from their own addresses and from others' (which anyone can
//! write on a packet). The hostile ones send first packets of every size,
//! cut, damaged, late, twice, in another order and from elsewhere, noise,
//! versions nobody speaks, packets for connections there are none of, early
//! data and tokens again and again, and stop or close at any point.
//! Whatever they do:
//!
//! - no address is sent more than three times what came from it until it has
//!   answered (RFC 9000, 8.1), and nothing is answered with more than it was
//!   where the RFC says so (6.1, 10.3.3);
//! - no timer stays in the past, the places for clients not taken yet do not
//!   run over, and what the server keeps has a bound;
//! - an honest client gets in;
//! - nothing is left once they are gone.
//!
//! Each engine's driver is played with, without its socket and its clock:
//! the tests are in `drive.rs` and `proto.rs`. `GIONG_STRANGERS_FROM` and
//! `GIONG_STRANGERS_RUNS` try other seeds than CI.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use super::attacks::held;
use super::hostile::Rng;
use super::rfc9000::fr;
use super::*;
use crate::native::cid::{self as cids, Home};

/// What one server's driver does, by hand.
pub(crate) trait Server {
    /// A datagram comes in; what answers it without a connection.
    fn hears(&self, now: Instant, from: SocketAddr, data: &[u8]) -> Sent;
    /// One turn: what goes out, and when the next is due.
    fn turns(&self, now: Instant) -> (Sent, Option<Instant>);
    /// The application takes a connection, and writes so much to it.
    fn takes(&self, write: usize) -> Option<usize>;
    /// The application is done with it.
    fn drops(&self, now: Instant, h: usize);
    /// The connections nobody has taken, and all.
    fn holds(&self) -> [usize; 2];
    /// The first deadline that has passed, and the connection it is of.
    fn late(&self, now: Instant) -> Option<(Instant, String)>;
    /// What is wrong with its books.
    fn audit(&self) -> Result<(), String>;
}

pub(crate) type Sent = Vec<(SocketAddr, Vec<u8>)>;

/// What `f` gives if it does not wait.
pub(crate) fn at_once<T>(f: impl std::future::Future<Output = T>) -> Option<T> {
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    match std::pin::pin!(f).poll(&mut cx) {
        std::task::Poll::Ready(t) => Some(t),
        std::task::Poll::Pending => None,
    }
}

/// Places for clients the application has not taken: more than there may be
/// before clients have to prove their address (64).
pub(crate) const PLACES: usize = 72;

/// What a server may hold on the heap for them all, and for those the
/// application has taken (a test's run needs a little over half).
const MOST: i64 = 5 << 20;

/// How long an honest client's packets take, and it to get in.
const WAY: Duration = Duration::from_millis(10);
const PATIENT: Duration = Duration::from_secs(8);

/// What went from and to an address, until it answered.
#[derive(Default)]
struct Book {
    got: usize,
    sent: usize,
    /// Connections that began from there.
    begun: usize,
    /// Packets from there that a connection may have moved with.
    moves: usize,
    proven: bool,
}

struct Client {
    c: Connection,
    /// Where it is, and where the server believes it to be.
    at: SocketAddr,
    /// It does as it should.
    honest: bool,
    since: Instant,
    /// It got in.
    up: bool,
    /// Where it has read what the server sent.
    heard: Vec<SocketAddr>,
}

/// When it arrives, its number, the client's address, whether it goes to the
/// server, and the datagram.
type OnTheWay = (Instant, u64, SocketAddr, bool, Vec<u8>);

struct World<S> {
    r: Rng,
    s: S,
    now: Instant,
    /// quinn-proto, which only it can change: it sends a new client one
    /// datagram more than three times what came, and one of 1,200 bytes or
    /// more to each address a client only says it is at now (DESIGN.md,
    /// section 6).
    loose: bool,
    /// With X25519MLKEM768, whose ClientHello takes two datagrams, and
    /// without.
    tls: [Arc<rustls::ClientConfig>; 2],
    /// Where the hostile ones read what comes, and where they do not.
    own: [SocketAddr; 4],
    forged: [SocketAddr; 4],
    books: HashMap<SocketAddr, Book>,
    clients: Vec<Client>,
    honest: u8,
    /// To the server from an honest client, or to one.
    way: BinaryHeap<Reverse<OnTheWay>>,
    sent: u64,
    /// The server has not had its turn since something came.
    due: bool,
    deadline: Option<Instant>,
    /// The Handshake and 1-RTT packets the clients made, and the addresses
    /// each had read something at by then: these it may prove, from wherever
    /// it comes (RFC 9000, 8.2.3).
    made: HashMap<Vec<u8>, Vec<SocketAddr>>,
    /// Tokens for an address, and for its port too (from a Retry).
    tokens: Vec<(Vec<u8>, SocketAddr, bool)>,
    /// What the hostile clients sent, and what honest ones did, to send
    /// again.
    old: Vec<Vec<u8>>,
    seen: Vec<Vec<u8>>,
    /// Connections the application has.
    taken: Vec<usize>,
    /// How seldom it takes one; never for 0.
    takes: usize,
    /// What the server holds on the heap more than at the start.
    heap: i64,
    most: i64,
}

/// An Initial packet of a client's, `size` bytes or as long as it has to
/// be.
fn initial([dcid, scid]: [&[u8]; 2], token: &[u8], pn: u64, frames: &[u8], size: usize) -> Vec<u8> {
    let head = packet::long_header_len(Kind::Initial, dcid.len(), scid.len(), token.len(), 4);
    let len = frames.len().max(4).max(size.saturating_sub(head + 16));
    let mut d = vec![0; head + len + 16];
    let v1 = packet::V1;
    let made = packet::write_long(&mut d, Kind::Initial, v1, dcid, scid, token, pn, 4, len, 16);
    let (head, at) = made.expect("an Initial packet");
    d[head..head + frames.len()].copy_from_slice(frames);
    let keys = initial_keys(dcid, rustls::Side::Client).local;
    packet::seal(&mut d, at, pn, keys::pair(&keys)).unwrap();
    d
}

/// The packets of a datagram.
fn packets(mut d: &[u8]) -> Vec<&[u8]> {
    let mut all = Vec::new();
    while let Some(len) = packet::parse(d, cids::LEN).ok().map(|h| h.len) {
        let (one, rest) = d.split_at(len);
        all.push(one);
        d = rest;
        if d.is_empty() || len == 0 {
            break;
        }
    }
    all
}

fn kind(d: &[u8]) -> Option<Kind> {
    packet::parse(d, cids::LEN).ok().map(|h| h.kind)
}

fn sizes(sent: &Sent) -> i64 {
    let each = std::mem::size_of::<(SocketAddr, Vec<u8>)>();
    let data: usize = sent.iter().map(|s| s.1.capacity()).sum();
    (data + sent.capacity() * each) as i64
}

impl<S: Server> World<S> {
    fn new(seed: u64, s: S, tls: [Arc<rustls::ClientConfig>; 2], loose: bool) -> Self {
        let mut r = Rng::new(seed);
        World {
            s,
            now: Instant::now(),
            loose,
            tls,
            own: [
                "203.0.113.9:4433",
                "203.0.113.10:4433",
                "198.51.100.7:50000",
                "198.51.100.7:61000",
            ]
            .map(at),
            // The last is on a host of theirs, behind another port.
            forged: [
                "192.0.2.50:53",
                "192.0.2.51:53",
                "[2001:db8::7]:53",
                "203.0.113.9:53",
            ]
            .map(at),
            books: HashMap::new(),
            clients: Vec::new(),
            honest: 0,
            way: BinaryHeap::new(),
            sent: 0,
            due: false,
            deadline: None,
            made: HashMap::new(),
            tokens: Vec::new(),
            old: Vec::new(),
            seen: Vec::new(),
            taken: Vec::new(),
            takes: r.below(4),
            heap: 0,
            most: 0,
            r,
        }
    }

    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.r.next() as u8).collect()
    }

    // -------------------------------------------------------- the server

    /// Something the server does, with its heap counted.
    fn server<T>(&mut self, does: impl FnOnce(&S) -> T) -> T {
        let before = held();
        let did = does(&self.s);
        self.heap += held() - before;
        did
    }

    /// The addresses that `d` from `from` can prove are read at: those of
    /// the client that made a packet in it, or `from` with a token the server
    /// gave for it.
    fn proves(&self, from: SocketAddr, d: &[u8]) -> Vec<SocketAddr> {
        let mut all = Vec::new();
        for p in packets(d) {
            all.extend(self.made.get(p).into_iter().flatten());
            let h = packet::parse(p, cids::LEN).unwrap();
            let given = |(t, to, port): &(Vec<u8>, SocketAddr, bool)| {
                t == h.token && to.ip() == from.ip() && (!port || *to == from)
            };
            if h.kind == Kind::Initial && self.tokens.iter().any(given) {
                all.push(from);
            }
        }
        all
    }

    /// `d` reaches the server.
    fn reaches(&mut self, from: SocketAddr, d: &[u8]) {
        self.asks(from, d);
    }

    /// `d` reaches the server. How much it answers without a connection.
    fn asks(&mut self, from: SocketAddr, d: &[u8]) -> usize {
        for proven in self.proves(from, d) {
            self.books.entry(proven).or_default().proven = true;
        }
        let b = self.books.entry(from).or_default();
        b.got += d.len();
        // quinn-proto has a connection move with a 0-RTT packet, too.
        let moves = |p: &&[u8]| matches!(kind(p), Some(Kind::Short | Kind::ZeroRtt));
        b.moves += usize::from(packets(d).iter().any(moves));
        let now = self.now;
        let before = self.s.holds()[1];
        let answers = self.server(|s| s.hears(now, from, d));
        let begun = self.s.holds()[1].saturating_sub(before);
        self.books.entry(from).or_default().begun += begun;
        self.heap -= sizes(&answers);
        let size = answers.iter().map(|a| a.1.len()).sum();
        self.due = true;
        self.goes_out(answers);
        size
    }

    /// The server's turn. A deadline that has passed is served, a
    /// millisecond later at the most, and is another one then: that one may
    /// have passed, too, as the timers of a client that answers at once are
    /// a few milliseconds.
    fn turn(&mut self) {
        let (mut last, mut again) = (None, 0);
        for _ in 0..1000 {
            let now = self.now;
            let (sent, next) = self.server(|s| s.turns(now));
            self.heap -= sizes(&sent);
            self.most = self.most.max(self.heap);
            self.deadline = next;
            self.goes_out(sent);
            let late = self.s.late(now);
            if late.is_none() && next.is_none_or(|at| at > now) {
                break;
            }
            again = if late == last { again + 1 } else { 0 };
            assert!(
                again < 8,
                "a timer that does not move on: {late:?}, {next:?}"
            );
            last = late;
            self.now += Duration::from_millis(1);
        }
        self.due = false;
        let [waiting, _] = self.s.holds();
        assert!(waiting <= PLACES, "{waiting} clients wait");
        assert!(self.heap <= MOST, "{} bytes held", self.heap);
    }

    fn goes_out(&mut self, sent: Sent) {
        for (to, d) in sent {
            let b = self.books.entry(to).or_default();
            b.sent += d.len();
            let more = usize::from(self.loose) * 1452 * (b.begun + b.moves);
            assert!(
                b.proven || b.sent <= 3 * b.got + more,
                "{} bytes to {to} for {} from there, {:?} the last",
                b.sent,
                b.got,
                kind(&d),
            );
            if self.own.contains(&to) {
                if self.r.below(6) > 0 {
                    self.is_read(to, d);
                }
            } else if self.clients.iter().any(|c| c.honest && c.at == to) {
                self.sent += 1;
                let at = self.now + WAY;
                self.way.push(Reverse((at, self.sent, to, false, d)));
            }
        }
    }

    // ------------------------------------------------------- the clients

    /// What the server sent to `at` is read there, by the client it is for.
    fn is_read(&mut self, at: SocketAddr, mut d: Vec<u8>) {
        if let Some(h) = packet::parse(&d, cids::LEN)
            .ok()
            .filter(|h| h.kind == Kind::Retry)
        {
            self.tokens.push((h.token.to_vec(), at, true));
        }
        let (now, theirs) = (self.now, self.own.contains(&at));
        let to = self.clients.iter().position(|c| {
            let mine = packet::parse(&d, c.c.local_cid.len())
                .is_ok_and(|h| c.c.local_cids().any(|id| **id == *h.dcid));
            mine && (c.at == at || theirs && !c.honest)
        });
        if let Some(i) = to {
            let c = &mut self.clients[i];
            if !c.heard.contains(&at) {
                c.heard.push(at);
            }
            c.c.handle(now, &mut d);
            self.sends(i);
        }
    }

    /// Client `i` sends what it has to.
    fn sends(&mut self, i: usize) {
        let mut buf = vec![0; 1500];
        for n in 0.. {
            assert!(n < 1000, "a client never stops");
            let c = &mut self.clients[i];
            while let Some(e) = c.c.poll_event() {
                match e {
                    Event::NewToken(t) if !c.honest => self.tokens.push((t, c.at, false)),
                    Event::Closed(why) if c.honest => assert!(c.up, "turned away: {why:?}"),
                    _ => {}
                }
            }
            c.up |= c.c.is_established();
            let (honest, from) = (c.honest, c.at);
            let Some(len) = c.c.poll_transmit(self.now, &mut buf) else {
                break;
            };
            let d = buf[..len].to_vec();
            for p in packets(&d) {
                if matches!(kind(p), Some(Kind::Handshake | Kind::Short)) {
                    let heard = self.clients[i].heard.clone();
                    self.made.insert(p.to_vec(), heard);
                }
            }
            if honest {
                self.sent += 1;
                let at = self.now + WAY;
                self.way.push(Reverse((at, self.sent, from, true, d)));
            } else {
                self.old.push(d.clone());
                self.meddles(from, d);
            }
        }
    }

    /// A client of either kind begins. Its connection IDs are as long as
    /// they may be, and it may have early data to send.
    fn begins(&mut self, honest: bool) {
        let from = if honest {
            // Each from a network of its own.
            self.honest += 1;
            SocketAddr::from(([100, 64 + self.honest, 0, 1], 5000))
        } else {
            self.r.pick(&self.own)
        };
        let lens = [self.r.below(21), 8 + self.r.below(13)];
        let ids = lens.map(|n| ConnectionId::new(&self.bytes(n)).unwrap());
        let tls = self.tls[usize::from(self.r.below(4) > 0)].clone();
        let config = Config {
            idle_timeout: Duration::from_secs(20),
            ..Config::default()
        };
        let name = "localhost".try_into().unwrap();
        let mut c = Connection::connect(tls, config, name, ids[0], ids[1], self.now).unwrap();
        if !honest && self.r.below(4) == 0 && !self.tokens.is_empty() {
            let t = self.r.below(self.tokens.len());
            c.set_token(self.tokens[t].0.clone());
        }
        if c.has_0rtt() || self.r.below(2) == 0 {
            if let Some(id) = c.open(Dir::Bi) {
                let n = 1 + self.r.below(5000);
                c.write(id, Bytes::from(vec![5; n]));
            }
        }
        self.clients.push(Client {
            c,
            at: from,
            honest,
            since: self.now,
            up: false,
            heard: Vec::new(),
        });
        self.sends(self.clients.len() - 1);
    }

    // ---------------------------------------------------- what may happen

    /// What a hostile client's datagram becomes on its way.
    fn meddles(&mut self, from: SocketAddr, mut d: Vec<u8>) {
        let elsewhere = [self.r.pick(&self.own), self.r.pick(&self.forged)];
        match self.r.below(20) {
            0 | 1 => {}
            2 => {
                self.reaches(from, &d);
                self.reaches(from, &d);
            }
            3 => self.reaches(elsewhere[0], &d),
            4 => self.reaches(elsewhere[1], &d),
            5 => {
                self.reaches(elsewhere[1], &d);
                self.reaches(from, &d);
            }
            6 => {
                d.truncate(self.r.below(d.len()));
                self.reaches(from, &d);
            }
            7 => {
                let at = self.r.below(d.len());
                d[at] ^= 1 << self.r.below(8);
                self.reaches(from, &d);
            }
            // Its packets one by one, as they are or in full datagrams.
            8 => {
                let full = self.r.below(2) * MIN_INITIAL;
                let parts: Vec<_> = packets(&d).into_iter().map(<[u8]>::to_vec).collect();
                for mut p in parts {
                    p.resize(p.len().max(full), 0);
                    self.reaches(from, &p);
                }
            }
            // With another one in one datagram.
            9 if !self.old.is_empty() => {
                let with = self.r.below(self.old.len());
                d.extend_from_slice(&self.old[with]);
                self.reaches(from, &d);
            }
            // With something behind it.
            10..14 => {
                let n = [1, 1 + self.r.below(300), 3000][self.r.below(3)];
                let more = self.bytes(n);
                d.extend(more);
                self.reaches(from, &d);
            }
            // The ClientHello in other pieces.
            14 | 15 => {
                let d = self.cuts(&d).unwrap_or(d);
                self.reaches(from, &d);
            }
            // After what comes next, or much later.
            16 => {}
            _ => self.reaches(from, &d),
        }
    }

    /// `d`, a client's first datagram or one like it, with the CRYPTO frames
    /// of its Initial packet cut in pieces and out of order, and in a
    /// datagram of another size.
    fn cuts(&mut self, d: &[u8]) -> Option<Vec<u8>> {
        let mut one = d.to_vec();
        let h = packet::parse(d, cids::LEN).ok()?;
        if h.kind != Kind::Initial {
            return None;
        }
        let keys = initial_keys(h.dcid, rustls::Side::Server).remote;
        let keys = (keys.header.as_ref(), keys.packet.as_ref());
        let (pn, frames) = packet::open(&mut one, &h, keys.0, keys.1, None).ok()?;
        let mut pieces = Vec::new();
        let mut rest = &one[frames];
        while !rest.is_empty() {
            let (f, n) = frame::parse(rest).ok()?;
            if let Frame::Crypto { offset, data } = f {
                let mut at = 0;
                while at < data.len() {
                    let n = (1 + self.r.below(400)).min(data.len() - at);
                    let fields = [offset + at as u64, n as u64];
                    pieces.push(fr(6, &fields, &data[at..at + n]));
                    at += n;
                }
            }
            rest = &rest[n..];
        }
        for i in (1..pieces.len()).rev() {
            pieces.swap(i, self.r.below(i + 1));
        }
        let size = MIN_INITIAL + self.r.below(2) * self.r.below(250);
        let mut new = initial([h.dcid, h.scid], h.token, pn, &pieces.concat(), size);
        new.extend_from_slice(&d[h.len..]);
        Some(new)
    }

    /// An Initial packet with something in it that begins no handshake, or
    /// one that never ends.
    fn wild(&mut self, from: SocketAddr) {
        let lens = [self.r.below(24), self.r.below(21)];
        let ids = lens.map(|n| self.bytes(n.min(20)));
        let token = match self.r.below(6) {
            0 => {
                let n = self.r.below(100);
                self.bytes(n)
            }
            1 if !self.tokens.is_empty() => {
                let t = self.r.below(self.tokens.len());
                self.tokens[t].0.clone()
            }
            _ => Vec::new(),
        };
        let some = self.r.next().to_be_bytes();
        let far = self.r.next() >> self.r.below(50);
        let frames = match self.r.below(12) {
            0..4 => vec![1],
            4 => vec![0],
            5 => fr(2, &[far >> 10, 0, 0, 0], &[]),
            6 => fr(6, &[0, 8], &some),
            7 => fr(6, &[far >> 10, 8], &some),
            8 => (0..200)
                .flat_map(|at| fr(6, &[1 + 2 * at, 1], &[1]))
                .collect(),
            9 => fr(0x1c, &[far >> 10, 0, 0], &[]),
            10 => fr(self.r.next() % 0x40, &[1, 1], &some),
            // The first half of a ClientHello.
            _ => [&fr(6, &[0, 300], &[1, 0, 5, 0, 3, 3]), &[7; 294][..]].concat(),
        };
        let size = self.size();
        let pn = self.r.below(3) as u64;
        let d = initial([&ids[0], &ids[1]], &token, pn, &frames, size);
        self.old.push(d.clone());
        self.reaches(from, &d);
    }

    /// A size to send in: as a rule one that is large enough, by a little.
    fn size(&mut self) -> usize {
        match self.r.below(8) {
            0 => 30 + self.r.below(1170),
            1 => MIN_INITIAL - 1,
            2 | 3 => MIN_INITIAL,
            4 => MIN_INITIAL + 1,
            5 => 9000,
            _ => MIN_INITIAL + self.r.below(300),
        }
    }

    /// A long header of a version the server does not speak.
    fn version(&mut self, from: SocketAddr) {
        let version = match self.r.below(4) {
            0 => packet::V2,
            1 => 0x0a1a_2a3a,
            2 => 0,
            _ => self.r.next() as u32,
        };
        let mut d = vec![0x80 | self.r.next() as u8];
        d.extend(version.to_be_bytes());
        for _ in 0..2 {
            let n = [self.r.below(21), self.r.below(256)][self.r.below(2)];
            d.push(n as u8);
            d.extend(self.bytes(n));
        }
        let size = match self.r.below(3) {
            0 => 0,
            _ => self.size(),
        };
        d.resize(size.max(d.len()), 0);
        let answer = self.asks(from, &d);
        assert!(answer <= d.len(), "{answer} bytes for {}", d.len());
    }

    /// A packet for a connection the server does not have.
    fn unknown(&mut self, from: SocketAddr) {
        let mut d = vec![0x40 | self.r.below(64) as u8];
        let (worker, place) = (self.r.below(3) as u16, 0);
        let random = self.r.next().to_be_bytes();
        d.extend(cids::issue(Home { worker, place }, random));
        let n = [self.r.below(60), self.r.below(1400)][self.r.below(2)];
        d.extend(self.bytes(n));
        let reset = self.asks(from, &d);
        assert!(reset == 0 || reset < d.len(), "{reset} for {}", d.len());
    }

    /// A 0-RTT packet of a client's that has the keys, by hand: it asks for
    /// answers to what is no address of its own yet.
    fn early(&mut self) {
        let Some(c) = self.clients.iter().rev().find(|c| c.c.zero_rtt.is_some()) else {
            return;
        };
        let (dcid, scid, from) = (c.c.remote_cid, c.c.local_cid, c.at);
        let pn = 1000 + self.r.below(1000) as u64;
        let mut frames = Vec::new();
        for _ in 0..1 + self.r.below(4) {
            frames.extend(fr(0x1a, &[], &self.r.next().to_be_bytes()));
        }
        let len = frames.len().max([4, 1000][self.r.below(2)]);
        let mut d = vec![0; 100 + len];
        let made = packet::write_long(
            &mut d,
            Kind::ZeroRtt,
            packet::V1,
            &dcid,
            &scid,
            &[],
            pn,
            4,
            len,
            16,
        );
        let (head, at) = made.unwrap();
        d.truncate(head + len + 16);
        d[head..head + frames.len()].copy_from_slice(&frames);
        let c = self.clients.iter().rev().find(|c| c.c.zero_rtt.is_some());
        let keys = c.unwrap().c.zero_rtt.as_ref().unwrap();
        packet::seal(&mut d, at, pn, keys::pair(keys)).unwrap();
        self.old.push(d.clone());
        self.reaches(from, &d);
    }

    /// Time goes by, and what it brings.
    fn passes(&mut self, time: Duration) {
        let until = self.now + time;
        for n in 0.. {
            assert!(n < 50_000, "no end of it");
            if self.due {
                self.turn();
            }
            let first = self.way.peek().map(|w| w.0 .0);
            let clients = self.clients.iter().filter_map(|c| c.c.next_timeout());
            let next = clients.chain(first).chain(self.deadline).min();
            let Some(next) = next.filter(|at| *at <= until) else {
                break;
            };
            self.now = self.now.max(next);
            while self.way.peek().is_some_and(|w| w.0 .0 <= self.now) {
                let Reverse((_, _, addr, up, d)) = self.way.pop().unwrap();
                if up {
                    self.reaches(addr, &d);
                    self.seen.push(d);
                } else {
                    self.is_read(addr, d);
                }
            }
            for i in 0..self.clients.len() {
                let c = &mut self.clients[i].c;
                if c.next_timeout().is_some_and(|t| t <= self.now) {
                    c.on_timeout(self.now);
                    self.sends(i);
                }
            }
            if self.deadline.is_some_and(|t| t <= self.now) {
                self.turn();
            }
            self.clients.retain(|c| !c.c.is_closed());
            self.gets_in();
        }
        // A turn may have taken longer; no clock goes back.
        self.now = self.now.max(until);
    }

    /// No honest client waits for long.
    fn gets_in(&self) {
        for c in self.clients.iter().filter(|c| c.honest && !c.up) {
            let waits = self.now - c.since;
            assert!(waits < PATIENT, "{} waits for {waits:?}", c.at);
        }
    }

    /// The application, now and then.
    fn takes(&mut self) {
        let write = [0, 0, 100, 20_000][self.r.below(4)];
        if let Some(h) = self.server(|s| s.takes(write)) {
            self.taken.push(h);
            self.due = true;
        }
        if !self.taken.is_empty() && self.r.below(2) == 0 {
            let h = self.taken.swap_remove(self.r.below(self.taken.len()));
            let now = self.now;
            self.server(|s| s.drops(now, h));
            self.due = true;
        }
    }

    fn step(&mut self) {
        let from = if self.r.below(2) == 0 {
            self.r.pick(&self.own)
        } else {
            self.r.pick(&self.forged)
        };
        match self.r.below(100) {
            0..12 => self.begins(false),
            12..15 if self.honest < 6 => self.begins(true),
            15..35 => self.wild(from),
            35..42 => self.version(from),
            42..50 => self.unknown(from),
            50..55 => self.early(),
            55..70 if !self.old.is_empty() => {
                let d = self.old[self.r.below(self.old.len())].clone();
                self.reaches(from, &d);
            }
            70..74 if !self.seen.is_empty() => {
                let d = self.seen[self.r.below(self.seen.len())].clone();
                self.reaches(from, &d);
            }
            // Clients that say nothing more, each from elsewhere.
            74 => {
                for _ in 0..self.r.below(80) {
                    let ip = [10, self.r.below(256) as u8, self.r.below(256) as u8, 1];
                    self.wild(SocketAddr::from((ip, 1)));
                }
            }
            75..80 if !self.clients.is_empty() => {
                let i = self.r.below(self.clients.len());
                if !self.clients[i].honest {
                    match self.r.below(3) {
                        0 => self.clients[i].c.close(self.now, 7, "no more"),
                        // It is elsewhere from now on.
                        1 => self.clients[i].at = self.r.pick(&self.own),
                        _ => {
                            self.clients.swap_remove(i);
                            return;
                        }
                    }
                    self.sends(i);
                }
            }
            80..99 => {
                let ms = [1, 30, 300, 4000][self.r.below(4)];
                let ms = self.r.below(ms) as u64;
                self.passes(Duration::from_millis(ms));
            }
            _ => {}
        }
        if self.takes > 0 && self.r.below(self.takes * 4) == 0 {
            self.takes();
        }
        // Several datagrams may come before the driver gets to them.
        if self.r.below(3) > 0 {
            self.turn();
        }
        self.s.audit().unwrap();
    }

    fn plays(&mut self) {
        for _ in 0..300 {
            self.step();
        }
        // One more, and the hostile ones stay where they are.
        self.begins(true);
        self.passes(PATIENT);
        self.gets_in();
        // Everybody goes without a word, and the application has seen enough.
        // What was closed stays for three probe timeouts, which are long
        // where a client took its time to answer.
        self.clients.clear();
        self.way.clear();
        for _ in 0..10 {
            while let Some(h) = self.server(|s| s.takes(0)) {
                self.taken.push(h);
            }
            for h in std::mem::take(&mut self.taken) {
                let now = self.now;
                self.server(|s| s.drops(now, h));
            }
            self.turn();
            self.passes(Duration::from_secs(60));
        }
        self.s.audit().unwrap();
        assert_eq!(self.s.holds(), [0, 0], "clients that are gone");
        assert_eq!(self.deadline, None, "nothing to wait for");
        // Sessions to resume, and buffers for what goes out next.
        assert!(self.heap < 2 << 20, "{} bytes left", self.heap);
    }
}

/// Configurations of a server and of its clients, the certificate naming
/// `names`.
fn configs_of(names: usize) -> (crate::ServerConfig, [Arc<rustls::ClientConfig>; 2]) {
    let names = (0..names).map(|n| format!("a-name-of-the-server-{n}.example"));
    let names: Vec<_> = names.chain(["localhost".to_string()]).collect();
    let cert = rcgen::generate_simple_self_signed(names).unwrap();
    let pem = cert.cert.pem();
    let server =
        crate::ServerConfig::from_pem(pem.as_bytes(), cert.key_pair.serialize_pem().as_bytes());
    let server = server.unwrap().alpn(&[b"giong"]).early_data(true);
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert.cert.der().clone()).unwrap();
    let plain = Arc::new(rustls::crypto::ring::default_provider());
    let clients = [crate::native::tls::tests::post_quantum_provider(), plain].map(|provider| {
        let mut tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(roots.clone())
            .with_no_client_auth();
        tls.alpn_protocols = vec![b"giong".to_vec()];
        tls.enable_early_data = true;
        Arc::new(tls)
    });
    (server, clients)
}

/// Plays with the servers `made` makes, each for one seed; `loose` is for
/// quinn-proto ([`World`]).
pub(crate) fn play<S: Server>(loose: bool, made: impl Fn(&crate::ServerConfig) -> S) {
    let number = |name: &str| std::env::var(name).ok()?.parse::<u64>().ok();
    let from = number("GIONG_STRANGERS_FROM").unwrap_or(1);
    let configs = [0, 100].map(configs_of);
    let mut most = 0;
    for seed in from..from + number("GIONG_STRANGERS_RUNS").unwrap_or(5) {
        let run = std::panic::AssertUnwindSafe(|| {
            let (server, clients) = &configs[seed as usize % 2];
            // Sessions are not carried over to the next server.
            let clients = clients.clone().map(|c| {
                let mut c = (*c).clone();
                c.resumption = rustls::client::Resumption::in_memory_sessions(8);
                Arc::new(c)
            });
            giong::block_on(async {
                let mut w = World::new(seed, made(server), clients, loose);
                w.plays();
                w.most
            })
        });
        match std::panic::catch_unwind(run) {
            Ok(held) => most = most.max(held),
            Err(_) => {
                panic!("GIONG_STRANGERS_FROM={seed} GIONG_STRANGERS_RUNS=1 fails, as said above")
            }
        }
    }
    eprintln!("attack cost: strangers: heap {most} B");
}
