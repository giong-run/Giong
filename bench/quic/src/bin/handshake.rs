//! What a connection costs to set up: quinn-proto and giong's own engine,
//! client and server without I/O, on virtual time (10 ms each way), so that
//! two runs see the same handshakes.
//!
//!   handshake --server native --client native --kind full --pq 1 --n 50
//!
//! `--kind` is `full`, `resumed` (a session ticket), `early` (a ticket and a
//! request in 0-RTT data), `half` (a client that is silent after its first
//! flight) or `refused` (an endpoint that takes no new connections);
//! `--request 1` sends a request of 100 bytes (`--bytes` for another size) as
//! soon as the client may, and the server answers with as much. An end called
//! `tls` is rustls alone, with no packets around it, for the share of a
//! handshake no engine can do anything about (both ends have to be).
//!
//! `--tick-us 1000` has timers go off at the next full millisecond, as those of
//! giong's runtime do: without it the pacer lets each datagram go to the
//! nanosecond, and every other one gets an ACK of its own.
//!
//! It prints allocations and memory for each end, and with `--trace 1` the
//! datagrams. Instructions are callgrind's; every handshake but the first
//! few runs inside `on_client` and `on_server`, so
//! `bench/quic-handshake.py` counts them apart.
#![allow(unexpected_cfgs, deprecated)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::any::Any;
use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use giong_quic::native::cid;
use giong_quic::native::conn::{Config, Event as NEvent};
use giong_quic::native::endpoint::{Endpoint as NEndpoint, EndpointConfig as NConfig, Received};
use giong_quic::native::packet;
use giong_quic::native::recovery::EcnCodepoint;
use giong_quic::native::stream::{Dir as NDir, StreamId as NStreamId};
use quinn_proto as qp;
use rustls::pki_types::ServerName;
use rustls::quic as rq;

include!("../args.rs");

/// giong-quic's post-quantum key exchange, which the crate keeps to itself.
#[allow(dead_code, unused_imports, clippy::all)]
#[path = "../../../../giong-quic/src/pq/mod.rs"]
mod pq;

/// Whose code is running: the memory it allocates is marked with it.
#[derive(Clone, Copy, PartialEq)]
enum Who {
    Bench = 0,
    Client = 1,
    Server = 2,
}

#[derive(Clone, Copy)]
struct Held {
    allocs: u64,
    bytes: u64,
    live: i64,
    peak: i64,
}

const NOTHING: Held = Held {
    allocs: 0,
    bytes: 0,
    live: 0,
    peak: 0,
};

thread_local! {
    static WHO: Cell<Who> = const { Cell::new(Who::Bench) };
    static COUNTS: [Cell<Held>; 3] = const { [const { Cell::new(NOTHING) }; 3] };
}

/// The system's allocator with 16 bytes in front of each block that say
/// whose it is.
struct Marked;

fn count(who: usize, add: usize, gone: usize) {
    let _ = COUNTS.try_with(|c| {
        let mut h = c[who].get();
        if add > 0 {
            h.allocs += 1;
            h.bytes += add as u64;
        }
        h.live += add as i64 - gone as i64;
        h.peak = h.peak.max(h.live);
        c[who].set(h);
    });
}

fn padded(l: Layout) -> (Layout, usize) {
    let front = l.align().max(16);
    let l = Layout::from_size_align(l.size() + front, front).expect("a layout");
    (l, front)
}

// SAFETY: every block is the system allocator's, `front` bytes larger and
// handed out from there on, which keeps the alignment asked for.
unsafe impl GlobalAlloc for Marked {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let (whole, front) = padded(l);
        let p = System.alloc(whole);
        if p.is_null() {
            return p;
        }
        let who = WHO.try_with(Cell::get).unwrap_or(Who::Bench) as usize;
        p.cast::<usize>().write(who);
        count(who, l.size(), 0);
        p.add(front)
    }

    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        let (whole, front) = padded(l);
        let p = p.sub(front);
        count(p.cast::<usize>().read(), 0, l.size());
        System.dealloc(p, whole);
    }

    unsafe fn realloc(&self, p: *mut u8, l: Layout, size: usize) -> *mut u8 {
        let (whole, front) = padded(l);
        let p = p.sub(front);
        let who = p.cast::<usize>().read();
        let q = System.realloc(p, whole, size + front);
        if q.is_null() {
            return q;
        }
        count(who, size, l.size());
        q.add(front)
    }
}

