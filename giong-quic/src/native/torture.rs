//! A client and a server host, each on either engine, on a network that
//! does what networks do at their worst, on virtual time and from a seed:
//! loss (single datagrams, bursts, one direction alone), copies, late and
//! damaged and cut datagrams, a path that comes to carry less, addresses
//! that change with and without the client's knowing, copies sent from
//! elsewhere, hosts that stop for up to a minute and clocks that jump, a
//! server that starts over; applications that open, write, read, finish,
//! reset, stop, close and hang at any moment, under limits small and large.
//!
//! After every step the engine's books are checked (`conn/tests/audit.rs`),
//! every byte and every end of a stream against what the other side did,
//! and what goes to an address against what came from it. Then the network
//! turns good, and everything still open has to end, a new connection has
//! to work, and nothing may be left.
//!
//! A failure prints its seed, and the same seed does the same again
//! (`GIONG_TORTURE_SEED=17 GIONG_TORTURE_TRACE=1`): every random byte, the
//! engines' and rustls' too, comes from it. `GIONG_TORTURE_RUNS=20000` runs
//! more seeds than the test does by itself, from `GIONG_TORTURE_FROM` on.
//!
//! `GIONG_TORTURE_HARD=1` plays another game with each seed ([`Hard`]):
//! windows of some hundred bytes, streams that pause between writes, before
//! their end and between reads, or are left unread while the others go on,
//! clients that only take, one direction silent for seconds, the next few
//! datagrams lost or the small ones alone, an MTU and a round trip that
//! change, clocks that stand still or tick coarsely, clients that move back
//! and forth, connections that come and go, and new keys all the time.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use bytes::{Bytes, BytesMut};
use quinn_proto as qp;

use super::conn::{Closed, Config, Event};
use super::endpoint::{Endpoint, EndpointConfig, Received};
use super::frame::code;
use super::packet;
use super::recovery::{Congestion, EcnCodepoint};
use super::stream::{Dir, Initiator, StreamId};
use super::token::{ResetKey, TokenKey};

// ------------------------------------------------------------- randomness

/// SplitMix64.
#[derive(Clone, Debug)]
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        mix(self.0)
    }

    /// Below `n`.
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }

    fn range(&mut self, from: u64, to: u64) -> u64 {
        from + self.below(to - from + 1)
    }

    /// True `n` times in 1,000.
    fn chance(&mut self, n: u64) -> bool {
        self.below(1000) < n
    }

    fn pick<T: Copy>(&mut self, of: &[T]) -> T {
        of[self.below(of.len() as u64) as usize]
    }

    /// Between two times, each order of magnitude as likely.
    fn spread(&mut self, from: Duration, to: Duration) -> Duration {
        let (a, b) = (from.as_micros() as f64, to.as_micros() as f64);
        // `a * (b / a).powf(at / 2^20)`, but the same on every platform:
        // `powf` is not, multiplication and square roots are.
        let (at, mut power, mut t) = (self.below(1 << 20), b / a, a);
        for bit in (0..20).rev() {
            power = power.sqrt();
            if at >> bit & 1 == 1 {
                t *= power;
            }
        }
        Duration::from_micros(t as u64)
    }
}

fn mix(mut x: u64) -> u64 {
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

thread_local! {
    /// The generator behind the engines' random bytes, while a simulation
    /// runs on this thread.
    static BYTES: Cell<Option<u64>> = const { Cell::new(None) };
}

/// Fills `b` from the simulation's seed, if one runs on this thread.
pub(super) fn seeded(b: &mut [u8]) -> bool {
    BYTES.with(|s| {
        let Some(at) = s.get() else { return false };
        let mut rng = Rng(at);
        for c in b.chunks_mut(8) {
            c.copy_from_slice(&rng.next().to_le_bytes()[..c.len()]);
        }
        s.set(Some(rng.0));
        true
    })
}

fn bytes<const N: usize>() -> [u8; N] {
    let mut b = [0; N];
    assert!(seeded(&mut b), "outside of a simulation");
    b
}

// -------------------------------------------------------------------- TLS

/// rustls' random bytes, key exchange and clock, from the seed.
#[derive(Debug)]
struct SeededTls;

impl rustls::crypto::SecureRandom for SeededTls {
    fn fill(&self, buf: &mut [u8]) -> Result<(), rustls::crypto::GetRandomFailed> {
        assert!(seeded(buf), "outside of a simulation");
        Ok(())
    }
}

/// Protects nothing, and does the same each time.
struct Exchange([u8; 32]);

impl rustls::crypto::SupportedKxGroup for SeededTls {
    fn start(&self) -> Result<Box<dyn rustls::crypto::ActiveKeyExchange>, rustls::Error> {
        Ok(Box::new(Exchange(bytes())))
    }

    fn name(&self) -> rustls::NamedGroup {
        rustls::NamedGroup::X25519
    }
}

impl rustls::crypto::ActiveKeyExchange for Exchange {
    fn complete(
        self: Box<Self>,
        peer: &[u8],
    ) -> Result<rustls::crypto::SharedSecret, rustls::Error> {
        let both: Vec<u8> = self.0.iter().zip(peer).map(|(a, b)| a ^ b).collect();
        Ok(both.as_slice().into())
    }

    fn pub_key(&self) -> &[u8] {
        &self.0
    }

    fn group(&self) -> rustls::NamedGroup {
        rustls::NamedGroup::X25519
    }
}

impl rustls::time_provider::TimeProvider for SeededTls {
    fn current_time(&self) -> Option<rustls::pki_types::UnixTime> {
        Some(rustls::pki_types::UnixTime::since_unix_epoch(
            Duration::from_secs(1_800_000_000),
        ))
    }
}

impl qp::TimeSource for SeededTls {
    fn now(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000)
    }
}

static SEEDED: SeededTls = SeededTls;

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::CryptoProvider {
        kx_groups: vec![&SEEDED],
        secure_random: &SEEDED,
        ..crate::config::ring_provider()
    })
}

/// A certificate with a signature of one length (Ed25519).
fn certificate() -> &'static (Vec<u8>, Vec<u8>) {
    static CERT: OnceLock<(Vec<u8>, Vec<u8>)> = OnceLock::new();
    CERT.get_or_init(|| {
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
        let mut params = rcgen::CertificateParams::new(vec!["localhost".to_string()]).unwrap();
        params.serial_number = Some(rcgen::SerialNumber::from(1u64));
        let cert = params.self_signed(&key).unwrap();
        (cert.der().to_vec(), key.serialize_der())
    })
}

fn server_tls(early: bool) -> Arc<rustls::ServerConfig> {
    let (cert, key) = certificate();
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(key.clone());
    let mut c = rustls::ServerConfig::builder_with_details(provider(), Arc::new(SeededTls))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.clone().into()], key.into())
        .unwrap();
    c.alpn_protocols = vec![b"giong".to_vec()];
    c.max_early_data_size = if early { u32::MAX } else { 0 };
    Arc::new(c)
}

fn client_tls() -> Arc<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(certificate().0.clone().into()).unwrap();
    let mut c = rustls::ClientConfig::builder_with_details(provider(), Arc::new(SeededTls))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    c.alpn_protocols = vec![b"giong".to_vec()];
    c.enable_early_data = true;
    Arc::new(c)
}

// ------------------------------------------------------------------ hosts

/// How a host is configured, whichever engine it runs.
#[derive(Clone, Debug)]
struct Limits {
    stream_window: u64,
    conn_window: u64,
    bidi: u64,
    uni: u64,
    idle: Duration,
    keep_alive: Option<Duration>,
    send_buffer: u64,
    key_update_after: Option<u64>,
    datagrams: bool,
    max_mtu: u16,
    cid_limit: u64,
    reno: bool,
    pacing: bool,
    ecn: bool,
    retry_above: usize,
    max_unaccepted: usize,
    /// quinn-proto: how long its connection IDs are, and are used.
    cid_len: usize,
    cid_life: Option<Duration>,
    max_ack_delay: Duration,
}

impl Limits {
    fn random(rng: &mut Rng, idle: Duration) -> Limits {
        let small = rng.chance(500);
        let window = if small {
            rng.pick(&[1, 100, 1_000, 1_000, 5_000, 5_000, 16_384, 16_384])
        } else {
            rng.pick(&[65_536, 1 << 20])
        };
        Limits {
            stream_window: window,
            conn_window: match rng.below(3) {
                0 => window,
                1 => window * 3 / 2 + 1,
                _ => window * 8,
            },
            bidi: rng.pick(&[1, 2, 5, 100]),
            uni: rng.pick(&[1, 2, 5, 100]),
            idle,
            keep_alive: rng
                .chance(300)
                .then(|| rng.spread(Duration::from_millis(100), Duration::from_secs(20))),
            send_buffer: rng.pick(&[1, 300, 1_000, 20_000, 20_000, 8 << 20, 8 << 20]),
            key_update_after: rng.pick(&[None, None, Some(1), Some(7), Some(100)]),
            datagrams: rng.chance(500),
            max_mtu: rng.pick(&[1200, 1300, 1452]),
            cid_limit: rng.pick(&[2, 3, 5]),
            reno: rng.chance(300),
            pacing: rng.chance(800),
            ecn: rng.chance(700),
            retry_above: rng.pick(&[0, 1, 64, 64]),
            max_unaccepted: rng.pick(&[2, 1024, 1024]),
            cid_len: rng.pick(&[4, 8, 8, 20]),
            cid_life: rng
                .chance(300)
                .then(|| rng.spread(Duration::from_millis(50), Duration::from_secs(10))),
            max_ack_delay: Duration::from_millis(rng.pick(&[0, 1, 25, 25, 200])),
        }
    }
}

/// Why a connection ended.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Cause {
    /// This side's application closed it.
    Local(u64),
    /// The other side's did.
    Peer(u64),
    /// This engine did, over what it took for a fault of the peer's.
    Fault(u64, String),
    /// The peer's engine did.
    PeerFault(u64, String),
    Idle,
    Reset,
    Other(String),
}

/// What a host tells its applications.
#[derive(Clone, Debug)]
enum Told {
    Connected,
    Opened(u64),
    Readable(u64),
    Writable(u64),
    Room,
    Available,
    Reset(u64, u64),
    Stopped(u64, u64),
    /// The early data was refused.
    Refused,
    Datagrams,
    Lost(Cause),
    /// The host forgot the connection.
    Gone,
}

#[derive(Debug, PartialEq, Eq)]
enum Wrote {
    Took(usize),
    Blocked,
    Stopped(u64),
    Closed,
}

#[derive(Debug, PartialEq, Eq)]
enum Got {
    Data(Bytes),
    Blocked,
    End,
    Reset(u64),
    Closed,
}

#[derive(Debug, PartialEq, Eq)]
enum Heard {
    All,
    Stopped(u64),
    NotYet,
}

/// A datagram a host sends, and which connection of its.
struct Out {
    conn: Option<usize>,
    to: SocketAddr,
    data: Vec<u8>,
    ecn: Option<EcnCodepoint>,
}

/// What a datagram did.
enum Did {
    New(usize),
    Else,
}

type Told2 = (usize, Told);

trait Host {
    fn connect(&mut self, now: Instant, to: SocketAddr) -> usize;
    fn receive(
        &mut self,
        now: Instant,
        from: SocketAddr,
        data: Vec<u8>,
        ecn: Option<EcnCodepoint>,
        out: &mut Vec<Out>,
    ) -> Did;
    fn deadline(&mut self) -> Option<Instant>;
    /// Timers that are due, events and what there is to send, of the
    /// connections something happened to.
    fn turn(&mut self, now: Instant, out: &mut Vec<Out>, told: &mut Vec<Told2>);
    fn open(&mut self, c: usize, dir: Dir) -> Option<u64>;
    fn write(&mut self, c: usize, id: u64, data: &[u8]) -> Wrote;
    fn finish(&mut self, c: usize, id: u64);
    fn reset(&mut self, c: usize, id: u64, code: u64);
    fn stop(&mut self, c: usize, id: u64, code: u64);
    fn read(&mut self, c: usize, id: u64) -> Got;
    /// Whether the peer has all of a stream, or its reset.
    fn heard(&mut self, c: usize, id: u64) -> Heard;
    fn priority(&mut self, c: usize, id: u64, priority: i32);
    fn send_datagram(&mut self, c: usize, data: Vec<u8>) -> bool;
    fn recv_datagram(&mut self, c: usize) -> Option<Bytes>;
    fn close(&mut self, c: usize, now: Instant, code: u64);
    fn update_keys(&mut self, c: usize);
    /// Whether the peer may update its keys: it was heard with the ones in
    /// use.
    fn follows_keys(&mut self, _: usize) -> bool {
        true
    }
    /// The host's address changed, and it knows.
    fn moved(&mut self, now: Instant);
    /// The application took a server's connection.
    fn accepted(&mut self, c: usize);
    /// The application let go of the connection.
    fn release(&mut self, c: usize);
    fn check(&mut self);
    /// Whether something was sent that an ACK or a timer has yet to settle.
    fn under_way(&mut self) -> bool {
        false
    }
    /// Everything ended and was acknowledged.
    fn check_quiet(&mut self, c: usize) -> Result<(), String>;
    fn live(&self) -> usize;
    /// No connection is left: nor should anything else be.
    fn check_empty(&self);
    /// A fault of quinn-proto's keeps the connection from ending: which.
    fn stuck(&mut self, _: usize) -> Option<&'static str> {
        None
    }
    /// PATH_CHALLENGEs sent for a fault of quinn-proto's.
    fn challenges(&self) -> u64 {
        0
    }
    fn describe(&mut self, c: usize) -> String;
}

struct Native {
    ep: Endpoint,
    limits: Limits,
    client: Option<Arc<rustls::ClientConfig>>,
    token: Option<Vec<u8>>,
    dirty: BTreeSet<usize>,
    released: BTreeSet<usize>,
    /// Those that closed and had a turn since.
    closing: BTreeSet<usize>,
    /// Timers served at one instant, by connection.
    served: HashMap<usize, (Instant, u32)>,
    /// What each connection got from and sent to an address it has not
    /// validated; `None` once it had.
    counted: HashMap<(usize, SocketAddr), Option<(usize, usize)>>,
}

impl Native {
    fn config(l: &Limits) -> Config {
        Config {
            stream_window: l.stream_window,
            conn_window: l.conn_window,
            max_streams_bidi: l.bidi,
            max_streams_uni: l.uni,
            idle_timeout: l.idle,
            max_mtu: l.max_mtu.into(),
            ack: super::space::AckPolicy {
                max_delay: l.max_ack_delay,
                ..Default::default()
            },
            congestion: if l.reno {
                Congestion::NewReno
            } else {
                Congestion::Cubic
            },
            pacing: l.pacing,
            ecn: l.ecn,
            key_update_after: l.key_update_after,
            datagram_frame_size: l.datagrams.then_some(1200),
            datagram_buffer: 4096,
            active_cid_limit: l.cid_limit,
            send_buffer: l.send_buffer,
            keep_alive: l.keep_alive,
            ..Config::default()
        }
    }

