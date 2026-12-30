//! Our connection against quinn-proto's, both ways, in memory: the first
//! interoperability check of the native engine (milestone 2). quinn-proto
//! is the referee here as it is in the fuzz targets; the QUIC interop
//! runner against quiche, ngtcp2 and msquic comes with milestone 6.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use quinn_proto as qp;

use super::cid::ConnectionId;
use super::conn::{Closed, Config, Connection, Event};
use super::packet;
use super::recovery::EcnCodepoint;
use super::stream::{Dir, StreamId};
use super::tls::tests::configs;
use super::token::ResetKey;

const OURS: &str = "127.0.0.1:5544";

pub(super) struct Quinn {
    ep: qp::Endpoint,
    conn: Option<(qp::ConnectionHandle, qp::Connection)>,
    /// Streams quinn accepted, with what it read from them.
    read: Vec<(qp::StreamId, Vec<u8>, bool)>,
    /// A server that answers a first Initial with a Retry.
    retry: bool,
    /// Where our datagrams come from, as quinn sees them.
    pub(super) peer: SocketAddr,
}

impl Quinn {
    pub(super) fn server(tls: &rustls::ServerConfig, seed: u8) -> Quinn {
        Self::server_with(tls, seed, qp::EndpointConfig::default())
    }

    fn server_with(tls: &rustls::ServerConfig, seed: u8, config: qp::EndpointConfig) -> Quinn {
        let crypto = qp::crypto::rustls::QuicServerConfig::try_from(tls.clone()).unwrap();
        let server = qp::ServerConfig::with_crypto(Arc::new(crypto));
        Quinn {
            ep: qp::Endpoint::new(
                Arc::new(config),
                Some(Arc::new(server)),
                false,
                Some([seed; 32]),
            ),
            conn: None,
            read: Vec::new(),
            retry: false,
            peer: OURS.parse().unwrap(),
        }
    }

    fn client(tls: &rustls::ClientConfig, now: Instant, seed: u8) -> Quinn {
        let crypto = qp::crypto::rustls::QuicClientConfig::try_from(tls.clone()).unwrap();
        Self::client_with(qp::ClientConfig::new(Arc::new(crypto)), now, seed)
    }

    /// A client with a configuration of the caller's: its clones share
    /// the tokens servers gave.
    fn client_with(config: qp::ClientConfig, now: Instant, seed: u8) -> Quinn {
        let mut ep = qp::Endpoint::new(
            Arc::new(qp::EndpointConfig::default()),
            None,
            false,
            Some([seed; 32]),
        );
        let conn = ep
            .connect(now, config, OURS.parse().unwrap(), "localhost")
            .unwrap();
        Quinn {
            ep,
            conn: Some(conn),
            read: Vec::new(),
            retry: false,
            peer: OURS.parse().unwrap(),
        }
    }

    /// A datagram from our side.
    pub(super) fn handle(&mut self, now: Instant, data: &[u8], replies: &mut Vec<Vec<u8>>) {
        self.handle_ecn(now, data, None, replies);
    }

    /// A datagram from our side, with the ECN codepoint it arrived with.
    fn handle_ecn(
        &mut self,
        now: Instant,
        data: &[u8],
        ecn: Option<EcnCodepoint>,
        replies: &mut Vec<Vec<u8>>,
    ) {
        let mut buf = Vec::new();
        let from = self.peer;
        let ecn = ecn.and_then(|e| qp::EcnCodepoint::from_bits(e.bits()));
        match self
            .ep
            .handle(now, from, None, ecn, BytesMut::from(data), &mut buf)
        {
            Some(qp::DatagramEvent::NewConnection(inc))
                if self.retry && !inc.remote_address_validated() =>
            {
                let mut b = Vec::new();
                let t = self.ep.retry(inc, &mut b).unwrap();
                replies.push(b[..t.size].to_vec());
            }
            Some(qp::DatagramEvent::NewConnection(inc)) => {
                let mut b = Vec::new();
                let c = self.ep.accept(inc, now, &mut b, None).unwrap();
                self.conn = Some(c);
            }
            Some(qp::DatagramEvent::ConnectionEvent(h, ev)) => {
                if let Some((ch, c)) = self.conn.as_mut() {
                    assert_eq!(*ch, h);
                    c.handle_event(ev);
                }
            }
            Some(qp::DatagramEvent::Response(t)) => replies.push(buf[..t.size].to_vec()),
            None => {}
        }
    }

    /// Datagrams quinn wants to send now.
    fn transmit(&mut self, now: Instant) -> Vec<Vec<u8>> {
        self.transmit_ecn(now).into_iter().map(|(d, _)| d).collect()
    }

    /// Datagrams quinn wants to send now, with their ECN codepoints.
    fn transmit_ecn(&mut self, now: Instant) -> Vec<(Vec<u8>, Option<EcnCodepoint>)> {
        self.transmit_to(now)
            .into_iter()
            .map(|(d, e, _)| (d, e))
            .collect()
    }