#[global_allocator]
static ALLOC: Marked = Marked;

fn held(who: Who) -> Held {
    COUNTS.with(|c| c[who as usize].get())
}

fn reset_peak(who: Who) {
    COUNTS.with(|c| {
        let mut h = c[who as usize].get();
        h.peak = h.live;
        c[who as usize].set(h);
    });
}

fn marked<R>(who: Who, f: impl FnOnce() -> R) -> R {
    let before = WHO.replace(who);
    let r = f();
    WHO.set(before);
    r
}

/// What the client's side does in a handshake that counts.
#[inline(never)]
fn on_client<R>(f: &mut dyn FnMut() -> R) -> R {
    // Not the same code as `on_server`, which would make them one function.
    std::hint::black_box(Who::Client);
    f()
}

/// And the server's.
#[inline(never)]
fn on_server<R>(f: &mut dyn FnMut() -> R) -> R {
    std::hint::black_box(Who::Server);
    f()
}

fn run<R>(who: Who, counts: bool, mut f: impl FnMut() -> R) -> R {
    marked(who, || match (counts, who) {
        (true, Who::Client) => on_client(&mut f),
        (true, Who::Server) => on_server(&mut f),
        _ => f(),
    })
}

type Out = Vec<(Vec<u8>, Option<u8>)>;

/// How far a connection has come.
#[derive(Clone, Copy, Default)]
struct Status {
    connected: bool,
    /// The request (server) or the answer (client) is here, whole.
    got: bool,
}

/// One end: an endpoint and all the connections it has had, the newest of
/// them at work.
trait End {
    fn connect(&mut self, now: Instant, early: bool);
    /// Room for the datagram, as the driver's receive buffer would give it,
    /// not counted.
    fn take(&mut self, data: &[u8]);
    fn handle(&mut self, now: Instant, ecn: Option<u8>);
    fn drive(&mut self, now: Instant, request: bool, status: &mut Status);
    /// What was written since the last call.
    fn sent(&mut self) -> Out;
    fn timeout(&mut self) -> Option<Instant>;
    fn refuse(&mut self);
    /// The next connection is another one: this one is left as it is.
    fn leave(&mut self);
}

/// More than a congestion window within the stream's of 1 MB.
const ROOM: usize = 1 << 21;

struct Native {
    ep: NEndpoint,
    client: Option<Arc<rustls::ClientConfig>>,
    conn: Option<usize>,
    other: SocketAddr,
    request: &'static [u8],
    stream: Option<NStreamId>,
    sent: Vec<(usize, Option<u8>)>,
    data: Vec<u8>,
    answer: Vec<u8>,
    out: Vec<u8>,
    used: usize,
}

impl End for Native {
    fn connect(&mut self, now: Instant, _early: bool) {
        let tls = self.client.clone().unwrap();
        let name = "localhost".try_into().unwrap();
        self.conn = Some(self.ep.connect(now, tls, name, self.other).unwrap());
        self.stream = None;
    }

    fn take(&mut self, data: &[u8]) {
        self.data.clear();
        self.data.extend_from_slice(data);
    }

    fn handle(&mut self, now: Instant, ecn: Option<u8>) {
        let ecn = ecn.and_then(EcnCodepoint::from_bits);
        let answer = &mut self.answer[..];
        match self.ep.handle(now, self.other, &mut self.data, ecn, answer) {
            Received::New(i) => {
                self.ep.accepted(i);
                self.conn = Some(i);
                self.stream = None;
            }
            Received::Answer(n) => {
                self.out[self.used..self.used + n].copy_from_slice(&self.answer[..n]);
                self.used += n;
                self.sent.push((n, None));
            }
            _ => {}
        }
    }