    fn new(
        limits: Limits,
        server: Option<Arc<rustls::ServerConfig>>,
        client: Option<Arc<rustls::ClientConfig>>,
        secret: u8,
    ) -> Native {
        let mut config = EndpointConfig::new(Self::config(&limits), server.map(Into::into), 1);
        config.reset_key = Arc::new(ResetKey::new(&[secret; 32]));
        config.token_key = Arc::new(TokenKey::new(&[7; 32]));
        config.retry_above = limits.retry_above;
        config.max_unaccepted = limits.max_unaccepted;
        Native {
            ep: Endpoint::new(config),
            limits,
            client,
            token: None,
            dirty: BTreeSet::new(),
            released: BTreeSet::new(),
            closing: BTreeSet::new(),
            served: HashMap::new(),
            counted: HashMap::new(),
        }
    }

    /// At most three times what came from an address goes there before it
    /// is validated (RFC 9000, 8.1 and 9.3.1).
    fn count(&mut self, c: usize, addr: SocketAddr, rx: usize, tx: usize) {
        let conn = self.ep.conn(c);
        if conn.is_client() {
            return;
        }
        let (known, now) = (conn.validated_addr(), conn.remote_addr());
        let known = known.filter(|_| conn.path_validated() || known != now);
        for theirs in known.into_iter().chain(conn.left_addr()) {
            assert!(!is_stranger(theirs), "{theirs} counts as validated");
            self.counted.insert((c, theirs), None);
        }
        if let Some((got, sent)) = self.counted.entry((c, addr)).or_insert(Some((0, 0))) {
            *got += rx;
            *sent += tx;
            assert!(*sent <= 3 * *got, "{sent} bytes to {addr} for {got}");
        }
    }

    fn cause(c: Closed) -> Cause {
        match c {
            Closed::Local {
                code, app: true, ..
            } => Cause::Local(code),
            Closed::Local { code, reason, .. } => Cause::Fault(code, reason),
            Closed::Peer {
                code, app: true, ..
            } => Cause::Peer(code),
            Closed::Peer { code, reason, .. } => {
                Cause::PeerFault(code, String::from_utf8_lossy(&reason).into_owned())
            }
            Closed::Idle => Cause::Idle,
            Closed::Reset => Cause::Reset,
            c => Cause::Other(format!("{c:?}")),
        }
    }
}

impl Host for Native {
    fn connect(&mut self, now: Instant, to: SocketAddr) -> usize {
        let tls = self.client.clone().unwrap();
        let c = self
            .ep
            .connect(now, tls, "localhost".try_into().unwrap(), to)
            .unwrap();
        if let Some(t) = self.token.take() {
            self.ep.conn(c).set_token(t);
        }
        self.dirty.insert(c);
        c
    }

    fn receive(
        &mut self,
        now: Instant,
        from: SocketAddr,
        mut data: Vec<u8>,
        ecn: Option<EcnCodepoint>,
        out: &mut Vec<Out>,
    ) -> Did {
        let mut answer = [0; 1500];
        let len = data.len();
        match self.ep.handle(now, from, &mut data, ecn, &mut answer) {
            Received::Conn(c) => {
                // (Time may stand still, and timers be set anew in it.)
                self.served.remove(&c);
                self.count(c, from, len, 0);
                self.dirty.insert(c);
                Did::Else
            }
            Received::New(c) => {
                self.counted.retain(|(of, _), _| *of != c);
                self.count(c, from, len, 0);
                self.dirty.insert(c);
                self.dirty.extend(self.ep.evicted());
                Did::New(c)
            }
            Received::Answer(n) => {
                assert!(n <= 3 * len, "an answer of {n} bytes to {len}");
                out.push(Out {
                    conn: None,
                    to: from,
                    data: answer[..n].to_vec(),
                    ecn: None,
                });
                Did::Else
            }
            Received::Dropped => Did::Else,
        }
    }

    fn deadline(&mut self) -> Option<Instant> {
        let slots: Vec<_> = self.ep.slots().collect();
        slots
            .into_iter()
            .filter_map(|c| self.ep.conn(c).next_timeout())
            .min()
    }

    fn turn(&mut self, now: Instant, out: &mut Vec<Out>, told: &mut Vec<Told2>) {
        for c in self.ep.slots().collect::<Vec<_>>() {
            let conn = self.ep.conn(c);
            let Some(t) = conn.next_timeout().filter(|t| *t <= now) else {
                continue;
            };
            // As `drive.rs` does: one that closed since the last turn tells
            // the peer first, even if its time is up (seeds 204443, 209184).
            if conn.is_closing() && self.dirty.contains(&c) && self.closing.insert(c) {
                continue;
            }
            conn.on_timeout(now);
            self.dirty.insert(c);
            let served = self.served.entry(c).or_insert((now, 0));
            if served.0 != now {
                *served = (now, 0);
            }
            served.1 += 1;
            assert!(
                served.1 < 32,
                "a deadline stays {:?} in the past: {}",
                now - t,
                self.ep.conn(c).describe()
            );
        }
        while let Some(c) = self.dirty.pop_first() {
            if !self.ep.slots().any(|s| s == c) {
                continue;
            }
            while let Some(e) = self.ep.poll_event(c) {
                let e = match e {
                    Event::Connected => Told::Connected,
                    Event::StreamOpened(id) => {
                        assert_eq!(self.ep.conn(c).accept_stream(), Some(id));
                        Told::Opened(id.0)
                    }
                    Event::Readable(id) => Told::Readable(id.0),
                    Event::Writable(id) => Told::Writable(id.0),
                    Event::Closed(why) => Told::Lost(Self::cause(why)),
                    Event::Datagrams => Told::Datagrams,
                    Event::CidRetired(_) => continue,
                    Event::StreamReset(id, code) => Told::Reset(id.0, code),
                    Event::StreamStopped(id, code) => Told::Stopped(id.0, code),
                    Event::WriteRoom => Told::Room,
                    Event::StreamsAvailable => Told::Available,
                    Event::NewToken(t) => {
                        self.token = Some(t);
                        continue;
                    }
                    Event::ZeroRttRejected => Told::Refused,
                };
                told.push((c, e));
            }
            let mut buf = [0; 1500];
            for n in 0.. {
                assert!(n < 20_000, "sends without end");
                let Some(t) = self.ep.poll_transmit(c, now, &mut buf) else {
                    break;
                };
                assert!(t.len <= usize::from(self.limits.max_mtu), "{} bytes", t.len);
                let to = t.to.expect("the endpoint knows where to");
                self.count(c, to, 0, t.len);
                out.push(Out {
                    conn: Some(c),
                    to,
                    data: buf[..t.len].to_vec(),
                    ecn: t.ecn,
                });
            }
            if self.released.contains(&c) && self.ep.conn(c).is_closed() {
                self.released.remove(&c);
                self.served.remove(&c);
                self.closing.remove(&c);
                self.counted.retain(|(of, _), _| *of != c);
                self.ep.remove(c);
                told.push((c, Told::Gone));
            } else if self.released.contains(&c) && self.ep.conn(c).has_ended() {
                self.ep.conn(c).forget_streams();
            }
        }
    }

    fn open(&mut self, c: usize, dir: Dir) -> Option<u64> {
        self.dirty.insert(c);
        Some(self.ep.conn(c).open(dir)?.0)
    }

    // As `drive.rs` writes.
    fn write(&mut self, c: usize, id: u64, data: &[u8]) -> Wrote {
        let id = StreamId(id);
        let conn = self.ep.conn(c);
        if let Some(code) = conn.stop_requested(id) {
            return Wrote::Stopped(code);
        }
        let Some(credit) = conn.stream_credit(id) else {
            return Wrote::Closed;
        };
        if credit == 0 {
            conn.wants_credit(id);
            self.dirty.insert(c);
            return Wrote::Blocked;
        }
        let room = conn.write_room();
        if room == 0 {
            conn.want_room();
            return Wrote::Blocked;
        }
        let n = data.len().min(credit.min(room) as usize);
        assert!(conn.write(id, Bytes::copy_from_slice(&data[..n])));
        self.dirty.insert(c);
        self.served.remove(&c);
        Wrote::Took(n)
    }

    fn finish(&mut self, c: usize, id: u64) {
        self.ep.conn(c).finish(StreamId(id));
        self.dirty.insert(c);
    }

    fn reset(&mut self, c: usize, id: u64, code: u64) {
        self.ep.conn(c).reset(StreamId(id), code);
        self.dirty.insert(c);
    }

    fn stop(&mut self, c: usize, id: u64, code: u64) {
        self.ep.conn(c).stop(StreamId(id), code);
        self.dirty.insert(c);
    }

    fn read(&mut self, c: usize, id: u64) -> Got {
        let id = StreamId(id);
        self.dirty.insert(c);
        let conn = self.ep.conn(c);
        if let Some(b) = conn.read_chunk(id) {
            Got::Data(b)
        } else if let Some(code) = conn.take_reset(id) {
            Got::Reset(code)
        } else if conn.is_finished(id) {
            Got::End
        } else {
            Got::Blocked
        }
    }

    fn heard(&mut self, c: usize, id: u64) -> Heard {
        let conn = self.ep.conn(c);
        if let Some(code) = conn.stop_requested(StreamId(id)) {
            Heard::Stopped(code)
        } else if conn.send_done(StreamId(id)) {
            Heard::All
        } else {
            Heard::NotYet
        }
    }

    fn priority(&mut self, c: usize, id: u64, priority: i32) {
        self.ep.conn(c).set_priority(StreamId(id), priority);
        self.dirty.insert(c);
    }

    fn send_datagram(&mut self, c: usize, data: Vec<u8>) -> bool {
        self.dirty.insert(c);
        self.ep.conn(c).send_datagram(data.into()).is_ok()
    }

    fn recv_datagram(&mut self, c: usize) -> Option<Bytes> {
        self.ep.conn(c).recv_datagram()
    }

    fn close(&mut self, c: usize, now: Instant, code: u64) {
        self.ep.conn(c).close(now, code, "over");
        self.dirty.insert(c);
    }

    fn update_keys(&mut self, c: usize) {
        self.ep.conn(c).initiate_key_update();
        self.dirty.insert(c);
    }

    fn follows_keys(&mut self, c: usize) -> bool {
        self.ep.conn(c).heard_with_these_keys()
    }

    fn moved(&mut self, now: Instant) {
        for c in self.ep.slots().collect::<Vec<_>>() {
            self.ep.conn(c).migrate(now);
            self.dirty.insert(c);
        }
    }

    fn accepted(&mut self, c: usize) {
        self.ep.accepted(c);
    }

    fn release(&mut self, c: usize) {
        self.ep.accepted(c);
        self.released.insert(c);
        self.dirty.insert(c);
    }

    fn check(&mut self) {
        for c in self.ep.slots().collect::<Vec<_>>() {
            if let Err(e) = self.ep.conn(c).audit() {
                panic!("connection {c}: {e}: {}", self.ep.conn(c).describe());
            }
        }
        if let Err(e) = self.ep.audit() {
            panic!("the endpoint: {e}");
        }
    }

    fn under_way(&mut self) -> bool {
        let slots: Vec<_> = self.ep.slots().collect();
        slots.into_iter().any(|c| self.ep.conn(c).under_way())
    }

    fn check_quiet(&mut self, c: usize) -> Result<(), String> {
        let conn = self.ep.conn(c);
        conn.audit_quiet()
            .map_err(|e| format!("connection {c}: {e}: {}", conn.describe()))
    }

    fn live(&self) -> usize {
        self.ep.slots().count()
    }

    fn check_empty(&self) {
        if let Err(e) = self.ep.audit_empty() {
            panic!("the endpoint, empty: {e}");
        }
    }

    fn describe(&mut self, c: usize) -> String {
        self.ep.conn(c).describe()
    }
}

/// quinn-proto's connection IDs, from the seed.
struct Cids {
    len: usize,
    life: Option<Duration>,
}

impl qp::ConnectionIdGenerator for Cids {
    fn generate_cid(&mut self) -> qp::ConnectionId {
        qp::ConnectionId::new(&bytes::<20>()[..self.len])
    }

    fn cid_len(&self) -> usize {
        self.len
    }

    fn cid_lifetime(&self) -> Option<Duration> {
        self.life
    }
}

struct QuinnConn {
    conn: qp::Connection,
    /// `None` once the endpoint forgot it.
    handle: Option<qp::ConnectionHandle>,
    client: bool,
    early: bool,
    released: bool,
    /// Streams whose bytes and FIN are acknowledged, and those stopped.
    finished: HashSet<u64>,
    stopped: HashMap<u64, u64>,
    ended: bool,
    /// Datagrams that came since the last one it sent.
    unanswered: u32,
    /// The peer has another address since the last turn.
    moved: bool,
}

impl QuinnConn {
    /// What is due, as the driver has it (`proto.rs`): after a move what
    /// goes out first starts the loss timer again, and so does a PING where
    /// the path before is taken back.
    fn on_timeout(&mut self, now: Instant) {
        let path = |c: &qp::Connection| std::ptr::from_ref(c.congestion_state()).cast::<()>();
        let was = path(&self.conn);
        self.conn.handle_timeout(now);
        if path(&self.conn) != was {
            self.conn.ping();
        }
    }
}

struct Quinn {
    ep: qp::Endpoint,
    client: Option<qp::ClientConfig>,
    /// By numbers of our own: the endpoint gives a drained connection's to
    /// the next one, before the application let go of it.
    conns: BTreeMap<usize, QuinnConn>,
    handles: HashMap<qp::ConnectionHandle, usize>,
    next: usize,
    dirty: BTreeSet<usize>,
    /// Connections that wait to be accepted get a Retry this often.
    retry: bool,
}

fn vi(n: u64) -> qp::VarInt {
    qp::VarInt::from_u64(n).unwrap()
}

impl Quinn {
    fn new(
        l: Limits,
        server: Option<Arc<rustls::ServerConfig>>,
        client: Option<Arc<rustls::ClientConfig>>,
        secret: u8,
    ) -> Quinn {
        let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &[secret; 32]);
        let mut config = qp::EndpointConfig::new(Arc::new(key));
        let (len, life) = (l.cid_len, l.cid_life);
        config.cid_generator(move || Box::new(Cids { len, life }));
        let mut t = qp::TransportConfig::default();
        t.max_concurrent_bidi_streams(vi(l.bidi))
            .max_concurrent_uni_streams(vi(l.uni))
            .max_idle_timeout((!l.idle.is_zero()).then(|| l.idle.try_into().unwrap()))
            .stream_receive_window(vi(l.stream_window))
            .receive_window(vi(l.conn_window))
            .send_window(l.send_buffer)
            .keep_alive_interval(l.keep_alive)
            .datagram_receive_buffer_size(l.datagrams.then_some(4096))
            .datagram_send_buffer_size(4096);
        let mut mtud = qp::MtuDiscoveryConfig::default();
        mtud.upper_bound(l.max_mtu);
        t.mtu_discovery_config(Some(mtud));
        let t = Arc::new(t);
        let server = server.map(|tls| {
            let crypto = qp::crypto::rustls::QuicServerConfig::try_from(tls).unwrap();
            let key = ring::hkdf::Salt::new(ring::hkdf::HKDF_SHA256, &[]).extract(&[7; 32]);
            let mut c = qp::ServerConfig::new(Arc::new(crypto), Arc::new(key));
            c.transport_config(t.clone())
                .time_source(Arc::new(SeededTls));
            Arc::new(c)
        });
        let client = client.map(|tls| {
            let crypto = qp::crypto::rustls::QuicClientConfig::try_from(tls).unwrap();
            let mut c = qp::ClientConfig::new(Arc::new(crypto));
            c.transport_config(t.clone())
                .initial_dst_cid_provider(Arc::new(|| qp::ConnectionId::new(&bytes::<8>())));
            c
        });
        Quinn {
            ep: qp::Endpoint::new(Arc::new(config), server, true, Some(bytes())),
            client,
            conns: BTreeMap::new(),
            handles: HashMap::new(),
            next: 0,
            dirty: BTreeSet::new(),
            retry: l.retry_above == 0,
        }
    }

    fn put(&mut self, h: qp::ConnectionHandle, conn: qp::Connection, client: bool) -> usize {
        let early = conn.has_0rtt();
        let c = self.next;
        self.next += 1;
        self.handles.insert(h, c);
        self.conns.insert(
            c,
            QuinnConn {
                conn,
                handle: Some(h),
                client,
                early,
                released: false,
                finished: HashSet::new(),
                stopped: HashMap::new(),
                ended: false,
                unanswered: 0,
                moved: false,
            },
        );
        self.dirty.insert(c);
        c
    }

    fn c(&mut self, c: usize) -> &mut QuinnConn {
        self.dirty.insert(c);
        self.conns.get_mut(&c).unwrap()
    }

    fn cause(e: qp::ConnectionError) -> Cause {
        use qp::ConnectionError as E;
        match e {
            E::TransportError(e) => Cause::Fault(e.code.into(), e.to_string()),
            E::ConnectionClosed(e) => Cause::PeerFault(
                e.error_code.into(),
                String::from_utf8_lossy(&e.reason).into_owned(),
            ),
            E::ApplicationClosed(e) => Cause::Peer(e.error_code.into_inner()),
            E::Reset => Cause::Reset,
            E::TimedOut => Cause::Idle,
            E::LocallyClosed => Cause::Local(0),
            e => Cause::Other(format!("{e:?}")),
        }
    }
}

