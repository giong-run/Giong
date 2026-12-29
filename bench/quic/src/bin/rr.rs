//! Small requests with no I/O at all: what a request costs each engine, in
//! instructions (run it under callgrind) and in datagrams. Both ends in
//! memory, one thread, virtual time: a client opens a bidirectional
//! stream, sends `--req` bytes and a FIN, the server answers `--size` bytes
//! and a FIN.
//!
//!   rr --client quinn --server native --conns 8 --streams 16 --reqs 20000
//!
//! `server_side` and `client_side` are functions of their own, so that
//! callgrind's `--toggle-collect='*server_side*'` counts one of them. The
//! handshakes are in the count: take the difference of two runs with other
//! `--reqs`. The datagrams, bytes and ACK frames are those of the requests,
//! a side's ACK frames counted by a quinn-proto peer only; `heap` is what
//! both ends of a connection still hold ten seconds after the last one.
use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use giong_quic::native::conn::{Config, Event as NEvent};
use giong_quic::native::endpoint::{Endpoint as NEndpoint, EndpointConfig as NConfig, Received};
use giong_quic::native::stream::{Dir as NDir, StreamId as NStreamId};
use quinn_proto as qp;

include!("../args.rs");

static ZEROS: [u8; 1 << 16] = [0; 1 << 16];

/// Datagrams on their way, by connection.
type Wire = VecDeque<(usize, Vec<u8>)>;

/// The application's side of a run.
#[derive(Clone, Copy)]
struct Work {
    client: bool,
    /// Bytes a client asks with, or a server answers with.
    size: usize,
    /// Requests of one connection at a time.
    streams: usize,
}

trait Peer {
    fn handle(&mut self, now: Instant, conn: usize, data: &mut Vec<u8>);
    /// Timers, events, the application's part, then what goes out. A
    /// client starts new requests while `left` allows it.
    fn drive(&mut self, now: Instant, left: &mut u64, out: &mut Wire);
    fn timeout(&mut self) -> Option<Instant>;
    fn ready(&self) -> usize;
    fn done(&self) -> u64;
    /// ACK frames received, if this engine counts them.
    fn acks_received(&self) -> Option<u64>;
}

fn addr(client: bool, conn: usize) -> SocketAddr {
    if client {
        SocketAddr::from(([127, 0, 0, 1], 5000 + conn as u16))
    } else {
        SocketAddr::from(([127, 0, 0, 1], 4433))
    }
}

#[derive(Default)]
struct NConn {
    h: usize,
    running: usize,
    connected: bool,
    dirty: bool,
}

struct Native {
    ep: NEndpoint,
    conns: Vec<NConn>,
    work: Work,
    done: u64,
    answer: Vec<u8>,
    buf: Vec<u8>,
    readable: Vec<NStreamId>,
}

impl Native {
    fn new(work: Work, conns: usize, now: Instant) -> Native {
        let config = Config {
            stream_window: 8 << 20,
            conn_window: 32 << 20,
            send_buffer: 32 << 20,
            max_streams_bidi: 1024,
            ..Config::default()
        };
        let tls = (!work.client).then(|| Arc::new(bench_quic::server_tls()));
        let mut ep = NEndpoint::new(NConfig::new(config, tls.map(Into::into), 0));
        let ctls = Arc::new(bench_quic::client_tls());
        let conns = (0..conns)
            .map(|_| NConn {
                h: match work.client {
                    true => ep
                        .connect(
                            now,
                            ctls.clone(),
                            "localhost".try_into().unwrap(),
                            addr(false, 0),
                        )
                        .unwrap(),
                    false => usize::MAX,
                },
                dirty: work.client,
                ..NConn::default()
            })
            .collect();
        Native {
            ep,
            conns,
            work,
            done: 0,
            answer: vec![0; 2048],
            buf: vec![0; 2048],
            readable: Vec::new(),
        }
    }
}

impl Peer for Native {
    fn handle(&mut self, now: Instant, conn: usize, data: &mut Vec<u8>) {
        let from = addr(!self.work.client, conn);
        match self.ep.handle(now, from, data, None, &mut self.answer) {
            Received::New(h) => self.conns[conn].h = h,
            Received::Answer(_) => panic!("an answer of the endpoint's"),
            _ => {}
        }
        self.conns[conn].dirty = true;
    }