    fn drive(&mut self, now: Instant, request: bool, status: &mut Status) {
        let Some(h) = self.conn else { return };
        if self.ep.conn(h).next_timeout().is_some_and(|t| t <= now) {
            self.ep.conn(h).on_timeout(now);
        }
        while let Some(ev) = self.ep.poll_event(h) {
            match ev {
                NEvent::Connected => status.connected = true,
                NEvent::StreamOpened(_) => self.stream = self.ep.conn(h).accept_stream(),
                _ => {}
            }
        }
        let c = self.ep.conn(h);
        let client = self.client.is_some();
        if client && request && self.stream.is_none() && (c.has_0rtt() || status.connected) {
            let id = c.open(NDir::Bi).unwrap();
            c.write(id, Bytes::from_static(self.request));
            c.finish(id);
            self.stream = Some(id);
        }
        if let Some(id) = self.stream {
            while c.read_chunk(id).is_some() {}
            if !status.got && c.is_finished(id) {
                status.got = true;
                if !client {
                    c.write(id, Bytes::from_static(self.request));
                    c.finish(id);
                }
            }
        }
        while let Some(t) =
            self.ep
                .poll_transmit(h, now, &mut self.out[self.used..self.used + 2048])
        {
            self.used += t.len;
            self.sent.push((t.len, t.ecn.map(EcnCodepoint::bits)));
        }
    }

    fn sent(&mut self) -> Out {
        let mut at = 0;
        self.used = 0;
        let cut = |(n, ecn)| {
            at += n;
            (self.out[at - n..at].to_vec(), ecn)
        };
        self.sent.drain(..).map(cut).collect()
    }

    fn timeout(&mut self) -> Option<Instant> {
        self.ep.conn(self.conn?).next_timeout()
    }

    fn refuse(&mut self) {
        self.ep.close();
    }

    fn leave(&mut self) {
        (self.conn, self.stream) = (None, None);
    }
}

struct Quinn {
    ep: qp::Endpoint,
    client: Option<qp::ClientConfig>,
    conns: HashMap<usize, qp::Connection>,
    conn: Option<qp::ConnectionHandle>,
    other: SocketAddr,
    request: &'static [u8],
    /// What flow control has not let out yet of the request or answer.
    left: &'static [u8],
    stream: Option<qp::StreamId>,
    refuses: bool,
    segments: usize,
    data: BytesMut,
    sent: Vec<(usize, Option<usize>, Option<u8>)>,
    scratch: Vec<u8>,
    out: Vec<u8>,
}

impl End for Quinn {
    fn connect(&mut self, now: Instant, _early: bool) {
        let config = self.client.clone().unwrap();
        let (h, c) = self
            .ep
            .connect(now, config, self.other, "localhost")
            .unwrap();
        self.conns.insert(h.0, c);
        self.conn = Some(h);
        self.stream = None;
    }

    fn take(&mut self, data: &[u8]) {
        self.data = BytesMut::from(data);
    }

    fn handle(&mut self, now: Instant, ecn: Option<u8>) {
        self.scratch.clear();
        let ecn = ecn.and_then(qp::EcnCodepoint::from_bits);
        let data = std::mem::take(&mut self.data);
        let ev = self
            .ep
            .handle(now, self.other, None, ecn, data, &mut self.scratch);
        let answer = match ev {
            Some(qp::DatagramEvent::NewConnection(inc)) if self.refuses => {
                Some(self.ep.refuse(inc, &mut self.scratch))
            }
            Some(qp::DatagramEvent::NewConnection(inc)) => {
                let (h, c) = self.ep.accept(inc, now, &mut self.scratch, None).unwrap();
                self.conns.insert(h.0, c);
                self.conn = Some(h);
                self.stream = None;
                None
            }
            Some(qp::DatagramEvent::ConnectionEvent(h, ev)) => {
                self.conns.get_mut(&h.0).unwrap().handle_event(ev);
                None
            }
            Some(qp::DatagramEvent::Response(t)) => Some(t),
            None => None,
        };
        if let Some(t) = answer {
            self.out.extend_from_slice(&self.scratch[..t.size]);
            self.sent.push((t.size, None, None));
        }
    }