fn sid(id: u64) -> qp::StreamId {
    let s = StreamId(id);
    qp::StreamId::new(
        match s.initiator() {
            Initiator::Client => qp::Side::Client,
            Initiator::Server => qp::Side::Server,
        },
        match s.dir() {
            Dir::Bi => qp::Dir::Bi,
            Dir::Uni => qp::Dir::Uni,
        },
        s.index(),
    )
}

fn out(conn: Option<usize>, t: &qp::Transmit, buf: &[u8]) -> Out {
    Out {
        conn,
        to: t.destination,
        data: buf[..t.size].to_vec(),
        ecn: t.ecn.and_then(|e| EcnCodepoint::from_bits(e as u8)),
    }
}

impl Host for Quinn {
    fn connect(&mut self, now: Instant, to: SocketAddr) -> usize {
        let config = self.client.clone().unwrap();
        let (h, conn) = self.ep.connect(now, config, to, "localhost").unwrap();
        self.put(h, conn, true)
    }

    fn receive(
        &mut self,
        now: Instant,
        from: SocketAddr,
        data: Vec<u8>,
        ecn: Option<EcnCodepoint>,
        outs: &mut Vec<Out>,
    ) -> Did {
        let mut buf = Vec::new();
        let ecn = ecn.and_then(|e| qp::EcnCodepoint::from_bits(e.bits()));
        match self
            .ep
            .handle(now, from, None, ecn, BytesMut::from(&data[..]), &mut buf)
        {
            Some(qp::DatagramEvent::ConnectionEvent(h, e)) => {
                let c = self.handles[&h];
                let conn = self.conns.get_mut(&c).unwrap();
                let was = conn.conn.remote_address();
                conn.conn.handle_event(e);
                conn.moved |= conn.conn.remote_address() != was;
                conn.unanswered += 1;
                self.dirty.insert(c);
                Did::Else
            }
            Some(qp::DatagramEvent::NewConnection(inc)) => {
                buf.clear();
                if self.retry && inc.may_retry() && !inc.remote_address_validated() {
                    let t = self.ep.retry(inc, &mut buf).unwrap();
                    outs.push(out(None, &t, &buf));
                    return Did::Else;
                }
                match self.ep.accept(inc, now, &mut buf, None) {
                    Ok((h, conn)) => Did::New(self.put(h, conn, false)),
                    Err(e) => {
                        if let Some(t) = e.response {
                            outs.push(out(None, &t, &buf));
                        }
                        Did::Else
                    }
                }
            }
            Some(qp::DatagramEvent::Response(t)) => {
                outs.push(out(None, &t, &buf));
                Did::Else
            }
            None => Did::Else,
        }
    }

    fn deadline(&mut self) -> Option<Instant> {
        self.conns
            .values_mut()
            .filter_map(|c| c.conn.poll_timeout())
            .min()
    }

    fn turn(&mut self, now: Instant, outs: &mut Vec<Out>, told: &mut Vec<Told2>) {
        for (h, c) in &mut self.conns {
            if !c.moved && c.conn.poll_timeout().is_some_and(|t| t <= now) {
                c.on_timeout(now);
                self.dirty.insert(*h);
            }
        }
        while let Some(h) = self.dirty.pop_first() {
            let Some(c) = self.conns.get_mut(&h) else {
                continue;
            };
            loop {
                let mut more = false;
                while let Some(e) = c.conn.poll_endpoint_events() {
                    let Some(of) = c.handle else { continue };
                    let gone = e.is_drained();
                    if let Some(e) = self.ep.handle_event(of, e) {
                        c.conn.handle_event(e);
                        more = true;
                    }
                    if gone {
                        c.handle = None;
                        self.handles.remove(&of);
                    }
                }
                crate::proto::tell_places(&mut c.conn);
                let mut buf = Vec::new();
                while let Some(t) = c.conn.poll_transmit(now, 1, &mut buf) {
                    outs.push(out(Some(h), &t, &buf));
                    buf.clear();
                    c.unanswered = 0;
                    more = true;
                }
                while let Some(e) = c.conn.poll() {
                    more = true;
                    use qp::StreamEvent as S;
                    let e = match e {
                        qp::Event::HandshakeDataReady | qp::Event::DatagramsUnblocked => continue,
                        qp::Event::Connected => {
                            if c.client && c.early && !c.conn.accepted_0rtt() {
                                told.push((h, Told::Refused));
                            }
                            Told::Connected
                        }
                        qp::Event::ConnectionLost { reason } => {
                            c.ended = true;
                            Told::Lost(Self::cause(reason))
                        }
                        qp::Event::DatagramReceived => Told::Datagrams,
                        qp::Event::Stream(s) => match s {
                            S::Opened { .. } => Told::Available,
                            S::Readable { id } => Told::Readable(id.into()),
                            S::Writable { id } => Told::Writable(id.into()),
                            S::Finished { id } => {
                                c.finished.insert(id.into());
                                Told::Writable(id.into())
                            }
                            S::Stopped { id, error_code } => {
                                c.stopped.insert(id.into(), error_code.into());
                                Told::Stopped(id.into(), error_code.into())
                            }
                            S::Available { .. } => Told::Available,
                        },
                    };
                    told.push((h, e));
                }
                if !c.ended {
                    for dir in [qp::Dir::Bi, qp::Dir::Uni] {
                        while let Some(id) = c.conn.streams().accept(dir) {
                            told.push((h, Told::Opened(id.into())));
                        }
                    }
                }
                if std::mem::take(&mut c.moved) && c.conn.poll_timeout().is_some_and(|t| t <= now) {
                    c.on_timeout(now);
                    more = true;
                }
                if !more {
                    break;
                }
            }
            // quinn-proto 0.11.19 sets no timer to end a connection that the
            // peer closed in its very first datagram: without an idle
            // timeout it stays for good.
            let stuck = c.ended && c.conn.poll_timeout().is_none();
            if let Some(of) = c.handle.filter(|_| stuck) {
                self.ep.handle_event(of, qp::EndpointEvent::drained());
                c.handle = None;
                self.handles.remove(&of);
            }
            if c.handle.is_none() && c.released {
                self.conns.remove(&h);
                told.push((h, Told::Gone));
            }
        }
    }

    fn open(&mut self, c: usize, dir: Dir) -> Option<u64> {
        let c = self.c(c);
        if c.conn.is_handshaking() && !c.conn.has_0rtt() {
            return None;
        }
        let dir = match dir {
            Dir::Bi => qp::Dir::Bi,
            Dir::Uni => qp::Dir::Uni,
        };
        c.conn.streams().open(dir).map(Into::into)
    }

    fn write(&mut self, c: usize, id: u64, data: &[u8]) -> Wrote {
        match self.c(c).conn.send_stream(sid(id)).write(data) {
            Ok(n) => Wrote::Took(n),
            Err(qp::WriteError::Blocked) => Wrote::Blocked,
            Err(qp::WriteError::Stopped(c)) => Wrote::Stopped(c.into()),
            Err(qp::WriteError::ClosedStream) => Wrote::Closed,
        }
    }

    fn finish(&mut self, c: usize, id: u64) {
        let c = self.c(c);
        // As quinn's `SendStream` does when it is let go of.
        if let Err(qp::FinishError::Stopped(code)) = c.conn.send_stream(sid(id)).finish() {
            let _ = c.conn.send_stream(sid(id)).reset(code);
        }
    }

    fn reset(&mut self, c: usize, id: u64, code: u64) {
        let c = self.c(c);
        let _ = c.conn.send_stream(sid(id)).reset(vi(code));
        c.finished.insert(id);
    }

    fn stop(&mut self, c: usize, id: u64, code: u64) {
        let conn = &mut self.c(c).conn;
        // As `proto.rs` does: a stream the peer has reset is over once the
        // reset is asked for, and the place of one it has ended is not given
        // back otherwise before the next packet (seeds 7639 and 132370).
        let mut s = conn.recv_stream(sid(id));
        if !matches!(s.received_reset(), Ok(Some(_))) {
            let _ = s.stop(vi(code));
        }
        let dir = sid(id).dir();
        let places = conn.max_concurrent_streams(dir);
        conn.set_max_concurrent_streams(dir, vi(places));
    }

    fn read(&mut self, c: usize, id: u64) -> Got {
        let c = self.c(c);
        let mut s = c.conn.recv_stream(sid(id));
        let Ok(mut chunks) = s.read(true) else {
            return Got::Closed;
        };
        let got = match chunks.next(usize::MAX) {
            Ok(Some(b)) => Got::Data(b.bytes),
            Ok(None) => Got::End,
            Err(qp::ReadError::Blocked) => Got::Blocked,
            Err(qp::ReadError::Reset(code)) => Got::Reset(code.into()),
        };
        let _ = chunks.finalize();
        got
    }

    fn heard(&mut self, c: usize, id: u64) -> Heard {
        let c = self.c(c);
        if let Some(code) = c.stopped.get(&id) {
            Heard::Stopped(*code)
        } else if c.finished.contains(&id) {
            Heard::All
        } else {
            Heard::NotYet
        }
    }

    fn priority(&mut self, c: usize, id: u64, priority: i32) {
        let _ = self.c(c).conn.send_stream(sid(id)).set_priority(priority);
    }

    fn send_datagram(&mut self, c: usize, data: Vec<u8>) -> bool {
        self.c(c).conn.datagrams().send(data.into(), true).is_ok()
    }

    fn recv_datagram(&mut self, c: usize) -> Option<Bytes> {
        self.c(c).conn.datagrams().recv()
    }

    fn close(&mut self, c: usize, now: Instant, code: u64) {
        let c = self.c(c);
        c.conn.close(now, vi(code), Bytes::from_static(b"over"));
        c.ended = true;
    }

    fn update_keys(&mut self, c: usize) {
        // quinn-proto 0.11.19 lets go of the previous keys when the 0-RTT
        // ones expire (`Timer::KeyDiscard` is for both), whether the peer
        // followed or not, and may then update a second time. A peer that
        // got nothing of the first update can read nothing any more.
        let c = &mut self.c(c).conn;
        if !c.has_0rtt() {
            c.force_key_update();
        }
    }

    fn moved(&mut self, _: Instant) {
        for (h, c) in &mut self.conns {
            c.conn.local_address_changed();
            self.dirty.insert(*h);
        }
    }

    fn accepted(&mut self, _: usize) {}

    fn release(&mut self, c: usize) {
        self.c(c).released = true;
    }

    fn check(&mut self) {}

    fn check_quiet(&mut self, _: usize) -> Result<(), String> {
        Ok(())
    }

    fn live(&self) -> usize {
        self.conns.len()
    }

    fn check_empty(&self) {}

    /// quinn-proto 0.11.19 gives a client's new port three probe timeouts of
    /// the old path to answer, without the floor of RFC 9000 (8.2.4). Where
    /// the round trip has come to take longer, each answer comes just too
    /// late, finds the server back on the old path and starts it over, and
    /// what the ACK with it says of the round trip is forgotten each time.
    fn challenges(&self) -> u64 {
        let of = |c: &QuinnConn| c.conn.stats().frame_tx.path_challenge;
        self.conns.values().map(of).sum()
    }

    /// quinn-proto 0.11.19 stops the loss timer of a server that has 1-RTT
    /// data under way when it drops its Handshake keys, one line before it
    /// counts the handshake as done (`connection/mod.rs`, 2612 to 2616),
    /// and starts it again with the next packet that asks for an ACK. If
    /// what is under way is lost and fills the congestion window, there is
    /// none: such a server never says HANDSHAKE_DONE, whatever the peer
    /// does.
    ///
    /// The other fault with that end comes with a new address of the
    /// client's: what was in flight to the old one is forgotten by the loss
    /// timer, not by the congestion window. Once that is full, the server
    /// does not even acknowledge the client's probes (seed 1514).
    fn stuck(&mut self, c: usize) -> Option<&'static str> {
        let c = self.conns.get_mut(&c).unwrap();
        if !c.client && !c.ended && c.unanswered >= 8 {
            return Some("quinn-proto's server answers nothing");
        }
        let silent = !c.client
            && !c.ended
            && !c.conn.is_handshaking()
            && c.conn.stats().frame_tx.handshake_done == 0;
        silent.then_some("quinn-proto's server stopped before HANDSHAKE_DONE")
    }

    fn describe(&mut self, c: usize) -> String {
        let c = &mut self.c(c).conn;
        format!(
            "quinn: 0-RTT={} handshaking={} closed={} rtt={:?} mtu={} streams={} {:?}",
            c.has_0rtt(),
            c.is_handshaking(),
            c.is_closed(),
            c.rtt(),
            c.current_mtu(),
            c.streams().send_streams(),
            c.stats()
        )
    }
}

// ----------------------------------------------------------- applications

/// How a stream's writer ends it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
    Fin,
    Reset(u64),
}

/// What the two applications do with one direction of a stream: made from
/// the seed and the stream's number, so that both know.
#[derive(Clone, Copy, Debug)]
struct Script {
    total: u64,
    end: End,
    chunk: usize,
    priority: i32,
    /// The reader stops here.
    stop: Option<(u64, u64)>,
    /// The reader does not read before the network is good.
    late: bool,
    /// Between two writes, before the end, and between two reads.
    pauses: [Duration; 3],
}

/// A stream's direction: the client's connection, the stream, and whether
/// the client writes it.
type Way = (u32, u64, bool);

fn way_key(seed: u64, w: Way) -> u64 {
    mix(seed ^ mix(u64::from(w.0) << 32 | w.1 << 1 | u64::from(w.2)))
}