    /// Datagrams quinn wants to send now, with their ECN codepoints and
    /// destinations.
    pub(super) fn transmit_to(
        &mut self,
        now: Instant,
    ) -> Vec<(Vec<u8>, Option<EcnCodepoint>, SocketAddr)> {
        let mut out = Vec::new();
        let Some((h, c)) = self.conn.as_mut() else {
            return out;
        };
        if c.poll_timeout().is_some_and(|t| t <= now) {
            c.handle_timeout(now);
        }
        while let Some(ev) = c.poll_endpoint_events() {
            if let Some(cev) = self.ep.handle_event(*h, ev) {
                c.handle_event(cev);
            }
        }
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match c.poll_transmit(now, 1, &mut buf) {
                Some(t) => out.push((
                    buf[..t.size].to_vec(),
                    t.ecn.and_then(|e| EcnCodepoint::from_bits(e as u8)),
                    t.destination,
                )),
                None => break,
            }
        }
        out
    }

    pub(super) fn c(&mut self) -> &mut qp::Connection {
        &mut self.conn.as_mut().unwrap().1
    }

    /// Echo server: reads every stream quinn accepted; once one is
    /// finished, writes its bytes back and finishes it.
    fn echo(&mut self) {
        let Some((_, c)) = self.conn.as_mut() else {
            return;
        };
        while let Some(id) = c.streams().accept(qp::Dir::Bi) {
            self.read.push((id, Vec::new(), false));
        }
        for (id, data, done) in self.read.iter_mut() {
            if *done {
                continue;
            }
            let mut rs = c.recv_stream(*id);
            let Ok(mut chunks) = rs.read(true) else {
                continue;
            };
            let mut finished = false;
            loop {
                match chunks.next(usize::MAX) {
                    Ok(Some(chunk)) => data.extend_from_slice(&chunk.bytes),
                    Ok(None) => {
                        finished = true;
                        break;
                    }
                    Err(_) => break,
                }
            }
            let _ = chunks.finalize();
            if finished {
                *done = true;
                let reply = std::mem::take(data);
                let mut sent = 0;
                while sent < reply.len() {
                    match c.send_stream(*id).write(&reply[sent..]) {
                        Ok(n) if n > 0 => sent += n,
                        _ => break,
                    }
                }
                // What flow control held back is pushed by `pending`.
                *data = reply[sent..].to_vec();
                if data.is_empty() {
                    c.send_stream(*id).finish().unwrap();
                }
            }
        }
    }

    /// Writes what flow control held back in `echo`.
    fn pending(&mut self) {
        let Some((_, c)) = self.conn.as_mut() else {
            return;
        };
        for (id, data, done) in self.read.iter_mut() {
            if !*done || data.is_empty() {
                continue;
            }
            while !data.is_empty() {
                match c.send_stream(*id).write(data) {
                    Ok(n) if n > 0 => {
                        data.drain(..n);
                    }
                    _ => break,
                }
            }
            if data.is_empty() {
                c.send_stream(*id).finish().unwrap();
            }
        }
    }
}

/// Moves datagrams between our connection and quinn until both are quiet.
pub(super) fn run(
    ours: &mut Connection,
    quinn: &mut Quinn,
    now: &mut Instant,
    mut app: impl FnMut(&mut Connection, &mut Quinn),
) {
    let mut buf = vec![0; 65536];
    let mut quiet = 0;
    for _ in 0..200_000 {
        let mut moved = false;
        let mut to_ours = Vec::new();
        while let Some(n) = ours.poll_transmit(*now, &mut buf) {
            quinn.handle(*now, &buf[..n], &mut to_ours);
            moved = true;
        }
        to_ours.extend(quinn.transmit(*now));
        for mut d in to_ours {
            ours.handle(*now, &mut d);
            moved = true;
        }
        app(ours, quinn);
        if moved {
            quiet = 0;
        } else {
            quiet += 1;
            if quiet > 5 {
                return;
            }
            *now += Duration::from_millis(30);
            ours.on_timeout(*now);
        }
    }
    panic!("no quiet");
}

/// Like `run`, through a path that drops every `every`-th datagram each
/// way and passes ECN marks on, until `app` says it is done; timers fire
/// on virtual time.
fn run_lossy(
    ours: &mut Connection,
    quinn: &mut Quinn,
    now: &mut Instant,
    every: usize,
    mut app: impl FnMut(&mut Connection, &mut Quinn) -> bool,
) {
    let start = *now;
    let mut buf = vec![0; 65536];
    let mut n = [0usize; 2];
    let mut keep = |dir: usize| {
        n[dir] += 1;
        n[dir] % every != 0
    };
    loop {
        let mut moved = false;
        let mut to_ours = Vec::new();
        while let Some((len, ecn)) = ours.poll_transmit_ecn(*now, &mut buf) {
            moved = true;
            if keep(0) {
                let mut replies = Vec::new();
                quinn.handle_ecn(*now, &buf[..len], ecn, &mut replies);
                to_ours.extend(replies.into_iter().map(|d| (d, None)));
            }
        }
        for d in quinn.transmit_ecn(*now) {
            moved = true;
            if keep(1) {
                to_ours.push(d);
            }
        }
        for (mut d, ecn) in to_ours {
            ours.handle_ecn(*now, &mut d, ecn);
        }
        if app(ours, quinn) {
            return;
        }
        if !moved {
            let theirs = quinn.conn.as_mut().and_then(|(_, c)| c.poll_timeout());
            let t = [ours.next_timeout(), theirs]
                .into_iter()
                .flatten()
                .min()
                .expect("a timer");
            // quinn's pacer may ask for the very moment it is called at, as
            // no time passes on this path: a clock would have moved on.
            *now = (*now + Duration::from_nanos(1)).max(t);
            ours.on_timeout(*now);
        }
        assert!(*now - start < Duration::from_secs(600), "stuck");
    }
}

fn cid(b: u8) -> ConnectionId {
    ConnectionId::new(&[b; 8]).unwrap()
}

fn message() -> Vec<u8> {
    (0..1u32 << 20).map(|i| (i % 253) as u8).collect()
}

/// quinn-proto updates its keys after a random 10 to 1000 packets (to
/// exercise its peers' key update code): several seeds, several points.
const SEEDS: [u8; 4] = [1, 7, 42, 200];

#[test]
fn our_client_echoes_through_a_quinn_server() {
    let updates: u32 = SEEDS.into_iter().map(client_against_quinn).sum();
    assert!(updates > 0, "quinn never updated its keys");
}

#[test]
fn a_quinn_client_echoes_through_our_server() {
    let updates: u32 = SEEDS.into_iter().map(quinn_against_server).sum();
    assert!(updates > 0, "quinn never updated its keys");
}

/// Returns the key updates our side followed.
fn client_against_quinn(seed: u8) -> u32 {
    let (sc, cc) = configs();
    let mut now = Instant::now();
    let mut quinn = Quinn::server(&sc, seed);
    let mut ours = Connection::connect(
        cc,
        Config::default(),
        "localhost".try_into().unwrap(),
        cid(1),
        cid(7),
        now,
    )
    .unwrap();
    run(&mut ours, &mut quinn, &mut now, |_, _| {});
    assert!(ours.is_established(), "handshake with quinn");
    assert!(std::iter::from_fn(|| ours.poll_event()).any(|e| e == Event::Connected));
    assert!(!quinn.c().is_handshaking());

    let msg = message();
    let id = ours.open(Dir::Bi).unwrap();
    ours.write(id, Bytes::from(msg.clone()));
    ours.finish(id);
    let mut back = Vec::new();
    run(&mut ours, &mut quinn, &mut now, |o, q| {
        q.echo();
        q.pending();
        o.read(id, |b| back.extend_from_slice(b));
    });
    assert_eq!(back.len(), msg.len());
    assert!(back == msg);
    assert!(ours.is_finished(id));

    // Closing: quinn hears our application error.
    ours.close(now, 7, "done");
    run(&mut ours, &mut quinn, &mut now, |_, _| {});
    let mut closed = false;
    while let Some(ev) = quinn.c().poll() {
        if let qp::Event::ConnectionLost { reason } = ev {
            closed = matches!(reason, qp::ConnectionError::ApplicationClosed(ref c) if c.error_code == qp::VarInt::from_u32(7));
        }
    }
    assert!(closed, "quinn saw the close");
    ours.key_updates
}

