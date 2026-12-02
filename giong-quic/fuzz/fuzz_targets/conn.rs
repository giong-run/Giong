//! The native connection between two of our endpoints, with a hostile
//! network and a hostile peer in between: datagrams dropped, reordered,
//! duplicated, corrupted or made up, frames of the fuzzer's choosing handed
//! in as if they came in authenticated packets (`Connection::fuzz_frames`,
//! past the AEAD a fuzzer cannot forge), the clock moved, and the
//! application opening, writing, reading, resetting, stopping and closing,
//! updating keys, sending datagrams and issuing connection IDs; stateless
//! resets forged with the ends' own reset key; the client's address
//! changing (with or without its knowing) and datagrams forwarded from
//! elsewhere. Never panic, never loop, and never send a datagram larger than allowed.
//!
//! The first byte is the mode: bit 0, the handshake completes cleanly
//! before the fuzzer's operations (else they start from the client's first
//! flight); bit 1, a warm-up connection with the same configurations runs
//! first, so that the TLS session is resumed (with whatever tickets the
//! operations left in the client's cache), and bit 2 lets its handshake
//! complete cleanly before them; bits 3 and 4 pick the path MTU (1,500,
//! 1,200, 1,300 or 1,400 bytes). Every later byte is an
//! operation, some followed by their arguments; 0xff ends the warm-up's.
#![no_main]

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use giong_quic::native::cid::ConnectionId;
use giong_quic::native::conn::{Closed, Config, Connection, Event};
use giong_quic::native::packet;
use giong_quic::native::recovery::EcnCodepoint;
use giong_quic::native::space::SpaceId;
use giong_quic::native::stream::{Dir, StreamId};
use giong_quic::native::token::ResetKey;
use giong_quic::rustls;
use libfuzzer_sys::fuzz_target;

/// A self-signed certificate for `localhost`, valid until 2126, made for
/// this target only (the key protects nothing).
const CERT: &[u8] = include_bytes!("../certs/localhost.der");
const KEY: &[u8] = include_bytes!("../certs/localhost.key.der");

/// The secret both ends derive their stateless reset tokens from.
const RESET_SECRET: [u8; 32] = [0x5e; 32];

/// At most this many datagrams wait in each direction.
const QUEUE: usize = 256;

/// Fresh configurations for each run, so that a run never depends on the
/// TLS sessions an earlier one left in a cache (libFuzzer needs every input
/// to replay alike); the warm-up connection makes resumption part of a run.
fn configs() -> (Arc<rustls::ServerConfig>, Arc<rustls::ClientConfig>) {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cert = rustls::pki_types::CertificateDer::from(CERT.to_vec());
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(KEY.to_vec());
    let mut server = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.clone()], key.into())
        .unwrap();
    server.alpn_protocols = vec![b"giong".to_vec()];
    // A warm-up connection's ticket lets the next one send 0-RTT data.
    server.max_early_data_size = u32::MAX;
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert).unwrap();
    let mut client = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    client.alpn_protocols = vec![b"giong".to_vec()];
    client.enable_early_data = true;
    (Arc::new(server), Arc::new(client))
}

fn config() -> Config {
    Config {
        stream_window: 16 * 1024,
        conn_window: 64 * 1024,
        max_streams_bidi: 4,
        max_streams_uni: 4,
        // Key updates within a run, on top of those asked for.
        key_update_after: Some(40),
        datagram_frame_size: Some(1200),
        datagram_buffer: 8 * 1024,
        // Fixed, so that the network can forge stateless resets.
        reset_key: Some(Arc::new(ResetKey::new(&RESET_SECRET))),
        ..Config::default()
    }
}

struct Ops<'a>(&'a [u8]);

impl Ops<'_> {
    fn byte(&mut self) -> u8 {
        let (&b, rest) = self.0.split_first().unwrap_or((&0, &[]));
        self.0 = rest;
        b
    }

    fn u16(&mut self) -> u16 {
        u16::from_le_bytes([self.byte(), self.byte()])
    }

    fn bytes(&mut self, n: usize) -> &[u8] {
        let n = n.min(self.0.len());
        let (b, rest) = self.0.split_at(n);
        self.0 = rest;
        b
    }
}

