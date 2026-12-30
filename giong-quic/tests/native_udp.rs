//! The native engine (`giong_quic::native`, work in progress) over real UDP
//! sockets on giong: our client and our server on loopback, each in its own
//! task, a stream echoed through them.
//!
//! The windows are the default ones, so a burst can overflow a socket's
//! receive buffer: what loopback drops, loss recovery sends again.

#![cfg(feature = "unstable-native-quic")]

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use giong::net::{SendOptions, UdpSocket};
use giong_quic::native::cid::ConnectionId;
use giong_quic::native::conn::{Closed, Config, Connection, Event};
use giong_quic::native::packet;
use giong_quic::native::recovery::EcnCodepoint;
use giong_quic::native::stream::{Dir, StreamId};

#[allow(deprecated)] // *ring* alone: a peer without post-quantum groups
fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn configs() -> (Arc<rustls::ServerConfig>, Arc<rustls::ClientConfig>) {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let der = cert.cert.der().clone();
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der());
    let mut server = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![der.clone()], key.into())
        .unwrap();
    server.alpn_protocols = vec![b"giong".to_vec()];
    let mut roots = rustls::RootCertStore::empty();
    roots.add(der).unwrap();
    let mut client = rustls::ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    client.alpn_protocols = vec![b"giong".to_vec()];
    (Arc::new(server), Arc::new(client))
}

fn config() -> Config {
    Config::default()
}

/// Sends whatever the connection has to send, where it says (`peer`
/// until it knows), with the ECN bits it asks for.
async fn flush(sock: &UdpSocket, peer: SocketAddr, c: &mut Connection) {
    let mut buf = vec![0; 2048];
    while let Some(t) = c.poll_transmit_to(Instant::now(), &mut buf) {
        let options = SendOptions::new().ecn(t.ecn.map_or(0, EcnCodepoint::bits));
        let to = t.to.unwrap_or(peer);
        assert_eq!(to, peer);
        let (r, _) = sock.send_to_with(buf[..t.len].to_vec(), to, &options).await;
        r.unwrap();
    }
}

/// Waits for one datagram (decrypted in a copy: giong's `Datagram` is
/// read-only) or the connection's next deadline.
async fn step(sock: &UdpSocket, c: &mut Connection) {
    let wait = c
        .next_timeout()
        .map_or(Duration::from_millis(50), |t| {
            t.saturating_duration_since(Instant::now())
        })
        .min(Duration::from_millis(50));
    match giong::time::timeout(wait, sock.recv_from()).await {
        Ok(Ok((d, from))) => {
            let mut copy = d.to_vec();
            let ecn = EcnCodepoint::from_bits(d.ecn());
            drop(d);
            c.handle_from(Instant::now(), from, &mut copy, ecn);
        }
        _ => c.on_timeout(Instant::now()),
    }
}

/// Whether the system's network carries ECN marks from one of these sockets
/// to the other: Linux does, gVisor drops the ones asked for in a send.
async fn carries_marks(from: &UdpSocket, to: &UdpSocket) -> bool {
    let options = SendOptions::new().ecn(EcnCodepoint::Ect0.bits());
    let addr = to.local_addr().unwrap();
    let (sent, _) = from.send_to_with(vec![0], addr, &options).await;
    sent.unwrap();
    let (got, _) = to.recv_from().await.unwrap();
    got.ecn() == EcnCodepoint::Ect0.bits()
}

#[test]
fn our_client_and_server_echo_over_udp() {
    giong::Builder::new()
        .workers(1)
        .block_on(async {
            let (sc, cc) = configs();
            let server_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
            let server_addr = server_sock.local_addr().unwrap();
            let client_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
            // The kernel says which ECN bits each datagram came with.
            let ecn = server_sock.set_recv_ecn(true).is_ok()
                && client_sock.set_recv_ecn(true).is_ok()
                && carries_marks(&client_sock, &server_sock).await;

            let server = giong::spawn(async move {
                let (first, peer) = server_sock.recv_from().await.unwrap();
                let first_ecn = EcnCodepoint::from_bits(first.ecn());
                let mut first = first.to_vec();
                let h = packet::parse(&first, 8).unwrap();
                let mut c = Connection::accept(
                    sc,
                    config(),
                    ConnectionId::new(&[2; 8]).unwrap(),
                    ConnectionId::new(h.dcid).unwrap(),
                    ConnectionId::new(h.scid).unwrap(),
                    Instant::now(),
                )
                .unwrap();
                c.handle_from(Instant::now(), peer, &mut first, first_ecn);
                let mut data = Vec::new();
                let mut echoed = false;
                let started = Instant::now();
                loop {
                    flush(&server_sock, peer, &mut c).await;
                    step(&server_sock, &mut c).await;
                    while c.accept_stream().is_some() {}
                    let id = StreamId(0);
                    c.read(id, |b| data.extend_from_slice(b));
                    if !echoed && c.is_finished(id) && !data.is_empty() {
                        c.write(id, Bytes::from(std::mem::take(&mut data)));
                        c.finish(id);
                        echoed = true;
                    }
                    while let Some(e) = c.poll_event() {
                        if let Event::Closed(why) = e {
                            return why;
                        }
                    }
                    assert!(started.elapsed() < Duration::from_secs(20), "server stuck");
                }
            });

            let msg: Vec<u8> = (0..4u32 << 20).map(|i| (i % 249) as u8).collect();
            let mut c = Connection::connect(
                cc,
                config(),
                "localhost".try_into().unwrap(),
                ConnectionId::new(&[1; 8]).unwrap(),
                ConnectionId::new(&[7; 8]).unwrap(),
                Instant::now(),
            )
            .unwrap();
            let started = Instant::now();
            let mut back = Vec::new();
            let mut id = None;
            loop {
                flush(&client_sock, server_addr, &mut c).await;
                step(&client_sock, &mut c).await;
                if id.is_none() && c.is_established() {
                    let s = c.open(Dir::Bi).unwrap();
                    c.write(s, Bytes::from(msg.clone()));
                    c.finish(s);
                    id = Some(s);
                }
                if let Some(s) = id {
                    c.read(s, |b| back.extend_from_slice(b));
                    if c.is_finished(s) && back.len() == msg.len() {
                        break;
                    }
                }
                assert!(
                    started.elapsed() < Duration::from_secs(20),
                    "client stuck at {} of {} bytes",
                    back.len(),
                    msg.len()
                );
            }
            assert!(back == msg);
            // Validated where the marks arrive, and given up where they do
            // not, without a loss to the transfer.
            if cfg!(target_os = "linux") {
                assert_eq!(c.ecn_capable(), ecn, "ECN validated over loopback");
            }
            c.close(Instant::now(), 0, "done");
            // Closing, then draining: a CONNECTION_CLOSE the path lost goes
            // again when the server's next datagram arrives.
            while !c.is_closed() {
                flush(&client_sock, server_addr, &mut c).await;
                step(&client_sock, &mut c).await;
            }
            let why = server.await.unwrap();
            assert_eq!(
                why,
                Closed::Peer {
                    code: 0,
                    app: true,
                    reason: b"done".to_vec()
                }
            );
        })
        .unwrap();
}