fn quinn_against_server(seed: u8) -> u32 {
    let (sc, cc) = configs();
    let mut now = Instant::now();
    let mut quinn = Quinn::client(&cc, now, seed);
    let first = quinn.transmit(now);
    let h = packet::parse(&first[0], 8).unwrap();
    let mut ours = Connection::accept(
        sc,
        Config::default(),
        cid(2),
        ConnectionId::new(h.dcid).unwrap(),
        ConnectionId::new(h.scid).unwrap(),
        now,
    )
    .unwrap();
    for mut d in first {
        ours.handle(now, &mut d);
    }
    run(&mut ours, &mut quinn, &mut now, |_, _| {});
    assert!(ours.is_established());
    assert!(!quinn.c().is_handshaking());

    let msg = message();
    let qid = quinn.c().streams().open(qp::Dir::Bi).unwrap();
    let mut sent = 0;
    let mut at_ours = Vec::new();
    let mut echoed = false;
    let mut back = Vec::new();
    run(&mut ours, &mut quinn, &mut now, |o, q| {
        let c = q.c();
        while sent < msg.len() {
            match c.send_stream(qid).write(&msg[sent..]) {
                Ok(n) if n > 0 => sent += n,
                _ => break,
            }
        }
        if sent == msg.len() {
            let _ = c.send_stream(qid).finish();
        }
        let id = StreamId(0);
        while o.accept_stream().is_some() {}
        o.read(id, |b| at_ours.extend_from_slice(b));
        if !echoed && o.is_finished(id) && at_ours.len() == msg.len() {
            o.write(id, Bytes::from(at_ours.clone()));
            o.finish(id);
            echoed = true;
        }
        let mut rs = c.recv_stream(qid);
        if let Ok(mut chunks) = rs.read(true) {
            while let Ok(Some(chunk)) = chunks.next(usize::MAX) {
                back.extend_from_slice(&chunk.bytes);
            }
            let _ = chunks.finalize();
        };
    });
    assert_eq!(at_ours.len(), msg.len());
    assert!(at_ours == msg);
    assert_eq!(back.len(), msg.len());
    assert!(back == msg);
    ours.key_updates
}

/// The 1 MiB echo through a path that loses one datagram in ten each way:
/// our loss recovery against quinn-proto's, both ways.
#[test]
fn our_client_follows_a_quinn_retry() {
    let (sc, cc) = configs();
    let mut now = Instant::now();
    let mut quinn = Quinn::server(&sc, 9);
    quinn.retry = true;
    let mut ours = Connection::connect(
        cc,
        Config::default(),
        "localhost".try_into().unwrap(),
        cid(1),
        cid(7),
        now,
    )
    .unwrap();
    run(&mut ours, &mut quinn, &mut now, |_, _| {});
    assert!(
        ours.is_established(),
        "handshake with quinn after its Retry"
    );
    assert!(ours.retry_scid.is_some());
    echo_with_quinn(&mut ours, &mut quinn, &mut now);
}

#[test]
fn a_quinn_client_follows_our_retry() {
    let (sc, cc) = configs();
    let mut now = Instant::now();
    let mut quinn = Quinn::client(&cc, now, 11);
    let key = super::token::TokenKey::random();
    let peer = [127, 0, 0, 1, 0x15, 0xb8];
    // The first Initial: answered with a Retry.
    let first = quinn.transmit(now);
    let h = packet::parse(&first[0], 8).unwrap();
    let odcid = ConnectionId::new(h.dcid).unwrap();
    let token = key.retry_token(&peer, &odcid, 50);
    let mut retry = [0; 256];
    let r = packet::write_retry(&mut retry, h.scid, &cid(9), &odcid, &token).unwrap();
    let mut none = Vec::new();
    quinn.handle(now, &retry[..r], &mut none);
    // The second carries the token, to the Retry's Source Connection ID.
    let second = quinn.transmit(now);
    let h = packet::parse(&second[0], 8).unwrap();
    assert_eq!(h.dcid, &cid(9)[..]);
    let original = key.validate_retry(h.token, &peer, 51, 10).unwrap();
    assert_eq!(original, odcid);
    let mut ours = Connection::accept_retried(
        sc,
        Config::default(),
        cid(2),
        cid(9),
        ConnectionId::new(h.scid).unwrap(),
        original,
        now,
    )
    .unwrap();
    for mut d in second {
        ours.handle(now, &mut d);
    }
    run(&mut ours, &mut quinn, &mut now, |_, _| {});
    assert!(ours.is_established());
    assert!(
        !quinn.c().is_handshaking(),
        "quinn took our Retry's parameters"
    );
}

/// quinn keeps the token of our NEW_TOKEN frame and brings it back in the
/// Initial of its next connection, where it opens as ours.
#[test]
fn a_quinn_client_brings_our_token_back() {
    let (sc, cc) = configs();
    let crypto = qp::crypto::rustls::QuicClientConfig::try_from((*cc).clone()).unwrap();
    let config = qp::ClientConfig::new(Arc::new(crypto));
    let key = super::token::TokenKey::random();
    let log = super::token::TokenLog::default();
    let ip = [127, 0, 0, 1];
    let mut now = Instant::now();
    let connect = |seed: u8, now: &mut Instant, token: Option<&[u8]>| {
        let mut quinn = Quinn::client_with(config.clone(), *now, seed);
        let first = quinn.transmit(*now);
        let h = packet::parse(&first[0], 8).unwrap();
        assert_eq!(h.token, token.unwrap_or_default());
        let mut ours = Connection::accept(
            sc.clone(),
            Config::default(),
            cid(2),
            ConnectionId::new(h.dcid).unwrap(),
            ConnectionId::new(h.scid).unwrap(),
            *now,
        )
        .unwrap();
        if token.is_some() {
            assert!(key.validate_address(h.token, &ip, 51, 100, &log));
            ours.address_validated();
            assert!(ours.path_validated());
        }
        for mut d in first {
            ours.handle(*now, &mut d);
        }
        run(&mut ours, &mut quinn, now, |_, _| {});
        assert!(ours.is_established());
        assert!(!quinn.c().is_handshaking());
        (ours, quinn)
    };
    let (mut ours, mut quinn) = connect(31, &mut now, None);
    let token = key.address_token([9; 12], &ip, 50);
    ours.send_new_token(token.clone());
    run(&mut ours, &mut quinn, &mut now, |_, _| {});
    connect(32, &mut now, Some(&token));
    // quinn used it up: its third connection has none.
    connect(33, &mut now, None);
}

