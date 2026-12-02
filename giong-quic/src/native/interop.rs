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
use super::conn::{Config, Connection, Event};
use super::packet;
use super::stream::{Dir, StreamId};
use super::tls::tests::configs;

const OURS: &str = "127.0.0.1:5544";

struct Quinn {
    ep: qp::Endpoint,
    conn: Option<(qp::ConnectionHandle, qp::Connection)>,
    /// Streams quinn accepted, with what it read from them.
    read: Vec<(qp::StreamId, Vec<u8>, bool)>,
}

impl Quinn {
    fn server(tls: &rustls::ServerConfig, seed: u8) -> Quinn {
        let crypto = qp::crypto::rustls::QuicServerConfig::try_from(tls.clone()).unwrap();
        let server = qp::ServerConfig::with_crypto(Arc::new(crypto));
        Quinn {
            ep: qp::Endpoint::new(
                Arc::new(qp::EndpointConfig::default()),
                Some(Arc::new(server)),
                false,
                Some([seed; 32]),
            ),
            conn: None,
            read: Vec::new(),
        }
    }

    fn client(tls: &rustls::ClientConfig, now: Instant, seed: u8) -> Quinn {
        let mut ep = qp::Endpoint::new(
            Arc::new(qp::EndpointConfig::default()),
            None,
            false,
            Some([seed; 32]),
        );
        let crypto = qp::crypto::rustls::QuicClientConfig::try_from(tls.clone()).unwrap();
        let conn = ep
            .connect(
                now,
                qp::ClientConfig::new(Arc::new(crypto)),
                OURS.parse().unwrap(),
                "localhost",
            )
            .unwrap();
        Quinn {
            ep,
            conn: Some(conn),
            read: Vec::new(),
        }
    }

    /// A datagram from our side.
    fn handle(&mut self, now: Instant, data: &[u8], replies: &mut Vec<Vec<u8>>) {
        let mut buf = Vec::new();
        let from: SocketAddr = OURS.parse().unwrap();
        match self
            .ep
            .handle(now, from, None, None, BytesMut::from(data), &mut buf)
        {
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
                Some(t) => out.push(buf[..t.size].to_vec()),
                None => break,
            }
        }
        out
    }

    fn c(&mut self) -> &mut qp::Connection {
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
fn run(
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
/// way, until `app` says it is done; timers fire on virtual time.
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
        while let Some(len) = ours.poll_transmit(*now, &mut buf) {
            moved = true;
            if keep(0) {
                quinn.handle(*now, &buf[..len], &mut to_ours);
            }
        }
        for d in quinn.transmit(*now) {
            moved = true;
            if keep(1) {
                to_ours.push(d);
            }
        }
        for mut d in to_ours {
            ours.handle(*now, &mut d);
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
            *now = (*now).max(t);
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
        Config::default(),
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
    (ours.lost_packets, back.len())
}

fn quinn_against_server_lossy(every: usize) -> (u64, usize) {
    let (sc, cc) = configs();
    let mut now = Instant::now();
    let mut quinn = Quinn::client(&cc, now, 5);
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
    (ours.lost_packets, at_ours.len())
}