    fn drive(&mut self, now: Instant, request: bool, status: &mut Status) {
        let Some(h) = self.conn else { return };
        let c = self.conns.get_mut(&h.0).unwrap();
        if c.poll_timeout().is_some_and(|t| t <= now) {
            c.handle_timeout(now);
        }
        while let Some(ev) = c.poll_endpoint_events() {
            if let Some(cev) = self.ep.handle_event(h, ev) {
                c.handle_event(cev);
            }
        }
        while let Some(ev) = c.poll() {
            if let qp::Event::Connected = ev {
                status.connected = true;
            }
        }
        let client = self.client.is_some();
        if !client && self.stream.is_none() {
            self.stream = c.streams().accept(qp::Dir::Bi);
        }
        if client && request && self.stream.is_none() && (c.has_0rtt() || status.connected) {
            self.stream = c.streams().open(qp::Dir::Bi);
            self.left = self.request;
        }
        if let Some(id) = self.stream.filter(|_| !status.got) {
            if let Ok(mut chunks) = c.recv_stream(id).read(true) {
                while let Ok(got) = chunks.next(usize::MAX) {
                    if got.is_none() {
                        status.got = true;
                        break;
                    }
                }
                let _ = chunks.finalize();
            }
            if status.got && !client {
                self.left = self.request;
            }
        }
        if let Some(id) = self.stream.filter(|_| !self.left.is_empty()) {
            while let Ok(n) = c.send_stream(id).write(self.left) {
                self.left = &self.left[n..];
                if self.left.is_empty() {
                    c.send_stream(id).finish().unwrap();
                    break;
                }
            }
        }
        loop {
            self.scratch.clear();
            let Some(t) = c.poll_transmit(now, self.segments, &mut self.scratch) else {
                break;
            };
            self.out.extend_from_slice(&self.scratch[..t.size]);
            let ecn = t.ecn.map(|e| e as u8);
            self.sent.push((t.size, t.segment_size, ecn));
        }
    }

    fn sent(&mut self) -> Out {
        let mut at = 0;
        let mut all = Vec::new();
        for (n, segment, ecn) in self.sent.drain(..) {
            for one in self.out[at..at + n].chunks(segment.unwrap_or(n)) {
                all.push((one.to_vec(), ecn));
            }
            at += n;
        }
        self.out.clear();
        all
    }

    fn timeout(&mut self) -> Option<Instant> {
        self.conns.get_mut(&self.conn?.0)?.poll_timeout()
    }

    fn refuse(&mut self) {
        self.refuses = true;
    }

    fn leave(&mut self) {
        (self.conn, self.stream) = (None, None);
    }
}

/// Connection IDs as giong-quic's endpoints on quinn-proto make them.
#[derive(Default)]
struct HomeCids(cid::Entropy);

impl qp::ConnectionIdGenerator for HomeCids {
    fn generate_cid(&mut self) -> qp::ConnectionId {
        let home = cid::Home {
            worker: 0,
            place: 0,
        };
        qp::ConnectionId::new(&cid::issue(home, self.0.draw()))
    }

    fn cid_len(&self) -> usize {
        cid::LEN
    }

    fn cid_lifetime(&self) -> Option<Duration> {
        None
    }
}

/// rustls alone: what it writes goes to the other end as it is, a byte for
/// the space in front of each piece.
struct Tls {
    client: Option<Arc<rustls::ClientConfig>>,
    server: Option<Arc<rustls::ServerConfig>>,
    params: Vec<u8>,
    kept: Vec<Box<dyn Any>>,
    conn: Option<rq::Connection>,
    space: u8,
    data: Vec<u8>,
    out: Vec<Vec<u8>>,
}

