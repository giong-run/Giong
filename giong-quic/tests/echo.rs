//! giong-quic end to end: its own client against its own server, and
//! quinn (on Tokio, another thread) against a giong-quic server.

use std::cell::{Cell, RefCell};
use std::net::SocketAddr;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use giong_quic::{ClientConfig, Endpoint, ServerConfig, TransportConfig};

const ALPN: &[u8] = b"giong-test";

/// How many handshakes the accept-bound tests start at once. Each one
/// sends the server a padded Initial and gets back a flight of about four
/// datagrams; under ThreadSanitizer, with one slow worker, a hundred at once
/// overflowed both sockets' default receive buffers (thousands of
/// `RcvbufErrors` a run), and a connect whose flights kept being lost
/// backed off past its 10 s timeout (#478).
const WAVE: usize = 25;

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn server_tls() -> (
    rustls::ServerConfig,
    rustls::pki_types::CertificateDer<'static>,
) {
    server_tls_with(rustls::server::WebPkiClientVerifier::no_client_auth())
}

fn server_tls_with(
    clients: Arc<dyn rustls::server::danger::ClientCertVerifier>,
) -> (
    rustls::ServerConfig,
    rustls::pki_types::CertificateDer<'static>,
) {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let der = cert.cert.der().clone();
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der());
    let mut tls = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_client_cert_verifier(clients)
        .with_single_cert(vec![der.clone()], key.into())
        .unwrap();
    tls.alpn_protocols = vec![ALPN.to_vec()];
    (tls, der)
}

fn client_tls(ca: rustls::pki_types::CertificateDer<'static>) -> rustls::ClientConfig {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(ca).unwrap();
    let mut tls = rustls::ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    tls.alpn_protocols = vec![ALPN.to_vec()];
    tls
}

/// Serves: every stream is answered with its own bytes reversed.
async fn serve(ep: Endpoint) {
    while let Some(conn) = ep.accept().await {
        giong::spawn(async move {
            while let Ok((mut send, mut recv)) = conn.accept_bi().await {
                giong::spawn(async move {
                    let mut req = recv.read_to_end(4 << 20).await.unwrap();
                    req.reverse();
                    send.write_all(&req).await.unwrap();
                    send.finish().unwrap();
                });
            }
        });
    }
}

fn payload(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i * 7 + i / 251) as u8).collect()
}

#[test]
fn giong_client_and_server() {
    giong::Builder::new()
        .recv_buffers(64, giong::net::GRO_RECV_BUFFER)
        .block_on(async {
            let (tls, ca) = server_tls();
            let server = Endpoint::server(
                "127.0.0.1:0".parse().unwrap(),
                ServerConfig::new(tls).unwrap(),
            )
            .unwrap();
            let addr = server.local_addr().unwrap();
            giong::spawn(serve(server));

            let client = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            let cfg = ClientConfig::new(client_tls(ca)).unwrap();
            let conn = client.connect(addr, "localhost", &cfg).await.unwrap();
            assert_eq!(conn.remote_addr(), addr);
            // Small and large streams, several at once.
            let mut tasks = Vec::new();
            let conn = std::rc::Rc::new(conn);
            for n in [0usize, 1, 1200, 70_000, 3 << 20] {
                let conn = conn.clone();
                tasks.push(giong::spawn(async move {
                    let (mut send, mut recv) = conn.open_bi().await.unwrap();
                    let data = payload(n);
                    send.write_all(&data).await.unwrap();
                    send.finish().unwrap();
                    let got = recv.read_to_end(4 << 20).await.unwrap();
                    let mut want = data;
                    want.reverse();
                    assert!(got == want, "stream of {n} bytes");
                }));
            }
            for t in tasks {
                giong::time::timeout(Duration::from_secs(20), t)
                    .await
                    .unwrap()
                    .unwrap();
            }
            // Five streams and more than 3 MiB each way went through.
            let stats = conn.stats();
            assert!(stats.sent_bytes > 3 << 20 && stats.received_bytes > 3 << 20);
            assert!(stats.sent_datagrams > 2000 && stats.received_datagrams > 2000);
            assert!(stats.sent_packets >= stats.sent_datagrams, "{stats:?}");
            assert!(stats.lost_packets < stats.sent_packets / 2, "{stats:?}");
            assert!(stats.rtt > Duration::ZERO && stats.rtt < Duration::from_secs(1));
            assert!(
                stats.congestion_window >= 1200 && stats.mtu >= 1200,
                "{stats:?}"
            );
        })
        .unwrap();
}

/// `write_chunk` hands owned `Bytes` to the stream: chunks larger than the
/// peer's 1 MiB stream window go out in parts (the chunk is advanced past
/// what each write took), several chunks follow one another in order, and
/// an empty chunk is a no-op.
#[test]
fn write_chunk_sends_owned_bytes_in_order() {
    giong::Builder::new()
        .recv_buffers(64, giong::net::GRO_RECV_BUFFER)
        .block_on(async {
            let (tls, ca) = server_tls();
            let server = Endpoint::server(
                "127.0.0.1:0".parse().unwrap(),
                ServerConfig::new(tls).unwrap(),
            )
            .unwrap();
            let addr = server.local_addr().unwrap();
            // Answers every stream with its bytes reversed, in two chunks.
            giong::spawn(async move {
                while let Some(conn) = server.accept().await {
                    giong::spawn(async move {
                        while let Ok((mut send, mut recv)) = conn.accept_bi().await {
                            giong::spawn(async move {
                                let mut req = recv.read_to_end(4 << 20).await.unwrap();
                                req.reverse();
                                let mut req = bytes::Bytes::from(req);
                                let tail = req.split_off(req.len() / 3);
                                send.write_chunk(req).await.unwrap();
                                send.write_chunk(bytes::Bytes::new()).await.unwrap();
                                send.write_chunk(tail).await.unwrap();
                                send.finish().unwrap();
                            });
                        }
                    });
                }
            });

            let client = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            let cfg = ClientConfig::new(client_tls(ca)).unwrap();
            let conn = std::rc::Rc::new(client.connect(addr, "localhost", &cfg).await.unwrap());
            let mut tasks = Vec::new();
            for n in [0usize, 1, 1200, 70_000, 3 << 20] {
                let conn = conn.clone();
                tasks.push(giong::spawn(async move {
                    let (mut send, mut recv) = conn.open_bi().await.unwrap();
                    let data = bytes::Bytes::from(payload(n));
                    send.write_chunk(data.clone()).await.unwrap();
                    send.finish().unwrap();
                    let got = recv.read_to_end(4 << 20).await.unwrap();
                    let mut want = data.to_vec();
                    want.reverse();
                    assert!(got == want, "stream of {n} bytes");
                }));
            }
            for t in tasks {
                giong::time::timeout(Duration::from_secs(20), t)
                    .await
                    .unwrap()
                    .unwrap();
            }
        })
        .unwrap();
}

#[test]
fn a_wrong_server_name_fails_with_its_code() {
    giong::Builder::new()
        .block_on(async {
            let (tls, ca) = server_tls();
            let server = Endpoint::server(
                "127.0.0.1:0".parse().unwrap(),
                ServerConfig::new(tls).unwrap(),
            )
            .unwrap();
            let addr = server.local_addr().unwrap();
            giong::spawn(serve(server));
            let client = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            let cfg = ClientConfig::new(client_tls(ca)).unwrap();
            let e = match client.connect(addr, "example.org", &cfg).await {
                Ok(_) => panic!("connected with a certificate for another name"),
                Err(e) => e,
            };
            assert_eq!(
                giong::error::code(&e),
                Some(giong::error::Code::QuicConnect),
                "{e}"
            );
        })
        .unwrap();
}

/// A provider with ChaCha20 as its only cipher suite.
fn chacha20_alone() -> Arc<rustls::crypto::CryptoProvider> {
    let mut p = rustls::crypto::ring::default_provider();
    p.cipher_suites
        .retain(|s| s.suite() == rustls::CipherSuite::TLS13_CHACHA20_POLY1305_SHA256);
    Arc::new(p)
}

/// ChaCha20 alone, offered by the client (the interop runner's `chacha20`
/// case): Initial packets still take AES-128-GCM, which QUIC prescribes
/// for them whatever the handshake picks, so such a configuration is taken.
#[test]
fn a_client_that_offers_chacha20_alone() {
    giong::Builder::new()
        .block_on(async {
            let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
            let der = cert.cert.der().clone();
            let key = rustls::pki_types::PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der());
            let mut tls = rustls::ServerConfig::builder_with_provider(provider())
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![der.clone()], key.into())
                .unwrap();
            tls.alpn_protocols = vec![ALPN.to_vec()];
            let server = Endpoint::server(
                "127.0.0.1:0".parse().unwrap(),
                ServerConfig::new(tls).unwrap(),
            )
            .unwrap();
            let addr = server.local_addr().unwrap();
            giong::spawn(serve(server));

            let mut roots = rustls::RootCertStore::empty();
            roots.add(der).unwrap();
            let mut tls = rustls::ClientConfig::builder_with_provider(chacha20_alone())
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth();
            tls.alpn_protocols = vec![ALPN.to_vec()];
            let client = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            let cfg = ClientConfig::new(tls).unwrap();
            let conn = client.connect(addr, "localhost", &cfg).await.unwrap();
            let (mut send, mut recv) = conn.open_bi().await.unwrap();
            send.write_all(b"chacha").await.unwrap();
            send.finish().unwrap();
            let got = giong::time::timeout(Duration::from_secs(10), recv.read_to_end(64))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(got, b"ahcahc");
        })
        .unwrap();
}

/// A server has to have AES-128-GCM for Initial packets: rustls refuses its
/// connections otherwise, so its configuration is refused before.
#[test]
fn a_server_config_without_aes_128_gcm_is_refused() {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der());
    let mut tls = rustls::ServerConfig::builder_with_provider(chacha20_alone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.cert.der().clone()], key.into())
        .unwrap();
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let e = ServerConfig::new(tls).err().unwrap();
    assert_eq!(
        giong::error::code(&e),
        Some(giong::error::Code::QuicConfig),
        "{e}"
    );
    assert!(e.to_string().contains("TLS13_AES_128_GCM_SHA256"), "{e}");
}

#[test]
fn a_config_without_alpn_is_refused() {
    let (mut tls, _) = server_tls();
    tls.alpn_protocols.clear();
    let e = ServerConfig::new(tls).err().unwrap();
    assert_eq!(
        giong::error::code(&e),
        Some(giong::error::Code::QuicConfig),
        "{e}"
    );
}

/// quinn on Tokio (its own thread) as the client of a giong-quic server.
#[test]
fn quinn_client_against_giong_server() {
    let (tls, ca) = server_tls();
    let (tx, rx) = std::sync::mpsc::channel::<SocketAddr>();
    let server = std::thread::spawn(move || {
        giong::Builder::new()
            .recv_buffers(64, giong::net::GRO_RECV_BUFFER)
            .block_on(async move {
                let ep = Endpoint::server(
                    "127.0.0.1:0".parse().unwrap(),
                    ServerConfig::new(tls).unwrap(),
                )
                .unwrap();
                tx.send(ep.local_addr().unwrap()).unwrap();
                let _ = giong::time::timeout(Duration::from_secs(30), serve(ep)).await;
            })
            .unwrap();
    });
    let addr = rx.recv().unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async move {
        let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(client_tls(ca)).unwrap();
        let mut ep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        ep.set_default_client_config(quinn::ClientConfig::new(Arc::new(crypto)));
        let conn = ep.connect(addr, "localhost").unwrap().await.unwrap();
        for n in [5usize, 100_000, 1 << 20] {
            let (mut send, mut recv) = conn.open_bi().await.unwrap();
            let data = payload(n);
            send.write_all(&data).await.unwrap();
            send.finish().unwrap();
            let got = recv.read_to_end(4 << 20).await.unwrap();
            let mut want = data;
            want.reverse();
            assert!(got == want, "stream of {n} bytes");
        }
        conn.close(0u32.into(), b"done");
        ep.wait_idle().await;
    });
    drop(server);
}