/// Our client takes the tokens of a quinn server's NEW_TOKEN frames, and
/// quinn reads the Initial that brings one back.
#[test]
fn our_client_takes_a_quinn_servers_tokens() {
    let (sc, cc) = configs();
    let mut now = Instant::now();
    let connect = |seed: u8, now: &mut Instant, token: Option<Vec<u8>>| {
        let crypto = qp::crypto::rustls::QuicServerConfig::try_from((*sc).clone()).unwrap();
        let mut server = qp::ServerConfig::with_crypto(Arc::new(crypto));
        let mut tokens = qp::ValidationTokenConfig::default();
        tokens.sent(2);
        server.validation_token_config(tokens);
        let mut quinn = Quinn {
            ep: qp::Endpoint::new(
                Arc::new(qp::EndpointConfig::default()),
                Some(Arc::new(server)),
                false,
                Some([seed; 32]),
            ),
            conn: None,
            read: Vec::new(),
            retry: false,
            peer: OURS.parse().unwrap(),
        };
        let mut ours = Connection::connect(
            cc.clone(),
            Config::default(),
            "localhost".try_into().unwrap(),
            cid(1),
            cid(7),
            *now,
        )
        .unwrap();
        if let Some(t) = token {
            ours.set_token(t);
        }
        let mut got = Vec::new();
        run(&mut ours, &mut quinn, now, |o, _| {
            while let Some(e) = o.poll_event() {
                if let Event::NewToken(t) = e {
                    got.push(t);
                }
            }
        });
        assert!(ours.is_established());
        got
    };
    let tokens = connect(41, &mut now, None);
    assert_eq!(tokens.len(), 2, "{tokens:?}");
    assert_ne!(tokens[0], tokens[1]);
    // quinn without its log takes no token back, and the handshake goes
    // on as with none.
    connect(42, &mut now, Some(tokens[0].clone()));
}

/// A 1 MiB echo through quinn's echo server.
fn echo_with_quinn(ours: &mut Connection, quinn: &mut Quinn, now: &mut Instant) {
    let msg = message();
    let id = ours.open(Dir::Bi).unwrap();
    ours.write(id, Bytes::from(msg.clone()));
    ours.finish(id);
    let mut back = Vec::new();
    run(ours, quinn, now, |o, q| {
        q.echo();
        q.pending();
        o.read(id, |b| back.extend_from_slice(b));
    });
    assert!(back == msg);
}

/// Configurations for early data.
fn early_configs() -> (rustls::ServerConfig, Arc<rustls::ClientConfig>) {
    let (sc, cc) = configs();
    let mut sc = (*sc).clone();
    sc.max_early_data_size = u32::MAX;
    let mut cc = (*cc).clone();
    cc.enable_early_data = true;
    (sc, Arc::new(cc))
}

#[test]
fn our_client_sends_early_data_to_quinn() {
    let (sc, cc) = early_configs();
    let mut now = Instant::now();
    let mut quinn = Quinn::server(&sc, 21);
    let connect = |now| {
        Connection::connect(
            cc.clone(),
            Config::default(),
            "localhost".try_into().unwrap(),
            cid(1),
            cid(7),
            now,
        )
        .unwrap()
    };
    // The first connection leaves a ticket.
    let mut ours = connect(now);
    assert!(!ours.has_0rtt());
    run(&mut ours, &mut quinn, &mut now, |_, _| {});
    assert!(ours.is_established());
    // The second sends its request in 0-RTT.
    let mut quinn = Quinn::server(&sc, 22);
    let mut ours = connect(now);
    assert!(ours.has_0rtt());
    let id = ours.open(Dir::Bi).unwrap();
    ours.write(id, Bytes::from_static(b"early request"));
    ours.finish(id);
    let mut back = Vec::new();
    // Whether quinn was still in its handshake when the stream came.
    let mut early_at_quinn = None;
    run(&mut ours, &mut quinn, &mut now, |o, q| {
        q.echo();
        if early_at_quinn.is_none() && !q.read.is_empty() {
            early_at_quinn = Some(q.c().is_handshaking());
        }
        q.pending();
        o.read(id, |b| back.extend_from_slice(b));
    });
    assert!(ours.accepted_0rtt());
    assert_eq!(early_at_quinn, Some(true), "quinn took the stream in 0-RTT");
    assert_eq!(back, b"early request");
}

