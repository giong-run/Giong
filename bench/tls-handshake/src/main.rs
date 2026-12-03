//! New TLS 1.3 connections, one after the other, client and server on one
//! thread over loopback: connect, handshake (ECDSA P-256 certificate), one
//! byte each way, close. Both ends set TCP_NODELAY, as an HTTP server and
//! client do. Run under callgrind by bench/tls-handshake.sh,
//! which takes the difference between two counts of connections.
//!
//!   bench-tls-handshake <stack> <full|resumed> <connections>
//!
//! Prints the microseconds a connection took.
//!
//! Stacks: `giong` (giong-tls as it comes; `GIONG_TLS_KX=classical` gives
//! the key exchange it had before, `GIONG_DRIVER` picks the driver),
//! `tokio-rustls` (rustls' defaults: aws-lc-rs, X25519MLKEM768 preferred)
//! and `tokio-rustls-ring` (rustls on *ring*: X25519).

use std::sync::Arc;
use std::time::Instant;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let usage = "bench-tls-handshake <giong|tokio-rustls|tokio-rustls-ring> <full|resumed> <n>";
    let [_, stack, mode, n] = &args[..] else {
        panic!("{usage}");
    };
    let resumed = match mode.as_str() {
        "full" => false,
        "resumed" => true,
        _ => panic!("{usage}"),
    };
    let n: usize = n.parse().expect(usage);
    let key = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).expect("a key");
    let cert = key.cert.pem();
    let key_pem = key.key_pair.serialize_pem();
    match stack.as_str() {
        "giong" => giong(&cert, &key_pem, resumed, n),
        "tokio-rustls" => tokio(
            rustls::crypto::aws_lc_rs::default_provider(),
            &key,
            resumed,
            n,
        ),
        "tokio-rustls-ring" => tokio(rustls::crypto::ring::default_provider(), &key, resumed, n),
        _ => panic!("{usage}"),
    }
}

fn giong(cert: &str, key: &str, resumed: bool, n: usize) {
    use giong::net::{TcpListener, TcpStream};
    use giong_tls::{Certificates, TlsAcceptor, TlsConnector};

    let certs = Certificates::from_pem(cert.as_bytes(), key.as_bytes()).expect("the certificate");
    let acceptor = TlsAcceptor::with_certificates(&certs).expect("the certificate");
    let cert = cert.to_string();
    giong::block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
        let addr = listener.local_addr().expect("an address");
        giong::spawn(async move {
            while let Ok(tcp) = listener.accept().await {
                tcp.set_nodelay(true).expect("TCP_NODELAY");
                let acceptor = acceptor.clone();
                giong::spawn(async move {
                    let Ok(tls) = acceptor.accept(tcp).await else {
                        return;
                    };
                    while let Ok(data) = tls.recv().await {
                        if data.is_empty() || tls.write_all(data.to_vec()).await.0.is_err() {
                            break;
                        }
                    }
                    let _ = tls.shutdown().await;
                });
            }
        });
        let connector = || TlsConnector::with_root_pem(cert.as_bytes()).expect("the root");
        let shared = connector();
        let mut resumptions = 0;
        let start = Instant::now();
        for _ in 0..n {
            // A connector of its own has no session to resume.
            let connector = if resumed { shared.clone() } else { connector() };
            let tcp = TcpStream::connect(addr).await.expect("connect");
            tcp.set_nodelay(true).expect("TCP_NODELAY");
            let tls = connector
                .connect("localhost", tcp)
                .await
                .expect("handshake");
            resumptions += usize::from(tls.resumed());
            tls.write_all(vec![b'x']).await.0.expect("send");
            assert_eq!(&tls.recv().await.expect("receive")[..], b"x");
            tls.shutdown().await.expect("close");
            while !tls.recv().await.expect("the server's close").is_empty() {}
        }
        check(resumed, resumptions, n, start);
    });
}

/// Checks that the connections were of the kind asked for, and prints the
/// microseconds each took.
fn check(resumed: bool, resumptions: usize, n: usize, start: Instant) {
    let each = start.elapsed().as_secs_f64() * 1e6 / n as f64;
    let expected = if resumed { n - 1 } else { 0 };
    assert_eq!(resumptions, expected, "resumed handshakes of {n}");
    println!("{each:.1}");
}

fn tokio(
    provider: rustls::crypto::CryptoProvider,
    key: &rcgen::CertifiedKey,
    resumed: bool,
    n: usize,
) {
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let provider = Arc::new(provider);
    let cert = CertificateDer::from(key.cert.der().to_vec());
    let private = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.key_pair.serialize_der()));
    let server = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("TLS 1.3")
        .with_no_client_auth()
        .with_single_cert(vec![cert.clone()], private)
        .expect("the certificate");
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server));
    let client = move || {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert.clone()).expect("the root");
        let config = rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .expect("TLS 1.3")
            .with_root_certificates(roots)
            .with_no_client_auth();
        tokio_rustls::TlsConnector::from(Arc::new(config))
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()
        .expect("the runtime");
    runtime.block_on(async move {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a port");
        let addr = listener.local_addr().expect("an address");
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                tcp.set_nodelay(true).expect("TCP_NODELAY");
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let Ok(mut tls) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let mut byte = [0u8; 1];
                    while let Ok(1) = tls.read(&mut byte).await {
                        if tls.write_all(&byte).await.is_err() || tls.flush().await.is_err() {
                            break;
                        }
                    }
                    let _ = tls.shutdown().await;
                });
            }
        });
        let shared = client();
        let mut resumptions = 0;
        let start = Instant::now();
        for _ in 0..n {
            let connector = if resumed { shared.clone() } else { client() };
            let tcp = tokio::net::TcpStream::connect(addr).await.expect("connect");
            tcp.set_nodelay(true).expect("TCP_NODELAY");
            let name = ServerName::try_from("localhost").expect("a name");
            let mut tls = connector.connect(name, tcp).await.expect("handshake");
            let kind = tls.get_ref().1.handshake_kind();
            resumptions += usize::from(kind == Some(rustls::HandshakeKind::Resumed));
            tls.write_all(b"x").await.expect("send");
            tls.flush().await.expect("send");
            let mut byte = [0u8; 1];
            tls.read_exact(&mut byte).await.expect("receive");
            tls.shutdown().await.expect("close");
            while tls.read(&mut byte).await.is_ok_and(|n| n > 0) {}
        }
        check(resumed, resumptions, n, start);
    });
}