    fn drive(&mut self, now: Instant, left: &mut u64, out: &mut Wire) {
        for i in 0..self.conns.len() {
            let c = &mut self.conns[i];
            if c.h == usize::MAX {
                continue;
            }
            if self.ep.conn(c.h).next_timeout().is_some_and(|t| t <= now) {
                self.ep.conn(c.h).on_timeout(now);
                c.dirty = true;
            }
            let asks = c.connected && c.running < self.work.streams && *left > 0;
            if !std::mem::take(&mut c.dirty) && !asks {
                continue;
            }
            while let Some(ev) = self.ep.poll_event(c.h) {
                match ev {
                    NEvent::Connected => {
                        c.connected = true;
                        self.ep.accepted(c.h);
                    }
                    NEvent::StreamOpened(id) => {
                        let _ = self.ep.conn(c.h).accept_stream();
                        self.readable.push(id);
                    }
                    NEvent::Readable(id) => self.readable.push(id),
                    NEvent::Closed(why) => panic!("native lost the connection: {why:?}"),
                    _ => {}
                }
            }
            let conn = self.ep.conn(c.h);
            while let Some(id) = self.readable.pop() {
                let mut got = false;
                while conn.read_chunk(id).is_some() {
                    got = true;
                }
                // The FIN comes with the bytes here.
                if !got || !conn.is_finished(id) {
                    continue;
                }
                if self.work.client {
                    c.running -= 1;
                } else {
                    let body = Bytes::copy_from_slice(&ZEROS[..self.work.size]);
                    assert!(conn.write(id, body) && conn.finish(id));
                }
                self.done += 1;
            }
            if self.work.client && c.connected {
                while c.running < self.work.streams && *left > 0 {
                    let Some(id) = conn.open(NDir::Bi) else {
                        break;
                    };
                    let body = Bytes::copy_from_slice(&ZEROS[..self.work.size]);
                    assert!(conn.write(id, body) && conn.finish(id));
                    c.running += 1;
                    *left -= 1;
                }
            }
            while let Some(t) = self.ep.poll_transmit(c.h, now, &mut self.buf) {
                out.push_back((i, self.buf[..t.len].to_vec()));
            }
        }
    }

    fn timeout(&mut self) -> Option<Instant> {
        let mut first = None;
        for c in self.conns.iter().filter(|c| c.h != usize::MAX) {
            let t = self.ep.conn(c.h).next_timeout();
            first = first.into_iter().chain(t).min();
        }
        first
    }

    fn ready(&self) -> usize {
        self.conns.iter().filter(|c| c.connected).count()
    }

    fn done(&self) -> u64 {
        self.done
    }

    fn acks_received(&self) -> Option<u64> {
        None
    }
}

#[derive(Default)]
struct QConn {
    c: Option<(qp::ConnectionHandle, qp::Connection)>,
    running: usize,
    connected: bool,
    dirty: bool,
}

struct Quinn {
    ep: qp::Endpoint,
    conns: Vec<QConn>,
    by_handle: HashMap<qp::ConnectionHandle, usize>,
    work: Work,
    done: u64,
    buf: Vec<u8>,
    readable: Vec<qp::StreamId>,
}

impl Quinn {
    fn new(work: Work, conns: usize, now: Instant) -> Quinn {
        let server = (!work.client).then(|| Arc::new(bench_quic::server_config()));
        let mut ep = qp::Endpoint::new(
            Arc::new(qp::EndpointConfig::default()),
            server,
            true,
            Some([7; 32]),
        );
        let mut by_handle = HashMap::new();
        let conns = (0..conns)
            .map(|i| {
                let c = work.client.then(|| {
                    ep.connect(
                        now,
                        bench_quic::client_config(),
                        addr(false, 0),
                        "localhost",
                    )
                    .unwrap()
                });
                if let Some((h, _)) = &c {
                    by_handle.insert(*h, i);
                }
                QConn {
                    c,
                    dirty: work.client,
                    ..QConn::default()
                }
            })
            .collect();
        Quinn {
            ep,
            conns,
            by_handle,
            work,
            done: 0,
            buf: Vec::new(),
            readable: Vec::new(),
        }
    }
}