#[test]
fn a_quinn_client_sends_early_data_to_us() {
    let (sc, cc) = early_configs();
    let sc = Arc::new(sc);
    let accept = |quinn: &mut Quinn, now| {
        let first = quinn.transmit(now);
        let h = packet::parse(&first[0], 8).unwrap();
        let mut ours = Connection::accept(
            sc.clone(),
            Config::default(),
            cid(2),
            ConnectionId::new(h.dcid).unwrap(),
            ConnectionId::new(h.scid).unwrap(),
            now,
        )
        .unwrap();
        for mut d in first {
            ours.handle(now, &mut d);
        }
        ours
    };
    let mut now = Instant::now();
    let mut quinn = Quinn::client(&cc, now, 23);
    let mut ours = accept(&mut quinn, now);
    run(&mut ours, &mut quinn, &mut now, |_, _| {});
    assert!(ours.is_established());
    // Again: quinn opens a stream before its first flight.
    let mut quinn = Quinn::client(&cc, now, 24);
    let c = quinn.c();
    assert!(c.has_0rtt(), "quinn resumes with early data");
    let qid = c.streams().open(qp::Dir::Bi).unwrap();
    c.send_stream(qid).write(b"early hello").unwrap();
    c.send_stream(qid).finish().unwrap();
    let mut ours = accept(&mut quinn, now);
    assert!(ours.has_0rtt());
    // The first flight brought the stream; answered at once.
    let id = StreamId(0);
    let mut got = Vec::new();
    let mut answered = false;
    run(&mut ours, &mut quinn, &mut now, |o, _| {
        while o.accept_stream().is_some() {}
        o.read(id, |b| got.extend_from_slice(b));
        if !answered && o.is_finished(id) {
            o.write(id, Bytes::from_static(b"hi"));
            o.finish(id);
            answered = true;
        }
    });
    assert_eq!(got, b"early hello");
    assert!(answered);
    assert!(quinn.c().accepted_0rtt());
}
/// giong-quic's server moves from quinn-proto to our engine and keeps its
/// session tickets: what a quinn client that had 0-RTT from it does next.
///
/// First that connection: the client keeps a ticket and what the server
/// said in its transport parameters.
fn quinn_leaves_a_ticket(sc: &rustls::ServerConfig, cc: &rustls::ClientConfig, seed: u8) {
    let mut now = Instant::now();
    let mut server = Quinn::server(sc, seed.wrapping_add(100));
    let crypto = qp::crypto::rustls::QuicServerConfig::try_from(sc.clone()).unwrap();
    let mut config = qp::ServerConfig::with_crypto(Arc::new(crypto));
    let transport = crate::config::TransportConfig::default();
    config.transport_config(Arc::new(transport.to_proto()));
    server.ep.set_server_config(Some(Arc::new(config)));
    let mut client = Quinn::client(cc, now, seed);
    for _ in 0..50 {
        for d in client.transmit(now) {
            server.handle(now, &d, &mut Vec::new());
        }
        for d in server.transmit(now) {
            client.handle(now, &d, &mut Vec::new());
        }
        now += Duration::from_millis(5);
    }
    assert!(!client.c().is_handshaking());
}

/// It took the ticket, and its 0-RTT is within what the new engine
/// allows: were that less than what the ticket remembers, the connection
/// would fail (RFC 9000, 7.4.1).
#[test]
fn a_quinn_client_keeps_its_early_data_across_the_switch() {
    use super::endpoint::{Endpoint, EndpointConfig, Received};

    // quinn advertises grease_quic_bit (RFC 9287), and its clients that
    // come back clear the bit in half of their Initials.
    let mut cleared = 0;
    for seed in 0..12u8 {
        let (sc, cc) = early_configs();
        quinn_leaves_a_ticket(&sc, &cc, seed);
        let start = Instant::now();
        let mut now = start;
        let mut client = Quinn::client(&cc, now, seed);
        assert!(client.c().has_0rtt());
        let id = client.c().streams().open(qp::Dir::Bi).unwrap();
        client.c().send_stream(id).write(b"early hello").unwrap();
        client.c().send_stream(id).finish().unwrap();
        let config = crate::config::TransportConfig::default().to_native();
        let mut server = Endpoint::new(EndpointConfig::new(config, Some(Arc::new(sc).into()), 1));
        let from: SocketAddr = "127.0.0.1:7000".parse().unwrap();
        let mut out = vec![0; 65536];
        let mut got = Vec::new();
        while client.c().is_handshaking() || got.is_empty() {
            for mut d in client.transmit(now) {
                cleared += usize::from(d[0] & 0xc0 == 0x80);
                let r = server.handle(now, from, &mut d, None, &mut out);
                assert_ne!(r, Received::Dropped, "seed {seed}: {:#x}", d[0]);
            }
            let s = server.slots().next().expect("a connection");
            while let Some(t) = server.poll_transmit(s, now, &mut out) {
                client.handle(now, &out[..t.len], &mut Vec::new());
            }
            let conn = server.conn(s);
            while conn.accept_stream().is_some() {}
            conn.read(StreamId(0), |b| got.extend_from_slice(b));
            while let Some(ev) = client.c().poll() {
                assert!(!matches!(ev, qp::Event::ConnectionLost { .. }), "{ev:?}");
            }
            assert!(now - start < Duration::from_millis(200), "seed {seed}");
            now += Duration::from_millis(5);
        }
        assert_eq!(got, b"early hello");
        assert!(client.c().accepted_0rtt(), "seed {seed}");
    }
    assert!(cleared > 0, "no client cleared the bit");
}

#[test]
fn datagrams_go_both_ways_with_quinn() {
    let (sc, cc) = configs();
    let mut now = Instant::now();
    let mut quinn = Quinn::server(&sc, 31);
    let config = Config {
        datagram_frame_size: Some(65_535),
        ..Config::default()
    };
    let mut ours = Connection::connect(
        cc,
        config,
        "localhost".try_into().unwrap(),
        cid(1),
        cid(7),
        now,
    )
    .unwrap();
    run(&mut ours, &mut quinn, &mut now, |_, _| {});
    assert!(ours.is_established());
    for i in 0..5u8 {
        ours.send_datagram(Bytes::from(vec![i; 900])).unwrap();
    }
    quinn
        .c()
        .datagrams()
        .send(Bytes::from_static(b"from quinn"), false)
        .unwrap();
    run(&mut ours, &mut quinn, &mut now, |_, _| {});
    let at_quinn: Vec<Bytes> = std::iter::from_fn(|| quinn.c().datagrams().recv()).collect();
    assert_eq!(at_quinn.len(), 5);
    assert!(at_quinn
        .iter()
        .enumerate()
        .all(|(i, d)| d[..] == [i as u8; 900][..]));
    assert_eq!(ours.recv_datagram().as_deref(), Some(&b"from quinn"[..]));
}