fn content(key: u64, at: u64) -> u8 {
    ((at ^ key).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 56) as u8
}

/// What was done to a direction of a stream, for the other side to check.
#[derive(Clone, Debug, Default)]
struct Half {
    written: u64,
    fin: bool,
    reset: Option<u64>,
}

#[derive(Default)]
struct Ledger {
    halves: HashMap<Way, Vec<Half>>,
    stops: HashMap<Way, Vec<u64>>,
    closes: HashMap<(u32, bool), Vec<u64>>,
    /// Datagrams sent, by number: from the client's side or not, and the
    /// connection.
    datagrams: HashMap<u64, (u32, bool)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Fate {
    Acknowledged,
    Reset,
    Stopped(u64),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Ending {
    Read,
    Reset(u64),
    Stopped,
}

#[derive(Debug)]
struct Writer {
    way: Way,
    half: usize,
    script: Script,
    off: u64,
    ended: bool,
    blocked: bool,
    fate: Option<Fate>,
    /// It pauses until then.
    at: Duration,
    lingered: bool,
}

#[derive(Debug)]
struct Reader {
    way: Way,
    script: Script,
    off: u64,
    blocked: bool,
    reset: Option<u64>,
    ending: Option<Ending>,
    /// It pauses until then.
    at: Duration,
}

/// One connection, as its application sees it.
#[derive(Debug)]
struct App {
    /// The client's connection it is, or is the other end of.
    k: u32,
    client: bool,
    connected: bool,
    lost: Option<Cause>,
    released: bool,
    want: [u64; 2],
    opened: [u64; 2],
    open_blocked: bool,
    accepted: [u64; 2],
    writers: BTreeMap<u64, Writer>,
    readers: BTreeMap<u64, Reader>,
    /// When the application runs again, if it is slow.
    run_at: Option<Duration>,
    /// When the first pause of a stream is over.
    wake: Option<Duration>,
    ready: bool,
    got_datagrams: HashSet<u64>,
    /// The network was good from its start.
    clean: bool,
    /// The moves of the client before it, and how often the server had
    /// started over: either during the handshake may end it.
    moves: u32,
    restarts: u32,
    /// When it began, on the server's clock.
    began: Duration,
}

impl App {
    fn done(&self, other: &App) -> bool {
        self.connected
            && self.opened == self.want
            && other.accepted == self.want
            && self.writers.values().all(|w| w.fate.is_some())
            && self.readers.values().all(|r| r.ending.is_some())
    }
}

/// A host with its applications.
struct Side {
    host: Box<dyn Host>,
    apps: BTreeMap<usize, App>,
    /// Ahead of the simulation's clock.
    ahead: Duration,
    paused: Option<Duration>,
    /// Its clock stands still: at what, and until when.
    stopped: Option<(Duration, Duration)>,
    /// And goes in steps of so much.
    tick: Duration,
    inbox: VecDeque<Wire>,
    limits: Limits,
    /// How often its applications are slow, in 1,000.
    lag: u64,
}

// ---------------------------------------------------------------- network

#[derive(Clone, Debug)]
struct Wire {
    from: SocketAddr,
    to: SocketAddr,
    data: Vec<u8>,
    ecn: Option<EcnCodepoint>,
}

/// One direction of the path, odds in 1,000.
#[derive(Clone, Debug)]
struct Path {
    delay: Duration,
    jitter: Duration,
    loss: u64,
    burst: u64,
    in_burst: bool,
    copy: u64,
    late: u64,
    damage: u64,
    cut: u64,
    bleach: u64,
    mark: u64,
    mtu: usize,
    dead: bool,
    stranger: u64,
}

impl Path {
    fn good(delay: Duration, mtu: usize) -> Path {
        Path {
            delay,
            jitter: Duration::ZERO,
            loss: 0,
            burst: 0,
            in_burst: false,
            copy: 0,
            late: 0,
            damage: 0,
            cut: 0,
            bleach: 0,
            mark: 0,
            mtu,
            dead: false,
            stranger: 0,
        }
    }

    fn random(rng: &mut Rng) -> Path {
        let mut odds = |often: u64, most: u64| {
            if rng.chance(often) {
                rng.below(most)
            } else {
                0
            }
        };
        Path {
            loss: odds(500, 400),
            burst: odds(200, 100),
            copy: odds(300, 300),
            late: odds(400, 300),
            damage: odds(300, 200),
            cut: odds(200, 100),
            bleach: odds(100, 1000),
            mark: odds(200, 300),
            stranger: odds(200, 100),
            delay: rng.spread(Duration::from_micros(10), Duration::from_millis(500)),
            jitter: rng.spread(Duration::from_micros(1), Duration::from_millis(100)),
            mtu: rng.pick(&[1200, 1200, 1250, 1350, 1452, 1500]),
            in_burst: false,
            dead: rng.chance(50),
        }
    }
}

/// What the harder runs add (`GIONG_TORTURE_HARD=1`), from random numbers
/// of its own: the other runs are what they were.
struct Hard {
    rng: Rng,
    /// Nothing a side sends arrives before then.
    out: [Duration; 2],
    /// Its next so many datagrams are lost.
    next: [u64; 2],
    /// And those smaller than this, until then.
    small: [(usize, Duration); 2],
    /// The clients ask, and only take.
    takes: bool,
    /// Much is lost and overtaken all the time, and the streams are short:
    /// what a probe brings again is under way beside what it repeats.
    lossy: bool,
    /// How often, in 1,000, a stream is left unread for long, and has
    /// pauses.
    late: u64,
    pauses: u64,
}

impl Hard {
    fn new(seed: u64, limits: &mut [Limits; 2]) -> Hard {
        let mut rng = Rng(mix(seed ^ 0x4a4d));
        for l in limits.iter_mut() {
            if rng.chance(600) {
                l.stream_window = rng.pick(&[200, 400, 700, 1_200, 1_300, 2_500, 4_096]);
                let w = l.stream_window;
                // (With a tenth of it free beside a stream nobody reads.)
                let tenth = w + w / 10;
                l.conn_window = rng.pick(&[w / 2 + 1, w, w + 1, tenth, tenth, w * 3 / 2, w * 8]);
            }
            if rng.chance(500) {
                l.key_update_after = Some(rng.pick(&[1, 2, 3, 10, 30]));
            }
            if rng.chance(300) {
                l.send_buffer = rng.pick(&[200, 1_000, 3_000]);
            }
            // (A byte in each round trip, of this many, takes too long.)
            l.send_buffer = l.send_buffer.max(100);
        }
        // Most connections have to live through it.
        if rng.chance(700) {
            limits.iter_mut().for_each(|l| l.idle = Duration::ZERO);
        }
        Hard {
            out: Default::default(),
            next: Default::default(),
            small: Default::default(),
            takes: rng.chance(250),
            lossy: rng.chance(350),
            late: rng.pick(&[0, 100, 400, 700]),
            pauses: rng.pick(&[0, 200, 600]),
            rng,
        }
    }

    fn script(&self, key: u64, w: Way, s: &mut Script) {
        let mut r = Rng(mix(key ^ 0x4a4d));
        s.late = r.chance(self.late);
        let us = Duration::from_micros;
        if r.chance(self.pauses) {
            // A stream has at most some fifty writes.
            s.pauses[0] = r.spread(us(10), us(200_000));
        }
        if r.chance(self.pauses) {
            s.pauses[1] = r.spread(us(10), us(10_000_000));
        }
        if r.chance(self.pauses) {
            s.pauses[2] = r.spread(us(10), us(200_000));
        }
        if self.lossy {
            s.total = s.total.min(r.range(1, 2_000));
            s.pauses[1] = r.spread(us(1_000), us(3_000_000));
        }
        if self.takes && w.2 {
            s.total = s.total.min(100);
            s.end = End::Fin;
            s.late = false;
        }
    }

    fn loses(&mut self, i: usize, len: usize, now: Duration) -> bool {
        let next = self.next[i] > 0;
        self.next[i] = self.next[i].saturating_sub(1);
        next || now < self.out[i] || len < self.small[i].0 && now < self.small[i].1
    }
}

const SERVER: &str = "192.0.2.1:443";

/// Addresses nobody is at: what is sent there is gone.
fn stranger(n: u64) -> SocketAddr {
    SocketAddr::from(([198, 18, 0, n as u8 % 3], 4433))
}

fn is_stranger(a: SocketAddr) -> bool {
    matches!(a.ip(), std::net::IpAddr::V4(ip) if ip.octets()[..2] == [198, 18])
}

struct Queued {
    at: Duration,
    seq: u64,
    wire: Wire,
}

impl PartialEq for Queued {
    fn eq(&self, o: &Self) -> bool {
        (self.at, self.seq) == (o.at, o.seq)
    }
}
impl Eq for Queued {}
impl PartialOrd for Queued {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Queued {
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        // The first out of the heap is the earliest.
        (o.at, o.seq).cmp(&(self.at, self.seq))
    }
}

struct Sim {
    seed: u64,
    rng: Rng,
    base: Instant,
    now: Duration,
    /// The client's host and the server's.
    sides: [Side; 2],
    engines: [bool; 2],
    ledger: Ledger,
    net: BinaryHeap<Queued>,
    seq: u64,
    /// From the client to the server, and back.
    paths: [Path; 2],
    client_at: SocketAddr,
    /// Addresses the client had that still reach it, and all it had.
    old_addresses: Vec<SocketAddr>,
    addresses: Vec<SocketAddr>,
    seen: VecDeque<Wire>,
    /// Client Source Connection IDs, to the connection.
    names: HashMap<Vec<u8>, u32>,
    /// Clients' connections that are gone, maybe with their last words yet
    /// to be sent, by the engine's name.
    left: HashMap<usize, u32>,
    /// Connections that did all they had to.
    done: HashSet<u32>,
    /// And those a fault of quinn-proto's keeps from it.
    stuck: HashSet<u32>,
    /// Those whose client got a Version Negotiation without the version
    /// spoken: every server lists it, so the network made that one.
    misled: HashSet<u32>,
    /// Connections whose server gave their place to another client.
    gave_way: HashSet<u32>,
    next_k: u32,
    next_datagram: u64,
    healed: Option<Duration>,
    /// The server started over, and forgot its connections.
    restarts: u32,
    moves: u32,
    reset_secret: u8,
    server_config: Arc<rustls::ServerConfig>,
    trace: bool,
    steps: u64,
    packets: u64,
    tally: BTreeMap<String, u64>,
    hard: Option<Hard>,
    /// The network is good, and the late readers wait for all the others.
    held: bool,
    /// Steps in which no time passed.
    still: u32,
    /// Of each connection on the good network that has something left to do:
    /// when a datagram of it was sent last, and the longest time without.
    quiet: BTreeMap<u32, (Duration, Duration)>,
}

fn host(
    native: bool,
    limits: &Limits,
    server: Option<Arc<rustls::ServerConfig>>,
    client: Option<Arc<rustls::ClientConfig>>,
    secret: u8,
) -> Box<dyn Host> {
    if native {
        Box::new(Native::new(limits.clone(), server, client, secret))
    } else {
        Box::new(Quinn::new(limits.clone(), server, client, secret))
    }
}

macro_rules! trace {
    ($sim:expr, $($t:tt)*) => {
        if $sim.trace {
            eprintln!("{:>12?} {}", $sim.now, format!($($t)*));
        }
    };
}

/// Whether the client's host and the server's run the native engine: half
/// of the seeds have it on both ends.
fn engines(seed: u64) -> [bool; 2] {
    match seed % 4 {
        0 | 1 => [true, true],
        2 => [true, false],
        _ => [false, true],
    }
}

impl Sim {
    fn new(seed: u64, trace: bool, hard: bool) -> Sim {
        static BASE: OnceLock<Instant> = OnceLock::new();
        BYTES.with(|b| b.set(Some(mix(seed ^ 0x5eed))));
        let mut rng = Rng(mix(seed));
        let engines = engines(seed);
        let idle = |rng: &mut Rng| {
            if rng.chance(500) {
                Duration::ZERO
            } else {
                rng.pick(&[
                    Duration::from_millis(100),
                    Duration::from_secs(1),
                    Duration::from_secs(10),
                    Duration::from_secs(30),
                ])
            }
        };
        let never = rng.chance(500);
        let mut limits = || {
            let idle = if never {
                Duration::ZERO
            } else {
                idle(&mut rng)
            };
            Limits::random(&mut rng, idle)
        };
        let mut limits = [limits(), limits()];
        let hard = hard.then(|| Hard::new(seed, &mut limits));
        // An acknowledgement held back for longer than a connection may be
        // idle comes too late on a good network too.
        let shortest = limits.iter().map(|l| l.idle).filter(|t| !t.is_zero());
        if let Some(t) = shortest.min() {
            for l in &mut limits {
                l.max_ack_delay = l.max_ack_delay.min(t / 4);
            }
        }
        let client_config = client_tls();
        let server_config = server_tls(rng.chance(700));
        let sides = [0, 1].map(|i| {
            let l = &limits[i];
            Side {
                host: host(
                    engines[i],
                    l,
                    (i == 1).then(|| server_config.clone()),
                    (i == 0).then(|| client_config.clone()),
                    i as u8,
                ),
                apps: BTreeMap::new(),
                ahead: Duration::from_millis(rng.below(1000)),
                paused: None,
                stopped: None,
                tick: Duration::ZERO,
                inbox: VecDeque::new(),
                limits: l.clone(),
                lag: rng.pick(&[0, 0, 100, 500]),
            }
        });
        Sim {
            seed,
            base: *BASE.get_or_init(Instant::now),
            now: Duration::ZERO,
            sides,
            engines,
            ledger: Ledger::default(),
            net: BinaryHeap::new(),
            seq: 0,
            paths: [
                Path::good(Duration::from_millis(10), 1500),
                Path::good(Duration::from_millis(10), 1500),
            ],
            client_at: "198.51.100.7:50000".parse().unwrap(),
            old_addresses: Vec::new(),
            addresses: Vec::new(),
            seen: VecDeque::new(),
            names: HashMap::new(),
            left: HashMap::new(),
            done: HashSet::new(),
            stuck: HashSet::new(),
            misled: HashSet::new(),
            gave_way: HashSet::new(),
            next_k: 0,
            next_datagram: 0,
            healed: None,
            restarts: 0,
            moves: 0,
            reset_secret: 1,
            server_config,
            trace,
            steps: 0,
            packets: 0,
            tally: BTreeMap::new(),
            hard,
            held: false,
            still: 0,
            quiet: BTreeMap::new(),
            rng,
        }
    }

    /// The time on a host's clock.
    fn clock(&self, i: usize) -> Instant {
        let s = &self.sides[i];
        if let Some((at, _)) = s.stopped {
            return self.base + at;
        }
        let t = self.now + s.ahead;
        if s.tick.is_zero() {
            return self.base + t;
        }
        self.base + t - Duration::from_nanos((t.as_nanos() % s.tick.as_nanos()) as u64)
    }

    /// When a host's clock says `t`.
    fn when(&self, i: usize, t: Instant) -> Duration {
        let s = &self.sides[i];
        let clock = self.clock(i);
        // quinn-proto's pacer asks for this instant again and again where
        // the clock saw no time pass in a round trip.
        let again = self.still > 8 && !self.engines[i];
        if t <= clock && !again {
            return self.now;
        }
        if let Some((_, until)) = s.stopped {
            return until;
        }
        let t = if again {
            t.max(clock + Duration::from_nanos(1))
        } else {
            t
        };
        let mut t = t - self.base;
        if !s.tick.is_zero() {
            let over = (t.as_nanos() % s.tick.as_nanos()) as u64;
            if over > 0 {
                t += s.tick - Duration::from_nanos(over);
            }
        }
        t - s.ahead
    }

    fn script(&self, w: Way) -> Script {
        let mut r = Rng(way_key(self.seed, w));
        let reader = &self.sides[usize::from(w.2)].limits;
        // Not more than a hundred round trips' worth.
        let most = reader.stream_window.min(reader.conn_window) * 20;
        let sender = &self.sides[usize::from(!w.2)].limits;
        let most = most.min(sender.send_buffer * 20);
        let most = if self.hard.is_some() { most * 3 } else { most };
        let total = match r.below(6) {
            0 => 0,
            1 => 1,
            2 => r.below(1200),
            3 => r.below(20_000),
            4 => r.below(100_000),
            _ => 1200 * r.below(10),
        }
        .min(most);
        let mut script = Script {
            total,
            end: if r.chance(150) {
                End::Reset(r.below(1 << 20))
            } else {
                End::Fin
            },
            chunk: r
                .pick(&[1, 100, 5_000, 1 << 20])
                .max(total as usize / 50 + 1),
            priority: r.pick(&[0, 0, 0, 1, -5]),
            stop: r
                .chance(150)
                .then(|| (r.below(total + 1), r.below(1 << 20))),
            late: r.chance(100),
            pauses: [Duration::ZERO; 3],
        };
        if let Some(h) = &self.hard {
            h.script(way_key(self.seed, w), w, &mut script);
        }
        script
    }

    fn app(&self, k: u32, client: bool, clean: bool) -> App {
        let mut r = Rng(mix(self.seed
            ^ mix(u64::from(k) << 1 | u64::from(client))
            ^ 0xa99));
        let want = if clean {
            [2, 1]
        } else {
            [
                r.pick(&[0, 1, 3, 8, if client { 40 } else { 0 }]),
                r.pick(&[0, 0, 1, 4]),
            ]
        };
        let want = match &self.hard {
            Some(h) if h.takes && !clean => [[0, 1][usize::from(client)] * want[0].max(1), 0],
            _ => want,
        };
        App {
            k,
            client,
            connected: false,
            lost: None,
            released: false,
            want,
            opened: [0; 2],
            open_blocked: false,
            accepted: [0; 2],
            writers: BTreeMap::new(),
            readers: BTreeMap::new(),
            run_at: None,
            wake: None,
            ready: true,
            got_datagrams: HashSet::new(),
            clean,
            moves: self.moves,
            restarts: self.restarts,
            began: self.now + self.sides[1].ahead,
        }
    }

    fn connect(&mut self) -> u32 {
        let k = self.next_k;
        self.next_k += 1;
        let now = self.clock(0);
        let c = self.sides[0].host.connect(now, SERVER.parse().unwrap());
        let app = self.app(k, true, self.healed.is_some());
        trace!(self, "client {c} is connection {k}, wants {:?}", app.want);
        self.sides[0].apps.insert(c, app);
        k
    }

    // ---- what the hosts send

    fn send(&mut self, i: usize, o: Out) {
        self.packets += 1;
        let of = o.conn.and_then(|c| self.sides[i].apps.get(&c)).map(|a| a.k);
        let of = of.filter(|k| !self.done.contains(k));
        if let Some((last, long)) = of.and_then(|k| self.quiet.get_mut(&k)) {
            *long = (*long).max(self.now - *last);
            *last = self.now;
        }
        let from = if i == 0 {
            self.client_at
        } else {
            SERVER.parse().unwrap()
        };
        if i == 0 {
            let k = o.conn.and_then(|c| {
                let app = self.sides[0].apps.get(&c).map(|a| a.k);
                app.or_else(|| self.left.get(&c).copied())
            });
            if let (Some(k), Ok(h)) = (k, packet::parse(&o.data, 8)) {
                if h.version != 0 && !self.names.contains_key(h.scid) {
                    self.names.insert(h.scid.to_vec(), k);
                }
            }
        }
        let wire = Wire {
            from,
            to: o.to,
            data: o.data,
            ecn: o.ecn,
        };
        trace!(
            self,
            "{} {:?} sends {} bytes to {} ({:02x}, {:?})",
            ["client", "server"][i],
            o.conn,
            wire.data.len(),
            wire.to,
            wire.data[0],
            wire.ecn,
        );
        if self.seen.len() < 64 || self.rng.chance(100) {
            if self.seen.len() >= 64 {
                self.seen.pop_front();
            }
            self.seen.push_back(wire.clone());
        }
        let path = &mut self.paths[i];
        let rng = &mut self.rng;
        if path.in_burst {
            path.in_burst = !rng.chance(200);
        } else if rng.chance(path.burst) {
            path.in_burst = true;
        }
        if rng.chance(path.stranger) {
            let mut w = wire.clone();
            w.from = stranger(rng.next());
            let at = self.now + path.delay.mul_f64(rng.below(200) as f64 / 100.0);
            self.seq += 1;
            self.net.push(Queued {
                at,
                seq: self.seq,
                wire: w,
            });
        }
        let small = self
            .hard
            .as_mut()
            .is_some_and(|h| h.loses(i, wire.data.len(), self.now));
        let path = &self.paths[i];
        if small
            || path.dead
            || path.in_burst
            || rng.chance(path.loss)
            || wire.data.len() > path.mtu
        {
            trace!(self, "  lost");
            return;
        }
        let copies = if rng.chance(path.copy) {
            rng.range(2, 3)
        } else {
            1
        };
        for _ in 0..copies {
            let mut w = wire.clone();
            let mut at = self.now + path.delay;
            if !path.jitter.is_zero() {
                at += Duration::from_nanos(rng.below(path.jitter.as_nanos() as u64));
            }
            if rng.chance(path.late) {
                at += path.delay.mul_f64(rng.below(500) as f64 / 100.0);
            }
            if rng.chance(path.damage) {
                let n = w.data.len() as u64;
                // The front has the header.
                let at = if rng.chance(500) {
                    rng.below(n.min(40))
                } else {
                    rng.below(n)
                };
                w.data[at as usize] ^= 1 << rng.below(8);
            }
            if rng.chance(path.cut) {
                let n = rng.range(1, w.data.len() as u64);
                w.data.truncate(n as usize);
            }
            if rng.chance(path.bleach) {
                w.ecn = None;
            }
            if w.ecn.is_some() && rng.chance(path.mark) {
                w.ecn = Some(EcnCodepoint::Ce);
            }
            self.seq += 1;
            self.net.push(Queued {
                at,
                seq: self.seq,
                wire: w,
            });
        }
    }

    // ---- one host's turn

    /// Everything a host has to do now.
    fn run(&mut self, i: usize) {
        let now = self.clock(i);
        let mut outs = Vec::new();
        while let Some(w) = self.sides[i].inbox.pop_front() {
            let h = packet::parse(&w.data, 8).ok();
            if let Some(h) = h.filter(|h| i == 0 && h.kind == packet::Kind::VersionNegotiation) {
                let versions = packet::negotiated_versions(&w.data, &h).unwrap_or_default();
                if let Some(k) = self.names.get(h.dcid) {
                    if !versions.contains(&packet::V1) {
                        trace!(self, "connection {k} is told of versions {versions:x?}");
                        self.misled.insert(*k);
                    }
                }
            }
            let scid = h.map(|h| h.scid.to_vec()).unwrap_or_default();
            let did = self.sides[i]
                .host
                .receive(now, w.from, w.data, w.ecn, &mut outs);
            if let Did::New(c) = did {
                let k = self.names.get(&scid).copied().unwrap_or(u32::MAX);
                let clean = self.sides[0].apps.values().any(|a| a.k == k && a.clean);
                let app = self.app(k, false, clean);
                trace!(self, "server {c} is connection {k}, wants {:?}", app.want);
                self.sides[i].apps.insert(c, app);
            }
        }
        for a in self.sides[i].apps.values_mut() {
            if a.wake.is_some_and(|t| t <= self.now) {
                a.wake = None;
                a.ready = true;
            }
        }
        let mut told = Vec::new();
        for turn in 0.. {
            assert!(turn < 10_000, "the application and the engine never rest");
            self.sides[i].host.turn(now, &mut outs, &mut told);
            for (c, e) in std::mem::take(&mut told) {
                self.hear(i, c, e);
            }
            let ready: Vec<usize> = self.sides[i]
                .apps
                .iter()
                .filter(|(_, a)| a.ready && a.run_at.is_none_or(|t| t <= self.now))
                .map(|(c, _)| *c)
                .collect();
            if ready.is_empty() {
                break;
            }
            for c in ready {
                let lag = self.sides[i].lag;
                let app = self.sides[i].apps.get_mut(&c).unwrap();
                if app.run_at.is_none() && self.healed.is_none() && self.rng.chance(lag) {
                    let wait = self
                        .rng
                        .spread(Duration::from_micros(10), Duration::from_secs(2));
                    app.run_at = Some(self.now + wait);
                    continue;
                }
                app.run_at = None;
                app.ready = false;
                self.act(i, c);
            }
        }
        self.sides[i].host.check();
        for o in outs {
            self.send(i, o);
        }
    }

    /// What the engine tells an application.
    fn hear(&mut self, i: usize, c: usize, e: Told) {
        trace!(self, "{} {c}: {e:?}", ["client", "server"][i]);
        if matches!(e, Told::Gone) {
            let app = self.sides[i].apps.remove(&c);
            if let Some(app) = app.filter(|_| i == 0) {
                self.left.insert(c, app.k);
            }
            return;
        }
        let Some(app) = self.sides[i].apps.get_mut(&c) else {
            panic!("{e:?} for {c}, which is gone");
        };
        app.ready = true;
        let ways = |id: u64, client: bool| (app.k, id, client);
        match e {
            Told::Connected => {
                app.connected = true;
                app.open_blocked = false;
                self.sides[i].host.accepted(c);
            }
            Told::Opened(id) => {
                let s = StreamId(id);
                assert_ne!(s.initiator() == Initiator::Client, app.client, "{s:?}");
                app.accepted[usize::from(s.dir() == Dir::Uni)] += 1;
                let (r, w) = (ways(id, !app.client), ways(id, app.client));
                let bi = s.dir() == Dir::Bi;
                self.reader(i, c, r);
                if bi {
                    self.writer(i, c, w);
                }
            }
            Told::Readable(id) => {
                if let Some(r) = app.readers.get_mut(&id) {
                    r.blocked = false;
                }
            }
            Told::Writable(id) => {
                if let Some(w) = app.writers.get_mut(&id) {
                    w.blocked = false;
                }
            }
            Told::Room => app.writers.values_mut().for_each(|w| w.blocked = false),
            Told::Available => app.open_blocked = false,
            Told::Reset(id, code) => {
                if let Some(r) = app.readers.get_mut(&id) {
                    r.blocked = false;
                    r.reset = Some(code);
                }
            }
            Told::Stopped(id, code) => {
                let way = ways(id, app.client);
                if let Some(w) = app.writers.get_mut(&id) {
                    w.blocked = false;
                    if w.fate.is_none() && !matches!(w.script.end, End::Reset(_) if w.ended) {
                        w.fate = Some(Fate::Stopped(code));
                        self.sides[i].host.finish(c, id);
                    }
                }
                let asked = self.ledger.stops.get(&way);
                assert!(
                    asked.is_some_and(|s| s.contains(&code)),
                    "{way:?} stopped with {code}, asked {asked:?}"
                );
            }
            Told::Refused => {
                app.opened = [0; 2];
                app.open_blocked = false;
                app.writers.clear();
                app.readers.clear();
                *self.tally.entry("early data refused".into()).or_default() += 1;
            }
            Told::Datagrams => {
                let (k, client) = (app.k, app.client);
                while let Some(d) = self.sides[i].host.recv_datagram(c) {
                    let n = u64::from_le_bytes(d[..8].try_into().unwrap());
                    assert_eq!(self.ledger.datagrams.get(&n), Some(&(k, !client)));
                    assert!(
                        d[8..]
                            .iter()
                            .enumerate()
                            .all(|(at, b)| *b == content(n, at as u64)),
                        "datagram {n} changed"
                    );
                    let app = self.sides[i].apps.get_mut(&c).unwrap();
                    assert!(app.got_datagrams.insert(n), "datagram {n} came twice");
                }
            }
            Told::Lost(why) => self.lost(i, c, why),
            Told::Gone => unreachable!(),
        }
    }

    fn lost(&mut self, i: usize, c: usize, why: Cause) {
        let app = self.sides[i].apps.get_mut(&c).unwrap();
        if app.lost.is_some() {
            return;
        }
        let (k, client, connected) = (app.k, app.client, app.connected);
        let (since, began) = ((app.moves, app.restarts), app.began);
        let clean = app.clean;
        self.unfinished();
        let heard = |client: bool, code: u64| {
            self.ledger
                .closes
                .get(&(k, client))
                .is_some_and(|c| c.contains(&code))
        };
        // Whether the client, or the server, reset a stream of it.
        let resets = |client: bool| {
            let mut halves = self.ledger.halves.iter();
            halves.any(|(w, h)| (w.0, w.2) == (k, client) && h.iter().any(|h| h.reset.is_some()))
        };
        let idle = self.sides.iter().any(|s| !s.limits.idle.is_zero());
        let fine = match &why {
            Cause::Local(code) => heard(client, *code),
            Cause::Peer(code) => heard(!client, *code),
            Cause::PeerFault(code::CONNECTION_REFUSED, _) => {
                self.sides[1].limits.max_unaccepted < 100
            }
            // For an address the client left, by a key that is gone, or older
            // than 15 seconds on the server's clock.
            Cause::PeerFault(code::INVALID_TOKEN, _) => {
                !clean
                    && ((self.moves, self.restarts) != since
                        || self.now + self.sides[1].ahead - began > Duration::from_secs(15))
            }
            // An application's close before the handshake is done.
            Cause::PeerFault(code::APPLICATION_ERROR, _) => {
                self.ledger.closes.contains_key(&(k, !client))
            }
            // The other side is gone, one way or another. (Refused when the
            // client was through with its handshake.)
            Cause::Reset if !clean || self.sides[1].limits.max_unaccepted < 100 => true,
            // A server that gave the place away and may send no more to an
            // address it has not validated cannot say so. If its stateless
            // resets were used up as well when the client's 1-RTT packets
            // came, the client hears nothing: until its handshake is confirmed
            // it probes with Handshake packets only, which draw none.
            Cause::Idle if client && idle && self.gave_way.contains(&k) => true,
            // Nothing was left to do. (The one to say so last may be told
            // by a stateless reset.)
            Cause::Idle | Cause::Reset if clean => idle && self.done.contains(&k),
            Cause::Idle => idle || !connected,
            // quinn-proto sends the ID of a lost frame again with the
            // retire_prior_to of now, which may be past it.
            Cause::Fault(7, why) | Cause::PeerFault(7, why) => {
                why == "Retire Prior To above Sequence Number"
                    && self.sides.iter().any(|s| s.limits.cid_life.is_some())
            }
            // A server of quinn-proto that sends nothing more ([`stuck`])
            // counts the connection IDs that come again with each of the
            // client's probes as so many more to retire.
            //
            // [`stuck`]: Host::stuck
            Cause::Fault(code::CONNECTION_ID_LIMIT_ERROR, why) if !client => {
                !self.engines[1] && why.contains("queued too many retired CIDs")
            }
            Cause::PeerFault(code::CONNECTION_ID_LIMIT_ERROR, _) if client => !self.engines[1],
            // quinn-proto 0.11.19 looks at the connection's limit before it
            // sees that a RESET_STREAM is a copy, and counts what the stream
            // never brought of its bytes once more (`Recv::reset`): with the
            // window used up that is past the limit (hard seed 8611).
            Cause::Fault(code::FLOW_CONTROL_ERROR, _) => !self.engines[i] && resets(!client),
            Cause::PeerFault(code::FLOW_CONTROL_ERROR, _) => !self.engines[1 - i] && resets(client),
            // It gave way to another.
            Cause::Fault(code::CONNECTION_REFUSED, _) => self.sides[1].limits.max_unaccepted < 100,
            // A damaged Version Negotiation, or a damaged version number that
            // became 0 and the packet with it one: nothing protects them, and
            // a client has to believe them (RFC 9000, 6.2).
            Cause::Other(why) if why.starts_with("VersionMismatch") => {
                client && !connected && self.misled.contains(&k)
            }
            // Or the version of a client's Initial was damaged, and version
            // 1 in the server's list of those it speaks as well.
            Cause::Other(why) if why.starts_with("VersionMismatch([") => {
                client && !connected && !clean && self.engines[0]
            }
            // quinn-proto's server ends a handshake for a Retry, which
            // nothing protects: a Handshake packet with one bit changed.
            Cause::Fault(code::PROTOCOL_VIOLATION, why)
            | Cause::PeerFault(code::PROTOCOL_VIOLATION, why)
                if why.contains("client sent Retry") =>
            {
                (client || !connected) && !clean && !self.engines[1]
            }
            // quinn-proto's client answers the server's close with one of its
            // own (RFC 9000, 10.2.2). By then a late copy of its first
            // packet has begun a new connection there, which gets it.
            Cause::PeerFault(code::NO_ERROR, _) if !client && !connected => {
                (self.restarts > 0 || idle) && !self.engines[0]
            }
            // The client acknowledged what a server sent before it started
            // over, or before its idle timeout ended a handshake that the
            // next Initial began again: the Initial keys come from the
            // client alone. Only the server's new connection finds it.
            Cause::Fault(code::PROTOCOL_VIOLATION, why) if !client && !connected => {
                (self.restarts > 0 || idle)
                    && (why.contains("unsent packet acked") || why == "ACK of an unsent packet")
            }
            Cause::PeerFault(code::PROTOCOL_VIOLATION, why) if client => {
                (self.restarts > 0 || idle)
                    && (why.contains("unsent packet acked") || why == "ACK of an unsent packet")
            }
            _ => false,
        };
        if !client && matches!(why, Cause::Fault(code::CONNECTION_REFUSED, _)) {
            self.gave_way.insert(k);
            // Nobody answers its client any more.
            self.quiet.remove(&k);
        }
        let when = if self.healed.is_some() { "good" } else { "bad" };
        let what = match &why {
            Cause::Local(_) => "Local".to_string(),
            Cause::Peer(_) => "Peer".to_string(),
            w => format!("{w:?}"),
        };
        *self
            .tally
            .entry(format!("{what} connected={connected} network={when}"))
            .or_default() += 1;
        if !fine {
            let all = self.report();
            panic!("connection {k} (client: {client}) lost: {why:?}{all}");
        }
        let app = self.sides[i].apps.get_mut(&c).unwrap();
        app.lost = Some(why);
        app.ready = true;
    }

    fn reader(&mut self, i: usize, c: usize, way: Way) {
        let mut script = self.script(way);
        if self.sides[i].apps[&c].clean {
            script.pauses = [Duration::ZERO; 3];
        }
        let r = Reader {
            way,
            script,
            off: 0,
            blocked: false,
            reset: None,
            ending: None,
            at: Duration::ZERO,
        };
        let app = self.sides[i].apps.get_mut(&c).unwrap();
        assert!(app.readers.insert(way.1, r).is_none(), "{way:?} twice");
    }

    fn writer(&mut self, i: usize, c: usize, way: Way) {
        let mut script = self.script(way);
        if self.sides[i].apps[&c].clean {
            script.pauses = [Duration::ZERO; 3];
        }
        if way.2 && !self.engines[0] && !self.sides[i].apps[&c].connected {
            // quinn-proto 0.11.19 does not send the FIN of an empty stream
            // again that it sent as early data in front of a Retry.
            script.total = script.total.max(1);
        }
        let halves = self.ledger.halves.entry(way).or_default();
        halves.push(Half::default());
        let w = Writer {
            way,
            half: halves.len() - 1,
            script,
            off: 0,
            ended: false,
            blocked: false,
            fate: None,
            at: Duration::ZERO,
            lingered: false,
        };
        let side = &mut self.sides[i];
        if script.priority != 0 {
            side.host.priority(c, way.1, script.priority);
        }
        let app = side.apps.get_mut(&c).unwrap();
        assert!(app.writers.insert(way.1, w).is_none(), "{way:?} twice");
    }

    // ---- what an application does

    fn act(&mut self, i: usize, c: usize) {
        let app = &self.sides[i].apps[&c];
        if app.lost.is_some() {
            if !app.released {
                self.sides[i].apps.get_mut(&c).unwrap().released = true;
                self.sides[i].host.release(c);
            }
            return;
        }
        let client = app.client;
        // Streams.
        while !self.sides[i].apps[&c].open_blocked {
            let app = &self.sides[i].apps[&c];
            let Some(d) = (0..2).find(|&d| app.opened[d] < app.want[d]) else {
                break;
            };
            // The other kind where one is held up.
            let mut opened = false;
            for d in [d, 1] {
                if self.sides[i].apps[&c].opened[d] == self.sides[i].apps[&c].want[d] {
                    continue;
                }
                let dir = [Dir::Bi, Dir::Uni][d];
                if let Some(id) = self.sides[i].host.open(c, dir) {
                    opened = true;
                    let app = self.sides[i].apps.get_mut(&c).unwrap();
                    app.opened[d] += 1;
                    let k = app.k;
                    let s = StreamId(id);
                    assert_eq!((s.dir(), s.index() + 1), (dir, app.opened[d]));
                    self.writer(i, c, (k, id, client));
                    if d == 0 {
                        self.reader(i, c, (k, id, !client));
                    }
                }
            }
            if !opened {
                self.sides[i].apps.get_mut(&c).unwrap().open_blocked = true;
            }
        }
        // Reading.
        let ids: Vec<u64> = self.sides[i].apps[&c]
            .readers
            .iter()
            .filter(|(_, r)| !r.blocked && r.ending.is_none())
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            self.read(i, c, id);
        }
        let ids: Vec<u64> = self.sides[i].apps[&c]
            .writers
            .iter()
            .filter(|(_, w)| !w.blocked && w.fate.is_none())
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            self.write(i, c, id);
        }
        if self.hard.is_some() {
            let app = self.sides[i].apps.get_mut(&c).unwrap();
            let writers = app.writers.values().filter(|w| w.fate.is_none());
            let readers = app.readers.values().filter(|r| r.ending.is_none());
            let pauses = writers.map(|w| w.at).chain(readers.map(|r| r.at));
            app.wake = pauses.filter(|t| *t > self.now).min();
        }
    }