struct End {
    c: Connection,
    /// Datagrams on their way to this end, with their ECN codepoints and
    /// where they come from.
    inbox: VecDeque<(Vec<u8>, Option<EcnCodepoint>, SocketAddr)>,
    /// Streams this end opened or accepted.
    streams: Vec<StreamId>,
}

struct Net {
    ends: [End; 2],
    now: Instant,
    /// The largest datagram the path carries: larger ones vanish, as path
    /// MTU discovery's probes do on a narrow path.
    path_mtu: usize,
    /// The ends' addresses: the client's moves.
    at: [SocketAddr; 2],
}

impl Net {
    /// Everything each end has to send now, into the other's inbox.
    fn pump(&mut self) {
        let mut buf = [0; 1500];
        for i in 0..2 {
            for _ in 0..QUEUE {
                let Some(t) = self.ends[i].c.poll_transmit_to(self.now, &mut buf) else {
                    break;
                };
                let n = t.len;
                assert!(n <= config().max_mtu, "a datagram of {n} bytes");
                // To an address the other end left: gone.
                let there = !t.to.is_some_and(|to| to != self.at[1 - i]);
                let inbox = &mut self.ends[1 - i].inbox;
                if there && n <= self.path_mtu && inbox.len() < QUEUE {
                    inbox.push_back((buf[..n].to_vec(), t.ecn, self.at[i]));
                }
            }
        }
    }

    fn deliver(&mut self, i: usize) {
        if let Some((mut d, ecn, from)) = self.ends[i].inbox.pop_front() {
            self.ends[i].c.handle_from(self.now, from, &mut d, ecn);
        }
    }

    fn advance(&mut self, by: Duration) {
        self.now += by;
        for e in &mut self.ends {
            if e.c.next_timeout().is_some_and(|t| t <= self.now) {
                e.c.on_timeout(self.now);
            }
        }
    }

    /// Delivers until both inboxes stay empty, for at most `rounds`.
    fn settle(&mut self, rounds: usize) {
        for _ in 0..rounds {
            self.pump();
            if self.ends.iter().all(|e| e.inbox.is_empty()) {
                return;
            }
            while !self.ends[0].inbox.is_empty() || !self.ends[1].inbox.is_empty() {
                self.deliver(0);
                self.deliver(1);
            }
        }
    }

    fn app(&mut self, i: usize, ops: &mut Ops) {
        let e = &mut self.ends[i];
        while let Some(id) = e.c.accept_stream() {
            e.streams.push(id);
        }
        let op = ops.byte();
        let pick = usize::from(ops.byte());
        let id = (!e.streams.is_empty()).then(|| e.streams[pick % e.streams.len()]);
        match op % 12 {
            0 => {
                let dir = if pick & 1 == 0 { Dir::Bi } else { Dir::Uni };
                if let Some(id) = e.c.open(dir) {
                    e.streams.push(id);
                }
            }
            1 => {
                if let Some(id) = id {
                    let n = usize::from(ops.u16());
                    e.c.write(id, Bytes::from(vec![op; n]));
                }
            }
            2 => {
                if let Some(id) = id {
                    e.c.finish(id);
                }
            }
            3 => {
                if let Some(id) = id {
                    e.c.read(id, |_| {});
                    let _ = e.c.is_finished(id);
                }
            }
            4 => {
                if let Some(id) = id {
                    e.c.reset(id, u64::from(ops.byte()));
                }
            }
            5 => {
                if let Some(id) = id {
                    e.c.stop(id, u64::from(ops.byte()));
                }
            }
            6 => {
                if let Some(id) = id {
                    let _ = e.c.send_credit(id);
                }
            }
            7 => e.c.close(self.now, u64::from(ops.byte()), "fuzz"),
            8 => {
                let _ = e.c.initiate_key_update(self.now);
            }
            9 => {
                let n = usize::from(ops.u16() % 1500);
                let _ = e.c.send_datagram(Bytes::from(vec![op; n]));
                while e.c.recv_datagram().is_some() {}
            }
            10 => {
                // A spare ID, sometimes one it already has, or of the
                // wrong length.
                if e.c.cids_wanted() > 0 || pick & 0x80 != 0 {
                    let len = if pick & 0x40 != 0 { 4 } else { 8 };
                    let _ =
                        e.c.add_cid(ConnectionId::new(&[pick as u8; 8][..len]).unwrap());
                }
            }
            _ => {
                let _ = e.c.local_cids().count();
            }
        }
        while e.c.poll_event().is_some() {}
    }
}