/// Connection IDs both ways, and quinn's stateless reset closing our
/// client once the quinn endpoint has forgotten the connection.
#[test]
fn our_client_takes_quinn_ids_and_its_stateless_reset() {
    let (sc, cc) = configs();
    let mut now = Instant::now();
    // IDs any endpoint with the same keys takes as its own (the default
    // ones carry a per-endpoint hash).
    let mut ec = qp::EndpointConfig::default();
    ec.cid_generator(|| Box::new(qp::RandomConnectionIdGenerator::new(8)));
    let mut quinn = Quinn::server_with(&sc, 41, ec);
    let mut ours = Connection::connect(
        cc,
        Config::default(),
        "localhost".try_into().unwrap(),
        cid(1),
        cid(7),
        now,
    )
    .unwrap();
    run(&mut ours, &mut quinn, &mut now, |_, _| {});
    assert!(ours.is_established());
    // quinn fills our limit of 5.
    assert_eq!(ours.remote_cid_count(), 5);
    let wanted = ours.cids_wanted();
    assert!(wanted > 0);
    for b in 0..wanted as u8 {
        assert!(ours.add_cid(cid(30 + b)));
    }
    run(&mut ours, &mut quinn, &mut now, |_, _| {});
    // At least once each: probes may repeat them.
    assert!(quinn.c().stats().frame_rx.new_connection_id >= wanted as u64);
    assert!(ours.is_established());
    while ours.poll_event().is_some() {}
    // A new endpoint with the same keys, as after a restart: our next
    // packet draws a reset.
    let config = Arc::new(quinn.ep.config().clone());
    quinn.ep = qp::Endpoint::new(config, None, false, None);
    quinn.conn = None;
    let id = ours.open(Dir::Bi).unwrap();
    ours.write(id, Bytes::from_static(b"anyone there?"));
    run(&mut ours, &mut quinn, &mut now, |_, _| {});
    assert_eq!(ours.poll_event(), Some(Event::Closed(Closed::Reset)));
}

/// Our server's IDs and reset tokens, as a quinn client takes them.
#[test]
fn a_quinn_client_takes_our_ids_and_our_stateless_reset() {
    let (sc, cc) = configs();
    let mut now = Instant::now();
    let mut quinn = Quinn::client(&cc, now, 43);
    let first = quinn.transmit(now);
    let h = packet::parse(&first[0], 8).unwrap();
    let key = Arc::new(ResetKey::random());
    let config = Config {
        reset_key: Some(key.clone()),
        ..Config::default()
    };
    let mut ours = Connection::accept(
        sc,
        config,
        cid(2),
        ConnectionId::new(h.dcid).unwrap(),
        ConnectionId::new(h.scid).unwrap(),
        now,
    )
    .unwrap();
    for mut d in first {
        ours.handle(now, &mut d);
    }
    run(&mut ours, &mut quinn, &mut now, |_, _| {});
    assert!(ours.is_established());
    let wanted = ours.cids_wanted();
    assert!(wanted > 0);
    for b in 0..wanted as u8 {
        assert!(ours.add_cid(cid(20 + b)));
    }
    run(&mut ours, &mut quinn, &mut now, |_, _| {});
    // At least once each: a probe on this run's 30 ms steps (past our
    // PTO, before quinn's delayed ACK) may repeat them.
    assert!(quinn.c().stats().frame_rx.new_connection_id >= wanted as u64);
    // The reset our endpoint would send for a packet to cid(2) once it
    // forgot the connection.
    let mut reset = [0; 43];
    let n =
        packet::write_stateless_reset(&mut reset, 43, &key.token(&cid(2)), &[0x33; 64]).unwrap();
    let mut replies = Vec::new();
    quinn.handle(now, &reset[..n], &mut replies);
    let mut lost = None;
    while let Some(e) = quinn.c().poll() {
        if let qp::Event::ConnectionLost { reason } = e {
            lost = Some(reason);
        }
    }
    assert_eq!(lost, Some(qp::ConnectionError::Reset));
}

/// Moves datagrams with addresses until `app` says it is done: ours come
/// to quinn from `quinn.peer`, and reach it only if sent to `quinn_at`
/// (when ours is the server); quinn's reach ours only if sent to
/// `quinn.peer`, from `quinn_at`. Timers fire on virtual time.
fn run_at(
    ours: &mut Connection,
    quinn: &mut Quinn,
    now: &mut Instant,
    mut quinn_at: impl FnMut() -> SocketAddr,
    mut app: impl FnMut(&mut Connection, &mut Quinn, Instant) -> bool,
) {
    let start = *now;
    let mut buf = vec![0; 65536];
    let server = !ours.is_client();
    loop {
        let mut moved = false;
        let mut to_ours = Vec::new();
        while let Some(t) = ours.poll_transmit_to(*now, &mut buf) {
            moved = true;
            if !server || t.to == Some(quinn_at()) {
                let mut replies = Vec::new();
                quinn.handle_ecn(*now, &buf[..t.len], t.ecn, &mut replies);
                to_ours.extend(replies.into_iter().map(|d| (d, None)));
            }
        }
        for (d, ecn, to) in quinn.transmit_to(*now) {
            moved = true;
            if server || to == quinn.peer {
                to_ours.push((d, ecn));
            }
        }
        for (mut d, ecn) in to_ours {
            ours.handle_from(*now, quinn_at(), &mut d, ecn);
        }
        if app(ours, quinn, *now) {
            return;
        }
        if !moved {
            let theirs = quinn.conn.as_mut().and_then(|(_, c)| c.poll_timeout());
            let t = [ours.next_timeout(), theirs]
                .into_iter()
                .flatten()
                .min()
                .expect("a timer");
            *now = (*now).max(t);
            ours.on_timeout(*now);
        }
        assert!(*now - start < Duration::from_secs(60), "stuck");
    }
}

/// Our client moves to a new address halfway through an upload; quinn's
/// server follows it and validates the path, and ours validates its own.
#[test]
fn our_client_moves_and_a_quinn_server_follows() {
    let (sc, cc) = configs();
    let mut now = Instant::now();
    let mut quinn = Quinn::server(&sc, 51);
    let server_at: SocketAddr = "192.0.2.1:443".parse().unwrap();
    let mut ours = Connection::connect(
        cc,
        Config::default(),
        "localhost".try_into().unwrap(),
        cid(1),
        cid(7),
        now,
    )
    .unwrap();
    run_at(
        &mut ours,
        &mut quinn,
        &mut now,
        || server_at,
        |o, _, _| {
            if o.is_established() {
                for b in 0..o.cids_wanted() as u8 {
                    o.add_cid(cid(30 + b));
                }
            }
            o.is_established() && o.remote_cid_count() > 1
        },
    );
    let id = ours.open(Dir::Uni).unwrap();
    let total = 1 << 20;
    ours.write(id, Bytes::from(vec![5; total]));
    ours.finish(id);
    let mut read = 0;
    let mut moved = false;
    let new_at: SocketAddr = "203.0.113.9:50001".parse().unwrap();
    run_at(
        &mut ours,
        &mut quinn,
        &mut now,
        || server_at,
        |o, q, t| {
            let c = q.c();
            if let Some(qid) = c.streams().accept(qp::Dir::Uni) {
                assert_eq!(qid.index(), 0);
            }
            let qid = qp::StreamId::new(qp::Side::Client, qp::Dir::Uni, 0);
            let mut rs = c.recv_stream(qid);
            if let Ok(mut chunks) = rs.read(true) {
                while let Ok(Some(chunk)) = chunks.next(usize::MAX) {
                    read += chunk.bytes.len();
                }
                let _ = chunks.finalize();
            }
            if !moved && read > total / 3 {
                assert!(o.migrate(t));
                q.peer = new_at;
                moved = true;
            }
            read == total && o.path_validated()
        },
    );
    assert!(moved);
    assert_eq!(quinn.c().remote_address(), new_at);
    assert!(ours.is_established());
}