    fn read(&mut self, i: usize, c: usize, id: u64) {
        let side = &mut self.sides[i];
        let r = side.apps.get_mut(&c).unwrap().readers.get_mut(&id).unwrap();
        if r.script.late && (self.healed.is_none() || self.held) {
            return;
        }
        let key = way_key(self.seed, r.way);
        while r.ending.is_none() && r.at <= self.now {
            if let Some((_, code)) = r.script.stop.filter(|s| r.off >= s.0) {
                self.ledger.stops.entry(r.way).or_default().push(code);
                side.host.stop(c, id, code);
                r.ending = Some(Ending::Stopped);
                break;
            }
            let halves = self.ledger.halves.get(&r.way);
            let known = |f: &dyn Fn(&Half) -> bool| halves.is_some_and(|h| h.iter().any(f));
            match side.host.read(c, id) {
                Got::Data(b) => {
                    for (n, b) in b.iter().enumerate() {
                        let at = r.off + n as u64;
                        assert_eq!(*b, content(key, at), "{:?} at {at}", r.way);
                    }
                    r.off += b.len() as u64;
                    assert!(
                        known(&|h| h.written >= r.off),
                        "{:?} has {} bytes, more than were written",
                        r.way,
                        r.off
                    );
                    if !r.script.pauses[2].is_zero() {
                        r.at = self.now + r.script.pauses[2];
                    }
                }
                Got::Blocked => {
                    if let Some(code) = r.reset {
                        panic!("{:?} was reset with {code} and waits", r.way);
                    }
                    r.blocked = true;
                    break;
                }
                Got::End => {
                    // The reset may have been read from the event alone.
                    assert_eq!(r.reset, None, "{:?} ends though it was reset", r.way);
                    assert!(
                        known(&|h| h.fin && h.written == r.off),
                        "{:?} ends after {} bytes: {halves:?}",
                        r.way,
                        r.off
                    );
                    r.ending = Some(Ending::Read);
                }
                Got::Reset(code) => {
                    assert!(
                        known(&|h| h.reset == Some(code)),
                        "{:?} reset with {code}: {halves:?}",
                        r.way
                    );
                    r.ending = Some(Ending::Reset(code));
                }
                Got::Closed => panic!("{:?} is gone, unread", r.way),
            }
        }
    }

