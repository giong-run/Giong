//! A TLS 1.3 connection taken out of its stream (`TlsStream::detach`) and
//! taken up again from its descriptor and state (`TlsStream::attach`), as a
//! new process does on deploy: the client goes on with the same connection,
//! with no new handshake.
#![cfg(all(feature = "unstable-handoff", target_os = "linux"))]

use std::future::Future;
use std::io::{Read, Write};
use std::net::TcpStream as StdTcpStream;
use std::os::fd::AsRawFd;
use std::sync::{mpsc, Arc};
use std::time::Duration;

use giong::net::{TcpListener, TcpStream};
use giong_tls::rustls::pki_types::{CertificateDer, ServerName};
use giong_tls::rustls::{self, ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use giong_tls::{Certificates, HandoffState, TlsAcceptor, TlsStream};

#[allow(deprecated)] // *ring* alone: a peer without post-quantum groups
fn setup(
    suites: Option<&'static [rustls::SupportedCipherSuite]>,
) -> (TlsAcceptor, Arc<ClientConfig>) {
    let key = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let acceptor = TlsAcceptor::with_certificates(
        &Certificates::from_pem(
            key.cert.pem().as_bytes(),
            key.key_pair.serialize_pem().as_bytes(),
        )
        .unwrap(),
    )
    .unwrap();
    let mut roots = RootCertStore::empty();
    roots
        .add(CertificateDer::from(key.cert.der().to_vec()))
        .unwrap();
    let mut provider = rustls::crypto::ring::default_provider();
    if let Some(suites) = suites {
        provider.cipher_suites = suites.to_vec();
    }
    let client = ClientConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    (acceptor, Arc::new(client))
}

async fn recv_exact(tls: &TlsStream, n: usize) -> Vec<u8> {
    let mut got = Vec::new();
    while got.len() < n {
        let chunk = tls.recv().await.unwrap();
        assert!(!chunk.is_empty(), "the client closed early");
        got.extend_from_slice(&chunk);
    }
    got
}

/// Moves the stream out and back in, through the descriptor and the
/// state's bytes only (as across processes: the bytes are copied).
async fn hand_over(tls: TlsStream) -> TlsStream {
    let (fd, state) = tls.detach().await.map_err(|(_, e)| e).unwrap();
    let bytes = state.as_bytes().to_vec();
    drop(state);
    let tcp = TcpStream::from_std(StdTcpStream::from(fd));
    TlsStream::attach(tcp, HandoffState::from_bytes(bytes)).unwrap()
}

/// The client sends `ping N`, the server answers `pong N`; between rounds
/// the server hands the connection over. With `early`, the client's next
/// message is sent before the hand-over, so it is in the socket or in the
/// driver's queue when the stream is detached, and has to come along.
fn rounds(suites: Option<&'static [rustls::SupportedCipherSuite]>, early: bool) {
    let (acceptor, client) = setup(suites);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (sent_tx, sent_rx) = mpsc::channel::<()>();
    let client = std::thread::spawn(move || {
        let tcp = StdTcpStream::connect(addr).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let name = ServerName::try_from("localhost").unwrap();
        let mut tls = StreamOwned::new(ClientConnection::new(client, name).unwrap(), tcp);
        for round in 0..5u8 {
            let mut pong = [0u8; 6];
            if !(early && round > 0) {
                tls.write_all(&[b'p', b'i', b'n', b'g', b' ', b'0' + round])
                    .unwrap();
            }
            tls.read_exact(&mut pong).unwrap();
            assert_eq!(&pong, &[b'p', b'o', b'n', b'g', b' ', b'0' + round]);
            if early && round < 4 {
                tls.write_all(&[b'p', b'i', b'n', b'g', b' ', b'1' + round])
                    .unwrap();
                tls.flush().unwrap();
                let _ = sent_tx.send(());
            }
        }
        // One connection, one handshake, never resumed.
        assert_eq!(tls.conn.handshake_kind(), Some(rustls::HandshakeKind::Full));
        // Wait for the server to close first: it hands the connection over
        // once more after the last pong, and a detach refuses a connection
        // whose peer has already ended its side.
        let mut rest = Vec::new();
        let _ = tls.read_to_end(&mut rest);
        assert!(rest.is_empty(), "the server sent more than asked");
    });
    giong::block_on(async move {
        let listener = TcpListener::from_std(listener);
        let tcp = listener.accept().await.unwrap();
        let mut tls = acceptor.accept(tcp).await.unwrap();
        for round in 0..5u8 {
            let ping = recv_exact(&tls, 6).await;
            assert_eq!(ping, [b'p', b'i', b'n', b'g', b' ', b'0' + round]);
            let pong = vec![b'p', b'o', b'n', b'g', b' ', b'0' + round];
            tls.write_all(pong).await.0.unwrap();
            if early && round < 4 {
                sent_rx.recv().unwrap();
                // Long enough for the bytes to reach the socket, or the
                // driver's queue on io_uring.
                giong::time::sleep(Duration::from_millis(20)).await;
            }
            tls = hand_over(tls).await;
        }
    });
    client.join().unwrap();
}

#[test]
fn a_connection_goes_on_after_it_is_handed_over() {
    rounds(None, false);
}

#[test]
fn bytes_received_before_the_hand_over_come_along() {
    rounds(None, true);
}

#[test]
fn every_tls_1_3_suite_hands_over() {
    use rustls::crypto::ring::cipher_suite as cs;
    static AES128: [rustls::SupportedCipherSuite; 1] = [cs::TLS13_AES_128_GCM_SHA256];
    static AES256: [rustls::SupportedCipherSuite; 1] = [cs::TLS13_AES_256_GCM_SHA384];
    static CHACHA: [rustls::SupportedCipherSuite; 1] = [cs::TLS13_CHACHA20_POLY1305_SHA256];
    for suites in [&AES128[..], &AES256[..], &CHACHA[..]] {
        rounds(Some(suites), true);
    }
}

#[test]
fn a_state_of_another_version_or_cut_short_is_refused() {
    let tcp = || {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        StdTcpStream::connect(l.local_addr().unwrap()).unwrap()
    };
    giong::block_on(async move {
        for bad in [&b""[..], b"GTH", b"GTH\x02", b"XYZ\x01", b"GTH\x01\x00\x01"] {
            let err = TlsStream::attach(
                TcpStream::from_std(tcp()),
                HandoffState::from_bytes(bad.to_vec()),
            )
            .unwrap_err();
            assert!(err.to_string().contains("not usable"), "{err}");
            assert_eq!(
                giong::error::code(&err),
                Some(giong::error::Code::HandoffState),
                "{err}"
            );
        }
    });
}

/// On io_uring a connection whose client has ended its side does not move,
/// and `detach` gives the stream back: what the client had sent can still
/// be read, and answered.
#[test]
fn a_stream_given_back_by_detach_still_works() {
    let (acceptor, client) = setup(None);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (ended_tx, ended_rx) = mpsc::channel();
    let client = std::thread::spawn(move || {
        let tcp = StdTcpStream::connect(addr).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let name = ServerName::try_from("localhost").unwrap();
        let mut tls = StreamOwned::new(ClientConnection::new(client, name).unwrap(), tcp);
        tls.write_all(b"ping").unwrap();
        let mut pong = [0u8; 4];
        tls.read_exact(&mut pong).unwrap();
        tls.write_all(b"last").unwrap();
        tls.sock.shutdown(std::net::Shutdown::Write).unwrap();
        ended_tx.send(()).unwrap();
        // The answer to it, on the half that is still open.
        tls.read_exact(&mut pong).unwrap();
        assert_eq!(&pong, b"seen");
    });
    giong::block_on(async move {
        let listener = TcpListener::from_std(listener);
        let tls = acceptor
            .accept(listener.accept().await.unwrap())
            .await
            .unwrap();
        assert_eq!(recv_exact(&tls, 4).await, b"ping");
        // A receive the driver goes on with after it is given up.
        {
            let mut recv = std::pin::pin!(tls.recv());
            std::future::poll_fn(|cx| {
                assert!(recv.as_mut().poll(cx).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
        }
        tls.write_all(&b"pong"[..]).await.0.unwrap();
        // The end of the client's side is in the socket. On io_uring, wait
        // until the driver has taken what came before it, too: then the
        // end is all that is left there, and the stream does not move.
        ended_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        let fd = tls.tcp().as_raw_fd();
        for _ in 0..200 {
            let mut byte = 0u8;
            let flags = libc::MSG_PEEK | libc::MSG_DONTWAIT;
            // SAFETY: at most one byte, written to a live one.
            let n = unsafe { libc::recv(fd, (&mut byte as *mut u8).cast(), 1, flags) };
            if n == 0 {
                break;
            }
            giong::time::sleep(Duration::from_millis(1)).await;
        }
        let tls = match tls.detach().await {
            Err((tls, _)) => tls,
            // epoll leaves all of it in the socket, and it moves along.
            Ok((fd, state)) => {
                TlsStream::attach(TcpStream::from_std(StdTcpStream::from(fd)), state).unwrap()
            }
        };
        assert_eq!(recv_exact(&tls, 4).await, b"last");
        tls.write_all(&b"seen"[..]).await.0.unwrap();
    });
    client.join().unwrap();
}