/// Neither side offers DATAGRAM frames (RFC 9221): giong-quic cannot read
/// them, and a peer could otherwise park megabytes of them on a connection.
#[test]
fn datagrams_are_offered_by_neither_side() {
    // quinn as the client of a giong server.
    let (tls, ca) = server_tls();
    let (tx, rx) = std::sync::mpsc::channel::<SocketAddr>();
    let server = std::thread::spawn(move || {
        giong::block_on(async move {
            let ep = Endpoint::server(
                "127.0.0.1:0".parse().unwrap(),
                ServerConfig::new(tls).unwrap(),
            )
            .unwrap();
            tx.send(ep.local_addr().unwrap()).unwrap();
            let _ = giong::time::timeout(Duration::from_secs(30), serve(ep)).await;
        });
    });
    let addr = rx.recv().unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async move {
        let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(client_tls(ca)).unwrap();
        let mut ep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        ep.set_default_client_config(quinn::ClientConfig::new(Arc::new(crypto)));
        let conn = ep.connect(addr, "localhost").unwrap().await.unwrap();
        assert_eq!(
            conn.max_datagram_size(),
            None,
            "the giong server offers datagrams"
        );
        conn.close(0u32.into(), b"done");
        ep.wait_idle().await;
    });
    drop(server);

    // A giong client of a quinn server.
    let (tls, ca) = server_tls();
    let (tx, rx) = std::sync::mpsc::channel::<SocketAddr>();
    let (seen_tx, seen_rx) = std::sync::mpsc::channel::<Option<usize>>();
    let server = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(tls).unwrap();
            let ep = quinn::Endpoint::server(
                quinn::ServerConfig::with_crypto(Arc::new(crypto)),
                "127.0.0.1:0".parse().unwrap(),
            )
            .unwrap();
            tx.send(ep.local_addr().unwrap()).unwrap();
            let conn = ep.accept().await.unwrap().await.unwrap();
            seen_tx.send(conn.max_datagram_size()).unwrap();
            conn.close(0u32.into(), b"done");
            ep.wait_idle().await;
        });
    });
    let addr = rx.recv().unwrap();
    giong::block_on(async move {
        let client = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        let cfg = ClientConfig::new(client_tls(ca)).unwrap();
        let conn = client.connect(addr, "localhost", &cfg).await.unwrap();
        // Waits without blocking the worker, which still has to send the
        // client's last handshake packets.
        let mut waited = 0;
        let seen = loop {
            match seen_rx.try_recv() {
                Ok(seen) => break seen,
                Err(_) if waited < 1000 => {
                    giong::time::sleep(Duration::from_millis(10)).await;
                    waited += 1;
                }
                Err(e) => panic!("the quinn server saw no connection: {e}"),
            }
        };
        assert_eq!(seen, None, "the giong client offers datagrams");
        conn.close(0, b"done");
    });
    server.join().unwrap();
}

/// Unidirectional streams both ways, a stream the sender resets and one the
/// receiver stops: each side sees the other's code as `GIONG-E3604`.
#[test]
fn unidirectional_streams_resets_and_stops() {
    giong::Builder::new()
        .recv_buffers(64, giong::net::GRO_RECV_BUFFER)
        .block_on(async {
            let (tls, ca) = server_tls();
            let server = Endpoint::server(
                "127.0.0.1:0".parse().unwrap(),
                ServerConfig::new(tls).unwrap(),
            )
            .unwrap();
            let addr = server.local_addr().unwrap();
            let served = giong::spawn(async move {
                let conn = server.accept().await.unwrap();
                // A one-way stream in, answered on a one-way stream out.
                let mut recv = conn.accept_uni().await.unwrap();
                assert_eq!(recv.id() & 3, 2, "client-initiated, unidirectional");
                let got = recv.read_to_end(1 << 20).await.unwrap();
                let mut send = conn.open_uni().await.unwrap();
                assert_eq!(send.id() & 3, 3, "server-initiated, unidirectional");
                send.write_all(&got).await.unwrap();
                send.write_all(b"!").await.unwrap();
                send.finish().unwrap();
                // The client resets the next one after its first bytes.
                let mut recv = conn.accept_uni().await.unwrap();
                let err = recv.read_to_end(1 << 20).await.unwrap_err();
                assert_eq!(
                    giong::error::code(&err),
                    Some(giong::error::Code::QuicStreamReset)
                );
                assert!(err.to_string().contains("code 77"), "{err}");
                // And we stop reading the one after: its writer learns why.
                let mut recv = conn.accept_uni().await.unwrap();
                let first = recv.read().await.unwrap().expect("some bytes");
                assert!(first.starts_with(b"start"));
                recv.stop(99);
                // Keep the connection until the client is done.
                let _ = conn.accept_uni().await;
            });

            let client = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            let cfg = ClientConfig::new(client_tls(ca)).unwrap();
            let conn = client.connect(addr, "localhost", &cfg).await.unwrap();
            let mut send = conn.open_uni().await.unwrap();
            send.write_all(b"one way").await.unwrap();
            send.finish().unwrap();
            let mut recv = conn.accept_uni().await.unwrap();
            assert_eq!(recv.read_to_end(100).await.unwrap(), b"one way!");

            let mut send = conn.open_uni().await.unwrap();
            send.write_all(b"never finished").await.unwrap();
            send.reset(77);

            let mut send = conn.open_uni().await.unwrap();
            send.write_all(b"start").await.unwrap();
            let chunk = vec![0u8; 64 * 1024];
            let err = giong::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let Err(e) = send.write_all(&chunk).await {
                        break e;
                    }
                }
            })
            .await
            .expect("the writer is told to stop");
            assert_eq!(
                giong::error::code(&err),
                Some(giong::error::Code::QuicStreamReset)
            );
            assert!(err.to_string().contains("code 99"), "{err}");
            drop(conn);
            let _ = giong::time::timeout(Duration::from_secs(5), served).await;
        })
        .unwrap();
}

/// A `connect` whose future is dropped (here by a timeout: nothing listens
/// on the port) closes its connection instead of leaving it behind.
#[test]
fn a_dropped_connect_leaves_no_connection() {
    giong::Builder::new()
        .recv_buffers(64, giong::net::GRO_RECV_BUFFER)
        .block_on(async {
            // A bound socket that never answers.
            let silent = giong::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let to = silent.local_addr().unwrap();
            let (_, ca) = server_tls();
            let client = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            let cfg = ClientConfig::new(client_tls(ca)).unwrap();
            let attempt = client.connect(to, "localhost", &cfg);
            assert!(giong::time::timeout(Duration::from_millis(100), attempt)
                .await
                .is_err());
            // Closed at once; forgotten when its draining period is over
            // (three probe timeouts, about three seconds before any RTT
            // sample).
            let gone = giong::time::timeout(Duration::from_secs(20), async {
                while client.connections() > 0 {
                    giong::time::sleep(Duration::from_millis(50)).await;
                }
            })
            .await;
            assert!(gone.is_ok(), "{} connections left", client.connections());
        })
        .unwrap();
}

/// quinn-proto reuses the name of a connection once it has drained, which
/// can be while streams of it are still held.
#[test]
fn streams_held_past_their_connection_do_not_touch_the_next_one() {
    giong::Builder::new()
        .recv_buffers(64, giong::net::GRO_RECV_BUFFER)
        .block_on(async {
            let (tls, ca) = server_tls();
            let server = Endpoint::server(
                "127.0.0.1:0".parse().unwrap(),
                ServerConfig::new(tls).unwrap(),
            )
            .unwrap();
            let addr = server.local_addr().unwrap();
            giong::spawn(serve(server));
            let client = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            let cfg = ClientConfig::new(client_tls(ca)).unwrap();

            let old = client.connect(addr, "localhost", &cfg).await.unwrap();
            let held = old.open_bi().await.unwrap();
            old.close(0, b"");
            drop(old);
            // Long enough for the closed connection to drain.
            giong::time::sleep(Duration::from_millis(500)).await;

            let new = client.connect(addr, "localhost", &cfg).await.unwrap();
            drop(held);
            let (mut send, mut recv) = new.open_bi().await.unwrap();
            send.write_all(b"abc").await.unwrap();
            send.finish().unwrap();
            assert_eq!(recv.read_to_end(16).await.unwrap(), b"cba");
        })
        .unwrap();
}

/// Everything a closed connection waits for is over by the time its endpoint
/// gets a turn: the worker was busy, or its machine stood still.
#[test]
fn a_close_is_sent_even_when_the_next_turn_comes_late() {
    let (tls, ca) = server_tls();
    let cfg = ServerConfig::new(tls).unwrap();
    giong::block_on(async move {
        let server = Endpoint::server("127.0.0.1:0".parse().unwrap(), cfg).unwrap();
        let client = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        let to = server.local_addr().unwrap();
        let cfg = ClientConfig::new(client_tls(ca)).unwrap();
        let accepting = giong::spawn(async move { (server.accept().await, server) });
        let connected = client.connect(to, "localhost", &cfg).await.unwrap();
        let (accepted, _server) = accepting.await.unwrap();
        let accepted = accepted.unwrap();
        // The path's round-trip time is known, and with it how long a closed
        // connection stays: three probe timeouts, well under a second.
        let (mut send, _recv) = connected.open_bi().await.unwrap();
        send.write_all(b"hello").await.unwrap();
        let (_send, mut recv) = accepted.accept_bi().await.unwrap();
        assert_eq!(&recv.read().await.unwrap().unwrap()[..], b"hello");
        accepted.close(42, b"done");
        std::thread::sleep(Duration::from_secs(1));
        let end = loop {
            match send.write_all(b"more").await {
                Ok(()) => giong::time::sleep(Duration::from_millis(1)).await,
                Err(e) => break e.to_string(),
            }
        };
        assert!(end.contains("42"), "{end}");
    });
}

/// How a client's connection ended, and what it still read of its stream.
/// The server writes "bye", closes with code 42 and lets go; the client's
/// next datagram gets a stateless reset. The client reads those of the
/// server's datagrams in one turn that `deliver` picks, by whether each came
/// after the close.
fn ends(deliver: fn(late: bool) -> bool) -> (String, Vec<u8>) {
    let (tls, ca) = server_tls();
    let cfg = ServerConfig::new(tls).unwrap();
    giong::block_on(async move {
        let server = Endpoint::server("127.0.0.1:0".parse().unwrap(), cfg).unwrap();
        let client = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        let to = server.local_addr().unwrap();
        // Between the two: what comes from the server waits in `held` while
        // `hold` is set.
        let socket = || {
            let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            socket.set_nonblocking(true).unwrap();
            Rc::new(socket)
        };
        let (front, back) = (socket(), socket());
        let relay = front.local_addr().unwrap();
        let from = client.local_addr().unwrap();
        let hold = Rc::new(Cell::new(false));
        let held = Rc::new(RefCell::new(Vec::new()));
        let (f, b, h, kept) = (front.clone(), back, hold.clone(), held.clone());
        giong::spawn(async move {
            let mut buf = [0; 2048];
            loop {
                while let Ok((n, _)) = f.recv_from(&mut buf) {
                    b.send_to(&buf[..n], to).unwrap();
                }
                while let Ok((n, _)) = b.recv_from(&mut buf) {
                    if h.get() {
                        kept.borrow_mut().push(buf[..n].to_vec());
                    } else {
                        f.send_to(&buf[..n], from).unwrap();
                    }
                }
                giong::time::sleep(Duration::from_millis(1)).await;
            }
        });

        let cfg = ClientConfig::new(client_tls(ca)).unwrap();
        let accepting = giong::spawn(async move { (server.accept().await, server) });
        let connected = client.connect(relay, "localhost", &cfg).await.unwrap();
        let (accepted, _server) = accepting.await.unwrap();
        let accepted = accepted.unwrap();
        let (mut send, mut answers) = connected.open_bi().await.unwrap();
        send.write_all(b"hello").await.unwrap();
        let (mut answer, mut recv) = accepted.accept_bi().await.unwrap();
        assert_eq!(&recv.read().await.unwrap().unwrap()[..], b"hello");
        giong::time::sleep(Duration::from_millis(50)).await;
        hold.set(true);
        answer.write_all(b"bye").await.unwrap();
        giong::time::sleep(Duration::from_millis(20)).await;
        assert!(!held.borrow().is_empty(), "the answer did not come");
        accepted.close(42, b"done");
        drop((accepted, answer, recv));
        // Three probe timeouts, and the server has let go of it.
        giong::time::sleep(Duration::from_secs(1)).await;
        let closed = held.borrow().len();
        while held.borrow().len() == closed {
            send.write_all(&[b'x'; 600]).await.unwrap();
            giong::time::sleep(Duration::from_millis(5)).await;
        }
        // Without a turn for the client in between: it reads them all in one.
        hold.set(false);
        for (i, datagram) in held.take().iter().enumerate() {
            if deliver(i >= closed) {
                front.send_to(datagram, from).unwrap();
            }
        }
        let end = loop {
            match send.write_all(b"more").await {
                Ok(()) => giong::time::sleep(Duration::from_millis(1)).await,
                Err(e) => break e.to_string(),
            }
        };
        let mut read = Vec::new();
        while let Ok(Some(data)) = answers.read().await {
            read.extend_from_slice(&data);
        }
        (end, read)
    })
}

/// A server that has let go of a connection answers what still comes for it
/// with a stateless reset. One that the client reads together with the close
/// does not take the place of the server's code.
#[test]
fn a_reset_right_behind_a_close_does_not_hide_its_code() {
    let (end, read) = ends(|_| true);
    assert!(end.contains("42"), "{end}");
    // What came before the close is there as without the reset.
    assert_eq!((end, read), ends(|late| !late));
}

#[test]
fn a_reset_alone_ends_a_connection_as_one() {
    let (end, _) = ends(|late| late);
    assert!(end.contains("reset by peer"), "{end}");
}