impl Tls {
    fn initial(&mut self, side: rustls::Side) {
        let suite = rustls::crypto::ring::cipher_suite::TLS13_AES_128_GCM_SHA256
            .tls13()
            .unwrap();
        let quic = suite.quic.unwrap();
        let keys = rq::Keys::initial(rq::Version::V1, suite, quic, &[5; 8], side);
        self.kept.push(Box::new(keys));
    }

    fn write(&mut self) {
        let Some(c) = &mut self.conn else { return };
        loop {
            let mut buf = Vec::new();
            let change = c.write_hs(&mut buf);
            if !buf.is_empty() {
                buf.insert(0, self.space);
                self.out.push(buf);
            }
            match change {
                Some(rq::KeyChange::Handshake { keys }) => {
                    self.space = 1;
                    self.kept.push(Box::new(keys));
                }
                Some(rq::KeyChange::OneRtt { keys, mut next }) => {
                    self.space = 2;
                    let after = next.next_packet_keys();
                    self.kept.push(Box::new((keys, next, after)));
                }
                None => break,
            }
        }
    }
}

impl End for Tls {
    fn connect(&mut self, _now: Instant, _early: bool) {
        self.initial(rustls::Side::Client);
        let c = rq::ClientConnection::new(
            self.client.clone().unwrap(),
            rq::Version::V1,
            "localhost".try_into().unwrap(),
            self.params.clone(),
        );
        self.conn = Some(c.unwrap().into());
        self.space = 0;
    }

    fn take(&mut self, data: &[u8]) {
        self.data.clear();
        self.data.extend_from_slice(data);
    }

    fn handle(&mut self, _now: Instant, _ecn: Option<u8>) {
        if self.conn.is_none() {
            self.initial(rustls::Side::Server);
            let c = rq::ServerConnection::new(
                self.server.clone().unwrap(),
                rq::Version::V1,
                self.params.clone(),
            );
            self.conn = Some(c.unwrap().into());
            self.space = 0;
        }
        let space = match self.data[0] {
            0 => rq::Space::Initial,
            1 => rq::Space::Handshake,
            _ => rq::Space::ApplicationData,
        };
        self.conn
            .as_mut()
            .unwrap()
            .read_hs_in_space(&self.data[1..], space)
            .unwrap();
    }

    fn drive(&mut self, _now: Instant, _request: bool, status: &mut Status) {
        self.write();
        let over = |c: &rq::Connection| !c.is_handshaking();
        status.connected = self.conn.as_ref().is_some_and(over);
        status.got = status.connected;
    }

    fn sent(&mut self) -> Out {
        self.out.drain(..).map(|d| (d, None)).collect()
    }

    fn timeout(&mut self) -> Option<Instant> {
        None
    }

    fn refuse(&mut self) {}

    fn leave(&mut self) {
        if let Some(old) = self.conn.take() {
            self.kept.push(Box::new(old));
        }
    }
}

/// Keeps the tickets it gets as the usual store does, and never gives one
/// out: every handshake is a full one.
#[derive(Debug)]
struct Forgets(rustls::client::ClientSessionMemoryCache);

impl rustls::client::ClientSessionStore for Forgets {
    fn set_kx_hint(&self, name: ServerName<'static>, group: rustls::NamedGroup) {
        self.0.set_kx_hint(name, group);
    }

    fn kx_hint(&self, name: &ServerName<'_>) -> Option<rustls::NamedGroup> {
        self.0.kx_hint(name)
    }

    fn set_tls12_session(
        &self,
        _: ServerName<'static>,
        _: rustls::client::Tls12ClientSessionValue,
    ) {
    }

    fn tls12_session(&self, _: &ServerName<'_>) -> Option<rustls::client::Tls12ClientSessionValue> {
        None
    }

