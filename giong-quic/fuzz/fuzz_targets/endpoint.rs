//! A server endpoint taking datagrams from several addresses: clients'
//! real handshakes, those datagrams damaged on the way, and datagrams made
//! up whole; connections forgotten and the endpoint closed. Never panic,
//! and never answer an address with more than three times what came from
//! it in one datagram (no amplification without a connection).
//!
//! Every byte is an operation, some followed by their arguments.
#![no_main]

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use giong_quic::native::conn::Config;
use giong_quic::native::endpoint::{Endpoint, EndpointConfig, Received};
use giong_quic::rustls;
use libfuzzer_sys::fuzz_target;

const CERT: &[u8] = include_bytes!("../certs/localhost.der");
const KEY: &[u8] = include_bytes!("../certs/localhost.key.der");

#[allow(deprecated)] // *ring* alone: a peer without post-quantum groups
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
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert).unwrap();
    let mut client = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    client.alpn_protocols = vec![b"giong".to_vec()];
    (Arc::new(server), Arc::new(client))
}

struct Ops<'a>(&'a [u8]);

impl Ops<'_> {
    fn byte(&mut self) -> u8 {
        let (&b, rest) = self.0.split_first().unwrap_or((&0, &[]));
        self.0 = rest;
        b
    }

    fn bytes(&mut self, n: usize) -> &[u8] {
        let n = n.min(self.0.len());
        let (b, rest) = self.0.split_at(n);
        self.0 = rest;
        b
    }
}

fn addr(i: u8) -> SocketAddr {
    SocketAddr::from(([10, 0, 0, i % 4], 40_000 + u16::from(i % 4)))
}

const SERVER: &str = "10.0.1.1:443";

fuzz_target!(|data: &[u8]| {
    let (sc, cc) = configs();
    let mut ops = Ops(data);
    let mode = ops.byte();
    let mut config = EndpointConfig::new(Config::default(), Some(sc.into()), 1);
    config.retry_above = usize::from(mode & 3);
    config.max_unaccepted = usize::from(mode >> 2 & 7);
    let mut server = Endpoint::new(config);
    let mut client = Endpoint::new(EndpointConfig::new(Config::default(), None, 2));
    let server_at: SocketAddr = SERVER.parse().unwrap();
    let mut now = Instant::now();
    // Datagrams from the clients on their way, with the client's address.
    let mut wire: Vec<(Vec<u8>, SocketAddr)> = Vec::new();
    let mut out = vec![0; 65536];
    let mut buf = vec![0; 65536];
    for _ in 0..512 {
        if ops.0.is_empty() {
            break;
        }
        let op = ops.byte();
        let from = addr(op >> 4);
        match op & 15 {
            0 => {
                if client.slots().count() < 4 {
                    let _ =
                        client.connect(now, cc.clone(), "localhost".try_into().unwrap(), server_at);
                }
            }
            1..=4 => {
                // The clients send; each datagram waits on the wire.
                for slot in client.slots().collect::<Vec<_>>() {
                    while let Some(t) = client.poll_transmit(slot, now, &mut buf) {
                        if wire.len() < 64 {
                            wire.push((buf[..t.len].to_vec(), from));
                        }
                    }
                }
            }
            5..=8 => {
                // The next datagram reaches the server, damaged or not; what
                // the server sends goes back to the clients.
                if wire.is_empty() {
                    continue;
                }
                let (mut d, at) = wire.remove(0);
                if op & 15 == 8 && !d.is_empty() {
                    let i = usize::from(ops.byte()) % d.len();
                    d[i] ^= ops.byte() | 1;
                }
                deliver(
                    &mut server,
                    &mut client,
                    now,
                    at,
                    &mut d,
                    &mut out,
                    &mut buf,
                );
            }
            9 | 10 => {
                let n = usize::from(ops.byte()) * 8;
                let mut d = ops.bytes(n).to_vec();
                if op & 15 == 10 && !d.is_empty() {
                    // Big enough to look like an Initial.
                    d.resize(1200, 0);
                }
                deliver(
                    &mut server,
                    &mut client,
                    now,
                    from,
                    &mut d,
                    &mut out,
                    &mut buf,
                );
            }
            11 => {
                now += Duration::from_millis(u64::from(ops.byte()) * 10);
                for ep in [&mut server, &mut client] {
                    for s in ep.slots().collect::<Vec<_>>() {
                        ep.conn(s).on_timeout(now);
                    }
                }
            }
            12 => {
                let pick = usize::from(ops.byte());
                let slots: Vec<usize> = server.slots().collect();
                if !slots.is_empty() {
                    server.remove(slots[pick % slots.len()]);
                }
            }
            13 => {
                let pick = usize::from(ops.byte());
                let slots: Vec<usize> = server.slots().collect();
                if !slots.is_empty() {
                    server.accepted(slots[pick % slots.len()]);
                }
            }
            14 => server.close(),
            _ => {
                for ep in [&mut server, &mut client] {
                    for s in ep.slots().collect::<Vec<_>>() {
                        while ep.poll_event(s).is_some() {}
                    }
                }
            }
        }
    }
});

fn deliver(
    server: &mut Endpoint,
    client: &mut Endpoint,
    now: Instant,
    from: SocketAddr,
    d: &mut [u8],
    out: &mut [u8],
    buf: &mut [u8],
) {
    let len = d.len();
    let server_at: SocketAddr = SERVER.parse().unwrap();
    match server.handle(now, from, d, None, out) {
        Received::Answer(n) => {
            assert!(n <= 3 * len, "an answer of {n} bytes to {len}");
            let mut a = out[..n].to_vec();
            client.handle(now, server_at, &mut a, None, buf);
        }
        Received::Conn(_) | Received::New(_) | Received::Dropped => {}
    }
    for slot in server.slots().collect::<Vec<_>>() {
        while let Some(t) = server.poll_transmit(slot, now, out) {
            let mut a = out[..t.len].to_vec();
            client.handle(now, server_at, &mut a, None, buf);
        }
    }
}