/// quinn-proto reports no event for a close of our own, and tasks may
/// wait on the connection when it is closed.
#[test]
fn closing_a_connection_ends_what_waits_on_it() {
    giong::Builder::new()
        .recv_buffers(64, giong::net::GRO_RECV_BUFFER)
        .block_on(async {
            let (tls, ca) = server_tls();
            let server = Endpoint::server(
                "127.0.0.1:0".parse().unwrap(),
                ServerConfig::new(tls).unwrap(),
            )
            .unwrap();
            let addr = server.local_addr().unwrap();
            giong::spawn(serve(server));
            let client = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            let cfg = ClientConfig::new(client_tls(ca)).unwrap();
            let conn = std::rc::Rc::new(client.connect(addr, "localhost", &cfg).await.unwrap());

            // A stream the server answers only once it is finished, which
            // it never is: the read waits.
            let (mut send, mut recv) = conn.open_bi().await.unwrap();
            send.write_all(b"abc").await.unwrap();
            let reader = giong::spawn(async move { recv.read().await });
            // The server opens no stream of its own: this waits too.
            let accepting = conn.clone();
            let acceptor = giong::spawn(async move { accepting.accept_uni().await.map(|_| ()) });
            giong::time::sleep(Duration::from_millis(50)).await;

            conn.close(7, b"done");
            let read = giong::time::timeout(Duration::from_secs(5), reader)
                .await
                .expect("the read never ends")
                .unwrap();
            assert!(read.unwrap_err().to_string().contains("GIONG-E3603"));
            let accepted = giong::time::timeout(Duration::from_secs(5), acceptor)
                .await
                .expect("the accept never ends")
                .unwrap();
            assert!(accepted.unwrap_err().to_string().contains("GIONG-E3603"));
            assert!(conn.open_bi().await.is_err());
            drop(send);
        })
        .unwrap();
}

/// A relay between a client and `server` over loopback that drops what
/// the client sends once `cut` is set. Returns the address to connect to.
fn relay(server: SocketAddr, cut: Arc<AtomicBool>) -> SocketAddr {
    let front = Arc::new(std::net::UdpSocket::bind("127.0.0.1:0").unwrap());
    let back = Arc::new(std::net::UdpSocket::bind("127.0.0.1:0").unwrap());
    let addr = front.local_addr().unwrap();
    let client = Arc::new(std::sync::Mutex::new(None));
    let (f, b, c) = (front.clone(), back.clone(), client.clone());
    std::thread::spawn(move || {
        let mut buf = [0u8; 65536];
        while let Ok((n, from)) = f.recv_from(&mut buf) {
            *c.lock().unwrap() = Some(from);
            if !cut.load(Ordering::Relaxed) {
                let _ = b.send_to(&buf[..n], server);
            }
        }
    });
    std::thread::spawn(move || {
        let mut buf = [0u8; 65536];
        while let Ok((n, _)) = back.recv_from(&mut buf) {
            if let Some(to) = *client.lock().unwrap() {
                let _ = front.send_to(&buf[..n], to);
            }
        }
    });
    addr
}

/// The server answers with more than its congestion window, whose ACKs
/// never come, and closes the connection while the rest of the answer
/// waits to be sent: with `Connection::close`, or by dropping the last
/// handle. The client must hear of the close well before its idle timeout.
fn close_while_data_waits(by_drop: bool) {
    giong::Builder::new()
        .recv_buffers(64, giong::net::GRO_RECV_BUFFER)
        .block_on(async move {
            let (tls, ca) = server_tls();
            let server = Endpoint::server(
                "127.0.0.1:0".parse().unwrap(),
                ServerConfig::new(tls).unwrap(),
            )
            .unwrap();
            let cut = Arc::new(AtomicBool::new(false));
            let addr = relay(server.local_addr().unwrap(), cut.clone());
            giong::spawn(async move {
                let conn = server.accept().await.unwrap();
                let (mut send, recv) = conn.accept_bi().await.unwrap();
                cut.store(true, Ordering::Relaxed);
                // Hands QUIC the answer (or what flow control takes of it).
                let _ = giong::time::timeout(
                    Duration::from_millis(50),
                    send.write_all(&payload(1 << 20)),
                )
                .await;
                // Long enough for a window of it to go out unacknowledged.
                giong::time::sleep(Duration::from_millis(50)).await;
                if by_drop {
                    drop((send, recv, conn));
                } else {
                    conn.close(9, b"enough");
                }
                giong::time::sleep(Duration::from_secs(10)).await;
            });
            let client = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            let cfg = ClientConfig::new(client_tls(ca)).unwrap();
            let conn = client.connect(addr, "localhost", &cfg).await.unwrap();
            let (mut send, mut recv) = conn.open_bi().await.unwrap();
            send.write_all(b"go").await.unwrap();
            // The idle timeout is 30 s: an answer within 3 s is the close.
            let read = giong::time::timeout(Duration::from_secs(3), recv.read_to_end(8 << 20))
                .await
                .expect("the close never reached the client");
            let e = read.unwrap_err().to_string();
            let expected = if by_drop {
                "closed by peer"
            } else {
                "closed by peer: enough (code 9)"
            };
            assert!(e.contains(expected), "{e}");
        })
        .unwrap();
}

#[test]
fn a_close_reaches_the_peer_while_data_waits_to_be_sent() {
    close_while_data_waits(false);
}

#[test]
fn dropping_the_last_handle_closes_while_data_waits_to_be_sent() {
    close_while_data_waits(true);
}

/// A server endpoint that answers every stream with its bytes reversed,
/// and notes for each stream whether it came in early data.
fn early_server(
    tls: rustls::ServerConfig,
    early: bool,
) -> (SocketAddr, std::rc::Rc<std::cell::RefCell<Vec<bool>>>) {
    let config = ServerConfig::new(tls).unwrap().early_data(early);
    let server = Endpoint::server("127.0.0.1:0".parse().unwrap(), config).unwrap();
    let addr = server.local_addr().unwrap();
    let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let noted = seen.clone();
    giong::spawn(async move {
        while let Some(conn) = server.accept().await {
            let noted = noted.clone();
            giong::spawn(async move {
                while let Ok((mut send, mut recv)) = conn.accept_bi().await {
                    noted.borrow_mut().push(recv.is_early());
                    let Ok(mut req) = recv.read_to_end(1 << 20).await else {
                        // Reset, or the connection is over.
                        continue;
                    };
                    req.reverse();
                    let _ = send.write_all(&req).await;
                    let _ = send.finish();
                }
            });
        }
    });
    (addr, seen)
}

async fn echo_on(conn: &giong_quic::Connection, data: &[u8]) -> std::io::Result<Vec<u8>> {
    let (mut send, mut recv) = conn.open_bi().await?;
    send.write_all(data).await?;
    send.finish()?;
    recv.read_to_end(1 << 20).await
}

/// Code of an application's TLS configuration that panics while `armed`,
/// and is what it wraps otherwise.
#[derive(Debug)]
struct Panics<T: ?Sized> {
    armed: AtomicBool,
    /// A verifier refuses, with an error whose text panics.
    refuses: AtomicBool,
    inner: Arc<T>,
}

impl<T: ?Sized> Panics<T> {
    fn new(inner: Arc<T>) -> Arc<Self> {
        Arc::new(Panics {
            armed: AtomicBool::new(false),
            refuses: AtomicBool::new(false),
            inner,
        })
    }

    fn get(&self) -> &T {
        if self.armed.load(Ordering::Relaxed) {
            panic!("the application's TLS code panics, as the test asks");
        }
        &self.inner
    }
}

/// An error of the application's that cannot be written down.
#[derive(Debug)]
struct Unspeakable;

impl std::fmt::Display for Unspeakable {
    fn fmt(&self, _: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        panic!("the application's TLS code panics, as the test asks")
    }
}

impl std::error::Error for Unspeakable {}

impl rustls::server::ResolvesServerCert for Panics<dyn rustls::server::ResolvesServerCert> {
    fn resolve(
        &self,
        hello: rustls::server::ClientHello<'_>,
    ) -> Option<Arc<rustls::sign::CertifiedKey>> {
        self.get().resolve(hello)
    }
}

impl rustls::KeyLog for Panics<dyn rustls::KeyLog> {
    fn log(&self, label: &str, client_random: &[u8], secret: &[u8]) {
        self.get().log(label, client_random, secret)
    }
}