    fn write(&mut self, i: usize, c: usize, id: u64) {
        let side = &mut self.sides[i];
        let w = side.apps.get_mut(&c).unwrap().writers.get_mut(&id).unwrap();
        let key = way_key(self.seed, w.way);
        let half = &mut self.ledger.halves.get_mut(&w.way).unwrap()[w.half];
        while w.fate.is_none() && !w.blocked && (w.at <= self.now || w.ended) {
            if w.ended {
                match side.host.heard(c, id) {
                    Heard::All => {
                        w.fate = Some(match w.script.end {
                            End::Fin => Fate::Acknowledged,
                            End::Reset(_) => Fate::Reset,
                        });
                    }
                    Heard::Stopped(_) if matches!(w.script.end, End::Reset(_)) => {
                        w.fate = Some(Fate::Reset);
                    }
                    Heard::Stopped(code) => w.fate = Some(Fate::Stopped(code)),
                    Heard::NotYet => w.blocked = true,
                }
                continue;
            }
            if w.off >= w.script.total {
                if !w.lingered && !w.script.pauses[1].is_zero() {
                    w.lingered = true;
                    w.at = self.now + w.script.pauses[1];
                    continue;
                }
                w.ended = true;
                match w.script.end {
                    End::Fin => {
                        half.fin = true;
                        side.host.finish(c, id);
                    }
                    End::Reset(code) => {
                        half.reset = Some(code);
                        side.host.reset(c, id, code);
                    }
                }
                continue;
            }
            let n = (w.script.chunk as u64).min(w.script.total - w.off);
            let data: Vec<u8> = (w.off..w.off + n).map(|at| content(key, at)).collect();
            match side.host.write(c, id, &data) {
                Wrote::Took(n) => {
                    w.off += n as u64;
                    half.written = w.off;
                    if !w.script.pauses[0].is_zero() {
                        w.at = self.now + w.script.pauses[0];
                    }
                }
                Wrote::Blocked => w.blocked = true,
                Wrote::Stopped(code) => {
                    w.fate = Some(Fate::Stopped(code));
                    side.host.finish(c, id);
                }
                Wrote::Closed => panic!("{:?} takes no more after {}", w.way, w.off),
            }
        }
    }

    fn close(&mut self, i: usize, c: usize, code: u64) {
        let now = self.clock(i);
        let side = &mut self.sides[i];
        let app = side.apps.get_mut(&c).unwrap();
        if app.lost.is_some() {
            return;
        }
        trace!(self, "{} {c} closes with {code}", ["client", "server"][i]);
        self.ledger
            .closes
            .entry((app.k, app.client))
            .or_default()
            .push(code);
        app.lost = Some(Cause::Local(code));
        app.ready = true;
        side.host.close(c, now, code);
    }

    // ---- trouble

    fn trouble(&mut self) {
        let what = self.rng.below(100);
        match what {
            0..=24 => {
                let i = self.rng.below(2) as usize;
                self.paths[i] = Path::random(&mut self.rng);
                if self.rng.chance(500) {
                    self.paths[1 - i] = Path::random(&mut self.rng);
                }
                trace!(self, "paths {:?}", self.paths);
            }
            25..=30 => {
                let i = self.rng.below(2) as usize;
                let long = self
                    .rng
                    .spread(Duration::from_millis(1), Duration::from_secs(60));
                self.sides[i].paused = Some(self.now + long);
                trace!(self, "host {i} stops for {long:?}");
            }
            31..=34 => {
                let i = self.rng.below(2) as usize;
                let by = self
                    .rng
                    .spread(Duration::from_millis(1), Duration::from_secs(60));
                self.sides[i].ahead += by;
                trace!(self, "clock {i} jumps {by:?}");
            }
            35..=42 => {
                // The client gets another port, or another address, and
                // the old one may go on working for a while.
                self.moves += 1;
                let old = self.client_at;
                self.addresses.push(old);
                let back = self.rng.chance(200) && !self.old_addresses.is_empty();
                self.client_at = if back {
                    self.rng.pick(&self.old_addresses)
                } else if self.rng.chance(500) {
                    SocketAddr::new(old.ip(), 50_000 + self.moves as u16)
                } else {
                    SocketAddr::from(([198, 51, 100, self.moves as u8], 50_000))
                };
                if self.rng.chance(500) {
                    self.old_addresses.push(old);
                } else {
                    self.old_addresses.clear();
                }
                let told = self.rng.chance(500);
                trace!(self, "the client is at {}, told: {told}", self.client_at);
                if told {
                    let now = self.clock(0);
                    self.sides[0].host.moved(now);
                    self.wake(0);
                }
            }
            43..=49 if self.next_k < 20 => {
                self.connect();
                self.wake(0);
            }
            50 | 51 if self.restarts < 4 => {
                self.restarts += 1;
                if self.rng.chance(500) {
                    // It does not know its tickets either.
                    self.server_config = server_tls(self.rng.chance(700));
                }
                if self.rng.chance(300) {
                    self.reset_secret += 1;
                }
                trace!(self, "the server starts over, key {}", self.reset_secret);
                self.sides[1].host = host(
                    self.engines[1],
                    &self.sides[1].limits,
                    Some(self.server_config.clone()),
                    None,
                    self.reset_secret,
                );
                self.sides[1].apps.clear();
                self.sides[1].inbox.clear();
            }
            52..=57 => {
                // Datagrams from before, some from elsewhere.
                for _ in 0..self.rng.range(1, 20) {
                    if self.seen.is_empty() {
                        break;
                    }
                    let at = self.rng.below(self.seen.len() as u64) as usize;
                    let mut w = self.seen[at].clone();
                    if self.rng.chance(200) {
                        w.from = stranger(self.rng.next());
                    }
                    self.inject(w);
                }
            }
            58..=60 => {
                // Noise, some of it with the start of something real.
                let to_server = self.rng.chance(500);
                let n = self.rng.range(1, 1452) as usize;
                let mut data: Vec<u8> = (0..n).map(|_| self.rng.next() as u8).collect();
                if let Some(w) = self.seen.back().filter(|_| self.rng.chance(500)) {
                    let n = self.rng.below(30).min(w.data.len() as u64).min(n as u64);
                    data[..n as usize].copy_from_slice(&w.data[..n as usize]);
                }
                let server: SocketAddr = SERVER.parse().unwrap();
                let w = if to_server {
                    let from = if self.rng.chance(500) {
                        self.client_at
                    } else {
                        stranger(self.rng.next())
                    };
                    Wire {
                        from,
                        to: server,
                        data,
                        ecn: None,
                    }
                } else {
                    Wire {
                        from: server,
                        to: self.client_at,
                        data,
                        ecn: None,
                    }
                };
                self.inject(w);
            }
            _ => {
                let i = self.rng.below(2) as usize;
                let cs: Vec<usize> = self.sides[i].apps.keys().copied().collect();
                if !cs.is_empty() {
                    let c = self.rng.pick(&cs);
                    self.meddle(i, c, what);
                }
            }
        }
    }