impl Net {
    fn new(
        sc: &Arc<rustls::ServerConfig>,
        cc: &Arc<rustls::ClientConfig>,
        now: Instant,
        path_mtu: usize,
    ) -> Net {
        // The client's first Initial goes to [7; 8] from [1; 8]: the
        // server takes those as a listener would from the datagram.
        let client = Connection::connect(
            cc.clone(),
            config(),
            "localhost".try_into().unwrap(),
            ConnectionId::new(&[1; 8]).unwrap(),
            ConnectionId::new(&[7; 8]).unwrap(),
            now,
        )
        .unwrap();
        let server = Connection::accept(
            sc.clone(),
            config(),
            ConnectionId::new(&[2; 8]).unwrap(),
            ConnectionId::new(&[7; 8]).unwrap(),
            ConnectionId::new(&[1; 8]).unwrap(),
            now,
        )
        .unwrap();
        let end = |c| End {
            c,
            inbox: VecDeque::new(),
            streams: Vec::new(),
        };
        Net {
            ends: [end(client), end(server)],
            now,
            path_mtu,
            at: [
                SocketAddr::from(([10, 0, 0, 1], 40_000)),
                SocketAddr::from(([10, 0, 0, 2], 443)),
            ],
        }
    }

    /// The fuzzer's operations, until the input ends, a 0xff byte (the
    /// end of the warm-up connection's part) or 4096 of them.
    fn run(&mut self, ops: &mut Ops) {
        for _ in 0..4096 {
            if ops.0.is_empty() {
                return;
            }
            let op = ops.byte();
            if op == 0xff {
                return;
            }
            // Bit 7 picks the end: 0 the client, 1 the server.
            let i = usize::from(op >> 7);
            match op & 0x7f {
                0..=31 => self.deliver(i),
                32..=39 => {
                    self.ends[i].inbox.pop_front();
                }
                40..=47 => {
                    // Duplicated.
                    if let Some(d) = self.ends[i].inbox.front().cloned() {
                        self.ends[i].inbox.push_back(d);
                    }
                }
                52..=55 => {
                    // Remarked: CE, ECT(1), or bleached.
                    let ecn = EcnCodepoint::from_bits(ops.byte());
                    if let Some((mut d, _, from)) = self.ends[i].inbox.pop_front() {
                        self.ends[i].c.handle_from(self.now, from, &mut d, ecn);
                    }
                }
                48..=51 => {
                    // Reordered: the next datagram goes to the back.
                    if let Some(d) = self.ends[i].inbox.pop_front() {
                        self.ends[i].inbox.push_back(d);
                    }
                }
                56..=63 => {
                    // Corrupted on the way.
                    let at = usize::from(ops.u16());
                    let x = ops.byte() | 1;
                    if let Some((mut d, ecn, from)) = self.ends[i].inbox.pop_front() {
                        let n = d.len();
                        d[at % n] ^= x;
                        self.ends[i].c.handle_from(self.now, from, &mut d, ecn);
                    }
                }
                64..=71 => {
                    // Made up whole.
                    let n = usize::from(ops.u16() % 1500);
                    let mut d = ops.bytes(n).to_vec();
                    let from = self.at[1 - i];
                    self.ends[i].c.handle_from(self.now, from, &mut d, None);
                }
                72..=95 => {
                    // Frames of a hostile peer, in an authenticated packet.
                    let space = match ops.byte() % 8 {
                        0 => SpaceId::Initial,
                        1 => SpaceId::Handshake,
                        _ => SpaceId::Data,
                    };
                    let pn = u64::from(ops.u16());
                    let n = usize::from(ops.byte()) * 4;
                    let payload = ops.bytes(n).to_vec();
                    self.ends[i].c.fuzz_frames(self.now, space, pn, &payload);
                }
                108..=111 => {
                    // The client's address changes: a NAT rebinding (a new
                    // port) or a move to another network, which the client
                    // itself may know of and migrate for.
                    let b = ops.byte();
                    let ip = if b & 1 == 0 {
                        [10, 0, 0, 1]
                    } else {
                        [10, 0, b, 2]
                    };
                    self.at[0] = SocketAddr::from((ip, 40_000 + u16::from(b)));
                    if b & 2 != 0 {
                        let now = self.now;
                        let _ = self.ends[0].c.migrate(now);
                    }
                }
                112..=115 => {
                    // An on-path attacker forwards a copy of the next
                    // datagram from its own address, ahead of the original.
                    let b = ops.byte();
                    if let Some((d, ecn, _)) = self.ends[i].inbox.front() {
                        let mut d = d.clone();
                        let ecn = *ecn;
                        let from = SocketAddr::from(([198, 18, 0, b], 4433));
                        self.ends[i].c.handle_from(self.now, from, &mut d, ecn);
                    }
                }
                104..=107 => {
                    // A stateless reset from the other end's side, for one
                    // of its IDs (only the one in use may count) or for
                    // none.
                    let other = &self.ends[1 - i].c;
                    let ids: Vec<ConnectionId> = other.local_cids().copied().collect();
                    let pick = usize::from(ops.byte());
                    let token = match ids.get(pick % (ids.len() + 1)) {
                        Some(id) => ResetKey::new(&RESET_SECRET).token(id),
                        None => [pick as u8; 16],
                    };
                    let len = packet::MIN_STATELESS_RESET + usize::from(ops.byte() % 48);
                    let mut random = ops.bytes(len - 16).to_vec();
                    random.resize(len - 16, 0x40);
                    let mut d = vec![0; len];
                    if let Some(n) = packet::write_stateless_reset(&mut d, len, &token, &random) {
                        let from = self.at[1 - i];
                        self.ends[i]
                            .c
                            .handle_from(self.now, from, &mut d[..n], None);
                    }
                }
                96..=103 => {
                    let ms = u64::from(ops.byte()) * u64::from(ops.byte() % 64 + 1);
                    self.advance(Duration::from_millis(ms));
                }
                _ => self.app(i, ops),
            }
            self.pump();
        }
    }