impl Peer for Quinn {
    fn handle(&mut self, now: Instant, conn: usize, data: &mut Vec<u8>) {
        self.buf.clear();
        let from = addr(!self.work.client, conn);
        let data = BytesMut::from(&data[..]);
        match self.ep.handle(now, from, None, None, data, &mut self.buf) {
            Some(qp::DatagramEvent::NewConnection(inc)) => {
                let mut b = Vec::new();
                let c = self.ep.accept(inc, now, &mut b, None).unwrap();
                self.by_handle.insert(c.0, conn);
                self.conns[conn].c = Some(c);
                self.conns[conn].dirty = true;
            }
            Some(qp::DatagramEvent::ConnectionEvent(h, ev)) => {
                let c = &mut self.conns[self.by_handle[&h]];
                c.c.as_mut().unwrap().1.handle_event(ev);
                c.dirty = true;
            }
            Some(qp::DatagramEvent::Response(_)) => panic!("an answer of the endpoint's"),
            None => {}
        }
    }

    fn drive(&mut self, now: Instant, left: &mut u64, out: &mut Wire) {
        for (i, q) in self.conns.iter_mut().enumerate() {
            let Some((h, c)) = q.c.as_mut() else { continue };
            if c.poll_timeout().is_some_and(|t| t <= now) {
                c.handle_timeout(now);
                q.dirty = true;
            }
            let asks = q.connected && q.running < self.work.streams && *left > 0;
            if !std::mem::take(&mut q.dirty) && !asks {
                continue;
            }
            while let Some(ev) = c.poll_endpoint_events() {
                if let Some(cev) = self.ep.handle_event(*h, ev) {
                    c.handle_event(cev);
                }
            }
            while let Some(ev) = c.poll() {
                match ev {
                    qp::Event::Connected => q.connected = true,
                    qp::Event::Stream(qp::StreamEvent::Opened { dir: qp::Dir::Bi }) => {
                        while let Some(id) = c.streams().accept(qp::Dir::Bi) {
                            self.readable.push(id);
                        }
                    }
                    qp::Event::Stream(qp::StreamEvent::Readable { id }) => self.readable.push(id),
                    qp::Event::ConnectionLost { reason } => {
                        panic!("quinn-proto lost the connection: {reason}")
                    }
                    _ => {}
                }
            }
            while let Some(id) = self.readable.pop() {
                let mut over = false;
                let mut rs = c.recv_stream(id);
                if let Ok(mut chunks) = rs.read(true) {
                    loop {
                        match chunks.next(usize::MAX) {
                            Ok(Some(_)) => {}
                            Ok(None) => {
                                over = true;
                                break;
                            }
                            Err(_) => break,
                        }
                    }
                    let _ = chunks.finalize();
                }
                if !over {
                    continue;
                }
                if self.work.client {
                    q.running -= 1;
                } else {
                    let mut s = c.send_stream(id);
                    let n = s.write(&ZEROS[..self.work.size]).unwrap();
                    assert_eq!(n, self.work.size);
                    s.finish().unwrap();
                }
                self.done += 1;
            }
            if self.work.client && q.connected {
                while q.running < self.work.streams && *left > 0 {
                    let Some(id) = c.streams().open(qp::Dir::Bi) else {
                        break;
                    };
                    let mut s = c.send_stream(id);
                    let n = s.write(&ZEROS[..self.work.size]).unwrap();
                    assert_eq!(n, self.work.size);
                    s.finish().unwrap();
                    q.running += 1;
                    *left -= 1;
                }
            }
            loop {
                self.buf.clear();
                match c.poll_transmit(now, 1, &mut self.buf) {
                    Some(t) => out.push_back((i, self.buf[..t.size].to_vec())),
                    None => break,
                }
            }
        }
    }

    fn timeout(&mut self) -> Option<Instant> {
        self.conns
            .iter_mut()
            .filter_map(|q| q.c.as_mut()?.1.poll_timeout())
            .min()
    }

    fn ready(&self) -> usize {
        self.conns.iter().filter(|c| c.connected).count()
    }

    fn done(&self) -> u64 {
        self.done
    }

    fn acks_received(&self) -> Option<u64> {
        let conns = self.conns.iter().filter_map(|q| q.c.as_ref());
        Some(conns.map(|(_, c)| c.stats().frame_rx.acks).sum())
    }
}

/// A turn of one side: all that came, then its connections.
fn turn(peer: &mut dyn Peer, now: Instant, left: &mut u64, inbox: &mut Wire, out: &mut Wire) {
    while let Some((conn, mut data)) = inbox.pop_front() {
        peer.handle(now, conn, &mut data);
    }
    peer.drive(now, left, out);
}