/// Panics where rustls asks it first, as the server's session is made.
impl rustls::server::danger::ClientCertVerifier
    for Panics<dyn rustls::server::danger::ClientCertVerifier>
{
    fn offer_client_auth(&self) -> bool {
        self.get().offer_client_auth()
    }

    fn root_hint_subjects(&self) -> &[rustls::DistinguishedName] {
        self.inner.root_hint_subjects()
    }

    fn verify_client_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        intermediates: &[rustls::pki_types::CertificateDer<'_>],
        now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::server::danger::ClientCertVerified, rustls::Error> {
        self.inner
            .verify_client_cert(end_entity, intermediates, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

impl rustls::client::danger::ServerCertVerifier
    for Panics<dyn rustls::client::danger::ServerCertVerifier>
{
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        intermediates: &[rustls::pki_types::CertificateDer<'_>],
        name: &rustls::pki_types::ServerName<'_>,
        ocsp: &[u8],
        now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        if self.refuses.load(Ordering::Relaxed) {
            return Err(rustls::OtherError(Arc::new(Unspeakable)).into());
        }
        self.get()
            .verify_server_cert(end_entity, intermediates, name, ocsp, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.get().verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.get().verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

impl rustls::client::ClientSessionStore for Panics<dyn rustls::client::ClientSessionStore> {
    fn set_kx_hint(&self, name: rustls::pki_types::ServerName<'static>, group: rustls::NamedGroup) {
        self.inner.set_kx_hint(name, group)
    }

    fn kx_hint(&self, name: &rustls::pki_types::ServerName<'_>) -> Option<rustls::NamedGroup> {
        self.inner.kx_hint(name)
    }

    fn set_tls12_session(
        &self,
        name: rustls::pki_types::ServerName<'static>,
        value: rustls::client::Tls12ClientSessionValue,
    ) {
        self.inner.set_tls12_session(name, value)
    }

    fn tls12_session(
        &self,
        name: &rustls::pki_types::ServerName<'_>,
    ) -> Option<rustls::client::Tls12ClientSessionValue> {
        self.inner.tls12_session(name)
    }

    fn remove_tls12_session(&self, name: &rustls::pki_types::ServerName<'static>) {
        self.inner.remove_tls12_session(name)
    }

    fn insert_tls13_ticket(
        &self,
        name: rustls::pki_types::ServerName<'static>,
        value: rustls::client::Tls13ClientSessionValue,
    ) {
        self.get().insert_tls13_ticket(name, value)
    }

    fn take_tls13_ticket(
        &self,
        name: &rustls::pki_types::ServerName<'static>,
    ) -> Option<rustls::client::Tls13ClientSessionValue> {
        self.inner.take_tls13_ticket(name)
    }
}

/// `connect` and `echo_on` with an end: without its driver an endpoint
/// answers nobody any more.
async fn connect_soon(
    client: &Endpoint,
    to: SocketAddr,
    cfg: &ClientConfig,
) -> std::io::Result<giong_quic::Connection> {
    let connects = client.connect(to, "localhost", cfg);
    giong::time::timeout(Duration::from_secs(20), connects)
        .await
        .expect("the endpoint is dead")
}

async fn echo_soon(conn: &giong_quic::Connection) -> std::io::Result<Vec<u8>> {
    giong::time::timeout(Duration::from_secs(20), echo_on(conn, b"echo"))
        .await
        .expect("the endpoint is dead")
}

/// The driver of an endpoint runs the application's part of the TLS
/// configuration, for every connection. What chooses a server's
/// certificate, logs its secrets, or says whether clients show one, panics for
/// one client: that client's handshake fails, and the endpoint goes on with the
/// others.
#[test]
fn a_panic_in_a_servers_tls_code_ends_only_its_connection() {
    giong::Builder::new()
        .recv_buffers(64, giong::net::GRO_RECV_BUFFER)
        .block_on(async {
            let clients = Panics::<dyn rustls::server::danger::ClientCertVerifier>::new(
                rustls::server::WebPkiClientVerifier::no_client_auth(),
            );
            let (mut tls, ca) = server_tls_with(clients.clone());
            let resolver = Panics::new(tls.cert_resolver.clone());
            tls.cert_resolver = resolver.clone();
            let log = Panics::<dyn rustls::KeyLog>::new(Arc::new(rustls::NoKeyLog));
            tls.key_log = log.clone();
            let server = Endpoint::server(
                "127.0.0.1:0".parse().unwrap(),
                ServerConfig::new(tls).unwrap(),
            )
            .unwrap();
            let addr = server.local_addr().unwrap();
            giong::spawn(serve(server));
            let client = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            let cfg = ClientConfig::new(client_tls(ca)).unwrap();
            let before = connect_soon(&client, addr, &cfg).await.unwrap();
            assert_eq!(echo_soon(&before).await.unwrap(), b"ohce");

            for armed in [&resolver.armed, &log.armed, &clients.armed] {
                armed.store(true, Ordering::Relaxed);
                let error = connect_soon(&client, addr, &cfg).await.err().unwrap();
                armed.store(false, Ordering::Relaxed);
                assert!(
                    !error.to_string().contains("as the test asks"),
                    "the peer reads the message of the panic: {error}"
                );
                assert!(error.to_string().contains("the peer's own code"), "{error}");
                assert_eq!(echo_soon(&before).await.unwrap(), b"ohce");
                let after = connect_soon(&client, addr, &cfg).await.unwrap();
                assert_eq!(echo_soon(&after).await.unwrap(), b"ohce");
            }
        })
        .unwrap();
}

/// The same for a client's endpoint, which all of its connections share:
/// a verifier of the server's certificate that panics during the handshake,
/// or gives an error that panics where its text is asked for, and a store of
/// session tickets that panics when one arrives after it.
#[test]
fn a_panic_in_a_clients_tls_code_ends_only_its_connection() {
    giong::Builder::new()
        .recv_buffers(64, giong::net::GRO_RECV_BUFFER)
        .block_on(async {
            let (tls, ca) = server_tls();
            let server = Endpoint::server(
                "127.0.0.1:0".parse().unwrap(),
                ServerConfig::new(tls).unwrap(),
            )
            .unwrap();
            let addr = server.local_addr().unwrap();
            giong::spawn(serve(server));
            let client = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            let cfg = ClientConfig::new(client_tls(ca.clone())).unwrap();
            let before = connect_soon(&client, addr, &cfg).await.unwrap();
            assert_eq!(echo_soon(&before).await.unwrap(), b"ohce");

            let mut roots = rustls::RootCertStore::empty();
            roots.add(ca.clone()).unwrap();
            let verifier = rustls::client::WebPkiServerVerifier::builder_with_provider(
                roots.into(),
                provider(),
            )
            .build()
            .unwrap();
            let verifier = Panics::<dyn rustls::client::danger::ServerCertVerifier>::new(verifier);
            let mut tls = client_tls(ca.clone());
            tls.dangerous().set_certificate_verifier(verifier.clone());
            let checked = ClientConfig::new(tls).unwrap();
            let ours = "this program's own code in the rustls configuration panicked";
            for armed in [&verifier.armed, &verifier.refuses] {
                armed.store(true, Ordering::Relaxed);
                let error = connect_soon(&client, addr, &checked).await.err().unwrap();
                armed.store(false, Ordering::Relaxed);
                assert!(error.to_string().contains(ours), "{error}");
                assert_eq!(echo_soon(&before).await.unwrap(), b"ohce");
            }
            connect_soon(&client, addr, &checked).await.unwrap();

            let store = Panics::<dyn rustls::client::ClientSessionStore>::new(Arc::new(
                rustls::client::ClientSessionMemoryCache::new(8),
            ));
            let mut tls = client_tls(ca);
            tls.resumption = rustls::client::Resumption::store(store.clone());
            let kept = ClientConfig::new(tls).unwrap();
            store.armed.store(true, Ordering::Relaxed);
            let conn = connect_soon(&client, addr, &kept).await.unwrap();
            // The ticket comes with the first answers at the latest.
            let mut answer = echo_soon(&conn).await;
            if answer.is_ok() {
                answer = echo_soon(&conn).await;
            }
            let error = answer.unwrap_err();
            assert!(error.to_string().contains(ours), "{error}");
            assert_eq!(echo_soon(&before).await.unwrap(), b"ohce");
        })
        .unwrap();
}

/// The ClientHello of most clients takes two datagrams, for the key share of
/// the post-quantum group. After a panic before the second is there, the second
/// is not the start of a connection that waits for the end of a handshake that
/// nobody makes.
#[test]
fn a_client_refused_for_a_panic_leaves_nothing_behind() {
    giong::Builder::new()
        .recv_buffers(64, giong::net::GRO_RECV_BUFFER)
        .block_on(async {
            let clients = Panics::<dyn rustls::server::danger::ClientCertVerifier>::new(
                rustls::server::WebPkiClientVerifier::no_client_auth(),
            );
            let (tls, ca) = server_tls_with(clients.clone());
            let server = Endpoint::server(
                "127.0.0.1:0".parse().unwrap(),
                ServerConfig::new(tls).unwrap(),
            )
            .unwrap();
            let addr = server.local_addr().unwrap();
            let client = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            let mut tls = client_tls(ca);
            // Names of protocols do for the length.
            tls.alpn_protocols
                .extend((0..8).map(|i| vec![b'a' + i; 255]));
            let cfg = ClientConfig::new(tls).unwrap();
            clients.armed.store(true, Ordering::Relaxed);
            let error = connect_soon(&client, addr, &cfg).await.err().unwrap();
            assert!(error.to_string().contains("the peer's own code"), "{error}");
            // Well before the time limit for a handshake, 30 s.
            let forgotten = async {
                while server.connections() > 0 {
                    giong::time::sleep(Duration::from_millis(10)).await;
                }
            };
            giong::time::timeout(Duration::from_secs(20), forgotten)
                .await
                .expect("the server holds a connection that nobody has");
        })
        .unwrap();
}

#[test]
fn a_resumed_client_sends_its_first_stream_in_early_data() {
    giong::Builder::new()
        .recv_buffers(64, giong::net::GRO_RECV_BUFFER)
        .block_on(async {
            let (tls, ca) = server_tls();
            let (addr, seen) = early_server(tls, true);
            let client = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            let cfg = ClientConfig::new(client_tls(ca)).unwrap().early_data(true);

            // A first connection leaves a ticket behind.
            let conn = client.connect_early(addr, "localhost", &cfg).await.unwrap();
            assert_eq!(echo_on(&conn, b"one").await.unwrap(), b"eno");
            assert!(!conn.handshake().await.unwrap());
            conn.close(0, b"");
            drop(conn);

            // The second one sends before its handshake is over.
            let conn = client.connect_early(addr, "localhost", &cfg).await.unwrap();
            let (mut send, mut recv) = conn.open_bi().await.unwrap();
            assert!(recv.is_early());
            send.write_all(b"early").await.unwrap();
            send.finish().unwrap();
            assert_eq!(recv.read_to_end(64).await.unwrap(), b"ylrae");
            assert!(conn.handshake().await.unwrap());
            // After the handshake, streams are not early any more.
            let (mut send, recv) = conn.open_bi().await.unwrap();
            assert!(!recv.is_early());
            // Ended empty (dropping it unfinished would reset it).
            send.finish().unwrap();
            drop((send, recv));
            assert_eq!(echo_on(&conn, b"late").await.unwrap(), b"etal");
            assert_eq!(*seen.borrow(), [false, true, false, false]);
        })
        .unwrap();
}

/// The task that opens a connection may do it for one that waits. That one's
/// request has room in the datagram that opens the connection, which is filled
/// up to 1,200 bytes (RFC 9000, section 14.1).
#[test]
fn who_waits_for_an_early_connection_sends_in_its_first_datagram() {
    giong::Builder::new()
        .block_on(async {
            let (tls, ca) = server_tls();
            let (addr, _) = early_server(tls, true);
            let client = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            let cfg = ClientConfig::new(client_tls(ca)).unwrap().early_data(true);
            // For the ticket.
            let conn = client.connect_early(addr, "localhost", &cfg).await.unwrap();
            assert_eq!(echo_on(&conn, b"one").await.unwrap(), b"eno");
            drop(conn);

            // Never answers.
            let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let to = silent.local_addr().unwrap();
            let (opened, waits) = giong::sync::oneshot::channel();
            let sends = giong::spawn(async move {
                let conn: giong_quic::Connection = waits.await.unwrap();
                let (mut send, recv) = conn.open_bi().await.unwrap();
                assert!(recv.is_early());
                send.write_all(b"early").await.unwrap();
                send.finish().unwrap();
                // Turns enough for a first datagram and a second one.
                for _ in 0..100 {
                    giong::yield_now().await;
                }
                conn.stats()
            });
            drop(giong::spawn(async move {
                let conn = client.connect_early(to, "localhost", &cfg).await;
                assert!(opened.send(conn.unwrap()).is_ok());
            }));
            let stats = sends.await.unwrap();
            // A small one would be the stream alone. (After a second without an
            // answer the client sends the whole again.)
            assert!(stats.sent_datagrams > 0);
            assert_eq!(stats.sent_bytes, 1200 * stats.sent_datagrams, "{stats:?}");
        })
        .unwrap();
}

/// A client's tickets, as many as it gets.
#[derive(Debug, Default)]
struct Tickets(std::sync::Mutex<Vec<rustls::client::Tls13ClientSessionValue>>);

impl Tickets {
    fn left(&self) -> usize {
        self.0.lock().unwrap().len()
    }

    /// Connects to `addr`, which gives 32 at a time, until there are `n`.
    async fn gather(&self, n: usize, client: &Endpoint, addr: SocketAddr, cfg: &ClientConfig) {
        while self.left() < n {
            let conn = client.connect(addr, "localhost", cfg).await.unwrap();
            assert_eq!(echo_on(&conn, b"one").await.unwrap(), b"eno");
            conn.close(0, b"");
        }
    }
}

impl rustls::client::ClientSessionStore for Tickets {
    fn set_kx_hint(&self, _: rustls::pki_types::ServerName<'static>, _: rustls::NamedGroup) {}

    fn kx_hint(&self, _: &rustls::pki_types::ServerName<'_>) -> Option<rustls::NamedGroup> {
        None
    }

    fn set_tls12_session(
        &self,
        _: rustls::pki_types::ServerName<'static>,
        _: rustls::client::Tls12ClientSessionValue,
    ) {
    }

    fn tls12_session(
        &self,
        _: &rustls::pki_types::ServerName<'_>,
    ) -> Option<rustls::client::Tls12ClientSessionValue> {
        None
    }

    fn remove_tls12_session(&self, _: &rustls::pki_types::ServerName<'static>) {}

    fn insert_tls13_ticket(
        &self,
        _: rustls::pki_types::ServerName<'static>,
        ticket: rustls::client::Tls13ClientSessionValue,
    ) {
        self.0.lock().unwrap().push(ticket);
    }

    fn take_tls13_ticket(
        &self,
        _: &rustls::pki_types::ServerName<'static>,
    ) -> Option<rustls::client::Tls13ClientSessionValue> {
        self.0.lock().unwrap().pop()
    }
}

/// A server that takes early data and gives 32 tickets for a connection, one
/// that gives none and to which those mean nothing, and a client for both.
fn servers_and_tickets() -> ([SocketAddr; 2], Endpoint, ClientConfig, Arc<Tickets>) {
    let (mut tls, ca) = server_tls();
    tls.send_tls13_tickets = 32;
    let mut other = tls.clone();
    other.session_storage = rustls::server::ServerSessionMemoryCache::new(256);
    other.send_tls13_tickets = 0;
    let servers = [early_server(tls, true).0, early_server(other, true).0];
    let tickets = Arc::new(Tickets::default());
    let mut tls = client_tls(ca);
    tls.resumption = rustls::client::Resumption::store(tickets.clone());
    let cfg = ClientConfig::new(tls).unwrap().early_data(true);
    let client = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    (servers, client, cfg, tickets)
}

/// As above for each of several, though one is opened as those woken for
/// another have their turn.
#[test]
fn who_waits_for_an_early_connection_beside_another_sends_in_its_first_datagram() {
    giong::Builder::new()
        .block_on(async {
            let ([addr, _], client, cfg, tickets) = servers_and_tickets();
            tickets.gather(8, &client, addr, &cfg).await;
            let client = Rc::new(client);

            // Never answers.
            let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let to = silent.local_addr().unwrap();
            let mut waiting = Vec::new();
            for after in [0, 1, 1, 2, 2, 3] {
                let (opened, waits) = giong::sync::oneshot::channel();
                waiting.push(giong::spawn(async move {
                    let conn: giong_quic::Connection = waits.await.unwrap();
                    let (mut send, recv) = conn.open_bi().await.unwrap();
                    assert!(recv.is_early());
                    send.write_all(b"early").await.unwrap();
                    send.finish().unwrap();
                    for _ in 0..100 {
                        giong::yield_now().await;
                    }
                    conn.stats()
                }));
                let (client, cfg) = (client.clone(), cfg.clone());
                drop(giong::spawn(async move {
                    for _ in 0..after {
                        giong::yield_now().await;
                    }
                    let conn = client.connect_early(to, "localhost", &cfg).await;
                    assert!(opened.send(conn.unwrap()).is_ok());
                }));
            }
            for (i, sends) in waiting.into_iter().enumerate() {
                let stats = sends.await.unwrap();
                assert!(stats.sent_datagrams > 0, "{i}");
                assert_eq!(
                    stats.sent_bytes,
                    1200 * stats.sent_datagrams,
                    "{i}: {stats:?}"
                );
            }
        })
        .unwrap();
}

/// The server refuses the early data of one connection while others are
/// opened beside it. A stream opened as soon as that is known is no stream of
/// the refused early data: the server gets what is sent on it, and it ends.
#[test]
fn a_stream_opened_as_the_early_data_is_refused_works() {
    giong::Builder::new()
        .block_on(async {
            let ([first, second], client, cfg, tickets) = servers_and_tickets();
            let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let to = silent.local_addr().unwrap();

            for round in 0..20 {
                tickets.gather(91, &client, first, &cfg).await;
                let conn = client.connect_early(second, "localhost", &cfg).await;
                let conn = conn.unwrap();
                let mut handshake = std::pin::pin!(conn.handshake());
                let mut beside = Vec::new();
                loop {
                    let known = std::future::poll_fn(|cx| {
                        std::task::Poll::Ready(std::future::Future::poll(handshake.as_mut(), cx))
                    });
                    if let std::task::Poll::Ready(taken) = known.await {
                        assert!(!taken.unwrap(), "{round}: the early data was taken");
                        break;
                    }
                    // Fewer than the 100 streams that it may open.
                    assert!(beside.len() < 90, "{round}: the answer is not read");
                    let other = client.connect_early(to, "localhost", &cfg).await;
                    beside.push(other.unwrap());
                    giong::yield_now().await;
                    drop(conn.open_bi().await.unwrap());
                }
                let long = Duration::from_secs(5);
                let echo = giong::time::timeout(long, echo_on(&conn, b"two")).await;
                let echo = echo.unwrap_or_else(|_| panic!("{round}: no answer"));
                assert_eq!(echo.unwrap(), b"owt", "{round}");
                let flushed = giong::time::timeout(long, conn.flushed()).await;
                assert!(
                    flushed.is_ok(),
                    "{round}: a stream that nobody has is not over"
                );
            }
        })
        .unwrap();
}

#[test]
fn early_data_the_server_refuses_fails_its_streams_and_not_the_connection() {
    giong::Builder::new()
        .recv_buffers(64, giong::net::GRO_RECV_BUFFER)
        .block_on(async {
            let (tls, ca) = server_tls();
            // Two servers with the same certificate but their own session
            // caches (a clone of a rustls configuration shares its cache):
            // a ticket of the first means nothing to the second.
            let mut other = tls.clone();
            other.session_storage = rustls::server::ServerSessionMemoryCache::new(256);
            let (first, _) = early_server(tls, true);
            let (second, seen) = early_server(other, true);
            let client = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            let cfg = ClientConfig::new(client_tls(ca)).unwrap().early_data(true);
            let conn = client.connect(first, "localhost", &cfg).await.unwrap();
            assert_eq!(echo_on(&conn, b"one").await.unwrap(), b"eno");
            conn.close(0, b"");
            drop(conn);

            let conn = client
                .connect_early(second, "localhost", &cfg)
                .await
                .unwrap();
            let (mut send, mut recv) = conn.open_bi().await.unwrap();
            assert!(recv.is_early());
            let _ = send.write_all(b"early").await;
            let _ = send.finish();
            let read = giong::time::timeout(Duration::from_secs(5), recv.read_to_end(64))
                .await
                .expect("the refused stream never ends");
            let error = read.unwrap_err();
            assert_eq!(
                giong::error::code(&error),
                Some(giong::error::Code::QuicEarlyDataRejected),
                "{error}"
            );
            assert!(send.write_all(b"more").await.is_err());
            assert!(!conn.handshake().await.unwrap());
            drop((send, recv));
            // The connection works, with streams numbered from 0 again.
            assert_eq!(echo_on(&conn, b"again").await.unwrap(), b"niaga");
            assert_eq!(*seen.borrow(), [false]);
        })
        .unwrap();
}

#[test]
fn a_server_without_early_data_waits_for_the_handshake() {
    giong::Builder::new()
        .recv_buffers(64, giong::net::GRO_RECV_BUFFER)
        .block_on(async {
            let (tls, ca) = server_tls();
            let (addr, seen) = early_server(tls, false);
            let client = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            let cfg = ClientConfig::new(client_tls(ca)).unwrap().early_data(true);
            for round in 0..2 {
                let conn = client.connect_early(addr, "localhost", &cfg).await.unwrap();
                let (mut send, recv) = conn.open_bi().await.unwrap();
                // No ticket that allows early data: connect_early waited.
                assert!(!recv.is_early(), "round {round}");
                send.finish().unwrap();
                drop((send, recv));
                assert_eq!(echo_on(&conn, b"x").await.unwrap(), b"x");
                conn.close(0, b"");
            }
            assert_eq!(*seen.borrow(), [false; 4]);
        })
        .unwrap();
}

#[test]
fn a_server_that_does_not_accept_refuses_connections_past_its_bound() {
    giong::Builder::new()
        .workers(1)
        .recv_buffers(512, giong::net::GRO_RECV_BUFFER)
        .block_on(async {
            let (tls, ca) = server_tls();
            // No connection may time out while the waves run: one that did
            // would free its place, and a later one would take it. Under
            // ThreadSanitizer the waves outlast the default 30 seconds.
            let patient = || TransportConfig::default().idle_timeout(Duration::from_secs(600));
            // Nobody accepts on this endpoint.
            let server = Endpoint::server(
                "127.0.0.1:0".parse().unwrap(),
                ServerConfig::new(tls).unwrap().transport(patient()),
            )
            .unwrap();
            let addr = server.local_addr().unwrap();
            let client =
                std::rc::Rc::new(Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap());
            let cfg = ClientConfig::new(client_tls(ca))
                .unwrap()
                .transport(patient());
            let (mut made, mut refused) = (Vec::new(), 0);
            // In waves of WAVE, so that neither socket overflows (#478).
            for _ in 0..1200 / WAVE {
                let tasks: Vec<_> = (0..WAVE)
                    .map(|_| {
                        let (client, cfg) = (client.clone(), cfg.clone());
                        giong::spawn(async move {
                            giong::time::timeout(
                                Duration::from_secs(10),
                                client.connect(addr, "localhost", &cfg),
                            )
                            .await
                        })
                    })
                    .collect();
                for t in tasks {
                    match t.await.unwrap().expect("a connect never ends") {
                        Ok(conn) => made.push(conn),
                        Err(e) => {
                            assert!(e.to_string().contains("refused"), "{e}");
                            refused += 1;
                        }
                    }
                }
            }
            assert_eq!((made.len(), refused), (1024, 176));
            drop(server);
        })
        .unwrap();
}

/// Connections that die while they wait to be accepted leave the accept
/// queue and their place in the bound (issue #222): after the clients of a
/// full queue close their connections, new clients are let in, and
/// `accept` gives only those.
#[test]
fn connections_lost_before_they_are_accepted_free_their_place() {
    giong::Builder::new()
        .workers(1)
        .recv_buffers(512, giong::net::GRO_RECV_BUFFER)
        .block_on(async {
            let (tls, ca) = server_tls();
            let patient = || TransportConfig::default().idle_timeout(Duration::from_secs(600));
            let server = Endpoint::server(
                "127.0.0.1:0".parse().unwrap(),
                ServerConfig::new(tls).unwrap().transport(patient()),
            )
            .unwrap();
            let addr = server.local_addr().unwrap();
            let client =
                std::rc::Rc::new(Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap());
            let cfg = ClientConfig::new(client_tls(ca))
                .unwrap()
                .transport(patient());
            let wave = |n: usize| {
                let tasks: Vec<_> = (0..n)
                    .map(|_| {
                        let (client, cfg) = (client.clone(), cfg.clone());
                        giong::spawn(async move {
                            giong::time::timeout(
                                Duration::from_secs(10),
                                client.connect(addr, "localhost", &cfg),
                            )
                            .await
                            .expect("a connect never ends")
                        })
                    })
                    .collect::<Vec<_>>();
                async move {
                    let mut made = Vec::new();
                    for t in tasks {
                        if let Ok(conn) = t.await.unwrap() {
                            made.push(conn);
                        }
                    }
                    made
                }
            };
            // Fill the server's queue: nobody accepts yet.
            let mut first = Vec::new();
            for _ in 0..1100 / WAVE {
                first.extend(wave(WAVE).await);
            }
            assert_eq!(first.len(), 1024);
            // Their clients close them while they wait in the queue, a few
            // at a time: a CONNECTION_CLOSE is sent once, and a burst of a
            // thousand could overflow the server's socket.
            for some in first.chunks(16) {
                for conn in some {
                    conn.close(0, b"bye");
                }
                giong::time::sleep(Duration::from_millis(10)).await;
            }
            drop(first);
            giong::time::sleep(Duration::from_millis(500)).await;
            // New clients get in, and they are what the server accepts.
            let mut second = Vec::new();
            for _ in 0..100 / WAVE {
                second.extend(wave(WAVE).await);
            }
            assert_eq!(second.len(), 100, "new clients were refused");
            let mut accepted = Vec::new();
            for _ in 0..100 {
                let conn = giong::time::timeout(Duration::from_secs(5), server.accept())
                    .await
                    .expect("a live connection is accepted")
                    .expect("the endpoint is open");
                accepted.push(conn);
            }
            let more = giong::time::timeout(Duration::from_millis(300), server.accept()).await;
            assert!(more.is_err(), "a closed connection came out of accept");
            drop((second, accepted));
        })
        .unwrap();
}

#[test]
fn a_client_can_count_a_connection_made_that_the_server_never_completes() {
    // Why the bound test above gives both sides a long idle timeout: the
    // client has the connection once the server's handshake flight is in,
    // but the server holds it towards its bound only until its own side of
    // the handshake times out, if the client's last flight is lost. Under
    // ThreadSanitizer, with a hundred handshakes at once on one worker,
    // some were lost, and after the default 30 s the server's half-open
    // connections were gone: their places were taken by later clients
    // (1025 and 175, once 1054).
    giong::Builder::new()
        .workers(1)
        .block_on(async {
            let (tls, ca) = server_tls();
            let brief = || TransportConfig::default().idle_timeout(Duration::from_secs(2));
            let server = Endpoint::server(
                "127.0.0.1:0".parse().unwrap(),
                ServerConfig::new(tls).unwrap().transport(brief()),
            )
            .unwrap();
            // Only the client's first datagram (its Initial) gets through.
            let addr = relay_first(server.local_addr().unwrap());
            let client = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            let cfg = ClientConfig::new(client_tls(ca))
                .unwrap()
                .transport(brief());
            let conn = giong::time::timeout(
                Duration::from_secs(5),
                client.connect(addr, "localhost", &cfg),
            )
            .await
            .expect("the client's handshake ends")
            .expect("the client counts the connection made");
            let accepted = giong::time::timeout(Duration::from_secs(4), server.accept()).await;
            assert!(accepted.is_err(), "the server never completes it");
            drop(conn);
        })
        .unwrap();
}

/// A relay between a client and `server` over loopback that passes on only
/// the first datagram the client sends. Returns the address to connect to.
fn relay_first(server: SocketAddr) -> SocketAddr {
    let cut = Arc::new(AtomicBool::new(false));
    let front = Arc::new(std::net::UdpSocket::bind("127.0.0.1:0").unwrap());
    let back = Arc::new(std::net::UdpSocket::bind("127.0.0.1:0").unwrap());
    let addr = front.local_addr().unwrap();
    let client = Arc::new(std::sync::Mutex::new(None));
    let (f, b, c) = (front.clone(), back.clone(), client.clone());
    std::thread::spawn(move || {
        let mut buf = [0u8; 65536];
        while let Ok((n, from)) = f.recv_from(&mut buf) {
            *c.lock().unwrap() = Some(from);
            if !cut.swap(true, Ordering::Relaxed) {
                let _ = b.send_to(&buf[..n], server);
            }
        }
    });
    std::thread::spawn(move || {
        let mut buf = [0u8; 65536];
        while let Ok((n, _)) = back.recv_from(&mut buf) {
            if let Some(to) = *client.lock().unwrap() {
                let _ = front.send_to(&buf[..n], to);
            }
        }
    });
    addr
}

/// The first Initial datagram of a QUIC client that will never answer: what
/// a client with a forged source address sends.
fn forged_initial(ca: &rustls::pki_types::CertificateDer<'static>, to: SocketAddr) -> Vec<u8> {
    let tls = Arc::new(client_tls(ca.clone()));
    let crypto = quinn_proto::crypto::rustls::QuicClientConfig::try_from(tls).unwrap();
    let cfg = quinn_proto::ClientConfig::new(Arc::new(crypto));
    let mut ep = quinn_proto::Endpoint::new(Default::default(), None, true, None);
    let now = std::time::Instant::now();
    let (_, mut conn) = ep.connect(now, cfg, to, "localhost").unwrap();
    let mut buf = Vec::new();
    let t = conn.poll_transmit(now, 1, &mut buf).unwrap();
    buf.truncate(t.size);
    buf
}

#[test]
fn a_flood_of_forged_initials_does_not_lock_real_clients_out() {
    giong::Builder::new()
        .workers(1)
        .recv_buffers(512, giong::net::GRO_RECV_BUFFER)
        .block_on(async {
            let (tls, ca) = server_tls();
            let server = Endpoint::server(
                "127.0.0.1:0".parse().unwrap(),
                ServerConfig::new(tls).unwrap(),
            )
            .unwrap();
            let addr = server.local_addr().unwrap();
            giong::spawn(serve(server));
            // More forged handshakes than the endpoint holds, each from an
            // address of its own that never reads what comes back.
            let forged: Vec<_> = (0..1200).map(|_| forged_initial(&ca, addr)).collect();
            let mut sockets = Vec::new();
            for (i, datagram) in forged.iter().enumerate() {
                let sock = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
                sock.send_to(datagram, addr).unwrap();
                sockets.push(sock);
                if i % 50 == 0 {
                    giong::time::sleep(Duration::from_millis(2)).await;
                }
            }
            giong::time::sleep(Duration::from_millis(100)).await;
            let client = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            let cfg = ClientConfig::new(client_tls(ca)).unwrap();
            let conn = giong::time::timeout(
                Duration::from_secs(5),
                client.connect(addr, "localhost", &cfg),
            )
            .await
            .expect("the real client got no answer")
            .expect("the real client was locked out");
            let (mut send, mut recv) = conn.open_bi().await.unwrap();
            send.write_all(b"abc").await.unwrap();
            send.finish().unwrap();
            assert_eq!(recv.read_to_end(10).await.unwrap(), b"cba");
        })
        .unwrap();
}

#[test]
fn connections_not_accepted_are_closed_with_their_endpoint() {
    giong::Builder::new()
        .recv_buffers(64, giong::net::GRO_RECV_BUFFER)
        .block_on(async {
            let (tls, ca) = server_tls();
            let server = Endpoint::server(
                "127.0.0.1:0".parse().unwrap(),
                ServerConfig::new(tls).unwrap(),
            )
            .unwrap();
            let addr = server.local_addr().unwrap();
            let client = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            let cfg = ClientConfig::new(client_tls(ca)).unwrap();
            // Connected, and waiting for an accept that never comes.
            let conn = client.connect(addr, "localhost", &cfg).await.unwrap();
            drop(server);
            // The idle timeout is 30 s: an end within 3 s is the close.
            let ended = giong::time::timeout(Duration::from_secs(3), conn.accept_uni())
                .await
                .expect("the connection outlived its endpoint");
            let e = ended.err().unwrap().to_string();
            assert!(e.contains("closed by peer"), "{e}");
        })
        .unwrap();
}

#[test]
fn a_writer_waiting_for_credit_is_woken_after_its_reading_half_is_dropped() {
    giong::Builder::new()
        .recv_buffers(64, giong::net::GRO_RECV_BUFFER)
        .block_on(async {
            let (tls, ca) = server_tls();
            let server = Endpoint::server(
                "127.0.0.1:0".parse().unwrap(),
                ServerConfig::new(tls).unwrap(),
            )
            .unwrap();
            let addr = server.local_addr().unwrap();
            // The server reads only after a while, so the client's writer
            // waits for flow control credit meanwhile.
            giong::spawn(async move {
                let conn = server.accept().await.unwrap();
                let (_send, mut recv) = conn.accept_bi().await.unwrap();
                giong::time::sleep(Duration::from_millis(200)).await;
                let got = recv.read_to_end(16 << 20).await.unwrap();
                assert_eq!(got.len(), 8 << 20);
                giong::time::sleep(Duration::from_secs(5)).await;
            });
            let client = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            let cfg = ClientConfig::new(client_tls(ca)).unwrap();
            let conn = client.connect(addr, "localhost", &cfg).await.unwrap();
            let (mut send, recv) = conn.open_bi().await.unwrap();
            let writer = giong::spawn(async move {
                send.write_all(&payload(8 << 20)).await.unwrap();
                send.finish().unwrap();
                send
            });
            // The reading half goes while the writer is blocked.
            giong::time::sleep(Duration::from_millis(50)).await;
            drop(recv);
            giong::time::timeout(Duration::from_secs(10), writer)
                .await
                .expect("the writer was never woken")
                .unwrap();
        })
        .unwrap();
}

// Needs a second address of this machine: macOS has 127.0.0.1 only,
// unless more are added to the interface.
#[test]
#[cfg(target_os = "linux")]
fn a_wildcard_server_answers_from_the_address_it_was_sent_to() {
    giong::Builder::new()
        .recv_buffers(64, giong::net::GRO_RECV_BUFFER)
        .block_on(async {
            let (tls, ca) = server_tls();
            let server = Endpoint::server(
                "0.0.0.0:0".parse().unwrap(),
                ServerConfig::new(tls).unwrap(),
            )
            .unwrap();
            let port = server.local_addr().unwrap().port();
            giong::spawn(serve(server));
            let client = Endpoint::client("0.0.0.0:0".parse().unwrap()).unwrap();
            let cfg = ClientConfig::new(client_tls(ca)).unwrap();
            // 127.0.0.2 is this machine too, but the route to the client
            // would answer from 127.0.0.1, which the client drops.
            let addr: SocketAddr = format!("127.0.0.2:{port}").parse().unwrap();
            let conn = giong::time::timeout(
                Duration::from_secs(5),
                client.connect(addr, "localhost", &cfg),
            )
            .await
            .expect("no answer from the address connected to")
            .unwrap();
            let (mut send, mut recv) = conn.open_bi().await.unwrap();
            send.write_all(b"abc").await.unwrap();
            send.finish().unwrap();
            assert_eq!(recv.read_to_end(64).await.unwrap(), b"cba");
        })
        .unwrap();
}

#[test]
fn streams_a_server_opens_are_never_early() {
    giong::Builder::new()
        .recv_buffers(64, giong::net::GRO_RECV_BUFFER)
        .block_on(async {
            let (tls, ca) = server_tls();
            let config = ServerConfig::new(tls).unwrap().early_data(true);
            let server = Endpoint::server("127.0.0.1:0".parse().unwrap(), config).unwrap();
            let addr = server.local_addr().unwrap();
            let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
            let noted = seen.clone();
            giong::spawn(async move {
                while let Some(conn) = server.accept().await {
                    // At once, which for a resumed client is before its
                    // handshake ends: what the server sends is not 0-RTT.
                    let mut send = conn.open_uni().await.unwrap();
                    noted.borrow_mut().push(send.is_early());
                    send.write_all(b"hi").await.unwrap();
                    send.finish().unwrap();
                    giong::spawn(async move {
                        let _stream = conn.accept_bi().await;
                        giong::time::sleep(Duration::from_secs(2)).await;
                    });
                }
            });
            let client = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            let cfg = ClientConfig::new(client_tls(ca)).unwrap().early_data(true);
            for _ in 0..2 {
                let conn = client.connect_early(addr, "localhost", &cfg).await.unwrap();
                let (mut send, _recv) = conn.open_bi().await.unwrap();
                send.write_all(b"x").await.unwrap();
                let mut uni = conn.accept_uni().await.unwrap();
                assert_eq!(uni.read_to_end(16).await.unwrap(), b"hi");
                conn.close(0, b"");
            }
            assert_eq!(*seen.borrow(), [false, false]);
        })
        .unwrap();
}

/// Two servers with the same stateless reset key, as after a restart: a
/// client of the first, whose packets now reach the second, learns at once
/// that its connection is gone (RFC 9000, section 10.3) instead of waiting
/// for its idle timeout.
#[test]
fn a_server_with_the_same_reset_key_ends_connections_it_does_not_know() {
    giong::Builder::new()
        .recv_buffers(64, giong::net::GRO_RECV_BUFFER)
        .block_on(async {
            let (tls, ca) = server_tls();
            let key = [7u8; 32];
            let server = |tls: rustls::ServerConfig| {
                let config = ServerConfig::new(tls).unwrap().stateless_reset_key(key);
                let ep = Endpoint::server("127.0.0.1:0".parse().unwrap(), config).unwrap();
                let addr = ep.local_addr().unwrap();
                giong::spawn(serve(ep));
                addr
            };
            let first = server(tls.clone());
            let second = server(tls);
            // A relay whose far side can be switched from one to the other.
            let target = Arc::new(std::sync::Mutex::new(first));
            let front = Arc::new(std::net::UdpSocket::bind("127.0.0.1:0").unwrap());
            let back = Arc::new(std::net::UdpSocket::bind("127.0.0.1:0").unwrap());
            let relay_addr = front.local_addr().unwrap();
            let client_addr = Arc::new(std::sync::Mutex::new(None));
            {
                let (front, back, target, client_addr) = (
                    front.clone(),
                    back.clone(),
                    target.clone(),
                    client_addr.clone(),
                );
                std::thread::spawn(move || {
                    let mut buf = [0u8; 65536];
                    while let Ok((n, from)) = front.recv_from(&mut buf) {
                        *client_addr.lock().unwrap() = Some(from);
                        let to = *target.lock().unwrap();
                        let _ = back.send_to(&buf[..n], to);
                    }
                });
            }
            std::thread::spawn(move || {
                let mut buf = [0u8; 65536];
                while let Ok((n, _)) = back.recv_from(&mut buf) {
                    if let Some(to) = *client_addr.lock().unwrap() {
                        let _ = front.send_to(&buf[..n], to);
                    }
                }
            });
            let client = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            let cfg = ClientConfig::new(client_tls(ca)).unwrap();
            let conn = client.connect(relay_addr, "localhost", &cfg).await.unwrap();
            assert_eq!(echo_on(&conn, b"abc").await.unwrap(), b"cba");
            // The first server is gone from the path; the second never
            // saw this connection.
            *target.lock().unwrap() = second;
            let ended = giong::time::timeout(Duration::from_secs(3), async {
                loop {
                    if echo_on(&conn, b"abc").await.is_err() {
                        break;
                    }
                }
            })
            .await;
            assert!(ended.is_ok(), "the client waited for its idle timeout");
        })
        .unwrap();
}

/// Clients that resume with 0-RTT data and never finish their handshakes
/// (from addresses that never answer, as when a recorded flight is
/// replayed to servers that do not share one session cache): past the
/// Retry bound, those handed over early but not validated make the next
/// unvalidated clients prove their address, instead of each taking a
/// connection.
#[test]
fn early_connections_that_never_validate_are_bounded() {
    giong::Builder::new()
        .workers(1)
        .recv_buffers(512, giong::net::GRO_RECV_BUFFER)
        .block_on(async {
            let (tls, ca) = server_tls();
            let config = ServerConfig::new(tls).unwrap().early_data(true);
            let server = Endpoint::server("127.0.0.1:0".parse().unwrap(), config).unwrap();
            let addr = server.local_addr().unwrap();
            let accepted = std::rc::Rc::new(std::cell::Cell::new(0usize));
            let count = accepted.clone();
            giong::spawn(async move {
                let mut held = Vec::new();
                while let Some(conn) = server.accept().await {
                    count.set(count.get() + 1);
                    held.push(conn);
                }
            });
            let mut client_tls = client_tls(ca);
            client_tls.enable_early_data = true;
            let cfg = ClientConfig::new(client_tls.clone())
                .unwrap()
                .early_data(true);
            let client = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            let crypto =
                quinn_proto::crypto::rustls::QuicClientConfig::try_from(Arc::new(client_tls))
                    .unwrap();
            let qcfg = quinn_proto::ClientConfig::new(Arc::new(crypto));
            let mut ep = quinn_proto::Endpoint::new(Default::default(), None, true, None);
            // First flights with a request in 0-RTT, one ticket each; real
            // connections fill the shared ticket store when it runs out.
            let mut flights = Vec::new();
            while flights.len() < 150 {
                let now = std::time::Instant::now();
                let (_, mut qconn) = ep.connect(now, qcfg.clone(), addr, "localhost").unwrap();
                let Some(id) = qconn.streams().open(quinn_proto::Dir::Bi) else {
                    let conn = client.connect_early(addr, "localhost", &cfg).await.unwrap();
                    conn.handshake().await.unwrap();
                    giong::time::sleep(Duration::from_millis(20)).await;
                    conn.close(0, b"");
                    continue;
                };
                qconn.send_stream(id).write(b"GET /").unwrap();
                let mut flight = Vec::new();
                loop {
                    let mut buf = Vec::new();
                    match qconn.poll_transmit(now, 1, &mut buf) {
                        Some(t) => {
                            buf.truncate(t.size);
                            flight.push(buf);
                        }
                        None => break,
                    }
                }
                flights.push(flight);
            }
            giong::time::sleep(Duration::from_millis(100)).await;
            accepted.set(0);
            // Each from an address that never answers.
            let mut sockets = Vec::new();
            for (i, flight) in flights.iter().enumerate() {
                let sock = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
                for datagram in flight {
                    sock.send_to(datagram, addr).unwrap();
                }
                sockets.push(sock);
                if i % 25 == 0 {
                    giong::time::sleep(Duration::from_millis(2)).await;
                }
            }
            giong::time::sleep(Duration::from_millis(300)).await;
            let taken = accepted.get();
            assert!(
                taken > 0,
                "none was handed over early: the test checks nothing"
            );
            assert!(
                taken <= 80,
                "{taken} unvalidated clients took a connection each"
            );
        })
        .unwrap();
}

#[test]
fn a_closed_endpoint_still_draining_refuses_new_clients_at_once() {
    giong::Builder::new()
        .recv_buffers(64, giong::net::GRO_RECV_BUFFER)
        .block_on(async {
            let (tls, ca) = server_tls();
            let server = Endpoint::server(
                "127.0.0.1:0".parse().unwrap(),
                ServerConfig::new(tls).unwrap(),
            )
            .unwrap();
            let addr = server.local_addr().unwrap();
            // One connection, held; then the endpoint goes, and the
            // connection keeps its socket open.
            giong::spawn(async move {
                let conn = server.accept().await.unwrap();
                drop(server);
                giong::time::sleep(Duration::from_secs(10)).await;
                drop(conn);
            });
            let client = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            let cfg = ClientConfig::new(client_tls(ca)).unwrap();
            let _held = client.connect(addr, "localhost", &cfg).await.unwrap();
            giong::time::sleep(Duration::from_millis(50)).await;
            let started = std::time::Instant::now();
            let refused = giong::time::timeout(
                Duration::from_secs(5),
                client.connect(addr, "localhost", &cfg),
            )
            .await
            .expect("the closed endpoint left the client to its timeout");
            assert!(refused.is_err());
            assert!(started.elapsed() < Duration::from_secs(2));
        })
        .unwrap();
}

#[test]
fn finishing_a_stream_the_peer_stopped_gives_its_code() {
    giong::Builder::new()
        .recv_buffers(64, giong::net::GRO_RECV_BUFFER)
        .block_on(async {
            let (tls, ca) = server_tls();
            let server = Endpoint::server(
                "127.0.0.1:0".parse().unwrap(),
                ServerConfig::new(tls).unwrap(),
            )
            .unwrap();
            let addr = server.local_addr().unwrap();
            giong::spawn(async move {
                let conn = server.accept().await.unwrap();
                let (_send, mut recv) = conn.accept_bi().await.unwrap();
                // "I have my answer": stop sending, code 7.
                recv.stop(7);
                giong::time::sleep(Duration::from_secs(2)).await;
            });
            let client = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            let cfg = ClientConfig::new(client_tls(ca)).unwrap();
            let conn = client.connect(addr, "localhost", &cfg).await.unwrap();
            let (mut send, _recv) = conn.open_bi().await.unwrap();
            send.write_all(b"abc").await.unwrap();
            // Something else is awaited before finishing; STOP_SENDING
            // arrives meanwhile.
            giong::time::sleep(Duration::from_millis(200)).await;
            let e = send.finish().expect_err("the peer stopped the stream");
            assert_eq!(giong_quic::reset_code(&e), Some(7), "{e}");
        })
        .unwrap();
}

#[test]
fn acknowledged_waits_until_the_peer_has_the_whole_stream() {
    giong::Builder::new()
        .recv_buffers(64, giong::net::GRO_RECV_BUFFER)
        .block_on(async {
            let (tls, ca) = server_tls();
            let server = Endpoint::server(
                "127.0.0.1:0".parse().unwrap(),
                ServerConfig::new(tls).unwrap(),
            )
            .unwrap();
            let addr = server.local_addr().unwrap();
            let (tx, rx) = std::sync::mpsc::channel();
            giong::spawn(async move {
                let conn = server.accept().await.unwrap();
                // The first stream is stopped with code 9; the second is
                // read whole.
                let (_send, mut recv) = conn.accept_bi().await.unwrap();
                recv.stop(9);
                let (_send, mut recv) = conn.accept_bi().await.unwrap();
                let read = recv.read_to_end(1 << 20).await.map(|all| all.len());
                tx.send(read).unwrap();
                // Held until the client closes it: dropping it would close
                // it before the acknowledgement of the end went out.
                let _ = conn.accept_bi().await;
            });
            let client = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            let cfg = ClientConfig::new(client_tls(ca)).unwrap();
            let conn = client.connect(addr, "localhost", &cfg).await.unwrap();
            let (mut stopped, _recv) = conn.open_bi().await.unwrap();
            stopped.write_all(b"abc").await.unwrap();
            let e = stopped
                .acknowledged()
                .await
                .expect_err("stopped by the peer");
            assert_eq!(giong_quic::reset_code(&e), Some(9), "{e}");
            // Half a megabyte is mostly still to send when finish returns;
            // once it is acknowledged, closing the connection loses none
            // of it.
            let (mut send, _recv) = conn.open_bi().await.unwrap();
            send.write_all(&vec![7; 512 << 10]).await.unwrap();
            send.finish().unwrap();
            send.acknowledged().await.unwrap();
            conn.close(0, b"");
            let mut read = None;
            for _ in 0..400 {
                read = rx.try_recv().ok();
                if read.is_some() {
                    break;
                }
                giong::time::sleep(Duration::from_millis(5)).await;
            }
            let read = read.expect("the server read the stream within 2 s");
            assert_eq!(read.unwrap(), 512 << 10);
        })
        .unwrap();
}

#[test]
fn flushed_waits_until_every_finished_stream_is_acknowledged() {
    giong::Builder::new()
        .recv_buffers(64, giong::net::GRO_RECV_BUFFER)
        .block_on(async {
            let (tls, ca) = server_tls();
            let server = Endpoint::server(
                "127.0.0.1:0".parse().unwrap(),
                ServerConfig::new(tls).unwrap(),
            )
            .unwrap();
            let addr = server.local_addr().unwrap();
            let (tx, rx) = std::sync::mpsc::channel();
            giong::spawn(async move {
                let conn = server.accept().await.unwrap();
                let mut total = 0;
                for _ in 0..3 {
                    let mut recv = conn.accept_uni().await.unwrap();
                    total += recv.read_to_end(1 << 20).await.map_or(0, |all| all.len());
                }
                tx.send(total).unwrap();
                let _ = conn.accept_bi().await;
            });
            let client = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            let cfg = ClientConfig::new(client_tls(ca)).unwrap();
            let conn = client.connect(addr, "localhost", &cfg).await.unwrap();
            // Three finished streams of 256 KiB, mostly still to send when
            // they are dropped; once flushed, closing loses none of them.
            for _ in 0..3 {
                let mut send = conn.open_uni().await.unwrap();
                send.write_all(&vec![7; 256 << 10]).await.unwrap();
                send.finish().unwrap();
            }
            // A stream still being written is not waited for.
            let mut open = conn.open_uni().await.unwrap();
            open.write_all(b"more to come").await.unwrap();
            conn.flushed().await;
            conn.close(0, b"");
            let mut total = None;
            for _ in 0..400 {
                total = rx.try_recv().ok();
                if total.is_some() {
                    break;
                }
                giong::time::sleep(Duration::from_millis(5)).await;
            }
            assert_eq!(total, Some(3 * (256 << 10)));
        })
        .unwrap();
}

/// A relay from a local address to `target`, which can be switched.
fn switchable_relay(target: Arc<std::sync::Mutex<SocketAddr>>) -> SocketAddr {
    let front = Arc::new(std::net::UdpSocket::bind("127.0.0.1:0").unwrap());
    let back = Arc::new(std::net::UdpSocket::bind("127.0.0.1:0").unwrap());
    let addr = front.local_addr().unwrap();
    let client = Arc::new(std::sync::Mutex::new(None));
    {
        let (front, back, client) = (front.clone(), back.clone(), client.clone());
        std::thread::spawn(move || {
            let mut buf = [0u8; 65536];
            while let Ok((n, from)) = front.recv_from(&mut buf) {
                *client.lock().unwrap() = Some(from);
                let to = *target.lock().unwrap();
                let _ = back.send_to(&buf[..n], to);
            }
        });
    }
    std::thread::spawn(move || {
        let mut buf = [0u8; 65536];
        while let Ok((n, _)) = back.recv_from(&mut buf) {
            if let Some(to) = *client.lock().unwrap() {
                let _ = front.send_to(&buf[..n], to);
            }
        }
    });
    addr
}

/// After a restart with fewer workers: a client whose connection IDs name
/// a worker that has no endpoint any more is still told at once that its
/// connection is gone (a stateless reset with the shared key).
#[test]
fn a_connection_id_of_a_worker_that_is_gone_gets_a_stateless_reset() {
    let (tls, ca) = server_tls();
    let key = [9u8; 32];
    // The new server: two workers, an endpoint on worker 1 only.
    let (bound, second) = std::sync::mpsc::channel();
    let rt = giong::Builder::new().workers(2).build().unwrap();
    let new_tls = tls.clone();
    std::thread::spawn(move || {
        rt.run(move |_| {
            let (tls, bound) = (new_tls.clone(), bound.clone());
            async move {
                if giong::worker_id() == 1 {
                    let config = ServerConfig::new(tls).unwrap().stateless_reset_key(key);
                    let any = "127.0.0.1:0".parse().unwrap();
                    let ep = Endpoint::server(any, config).unwrap();
                    bound.send(ep.local_addr().unwrap()).unwrap();
                    serve(ep).await;
                } else {
                    std::future::pending::<()>().await;
                }
            }
        })
        .unwrap();
    });
    let second = second.recv().unwrap();
    giong::Builder::new()
        .recv_buffers(64, giong::net::GRO_RECV_BUFFER)
        .block_on(async {
            // The old server: its connection IDs name worker 0.
            let config = ServerConfig::new(tls).unwrap().stateless_reset_key(key);
            let ep = Endpoint::server("127.0.0.1:0".parse().unwrap(), config).unwrap();
            let first = ep.local_addr().unwrap();
            giong::spawn(serve(ep));
            let target = Arc::new(std::sync::Mutex::new(first));
            let relay = switchable_relay(target.clone());
            let client = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            let cfg = ClientConfig::new(client_tls(ca)).unwrap();
            let conn = client.connect(relay, "localhost", &cfg).await.unwrap();
            assert_eq!(echo_on(&conn, b"abc").await.unwrap(), b"cba");
            *target.lock().unwrap() = second;
            let ended = giong::time::timeout(Duration::from_secs(3), async {
                while echo_on(&conn, b"abc").await.is_ok() {}
            })
            .await;
            assert!(ended.is_ok(), "the client waited for its idle timeout");
        })
        .unwrap();
}

#[test]
fn acknowledged_after_a_reset_waits_for_the_reset_to_be_acknowledged() {
    giong::Builder::new()
        .recv_buffers(64, giong::net::GRO_RECV_BUFFER)
        .block_on(async {
            let (tls, ca) = server_tls();
            let server = Endpoint::server(
                "127.0.0.1:0".parse().unwrap(),
                ServerConfig::new(tls).unwrap(),
            )
            .unwrap();
            let addr = server.local_addr().unwrap();
            let (tx, rx) = std::sync::mpsc::channel();
            giong::spawn(async move {
                let conn = server.accept().await.unwrap();
                let (_send, mut recv) = conn.accept_bi().await.unwrap();
                let read = recv.read_to_end(1 << 20).await;
                tx.send(read.err().and_then(|e| giong_quic::reset_code(&e)))
                    .unwrap();
                let _ = conn.accept_bi().await;
            });
            let client = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            let cfg = ClientConfig::new(client_tls(ca)).unwrap();
            let conn = client.connect(addr, "localhost", &cfg).await.unwrap();
            let (mut send, _recv) = conn.open_bi().await.unwrap();
            send.write_all(b"abc").await.unwrap();
            send.reset(5);
            // quinn-proto gives no event for the acknowledgement of a reset;
            // a round trip here takes well under a millisecond. (A future
            // polled for another reason, such as a timeout running out,
            // sees it, so the time is what tells.)
            let start = std::time::Instant::now();
            send.acknowledged().await.unwrap();
            let took = start.elapsed();
            assert!(took < Duration::from_secs(1), "{took:?}");
            let mut code = None;
            for _ in 0..400 {
                code = rx.try_recv().ok();
                if code.is_some() {
                    break;
                }
                giong::time::sleep(Duration::from_millis(5)).await;
            }
            assert_eq!(code.expect("the server saw the reset"), Some(5));
        })
        .unwrap();
}

#[test]
fn flushed_does_not_wait_for_early_streams_not_accepted_yet() {
    giong::Builder::new()
        .recv_buffers(64, giong::net::GRO_RECV_BUFFER)
        .block_on(async {
            let (tls, ca) = server_tls();
            let config = ServerConfig::new(tls).unwrap().early_data(true);
            let server = Endpoint::server("127.0.0.1:0".parse().unwrap(), config).unwrap();
            let addr = server.local_addr().unwrap();
            let (tx, rx) = std::sync::mpsc::channel();
            giong::spawn(async move {
                // The first connection only leaves a ticket behind.
                let conn = server.accept().await.unwrap();
                let (mut send, mut recv) = conn.accept_bi().await.unwrap();
                let _ = recv.read_to_end(64).await;
                let _ = send.finish();
                let _ = conn.accept_bi().await;
                // The second one opens a stream in early data, which waits
                // to be accepted while the server shuts the connection down.
                let conn = server.accept().await.unwrap();
                let early = conn.handshake().await.unwrap();
                let flushed = giong::time::timeout(Duration::from_secs(2), conn.flushed())
                    .await
                    .is_ok();
                let accepted = conn.accept_bi().await.map(|(_, recv)| recv.is_early());
                tx.send((early, flushed, accepted.ok())).unwrap();
                let _ = conn.accept_bi().await;
            });
            let client = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            let cfg = ClientConfig::new(client_tls(ca)).unwrap().early_data(true);
            let conn = client.connect_early(addr, "localhost", &cfg).await.unwrap();
            let (mut send, mut recv) = conn.open_bi().await.unwrap();
            send.write_all(b"one").await.unwrap();
            send.finish().unwrap();
            let _ = recv.read_to_end(64).await;
            assert!(!conn.handshake().await.unwrap());
            conn.close(0, b"");
            drop((send, recv, conn));

            let conn = client.connect_early(addr, "localhost", &cfg).await.unwrap();
            let (mut send, _recv) = conn.open_bi().await.unwrap();
            assert!(send.is_early());
            send.write_all(b"early").await.unwrap();
            let mut seen = None;
            for _ in 0..800 {
                seen = rx.try_recv().ok();
                if seen.is_some() {
                    break;
                }
                giong::time::sleep(Duration::from_millis(5)).await;
            }
            let (early, flushed, accepted) = seen.expect("the server answered within 4 s");
            assert!(early, "the stream came in early data");
            assert_eq!(accepted, Some(true), "it waited to be accepted, early");
            assert!(flushed, "flushed waited for a stream nobody had accepted");
        })
        .unwrap();
}

#[test]
fn flushed_after_refused_early_data_waits_for_the_new_streams() {
    giong::Builder::new()
        .recv_buffers(64, giong::net::GRO_RECV_BUFFER)
        .block_on(async {
            let (tls, ca) = server_tls();
            // As in early_data_the_server_refuses_fails_its_streams_and_not_the_connection:
            // a ticket of the first server means nothing to the second.
            let mut other = tls.clone();
            other.session_storage = rustls::server::ServerSessionMemoryCache::new(256);
            let (first, _) = early_server(tls, true);
            let config = ServerConfig::new(other).unwrap().early_data(true);
            let second = Endpoint::server("127.0.0.1:0".parse().unwrap(), config).unwrap();
            let second_addr = second.local_addr().unwrap();
            let (tx, rx) = std::sync::mpsc::channel();
            giong::spawn(async move {
                let conn = second.accept().await.unwrap();
                let (_send, mut recv) = conn.accept_bi().await.unwrap();
                let read = recv.read_to_end(1 << 20).await.map(|all| all.len());
                tx.send(read).unwrap();
                let _ = conn.accept_bi().await;
            });
            let client = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            let cfg = ClientConfig::new(client_tls(ca)).unwrap().early_data(true);
            let conn = client.connect(first, "localhost", &cfg).await.unwrap();
            assert_eq!(echo_on(&conn, b"one").await.unwrap(), b"eno");
            conn.close(0, b"");
            drop(conn);

            let conn = client
                .connect_early(second_addr, "localhost", &cfg)
                .await
                .unwrap();
            // Opened in early data the server refuses, and held unfinished.
            let (refused, _r) = conn.open_bi().await.unwrap();
            assert!(refused.is_early());
            assert!(!conn.handshake().await.unwrap());
            // Half a megabyte is mostly still to send when finish returns.
            let (mut send, _recv) = conn.open_bi().await.unwrap();
            send.write_all(&vec![7; 512 << 10]).await.unwrap();
            send.finish().unwrap();
            conn.flushed().await;
            conn.close(0, b"");
            let mut read = None;
            for _ in 0..400 {
                read = rx.try_recv().ok();
                if read.is_some() {
                    break;
                }
                giong::time::sleep(Duration::from_millis(5)).await;
            }
            let read = read.expect("the server read the stream within 2 s");
            assert_eq!(read.unwrap(), 512 << 10);
            drop(refused);
        })
        .unwrap();
}

/// A quinn client whose 1-RTT packet protection, once armed, replaces the
/// plaintext of the next short-header packet that has room with one
/// MAX_STREAM_DATA frame naming `stream` (then PADDING). quinn-proto never
/// sends such a frame itself; this is the only way to put one on the wire
/// inside a real connection.
mod forged_frame {
    use std::any::Any;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    use quinn_proto::crypto::{
        self, ExportKeyingMaterialError, HeaderKey, KeyPair, Keys, PacketKey, Session,
    };
    use quinn_proto::transport_parameters::TransportParameters;
    use quinn_proto::{ConnectError, ConnectionId, Side, TransportError};

    /// The stream id the next 1-RTT packet with room names, or `u64::MAX`
    /// while disarmed. Taken (reset to disarmed) by the packet that carries it.
    pub struct Arm(pub AtomicU64);

    impl Arm {
        pub fn new() -> Arc<Self> {
            Arc::new(Self(AtomicU64::new(u64::MAX)))
        }
    }

    pub struct Config {
        pub inner: Arc<dyn crypto::ClientConfig>,
        pub arm: Arc<Arm>,
    }

    impl crypto::ClientConfig for Config {
        fn start_session(
            self: Arc<Self>,
            version: u32,
            server_name: &str,
            params: &TransportParameters,
        ) -> Result<Box<dyn Session>, ConnectError> {
            let inner = self
                .inner
                .clone()
                .start_session(version, server_name, params)?;
            Ok(Box::new(Tls {
                inner,
                arm: self.arm.clone(),
            }))
        }
    }

    struct Tls {
        inner: Box<dyn Session>,
        arm: Arc<Arm>,
    }

    impl Session for Tls {
        fn initial_keys(&self, dst_cid: &ConnectionId, side: Side) -> Keys {
            self.inner.initial_keys(dst_cid, side)
        }
        fn handshake_data(&self) -> Option<Box<dyn Any>> {
            self.inner.handshake_data()
        }
        fn peer_identity(&self) -> Option<Box<dyn Any>> {
            self.inner.peer_identity()
        }
        fn early_crypto(&self) -> Option<(Box<dyn HeaderKey>, Box<dyn PacketKey>)> {
            self.inner.early_crypto()
        }
        fn early_data_accepted(&self) -> Option<bool> {
            self.inner.early_data_accepted()
        }
        fn is_handshaking(&self) -> bool {
            self.inner.is_handshaking()
        }
        fn read_handshake(&mut self, buf: &[u8]) -> Result<bool, TransportError> {
            self.inner.read_handshake(buf)
        }
        fn transport_parameters(&self) -> Result<Option<TransportParameters>, TransportError> {
            self.inner.transport_parameters()
        }
        // Handshake keys protect long-header packets only, which `Forge`
        // leaves alone, so every key set can be wrapped the same way.
        fn write_handshake(&mut self, buf: &mut Vec<u8>) -> Option<Keys> {
            let keys = self.inner.write_handshake(buf)?;
            Some(Keys {
                header: keys.header,
                packet: KeyPair {
                    local: Box::new(Forge {
                        inner: keys.packet.local,
                        arm: self.arm.clone(),
                    }),
                    remote: keys.packet.remote,
                },
            })
        }
        fn next_1rtt_keys(&mut self) -> Option<KeyPair<Box<dyn PacketKey>>> {
            self.inner.next_1rtt_keys()
        }
        fn is_valid_retry(&self, orig: &ConnectionId, header: &[u8], payload: &[u8]) -> bool {
            self.inner.is_valid_retry(orig, header, payload)
        }
        fn export_keying_material(
            &self,
            output: &mut [u8],
            label: &[u8],
            context: &[u8],
        ) -> Result<(), ExportKeyingMaterialError> {
            self.inner.export_keying_material(output, label, context)
        }
    }

    struct Forge {
        inner: Box<dyn PacketKey>,
        arm: Arc<Arm>,
    }

    impl PacketKey for Forge {
        fn encrypt(&self, packet: u64, buf: &mut [u8], header_len: usize) {
            // MAX_STREAM_DATA: type 0x11, the stream id as an 8-byte
            // varint, a 1-byte offset. Header protection is applied after
            // this call, so the first byte still tells a short header (bit
            // 0x80 clear) from a long one.
            let end = buf.len() - self.inner.tag_len();
            if buf[0] & 0x80 == 0 && end - header_len >= 10 {
                let id = self.arm.0.load(Ordering::Relaxed);
                if id != u64::MAX
                    && self
                        .arm
                        .0
                        .compare_exchange(id, u64::MAX, Ordering::Relaxed, Ordering::Relaxed)
                        .is_ok()
                {
                    let frame = &mut buf[header_len..end];
                    frame.fill(0);
                    frame[0] = 0x11;
                    frame[1..9].copy_from_slice(&(id | 0xc0 << 56).to_be_bytes());
                    frame[9] = 0x3f;
                }
            }
            self.inner.encrypt(packet, buf, header_len)
        }
        fn decrypt(
            &self,
            packet: u64,
            header: &[u8],
            payload: &mut bytes::BytesMut,
        ) -> Result<(), crypto::CryptoError> {
            self.inner.decrypt(packet, header, payload)
        }
        fn tag_len(&self) -> usize {
            self.inner.tag_len()
        }
        fn confidentiality_limit(&self) -> u64 {
            self.inner.confidentiality_limit()
        }
        fn integrity_limit(&self) -> u64 {
            self.inner.integrity_limit()
        }
    }
}

/// RUSTSEC-2026-0523: one MAX_STREAM_DATA frame naming a client-initiated
/// bidirectional stream far past the server's stream limit once made the
/// server open every stream below it, so `accept_bi` handed out up to 2^40
/// streams. With quinn-proto 0.11.19 (giong-quic's floor) the frame closes
/// the connection with STREAM_LIMIT_ERROR, and the server accepts no more
/// streams than its limit.
#[test]
fn max_stream_data_past_the_stream_limit_opens_no_streams() {
    const LIMIT: u32 = 8;
    let (tls, ca) = server_tls();
    let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let done = Arc::new(AtomicBool::new(false));
    let (tx, rx) = std::sync::mpsc::channel::<SocketAddr>();
    let server = {
        let (accepted, done) = (accepted.clone(), done.clone());
        std::thread::spawn(move || {
            giong::Builder::new()
                .recv_buffers(64, giong::net::GRO_RECV_BUFFER)
                .block_on(async move {
                    let config = ServerConfig::new(tls)
                        .unwrap()
                        .transport(TransportConfig::default().max_streams(LIMIT, LIMIT));
                    let ep = Endpoint::server("127.0.0.1:0".parse().unwrap(), config).unwrap();
                    tx.send(ep.local_addr().unwrap()).unwrap();
                    // Counts every stream handed out. The connection may be
                    // closed before `accept` hands it out (the forged frame
                    // can share a datagram with the client's Finished), which
                    // counts as none. Stops well past the limit so that a
                    // server handing out streams without bound fails the
                    // assertion below instead of running out of memory.
                    giong::spawn(async move {
                        while let Some(conn) = ep.accept().await {
                            let accepted = accepted.clone();
                            giong::spawn(async move {
                                while conn.accept_bi().await.is_ok() {
                                    if accepted.fetch_add(1, Ordering::Relaxed) > 4 * LIMIT as usize
                                    {
                                        break;
                                    }
                                }
                            });
                        }
                    });
                    while !done.load(Ordering::Relaxed) {
                        giong::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .unwrap();
        })
    };
    let addr = rx.recv().unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (reason, sent) = rt.block_on(async move {
        let arm = forged_frame::Arm::new();
        let inner = quinn::crypto::rustls::QuicClientConfig::try_from(client_tls(ca)).unwrap();
        let crypto = forged_frame::Config {
            inner: Arc::new(inner),
            arm: arm.clone(),
        };
        let mut ep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        ep.set_default_client_config(quinn::ClientConfig::new(Arc::new(crypto)));
        let conn = ep.connect(addr, "localhost").unwrap().await.unwrap();
        // Client-initiated bidirectional stream 2^40 (id = index * 4).
        arm.0.store(1 << 42, Ordering::Relaxed);
        let (mut send, _recv) = conn.open_bi().await.unwrap();
        // A stream frame with room for the forged frame.
        let _ = send.write_all(&[7; 200]).await;
        let reason = tokio::time::timeout(Duration::from_secs(20), conn.closed()).await;
        (reason, arm.0.load(Ordering::Relaxed) == u64::MAX)
    });
    done.store(true, Ordering::Relaxed);
    server.join().unwrap();
    assert!(sent, "the forged frame was never sent");
    let n = accepted.load(Ordering::Relaxed);
    assert!(
        n <= LIMIT as usize,
        "{n} streams accepted past a limit of {LIMIT}"
    );
    match reason.expect("the server kept the connection") {
        quinn::ConnectionError::ConnectionClosed(close) => assert_eq!(
            close.error_code,
            quinn_proto::TransportErrorCode::STREAM_LIMIT_ERROR,
            "{close}"
        ),
        other => panic!("closed with {other:?}"),
    }
}