/// A quinn client's NAT rebinding: our server follows it to the new port
/// and validates the path with quinn's PATH_RESPONSE.
#[test]
fn our_server_follows_a_rebound_quinn_client() {
    let (sc, cc) = configs();
    let mut now = Instant::now();
    let mut quinn = Quinn::client(&cc, now, 53);
    let first = quinn.transmit(now);
    let h = packet::parse(&first[0], 8).unwrap();
    let mut ours = Connection::accept(
        sc,
        Config::default(),
        cid(2),
        ConnectionId::new(h.dcid).unwrap(),
        ConnectionId::new(h.scid).unwrap(),
        now,
    )
    .unwrap();
    let old_at: SocketAddr = "198.51.100.7:50000".parse().unwrap();
    let new_at: SocketAddr = "198.51.100.7:61000".parse().unwrap();
    for mut d in first {
        ours.handle_from(now, old_at, &mut d, None);
    }
    let at = std::cell::Cell::new(old_at);
    run_at(
        &mut ours,
        &mut quinn,
        &mut now,
        || at.get(),
        |o, q, _| {
            if o.is_established() {
                for b in 0..o.cids_wanted() as u8 {
                    o.add_cid(cid(20 + b));
                }
            }
            o.is_established() && !q.c().is_handshaking() && o.remote_cid_count() > 1
        },
    );
    let qid = quinn.c().streams().open(qp::Dir::Uni).unwrap();
    let total = 1 << 20;
    let msg = vec![9u8; total];
    let mut sent = 0;
    let mut got = 0;
    run_at(
        &mut ours,
        &mut quinn,
        &mut now,
        || at.get(),
        |o, q, _| {
            let c = q.c();
            while sent < total {
                match c.send_stream(qid).write(&msg[sent..]) {
                    Ok(n) if n > 0 => sent += n,
                    _ => break,
                }
            }
            if sent == total {
                let _ = c.send_stream(qid).finish();
            }
            while o.accept_stream().is_some() {}
            o.read(StreamId(2), |b| got += b.len());
            if got > total / 3 {
                at.set(new_at);
            }
            got == total && o.path_validated()
        },
    );
    assert_eq!(ours.remote_addr(), Some(new_at));
}

#[test]
fn echoes_with_quinn_survive_loss() {
    for every in [10, 7] {
        let (lost_c, back_c) = client_against_quinn_lossy(every);
        assert!(lost_c > 0, "our client lost nothing");
        assert_eq!(back_c, 1 << 20);
        let (lost_s, at_ours) = quinn_against_server_lossy(every);
        assert!(lost_s > 0, "our server lost nothing");
        assert_eq!(at_ours, 1 << 20);
    }
}

fn client_against_quinn_lossy(every: usize) -> (u64, usize) {
    let (sc, cc) = configs();
    let mut now = Instant::now();
    let mut quinn = Quinn::server(&sc, 3);
    let mut ours = Connection::connect(
        cc,
        lossy_config(),
        "localhost".try_into().unwrap(),
        cid(1),
        cid(7),
        now,
    )
    .unwrap();
    let msg = message();
    let mut id = None;
    let mut back = Vec::new();
    run_lossy(&mut ours, &mut quinn, &mut now, every, |o, q| {
        if id.is_none() && o.is_established() {
            let i = o.open(Dir::Bi).unwrap();
            o.write(i, Bytes::from(msg.clone()));
            o.finish(i);
            id = Some(i);
        }
        let Some(id) = id else {
            return false;
        };
        q.echo();
        q.pending();
        o.read(id, |b| back.extend_from_slice(b));
        o.is_finished(id) && back.len() == msg.len()
    });
    assert!(back == msg);
    assert_ecn_both_ways(&ours);
    (ours.lost_packets, back.len())
}

/// Our side updates its keys every 64 packets.
fn lossy_config() -> Config {
    Config {
        key_update_after: Some(64),
        ..Config::default()
    }
}

/// Our side validated quinn's ECN counts, quinn kept marking, so it
/// validated ours, and it followed our key updates.
fn assert_ecn_both_ways(ours: &Connection) {
    assert!(ours.ecn_capable(), "ours did not validate quinn's counts");
    // ... and quinn followed our key updates.
    assert!(ours.own_key_updates > 10, "{}", ours.own_key_updates);
    let ect0 = ours.ecn_received().ect0;
    assert!(ect0 > 200, "quinn marked {ect0} packets");
}

fn quinn_against_server_lossy(every: usize) -> (u64, usize) {
    let (sc, cc) = configs();
    let mut now = Instant::now();
    let mut quinn = Quinn::client(&cc, now, 5);
    let first = quinn.transmit_ecn(now);
    let h = packet::parse(&first[0].0, 8).unwrap();
    let mut ours = Connection::accept(
        sc,
        lossy_config(),
        cid(2),
        ConnectionId::new(h.dcid).unwrap(),
        ConnectionId::new(h.scid).unwrap(),
        now,
    )
    .unwrap();
    for (mut d, ecn) in first {
        ours.handle_ecn(now, &mut d, ecn);
    }
    let msg = message();
    let mut qid = None;
    let mut sent = 0;
    let mut at_ours = Vec::new();
    let mut echoed = false;
    let mut back = Vec::new();
    run_lossy(&mut ours, &mut quinn, &mut now, every, |o, q| {
        let c = q.c();
        if qid.is_none() && !c.is_handshaking() {
            qid = c.streams().open(qp::Dir::Bi);
        }
        let Some(qid) = qid else {
            return false;
        };
        while sent < msg.len() {
            match c.send_stream(qid).write(&msg[sent..]) {
                Ok(n) if n > 0 => sent += n,
                _ => break,
            }
        }
        if sent == msg.len() {
            let _ = c.send_stream(qid).finish();
        }
        let id = StreamId(0);
        while o.accept_stream().is_some() {}
        o.read(id, |b| at_ours.extend_from_slice(b));
        if !echoed && o.is_finished(id) && at_ours.len() == msg.len() {
            o.write(id, Bytes::from(at_ours.clone()));
            o.finish(id);
            echoed = true;
        }
        let mut rs = c.recv_stream(qid);
        let mut finished = false;
        if let Ok(mut chunks) = rs.read(true) {
            loop {
                match chunks.next(usize::MAX) {
                    Ok(Some(chunk)) => back.extend_from_slice(&chunk.bytes),
                    Ok(None) => {
                        finished = true;
                        break;
                    }
                    Err(_) => break,
                }
            }
            let _ = chunks.finalize();
        };
        finished && back.len() == msg.len()
    });
    assert!(at_ours == msg);
    assert!(back == msg);
    assert_ecn_both_ways(&ours);
    (ours.lost_packets, at_ours.len())
}