    /// Whatever state the operations left: the network turns honest and
    /// the clock runs on, until both ends close or idle out.
    fn finish(&mut self) {
        for _ in 0..64 {
            self.settle(16);
            self.advance(Duration::from_millis(500));
        }
        self.advance(Duration::from_secs(120));
        self.settle(16);
    }
}

fuzz_target!(|data: &[u8]| {
    let (sc, cc) = configs();
    let mut ops = Ops(data);
    let mode = ops.byte();
    let now = Instant::now();
    // Bits 3 and 4: the path MTU.
    let path_mtu = [1500, 1200, 1300, 1400][usize::from(mode >> 3) & 3];
    if mode & 2 == 2 {
        // A warm-up connection first, run by the operations up to the
        // first 0xff, so that the next one resumes its TLS session (or
        // tries to, with whatever tickets the operations left).
        // Bit 2: its handshake completes cleanly first.
        let mut warm = Net::new(&sc, &cc, now, path_mtu);
        if mode & 4 == 4 {
            warm.settle(32);
        }
        warm.run(&mut ops);
        warm.finish();
    }
    let mut net = Net::new(&sc, &cc, now, path_mtu);
    if mode & 1 == 1 {
        net.settle(32);
        if !(net.ends[0].c.is_established() && net.ends[1].c.is_established()) {
            // Only a ticket the warm-up's hostile peer forged may stop it:
            // CRYPTO data handed in ahead of the server's NewSessionTicket
            // wins the overlap, the client derives the wrong PSK, and the
            // server refuses its binder with a TLS alert (a CRYPTO_ERROR).
            for e in &mut net.ends {
                let closed = std::iter::from_fn(|| e.c.poll_event()).find_map(|ev| match ev {
                    Event::Closed(Closed::Local { code, .. } | Closed::Peer { code, .. }) => {
                        Some(code)
                    }
                    _ => None,
                });
                assert!(
                    mode & 2 == 2 && closed.is_some_and(|c| (0x100..0x200).contains(&c)),
                    "handshake failed: {closed:?}"
                );
            }
        }
    }
    net.run(&mut ops);
    net.finish();
});