    /// What a harder run does besides.
    fn hard_trouble(&mut self) {
        let h = self.hard.as_mut().unwrap();
        let rng = &mut h.rng;
        let ms = Duration::from_millis;
        let i = rng.below(2) as usize;
        if h.lossy && rng.chance(500) {
            for p in &mut self.paths {
                let delay = rng.spread(ms(5), ms(300));
                *p = Path::good(delay, 1500);
                p.jitter = delay * rng.range(0, 3) as u32;
                p.loss = rng.range(100, 500);
            }
            trace!(self, "lossy paths {:?}", self.paths);
            return;
        }
        let what = rng.below(100);
        match what {
            // Nothing arrives, one way or both.
            0..=19 => {
                let until = self.now + rng.spread(ms(20), ms(20_000));
                h.out[i] = until;
                if rng.chance(200) {
                    h.out[1 - i] = until;
                }
                trace!(
                    self,
                    "nothing arrives: {:?}",
                    self.hard.as_ref().unwrap().out
                );
            }
            // The next few are lost.
            20..=34 => {
                h.next[i] = rng.range(1, 6);
                trace!(
                    self,
                    "the next {} of {i} are lost",
                    self.hard.as_ref().unwrap().next[i]
                );
            }
            // Small ones are.
            35..=42 => {
                let than = rng.pick(&[45, 60, 100, 600]);
                h.small[i] = (than, self.now + rng.spread(ms(20), ms(10_000)));
                trace!(
                    self,
                    "small ones are lost: {:?}",
                    self.hard.as_ref().unwrap().small
                );
            }
            43..=50 => {
                let mtu = rng.pick(&[1200, 1210, 1300, 1400, 1452, 1500]);
                self.paths[i].mtu = mtu;
                if rng.chance(700) {
                    self.paths[1 - i].mtu = mtu;
                }
                trace!(self, "path {i} carries {mtu}");
            }
            51..=56 => {
                let by = rng.pick(&[1, 2, 5, 20, 100]);
                let p = &mut self.paths[i];
                p.delay = if rng.chance(500) {
                    p.delay * by
                } else {
                    p.delay / by
                };
                p.delay = p.delay.clamp(Duration::from_micros(10), ms(2_000));
                trace!(self, "path {i} takes {:?}", self.paths[i].delay);
            }
            // A clock stands still, and goes on from there or catches up.
            57..=62 => {
                let long = rng.spread(ms(1), ms(5_000));
                let clock = self.clock(i) - self.base;
                let behind = self.hard.as_mut().unwrap().rng.chance(500);
                let s = &mut self.sides[i];
                if s.stopped.is_none() {
                    s.stopped = Some((clock, self.now + long));
                    if behind {
                        // Never back.
                        s.ahead = s.ahead.saturating_sub(long);
                    }
                }
                trace!(self, "clock {i} stands still for {long:?}, behind {behind}");
            }
            63..=65 => {
                let tick = rng.pick(&[ms(1), ms(4), ms(16), ms(100)]);
                if self.sides[i].tick.is_zero() {
                    self.sides[i].tick = tick;
                    // Never back.
                    self.sides[i].ahead += tick;
                }
                trace!(self, "clock {i} goes by {tick:?}");
            }
            // Back and forth.
            66..=77 => {
                let every = rng.spread(Duration::from_micros(100), ms(500));
                let times = rng.range(1, 24);
                let (told, keeps) = (rng.pick(&[0, 500, 1000]), rng.chance(700));
                self.moves += 1;
                let here = self.client_at;
                let there = if rng.chance(500) {
                    SocketAddr::new(here.ip(), 50_000 + self.moves as u16)
                } else {
                    SocketAddr::from(([198, 51, 100, self.moves as u8], 50_000))
                };
                self.addresses.extend([here, there]);
                self.old_addresses.clear();
                if keeps {
                    self.old_addresses.extend([here, there]);
                }
                for n in 0..times {
                    self.client_at = [there, here][(n % 2) as usize];
                    let told = self.hard.as_mut().unwrap().rng.chance(told);
                    trace!(self, "the client is at {}, told: {told}", self.client_at);
                    if told {
                        let now = self.clock(0);
                        self.sides[0].host.moved(now);
                        self.wake(0);
                    }
                    self.until(self.now + every);
                }
            }
            // Connections that come and go.
            78..=85 => {
                for _ in 0..rng.range(1, 6) {
                    if self.next_k >= 40 {
                        break;
                    }
                    let k = self.connect();
                    self.wake(0);
                    let rng = &mut self.hard.as_mut().unwrap().rng;
                    let after = rng.spread(Duration::from_micros(10), ms(1_000));
                    let (i, close) = (rng.below(2) as usize, rng.chance(700));
                    self.until(self.now + after);
                    let of = self.sides[i].apps.iter().find(|(_, a)| a.k == k);
                    if let Some(c) = of.map(|(c, _)| *c).filter(|_| close) {
                        self.close(i, c, u64::from(k) + 7);
                        self.wake(i);
                    }
                }
            }
            // New keys, again and again.
            86..=91 => {
                for _ in 0..rng.range(2, 12) {
                    let cs: Vec<usize> = self.sides[i].apps.keys().copied().collect();
                    for c in cs {
                        if self.sides[i].apps.contains_key(&c) {
                            self.meddle(i, c, 84);
                        }
                    }
                    let rng = &mut self.hard.as_mut().unwrap().rng;
                    let wait = rng.spread(Duration::from_micros(10), ms(300));
                    self.until(self.now + wait);
                }
            }
            _ => {
                self.paths = [
                    Path::good(rng.spread(Duration::from_micros(50), ms(200)), 1500),
                    Path::good(rng.spread(Duration::from_micros(50), ms(200)), 1500),
                ];
                trace!(self, "good paths");
            }
        }
    }

    /// The streams that are read end though others are left unread, as long
    /// as those leave room in the connection's window.
    fn finish_held(&mut self, bound: Duration) {
        while !self.held_up().is_empty() {
            if self.now >= bound || !self.step(bound) {
                self.excuse();
                let left = self.held_up();
                if !left.is_empty() {
                    panic!("{left:?} wait for streams nobody reads: {}", self.report());
                }
            }
        }
        trace!(self, "the late readers read");
        self.held = false;
        for i in 0..2 {
            for a in self.sides[i].apps.values_mut() {
                a.ready = true;
            }
            self.run(i);
        }
    }

    /// Streams still open that nothing holds up but the engines.
    fn held_up(&mut self) -> Vec<Way> {
        let mut ways = Vec::new();
        for k in self.unfinished() {
            let ends = [0, 1].map(|i| {
                let mut apps = self.sides[i].apps.values();
                apps.find(|a| a.k == k && a.connected)
            });
            let [Some(client), Some(server)] = ends else {
                continue;
            };
            let apps = [client, server];
            // A stream of both directions needs room in both: its other end
            // may not know of it yet.
            let room = [0, 1].iter().all(|&i| {
                let limits = &self.sides[i].limits;
                let unread = |r: &&Reader| r.ending.is_none() && r.script.late;
                let held = apps[i].readers.values().filter(unread);
                let held: u64 = held.map(|r| r.script.total.min(limits.stream_window)).sum();
                // (With a byte of room each round trip takes a byte, and
                // quinn-proto holds back up to an eighth.)
                let window = limits.conn_window;
                let least = if self.engines[i] { 0 } else { window / 8 };
                held + least.max(50) <= window
            });
            for r in apps
                .iter()
                .filter(|_| room)
                .flat_map(|a| a.readers.values())
            {
                if r.ending.is_none() && !r.script.late {
                    ways.push(r.way);
                }
            }
        }
        ways
    }

    fn inject(&mut self, wire: Wire) {
        self.seq += 1;
        let at = self.now
            + self
                .rng
                .spread(Duration::from_micros(1), Duration::from_millis(100));
        self.net.push(Queued {
            at,
            seq: self.seq,
            wire,
        });
    }

    /// Something an application does out of the blue.
    fn meddle(&mut self, i: usize, c: usize, what: u64) {
        let app = &self.sides[i].apps[&c];
        if app.lost.is_some() {
            return;
        }
        let writers: Vec<u64> = app
            .writers
            .iter()
            .filter(|(_, w)| w.fate.is_none())
            .map(|(id, _)| *id)
            .collect();
        let readers: Vec<u64> = app
            .readers
            .iter()
            .filter(|(_, r)| r.ending.is_none())
            .map(|(id, _)| *id)
            .collect();
        let (k, client) = (app.k, app.client);
        match what {
            61..=68 if !writers.is_empty() => {
                // Reset, whatever is under way.
                let id = self.rng.pick(&writers);
                let code = self.rng.below(1 << 30);
                let side = &mut self.sides[i];
                let w = side.apps.get_mut(&c).unwrap().writers.get_mut(&id).unwrap();
                if side.host.heard(c, id) != Heard::NotYet {
                    return;
                }
                if matches!(w.script.end, End::Reset(_)) && w.ended {
                    return;
                }
                trace!(self, "{:?} is reset with {code}", w.way);
                w.script.end = End::Reset(code);
                w.ended = true;
                w.blocked = false;
                self.ledger.halves.get_mut(&w.way).unwrap()[w.half].reset = Some(code);
                side.host.reset(c, id, code);
            }
            69..=72 if !writers.is_empty() => {
                // Finished early.
                let id = self.rng.pick(&writers);
                let app = self.sides[i].apps.get_mut(&c).unwrap();
                let w = app.writers.get_mut(&id).unwrap();
                w.script.total = w.off.max(w.script.total.min(1));
                w.blocked = false;
            }
            73..=79 if !readers.is_empty() => {
                let id = self.rng.pick(&readers);
                let code = self.rng.below(1 << 30);
                let app = self.sides[i].apps.get_mut(&c).unwrap();
                let r = app.readers.get_mut(&id).unwrap();
                r.script.stop = Some((0, code));
                r.script.late = false;
                r.blocked = false;
            }
            80..=83 if !writers.is_empty() => {
                let id = self.rng.pick(&writers);
                let p = self.rng.range(0, 20) as i32 - 10;
                self.sides[i].host.priority(c, id, p);
            }
            84..=87 => {
                // quinn-proto 0.11.19 takes any packet of the new phase for
                // the peer's word that it has the new keys, one of an update
                // of the peer's own too, and updates again; RFC 9001 (6.1)
                // has it wait for an ACK.
                let other = &mut self.sides[1 - i];
                let peer = other.apps.iter().find(|(_, a)| a.k == k && a.connected);
                let follows = peer.is_some_and(|(o, _)| other.host.follows_keys(*o));
                if follows || self.engines[i] {
                    self.sides[i].host.update_keys(c);
                }
            }
            88..=95 => {
                for _ in 0..self.rng.range(1, 10) {
                    let n = self.next_datagram;
                    self.next_datagram += 1;
                    let mut d = n.to_le_bytes().to_vec();
                    d.extend((0..self.rng.below(1300)).map(|at| content(n, at)));
                    self.ledger.datagrams.insert(n, (k, client));
                    self.sides[i].host.send_datagram(c, d);
                }
            }
            96 | 97 => {
                let code = self.rng.below(1 << 30);
                self.close(i, c, code);
            }
            _ => {}
        }
        if let Some(app) = self.sides[i].apps.get_mut(&c) {
            app.ready = true;
        }
        self.wake(i);
    }

    /// The host runs again now, unless it is stopped.
    fn wake(&mut self, i: usize) {
        if self.sides[i].paused.is_none() {
            self.run(i);
        }
    }

    // ---- time

    /// The next thing that happens, up to `until`; `false` once nothing
    /// does before that.
    fn step(&mut self, until: Duration) -> bool {
        self.steps += 1;
        let mut next = until;
        if let Some(q) = self.net.peek() {
            next = next.min(q.at);
        }
        let mut due = [None; 2];
        for (i, due) in due.iter_mut().enumerate() {
            if self.sides[i].stopped.is_some_and(|(_, t)| t <= self.now) {
                self.sides[i].stopped = None;
            }
            if let Some(t) = self.sides[i].paused {
                *due = Some(t);
            } else {
                let deadline = self.sides[i].host.deadline();
                let timer = deadline.map(|t| self.when(i, t));
                let apps = self.sides[i].apps.values();
                let app = apps
                    .clone()
                    .filter(|a| a.ready)
                    .filter_map(|a| a.run_at)
                    .chain(apps.filter(|a| a.lost.is_none()).filter_map(|a| a.wake));
                *due = app.chain(timer).min();
            }
            next = next.min(due.unwrap_or(until));
        }
        self.still = if next <= self.now { self.still + 1 } else { 0 };
        assert!(self.still < 100_000, "never rests: {}", self.report());
        self.now = self.now.max(next);
        if next == until {
            return false;
        }
        let mut runs = [false; 2];
        for (i, runs) in runs.iter_mut().enumerate() {
            if due[i].is_some_and(|t| t <= self.now) {
                self.sides[i].paused = None;
                *runs = true;
            }
        }
        while self.net.peek().is_some_and(|q| q.at <= self.now) {
            let w = self.net.pop().unwrap().wire;
            let i = if w.to == SERVER.parse().unwrap() {
                1
            } else if w.to == self.client_at || self.old_addresses.contains(&w.to) {
                0
            } else {
                trace!(self, "{} bytes to {}, where nobody is", w.data.len(), w.to);
                continue;
            };
            let s = &mut self.sides[i];
            // A socket's buffer.
            if s.inbox.len() < 200 {
                s.inbox.push_back(w);
            }
            runs[i] |= s.paused.is_none();
        }
        for (i, runs) in runs.into_iter().enumerate() {
            if runs {
                if self.sides[i].stopped.is_some_and(|(_, t)| t <= self.now) {
                    self.sides[i].stopped = None;
                }
                self.run(i);
            }
        }
        true
    }

    fn until(&mut self, t: Duration) {
        while self.step(t) {}
    }

    /// The other end of a connection.
    fn other(&self, i: usize, k: u32) -> Option<&App> {
        // The newest: a copy of the first packet may have made another.
        let mut of = self.sides[1 - i].apps.values().filter(|a| a.k == k);
        of.clone().find(|a| a.connected).or(of.next_back())
    }