/// One stream of 256 MiB from client to server in memory, on real time:
/// our engine against itself, then quinn-proto against itself. A rough
/// look at where the engine stands, not a benchmark to publish (one
/// thread, no I/O, no syscalls). `cargo test --release -p giong-quic
/// --all-features --lib bench_engines -- --ignored --nocapture`.
#[test]
#[ignore]
fn bench_engines() {
    let mib: usize = std::env::var("BENCH_MIB").map_or(256, |v| v.parse().unwrap());
    let rounds: usize = std::env::var("BENCH_ROUNDS").map_or(3, |v| v.parse().unwrap());
    let total = mib << 20;
    // BENCH_ONLY=ours or quinn runs one side, for callgrind.
    let only = std::env::var("BENCH_ONLY").unwrap_or_default();
    for round in 0..rounds {
        let ours = if only == "quinn" {
            Duration::ZERO
        } else {
            bench_ours(total)
        };
        let theirs = if only == "ours" {
            Duration::ZERO
        } else {
            bench_quinn(total)
        };
        let mbs = |d: Duration| total as f64 / d.as_secs_f64() / 1e6;
        println!(
            "round {round}: ours {:.0} MB/s ({:?}), quinn-proto {:.0} MB/s ({:?})",
            mbs(ours),
            ours,
            mbs(theirs),
            theirs
        );
    }
}

fn bench_ours(total: usize) -> Duration {
    let (sc, cc) = configs();
    // Virtual time: it moves only when neither side has anything to do,
    // so each run does the same work whatever the machine's speed.
    let mut now = Instant::now();
    let mut client = Connection::connect(
        cc,
        Config::default(),
        "localhost".try_into().unwrap(),
        cid(1),
        cid(7),
        now,
    )
    .unwrap();
    let mut buf = vec![0; 2048];
    let n = client.poll_transmit(now, &mut buf).unwrap();
    let mut server =
        Connection::accept(sc, Config::default(), cid(2), cid(7), cid(1), now).unwrap();
    server.handle(now, &mut buf[..n]);
    let data = Bytes::from(vec![0x5a; total]);
    let mut id = None;
    let mut got = 0;
    let mut start = None;
    loop {
        let mut moved = false;
        while let Some(n) = client.poll_transmit(now, &mut buf) {
            server.handle(now, &mut buf[..n]);
            moved = true;
        }
        while let Some(n) = server.poll_transmit(now, &mut buf) {
            client.handle(now, &mut buf[..n]);
            moved = true;
        }
        if id.is_none() && client.is_established() {
            let s = client.open(Dir::Bi).unwrap();
            client.write(s, data.clone());
            client.finish(s);
            id = Some(s);
            start = Some(Instant::now());
        }
        if let Some(s) = id {
            while server.accept_stream().is_some() {}
            server.read(s, |b| got += b.len());
            if got == total && server.is_finished(s) {
                return start.unwrap().elapsed();
            }
        }
        if !moved {
            let t = [client.next_timeout(), server.next_timeout()]
                .into_iter()
                .flatten()
                .min()
                .unwrap();
            now = now.max(t);
            client.on_timeout(now);
            server.on_timeout(now);
        }
    }
}

fn bench_quinn(total: usize) -> Duration {
    let (sc, cc) = configs();
    let mut now = Instant::now();
    let mut client = Quinn::client(&cc, now, 9);
    let mut server = Quinn::server(&sc, 9);
    let data = vec![0x5a; 64 << 10];
    let mut sent = 0;
    let mut got = 0;
    let mut id = None;
    let mut start = None;
    loop {
        let mut moved = false;
        let mut replies = Vec::new();
        for d in client.transmit(now) {
            server.handle(now, &d, &mut replies);
            moved = true;
        }
        for d in server.transmit(now).into_iter().chain(replies) {
            let mut none = Vec::new();
            client.handle(now, &d, &mut none);
            moved = true;
        }
        if !moved {
            let t = [&mut client, &mut server]
                .into_iter()
                .filter_map(|q| q.conn.as_mut().and_then(|(_, c)| c.poll_timeout()))
                .min();
            if let Some(t) = t {
                now = now.max(t);
            }
        }
        let c = client.c();
        if id.is_none() && !c.is_handshaking() {
            id = c.streams().open(qp::Dir::Uni);
            start = Some(Instant::now());
        }
        if let Some(s) = id {
            while sent < total {
                let n = (total - sent).min(data.len());
                match c.send_stream(s).write(&data[..n]) {
                    Ok(w) if w > 0 => sent += w,
                    _ => break,
                }
            }
            if sent == total {
                let _ = c.send_stream(s).finish();
            }
            let sc = server.c();
            while let Some(r) = sc.streams().accept(qp::Dir::Uni) {
                assert_eq!(r, s);
            }
            let mut rs = sc.recv_stream(s);
            let mut finished = false;
            if let Ok(mut chunks) = rs.read(true) {
                loop {
                    match chunks.next(usize::MAX) {
                        Ok(Some(chunk)) => got += chunk.bytes.len(),
                        Ok(None) => {
                            finished = true;
                            break;
                        }
                        Err(_) => break,
                    }
                }
                let _ = chunks.finalize();
            }
            if finished && got == total {
                return start.unwrap().elapsed();
            }
        }
    }
}