#[inline(never)]
fn client_side(p: &mut dyn Peer, now: Instant, left: &mut u64, i: &mut Wire, o: &mut Wire) {
    // Else the compiler makes the two one.
    std::hint::black_box("client");
    turn(p, now, left, i, o);
}

#[inline(never)]
fn server_side(p: &mut dyn Peer, now: Instant, left: &mut u64, i: &mut Wire, o: &mut Wire) {
    std::hint::black_box("server");
    turn(p, now, left, i, o);
}

fn peer(engine: &str, work: Work, conns: usize, now: Instant) -> Box<dyn Peer> {
    match engine {
        "native" => Box::new(Native::new(work, conns, now)),
        "quinn" => Box::new(Quinn::new(work, conns, now)),
        other => panic!("no engine {other}: native or quinn"),
    }
}

/// Bytes allocated and not freed.
fn heap() -> usize {
    // SAFETY: no arguments, and it returns plain numbers.
    unsafe { libc::mallinfo2() }.uordblks
}

fn main() {
    let conns: usize = arg("conns", 8);
    let streams: usize = arg("streams", 16);
    let reqs: u64 = arg("reqs", 20_000);
    let (req, size): (usize, usize) = (arg("req", 100), arg("size", 100));
    let half_rtt = Duration::from_micros(arg("half-rtt-us", 50));
    let (ce, se): (String, String) = (
        arg("client", "native".into()),
        arg("server", "native".into()),
    );

    let mut now = Instant::now();
    let work = |client, size| Work {
        client,
        size,
        streams,
    };
    // Loaded once, whatever the number of connections.
    drop((bench_quic::client_tls(), bench_quic::server_tls()));
    let empty = heap();
    let mut client = peer(&ce, work(true, req), conns, now);
    let mut server = peer(&se, work(false, size), conns, now);
    let (mut c2s, mut s2c) = (Wire::new(), Wire::new());
    // Nothing is asked before every connection stands and is quiet.
    let mut none = 0;
    let mut left = reqs;
    let mut asking = false;
    // Datagrams and bytes each side sent, and the ACK frames the other saw.
    let mut sent = [[0u64; 2]; 2];
    let mut acks = [None, None];
    let start = now;
    let mut over = None;
    while over.is_none_or(|t| now < t + Duration::from_secs(10)) {
        if client.done() == reqs && over.is_none() {
            over = Some(now);
        }
        if !asking && client.ready() == conns && now > start + Duration::from_secs(1) {
            asking = true;
            sent = [[0; 2]; 2];
            acks = [server.acks_received(), client.acks_received()];
        }
        let asks = if asking { &mut left } else { &mut none };
        client_side(&mut *client, now, asks, &mut s2c, &mut c2s);
        now += half_rtt;
        for (_, d) in c2s.iter().filter(|_| over.is_none()) {
            sent[0][0] += 1;
            sent[0][1] += d.len() as u64;
        }
        server_side(&mut *server, now, &mut none, &mut c2s, &mut s2c);
        now += half_rtt;
        for (_, d) in s2c.iter().filter(|_| over.is_none()) {
            sent[1][0] += 1;
            sent[1][1] += d.len() as u64;
        }
        if s2c.is_empty() && !(asking && left > 0) {
            // Quiet: on to the next timer.
            let next = client.timeout().into_iter().chain(server.timeout()).min();
            let quiet = start + Duration::from_millis(1001);
            now = now.max(next.unwrap_or(quiet).min(now + Duration::from_millis(100)));
        }
    }
    drop((c2s, s2c));
    let heap = (heap() - empty) / conns;
    let per = |n: u64| n as f64 / reqs as f64;
    let seen = |peer: &dyn Peer, before: Option<u64>| match (peer.acks_received(), before) {
        (Some(n), Some(b)) => format!("{:.4}", per(n - b)),
        _ => "-".into(),
    };
    println!(
        "client={ce} server={se} conns={conns} streams={streams} reqs={reqs} \
         c_dgrams={:.4} c_bytes={:.1} c_acks={} s_dgrams={:.4} s_bytes={:.1} s_acks={} heap={heap} virtual_ms={}",
        per(sent[0][0]),
        per(sent[0][1]),
        seen(&*server, acks[0]),
        per(sent[1][0]),
        per(sent[1][1]),
        seen(&*client, acks[1]),
        (over.unwrap() - start).as_millis(),
    );
}