    /// Both sides tell the same of how each stream `app` wrote ended.
    fn agree(&self, app: &App, other: &App) {
        for w in app.writers.values() {
            let Some(r) = other.readers.get(&w.way.1) else {
                panic!("{:?} never came", w.way);
            };
            let (fate, ending) = (w.fate.as_ref().unwrap(), r.ending.as_ref().unwrap());
            // Reset after the FIN, and read to its end before that came
            // (RFC 9000, 3.2).
            let late = self.ledger.halves[&w.way][w.half].fin;
            let fine = matches!(
                (fate, ending),
                (Fate::Acknowledged, Ending::Read)
                    | (Fate::Reset, Ending::Reset(_))
                    | (_, Ending::Stopped)
            ) || late && matches!((fate, ending), (Fate::Reset, Ending::Read));
            assert!(fine, "{:?}: written {fate:?}, read {ending:?}", w.way);
        }
    }

    /// Connections with both ends alive that have something left to do.
    fn unfinished(&mut self) -> Vec<u32> {
        let mut ks = Vec::new();
        let mut done = Vec::new();
        for app in self.sides[0].apps.values() {
            if app.lost.is_some() || self.done.contains(&app.k) || self.stuck.contains(&app.k) {
                continue;
            }
            let Some(other) = self.other(0, app.k) else {
                if app.clean {
                    ks.push(app.k);
                }
                continue;
            };
            // (A copy of the first packet makes a server's connection anew
            // once the server started over; nobody goes on with it.)
            let unlike = (app.moves, app.restarts) != (self.moves, self.restarts);
            if other.lost.is_some() || !other.connected && unlike {
                continue;
            }
            if app.done(other) && other.done(app) {
                done.push(app.k);
            } else {
                ks.push(app.k);
            }
        }
        self.done.extend(done);
        ks
    }

    fn report(&mut self) -> String {
        let mut s = String::new();
        for i in 0..2 {
            let clock = self.clock(i);
            let side = &mut self.sides[i];
            for (c, a) in &side.apps {
                s += &format!(
                    "\n{} {c}: connection {} connected={} lost={:?} opened {:?} of {:?}, accepted {:?}, now {clock:?}\n  {}",
                    ["client", "server"][i],
                    a.k,
                    a.connected,
                    a.lost,
                    a.opened,
                    a.want,
                    a.accepted,
                    side.host.describe(*c),
                );
                for w in a.writers.values().filter(|w| w.fate.is_none()) {
                    s += &format!("\n  {w:?}");
                }
                for r in a.readers.values().filter(|r| r.ending.is_none()) {
                    s += &format!("\n  {r:?}");
                }
            }
        }
        s
    }

    fn play(&mut self) {
        trace!(self, "engines {:?}", self.engines);
        for i in 0..2 {
            trace!(self, "{:?}", self.sides[i].limits);
        }
        if self.rng.chance(700) {
            self.paths = [Path::random(&mut self.rng), Path::random(&mut self.rng)];
        }
        for _ in 0..self.rng.range(1, 4) {
            self.connect();
        }
        self.run(0);
        let end = self
            .rng
            .spread(Duration::from_millis(100), Duration::from_secs(100));
        let every = self
            .rng
            .spread(Duration::from_millis(1), Duration::from_secs(5))
            .max(end / 200);
        while self.now < end {
            let wait = self.rng.spread(Duration::from_micros(10), every * 2);
            self.until((self.now + wait).min(end));
            if self.hard.as_mut().is_some_and(|h| h.rng.chance(600)) {
                self.hard_trouble();
            } else {
                self.trouble();
            }
        }
        self.heal();
    }

    /// The network is good from here on: what is still open ends, new
    /// connections work, and nothing is left.
    fn heal(&mut self) {
        let mtu = self.rng.pick(&[1200, 1300, 1500]);
        let delay = self
            .rng
            .spread(Duration::from_micros(50), Duration::from_millis(100));
        self.paths = [Path::good(delay, mtu), Path::good(delay, mtu)];
        self.healed = Some(self.now);
        // A client that does not know that it moved, and has nothing to
        // say, is still where the server last heard from it.
        self.old_addresses = self.addresses.clone();
        trace!(self, "the network is good: {delay:?}, {mtu}");
        if let Some(h) = &mut self.hard {
            (h.out, h.next, h.small) = Default::default();
            self.held = true;
        }
        for i in 0..2 {
            // The clock is good too, and does not go back.
            if let Some((at, _)) = self.sides[i].stopped.take() {
                let ahead = at.saturating_sub(self.now);
                self.sides[i].ahead = self.sides[i].ahead.max(ahead);
            }
            self.sides[i].tick = Duration::ZERO;
            self.sides[i].paused = None;
            for a in self.sides[i].apps.values_mut() {
                a.ready = true;
                a.run_at = None;
            }
            self.run(i);
        }
        if self.held {
            self.finish_held(self.now + Duration::from_secs(3600));
        }
        // The backoff of a probe timeout may be as long as the trouble was.
        let bound = self.now + Duration::from_secs(1200);
        self.finish_by(bound);
        // New ones.
        for _ in 0..2 {
            let k = self.connect();
            self.quiet.insert(k, (self.now, Duration::ZERO));
        }
        self.run(0);
        // (Among those from before may be some whose handshake ended late.)
        let most = if self.hard.is_some() { 1200 } else { 300 };
        self.finish_by(self.now + Duration::from_secs(most));
        // Nothing was lost but MTU probes: no side ever waited for longer than
        // the other's delayed ACK takes.
        let native = self.sides.iter().zip(self.engines);
        let ack = native.map(|(s, native)| match native {
            true => s.limits.max_ack_delay,
            false => Duration::from_millis(25),
        });
        let most = 2 * delay + ack.max().unwrap() + Duration::from_millis(2);
        for (k, (_, long)) in &self.quiet {
            assert!(
                *long <= most,
                "connection {k} said nothing for {long:?}, a round trip takes {:?}",
                2 * delay
            );
        }
        // At rest: what is left is quiet, and says little.
        // What was lost on the way there is sent again after a probe timeout,
        // of a round trip that may be the bad network's (seed 201243).
        self.until(self.now + Duration::from_secs(5));
        let bound = self.now + Duration::from_secs(60);
        while self.now < bound && self.sides.iter_mut().any(|s| s.host.under_way()) {
            self.until((self.now + Duration::from_secs(1)).min(bound));
        }
        let mut pairs = Vec::new();
        for (c, app) in &self.sides[0].apps {
            // (One that is not connected came from a copy of the first
            // packet, after the real one ended.)
            let mut others = self.sides[1].apps.iter();
            let Some((o, other)) = others.find(|(_, a)| a.k == app.k && a.connected) else {
                continue;
            };
            if app.lost.is_none() && other.lost.is_none() && self.done.contains(&app.k) {
                pairs.push((*c, *o));
            }
        }
        for (c, o) in pairs {
            let quiet = self.sides[0].host.check_quiet(c);
            if let Err(e) = quiet.and_then(|()| self.sides[1].host.check_quiet(o)) {
                // What such a server still owes its client never comes, be
                // it the end of a stream that nobody waits for (seed 20942).
                let Some(why) = self.sides[1].host.stuck(o) else {
                    panic!("{e}");
                };
                *self.tally.entry(format!("{why}, at rest")).or_default() += 1;
            }
            let (c, o) = (&self.sides[0].apps[&c], &self.sides[1].apps[&o]);
            self.agree(c, o);
            self.agree(o, c);
        }
        let asked = |s: &Sim| s.sides.iter().map(|s| s.host.challenges()).sum::<u64>();
        let (before, conns) = (self.packets, self.next_k as u64 + 1);
        let asked_before = asked(self);
        let done = self.done.len();
        // (One may have come late: its client asked and asked. It is counted
        // here too, as it may be over, idle, before the rest is.)
        let late = !self.unfinished().is_empty();
        let rest = Duration::from_secs(60);
        self.until(self.now + rest);
        // (With each challenge of quinn-proto's an answer, an ACK of it and
        // new connection IDs.)
        let excused = 5 * asked(self).saturating_sub(asked_before);
        let said = (self.packets - before).saturating_sub(excused);
        // A keep-alive and its ACK each way, and a few for the like of new
        // connection IDs.
        let every = self
            .sides
            .iter()
            .filter_map(|s| {
                [s.limits.keep_alive, s.limits.cid_life]
                    .into_iter()
                    .flatten()
                    .min()
            })
            .min()
            .map_or(1.0, |t| rest.as_secs_f64() / t.as_secs_f64());
        let most = conns * (60 + (every * 12.0) as u64);
        let late = late || !self.unfinished().is_empty() || self.done.len() > done;
        trace!(self, "at rest {said} datagrams of {most}, {conns} {every}");
        assert!(
            said <= most || late,
            "{said} datagrams at rest, {most} at most: {}",
            self.report()
        );
        // All closed, from one side or both.
        for i in 0..2 {
            for c in self.sides[i].apps.keys().copied().collect::<Vec<_>>() {
                let k = self.sides[i].apps[&c].k;
                // A server that started over with another key cannot tell its
                // clients so, and without an idle timeout a client whose
                // peer is gone asks for ever.
                let idle = self.sides.iter().any(|s| !s.limits.idle.is_zero());
                let alone = self.other(i, k).is_none()
                    || self.reset_secret > 1
                    || !idle && !self.done.contains(&k);
                if alone || i == 1 || self.rng.chance(700) {
                    self.close(i, c, u64::from(k) + 1);
                }
            }
            self.run(i);
        }
        // Three probe timeouts, of a round trip that a stop of a minute was in.
        let bound = self.now + Duration::from_secs(3000);
        while self.sides.iter().any(|s| s.host.live() > 0) {
            assert!(
                self.now < bound && self.step(bound),
                "connections left: {}",
                self.report()
            );
        }
        for s in &self.sides {
            s.host.check_empty();
        }
    }

    /// Notes the connections that a fault of quinn-proto's holds up.
    fn excuse(&mut self) {
        for (i, k) in self.unfinished().into_iter().flat_map(|k| [(0, k), (1, k)]) {
            let side = &mut self.sides[i];
            let of: Vec<usize> = side
                .apps
                .iter()
                .filter(|(_, a)| a.k == k)
                .map(|(c, _)| *c)
                .collect();
            for why in of.into_iter().filter_map(|c| side.host.stuck(c)) {
                self.stuck.insert(k);
                *self.tally.entry(why.into()).or_default() += 1;
            }
        }
    }

    fn finish_by(&mut self, bound: Duration) {
        loop {
            let left = self.unfinished();
            if left.is_empty() {
                return;
            }
            if self.now >= bound || !self.step(bound) {
                self.excuse();
                let left = self.unfinished();
                if !left.is_empty() {
                    panic!("{left:?} do not end: {}", self.report());
                }
            }
        }
    }
}

// ------------------------------------------------------------------ tests

fn number(name: &str) -> Option<u64> {
    std::env::var(name).ok()?.parse().ok()
}

/// What a run came to.
#[derive(Default)]
struct Ran {
    /// It ended before its time, over [`KNOWN`].
    cut_short: bool,
    steps: u64,
    packets: u64,
    tally: BTreeMap<String, u64>,
}

/// An assertion of quinn-proto 0.11.19 that fails in debug builds in a
/// server whose client's address changed (`connection/mod.rs`, 1836): the
/// new path has nothing in flight, and the timer that goes off is the old
/// one's. [`Conn`](crate::proto) sends a PING there, which sets the timer
/// again. It cannot where the client's first packet from the new address
/// came in one datagram behind one of the handshake: quinn-proto counts that
/// datagram for the old path, and then it may send nothing on the new one
/// until more comes. About 3 runs in 2,000 end so. Without the assertion
/// the probe is asked of a packet number space without keys and nothing
/// comes of it: `--config
/// 'profile.dev.package.quinn-proto.debug-assertions=false'` lets these runs
/// go on. Any other panic in quinn-proto is a failure.
const KNOWN: &str = "assertion failed: !self.peer_completed_address_validation()";

fn run(seed: u64, trace: bool, hard: bool) -> Result<Ran, String> {
    let r = std::panic::catch_unwind(|| {
        let mut sim = Sim::new(seed, trace, hard);
        sim.play();
        Ran {
            cut_short: false,
            steps: sim.steps,
            packets: sim.packets,
            tally: sim.tally,
        }
    });
    BYTES.with(|b| b.set(None));
    r.or_else(|e| {
        let what = e
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_default();
        if what == KNOWN && !engines(seed)[1] {
            Ok(Ran {
                cut_short: true,
                ..Ran::default()
            })
        } else {
            Err(what)
        }
    })
}

#[test]
fn whatever_the_network_does_every_stream_ends_as_it_should() {
    play(number("GIONG_TORTURE_HARD") == Some(1));
}

/// The same with what [`Hard`] adds.
#[test]
fn on_harder_ground_every_stream_ends_as_it_should() {
    play(true);
}

fn play(hard: bool) {
    if let Some(seed) = number("GIONG_TORTURE_SEED") {
        let ran = run(seed, number("GIONG_TORTURE_TRACE") == Some(1), hard).unwrap();
        println!(
            "{} steps, {} datagrams, {:?}",
            ran.steps, ran.packets, ran.tally
        );
        return;
    }
    let from = number("GIONG_TORTURE_FROM").unwrap_or(0);
    let runs = number("GIONG_TORTURE_RUNS");
    let mut failed = Vec::new();
    // Runs that went to their end, and those that were cut short: the next
    // seed takes the place of one.
    let (mut whole, mut cut_short) = (0, 0);
    let (mut steps, mut packets) = (0, 0);
    let mut tally: BTreeMap<String, u64> = BTreeMap::new();
    for seed in from.. {
        if whole == runs.unwrap_or(24) {
            break;
        }
        match run(seed, false, hard) {
            Ok(ran) if ran.cut_short => cut_short += 1,
            Ok(ran) => {
                whole += 1;
                steps += ran.steps;
                packets += ran.packets;
                for (what, n) in ran.tally {
                    *tally.entry(what).or_default() += n;
                }
            }
            Err(e) => {
                whole += 1;
                let line = e.lines().next().unwrap_or_default().to_string();
                println!("GIONG_TORTURE_SEED={seed}: {line}");
                failed.push(seed);
            }
        }
        if runs.is_some() && seed % 500 == 499 {
            println!(
                "up to {seed}: {steps} steps, {packets} datagrams, {} failed, {cut_short} cut short",
                failed.len()
            );
        }
    }
    println!("{steps} steps, {packets} datagrams, {cut_short} runs cut short, {tally:#?}");
    assert!(
        failed.is_empty(),
        "{} seeds failed: {failed:?} (GIONG_TORTURE_SEED=.. GIONG_TORTURE_TRACE=1 replays one{})",
        failed.len(),
        if hard {
            ", with GIONG_TORTURE_HARD=1"
        } else {
            ""
        }
    );
}

#[test]
fn a_seed_does_the_same_again() {
    for seed in 20..24 {
        let ends = [0, 1].map(|_| match run(seed, false, false) {
            Ok(r) => (r.steps, r.packets, format!("{:?}", r.tally)),
            Err(e) => (0, 0, e.lines().next().unwrap_or_default().to_string()),
        });
        assert_eq!(ends[0], ends[1], "seed {seed}");
    }
}