    fn remove_tls12_session(&self, _: &ServerName<'static>) {}

    fn insert_tls13_ticket(
        &self,
        name: ServerName<'static>,
        ticket: rustls::client::Tls13ClientSessionValue,
    ) {
        self.0.insert_tls13_ticket(name, ticket);
    }

    fn take_tls13_ticket(
        &self,
        _: &ServerName<'static>,
    ) -> Option<rustls::client::Tls13ClientSessionValue> {
        None
    }
}

#[allow(deprecated)] // *ring* alone: a peer without post-quantum groups
fn tls_configs(pq: bool, kind: &str) -> (Arc<rustls::ServerConfig>, Arc<rustls::ClientConfig>) {
    let early = kind == "early";
    let ring = rustls::crypto::ring::default_provider();
    let provider = Arc::new(if pq {
        pq::post_quantum(ring)
    } else {
        // The order of the groups is the rustls version's: 0.23.48 begins
        // with secp384r1, which costs some thirty times what X25519 does.
        use rustls::crypto::ring::kx_group::{SECP256R1, SECP384R1, X25519};
        rustls::crypto::CryptoProvider {
            kx_groups: vec![X25519, SECP256R1, SECP384R1],
            ..ring
        }
    });
    let (certs, key) = bench_quic::certificate();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(certs[0].clone()).unwrap();
    let mut server = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .unwrap();
    server.alpn_protocols = vec![bench_quic::ALPN.to_vec()];
    server.max_early_data_size = if early { u32::MAX } else { 0 };
    let mut client = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    client.alpn_protocols = vec![bench_quic::ALPN.to_vec()];
    client.enable_early_data = early;
    if !early && kind != "resumed" {
        let store = rustls::client::ClientSessionMemoryCache::new(256);
        client.resumption = rustls::client::Resumption::store(Arc::new(Forgets(store)));
    }
    (Arc::new(server), Arc::new(client))
}

/// giong-quic's defaults (`TransportConfig`), for quinn-proto.
fn quinn_transport() -> Arc<qp::TransportConfig> {
    let mut t = qp::TransportConfig::default();
    t.max_concurrent_bidi_streams(100u32.into())
        .max_concurrent_uni_streams(100u32.into())
        .stream_receive_window((1u32 << 20).into())
        .receive_window((8u32 << 20).into())
        .send_window(8 << 20)
        .datagram_receive_buffer_size(None);
    Arc::new(t)
}

fn packets(mut d: &[u8]) -> String {
    let mut s = String::new();
    while !d.is_empty() {
        let Ok(h) = packet::parse(d, cid::LEN) else {
            // Padding behind the last packet, or a client's ID of no bytes.
            break;
        };
        s += &format!("{:?}({}) ", h.kind, h.len);
        d = &d[h.len.min(d.len())..];
    }
    s
}

fn main() {
    let server: String = arg("server", "native".into());
    let client: String = arg("client", "native".into());
    let kind: String = arg("kind", "full".into());
    let pq = arg("pq", 1u8) == 1;
    let n: usize = arg("n", 50);
    let request = arg("request", 0u8) == 1 || kind == "early";
    let bytes: &'static [u8] = vec![7; arg("bytes", 100)].leak();
    let trace = arg("trace", 0u8) == 1;
    let segments: usize = arg("segments", 10);
    let warm: usize = arg("warm", 3);
    let delay = Duration::from_millis(10);

    let (st, ct) = tls_configs(pq, &kind);
    let client_at: SocketAddr = "10.0.0.2:5555".parse().unwrap();
    let server_at: SocketAddr = "10.0.0.1:4433".parse().unwrap();
    let make = |who: &str, client: bool| -> Box<dyn End> {
        let other = if client { server_at } else { client_at };
        match who {
            "native" => {
                let mut c =
                    NConfig::new(Config::default(), (!client).then(|| st.clone().into()), 0);
                if kind == "half" {
                    c.retry_above = usize::MAX;
                    c.max_unaccepted = usize::MAX;
                }
                Box::new(Native {
                    ep: NEndpoint::new(c),
                    client: client.then(|| ct.clone()),
                    conn: None,
                    other,
                    request: bytes,
                    stream: None,
                    sent: Vec::with_capacity(64),
                    data: Vec::with_capacity(ROOM),
                    answer: vec![0; 2048],
                    out: vec![0; ROOM],
                    used: 0,
                })
            }
            "quinn" => {
                let mut ep = qp::EndpointConfig::default();
                ep.cid_generator(|| Box::<HomeCids>::default());
                let server = (!client).then(|| {
                    use qp::crypto::rustls::QuicServerConfig;
                    let crypto = QuicServerConfig::try_from(st.clone()).unwrap();
                    let mut c = qp::ServerConfig::with_crypto(Arc::new(crypto));
                    c.transport_config(quinn_transport());
                    Arc::new(c)
                });
                Box::new(Quinn {
                    ep: qp::Endpoint::new(Arc::new(ep), server, true, None),
                    client: client.then(|| {
                        use qp::crypto::rustls::QuicClientConfig;
                        let crypto = QuicClientConfig::try_from(ct.clone()).unwrap();
                        let mut c = qp::ClientConfig::new(Arc::new(crypto));
                        c.transport_config(quinn_transport());
                        c
                    }),
                    conns: HashMap::new(),
                    conn: None,
                    other,
                    request: bytes,
                    left: &[],
                    stream: None,
                    refuses: false,
                    segments,
                    data: BytesMut::new(),
                    sent: Vec::with_capacity(64),
                    scratch: Vec::with_capacity(ROOM),
                    out: Vec::with_capacity(ROOM),
                })
            }
            "tls" => Box::new(Tls {
                client: client.then(|| ct.clone()),
                server: (!client).then(|| st.clone().into()),
                params: vec![0x40; 90],
                kept: Vec::new(),
                conn: None,
                space: 0,
                data: Vec::with_capacity(ROOM),
                out: Vec::new(),
            }),
            other => panic!("no engine called {other}"),
        }
    };
    let mut c = marked(Who::Client, || make(&client, true));
    let mut s = marked(Who::Server, || make(&server, false));
    let start = Instant::now();
    let mut now = start;
    let both = [Who::Client, Who::Server];
    // When a timer set for `t` goes off.
    let tick = arg("tick-us", 0u128) * 1000;
    let fires = |t: Instant| match (t - start).as_nanos() {
        ns if tick > 0 => start + Duration::from_nanos((ns.div_ceil(tick) * tick) as u64),
        _ => t,
    };

    // Sums over the connections counted, for each end.
    let mut used = [NOTHING; 2];
    // What each held above what it held before: after the first flight, at
    // the end of the handshake, once nothing is under way, and at most.
    let mut kept = [[0i64; 4]; 2];
    let mut datagrams = [[0usize; 2]; 2];
    let mut times = [0f64; 4];
    for k in 0..n + warm {
        let counts = k >= warm;
        // A ticket first, where one is needed; and nothing to forget of the
        // last connection.
        let first = k == 0 && matches!(&kind[..], "resumed" | "early");
        let kind = if first || k == 0 && kind == "half" {
            "full"
        } else {
            &kind[..]
        };
        if kind == "refused" {
            s.refuse();
        }
        c.leave();
        s.leave();
        both.iter().for_each(|w| reset_peak(*w));
        let before = both.map(held);
        let began = now;
        let mut state = [Status::default(); 2];
        let mut at = [None::<f64>; 4];
        let mut halves = [None::<i64>; 2];
        let mut done = [None::<i64>; 2];
        // What is under way: when it arrives, to whom, and what.
        let mut flying: VecDeque<(Instant, usize, Vec<u8>, Option<u8>)> = VecDeque::new();
        run(Who::Client, counts, || c.connect(now, kind == "early"));
        loop {
            for i in [1, 0] {
                let end: &mut dyn End = if i == 0 { &mut *c } else { &mut *s };
                let who = both[i];
                let mut came = i == 0 && now == began;
                while let Some(p) = flying.iter().position(|f| f.0 <= now && f.1 == i) {
                    let (_, _, d, ecn) = flying.remove(p).unwrap();
                    marked(who, || {
                        let h = held(who);
                        end.take(&d);
                        // Not the engine's.
                        COUNTS.with(|c| {
                            let mut now = c[who as usize].get();
                            (now.allocs, now.bytes) = (h.allocs, h.bytes);
                            c[who as usize].set(now);
                        });
                    });
                    run(who, counts, || end.handle(now, ecn));
                    came = true;
                }
                if !came && end.timeout().is_none_or(|t| fires(t) > now) {
                    continue;
                }
                let state = &mut state[i];
                run(who, counts, || end.drive(now, request, state));
                let ms = (now - began).as_secs_f64() * 1e3;
                if state.connected {
                    at[i].get_or_insert(ms);
                }
                if state.got {
                    at[2 + i].get_or_insert(ms);
                }
                let live = held(who).live - before[i].live;
                halves[i].get_or_insert(live);
                if state.connected {
                    done[i].get_or_insert(live);
                }
                for (d, ecn) in end.sent() {
                    if trace && counts {
                        println!(
                            "{ms:7.1} ms {} {:5} bytes {}",
                            ["C -> S", "S -> C"][i],
                            d.len(),
                            packets(&d)
                        );
                    }
                    if counts {
                        datagrams[i][0] += 1;
                        datagrams[i][1] += d.len();
                    }
                    if kind != "half" || i == 0 {
                        flying.push_back((now + delay, 1 - i, d, ecn));
                    }
                }
            }
            let timers = [c.timeout(), s.timeout()].map(|t| t.map(fires));
            let Some(next) = [flying.front().map(|f| f.0), timers[0], timers[1]]
                .into_iter()
                .flatten()
                .filter(|t| {
                    !(kind == "half" || kind == "refused") || !flying.is_empty() || *t <= now
                })
                .min()
            else {
                break;
            };
            if flying.is_empty() && next > now + Duration::from_millis(500) {
                break;
            }
            now = now.max(next);
        }
        for i in 0..2 {
            let h = held(both[i]);
            if counts {
                used[i].allocs += h.allocs - before[i].allocs;
                used[i].bytes += h.bytes - before[i].bytes;
                kept[i][0] += halves[i].unwrap_or(0);
                kept[i][1] += done[i].unwrap_or(0);
                kept[i][2] += h.live - before[i].live;
                kept[i][3] += h.peak - before[i].live;
            }
        }
        if counts {
            for (sum, at) in times.iter_mut().zip(at) {
                *sum += at.unwrap_or(f64::NAN);
            }
        }
        now += Duration::from_secs(1);
    }
    let per = |v: f64| v / n as f64;
    println!(
        "client={client} server={server} kind={kind} pq={} request={} n={n} \
         client_connected_ms={:.0} server_connected_ms={:.0} request_ms={:.0} answer_ms={:.0}",
        u8::from(pq),
        u8::from(request),
        per(times[0]),
        per(times[1]),
        per(times[3]),
        per(times[2]),
    );
    for i in 0..2 {
        println!(
            "  {} datagrams={:.1} sent_bytes={:.0} allocs={:.1} alloc_bytes={:.0} \
             live_first_flight={:.0} live_connected={:.0} live_settled={:.0} peak={:.0}",
            ["client", "server"][i],
            per(datagrams[i][0] as f64),
            per(datagrams[i][1] as f64),
            per(used[i].allocs as f64),
            per(used[i].bytes as f64),
            per(kept[i][0] as f64),
            per(kept[i][1] as f64),
            per(kept[i][2] as f64),
            per(kept[i][3] as f64),
        );
    }
    // Still there at the end, for `valgrind --tool=dhat`: what the settled
    // connections hold, by who allocated it.
    std::mem::forget((c, s));
}
