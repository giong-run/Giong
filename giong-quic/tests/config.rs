//! The stable configuration API, without rustls: certificates in PEM or DER,
//! ALPN, and what is refused.

use giong::error::Code;
use giong_quic::{CertificateDer, ClientConfig, Endpoint, PrivateKeyDer, ServerConfig};

fn identity() -> (String, String) {
    let made = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    (made.cert.pem(), made.key_pair.serialize_pem())
}

fn code(e: &std::io::Error) -> Option<Code> {
    giong::error::code(e)
}

#[test]
fn a_server_from_pem_and_a_client_trusting_it_talk() {
    let (cert, key) = identity();
    let server = ServerConfig::from_pem(cert.as_bytes(), key.as_bytes())
        .unwrap()
        .alpn(&[b"other", b"giong-test"]);
    let client = ClientConfig::with_root_pem(cert.as_bytes())
        .unwrap()
        .alpn(&[b"giong-test"]);
    giong::Builder::new()
        .recv_buffers(64, giong::net::GRO_RECV_BUFFER)
        .block_on(async move {
            let ep = Endpoint::server("127.0.0.1:0".parse().unwrap(), server).unwrap();
            let addr = ep.local_addr().unwrap();
            giong::spawn(async move {
                let conn = ep.accept().await.unwrap();
                let (mut send, mut recv) = conn.accept_bi().await.unwrap();
                let mut req = recv.read_to_end(1024).await.unwrap();
                req.reverse();
                send.write_all(&req).await.unwrap();
                send.finish().unwrap();
                // Until the client has read the answer.
                let _ = conn.accept_bi().await;
            });
            let ep = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            let conn = ep.connect(addr, "localhost", &client).await.unwrap();
            let (mut send, mut recv) = conn.open_bi().await.unwrap();
            send.write_all(b"stable").await.unwrap();
            send.finish().unwrap();
            assert_eq!(recv.read_to_end(1024).await.unwrap(), b"elbats");
            conn.close(0, b"");
        })
        .unwrap();
}

#[test]
fn der_certificates_work_as_pem_does() {
    let made = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let der: CertificateDer<'static> = made.cert.der().clone();
    let key = PrivateKeyDer::Pkcs8(made.key_pair.serialize_der().into());
    ServerConfig::with_single_cert(vec![der.clone()], key).unwrap();
    ClientConfig::with_roots([der]).unwrap();
}

#[test]
fn a_configuration_without_alpn_is_refused_where_it_is_used() {
    let (cert, key) = identity();
    let server = ServerConfig::from_pem(cert.as_bytes(), key.as_bytes()).unwrap();
    let client = ClientConfig::with_root_pem(cert.as_bytes()).unwrap();
    giong::block_on(async move {
        let e = Endpoint::server("127.0.0.1:0".parse().unwrap(), server.clone())
            .err()
            .unwrap();
        assert_eq!(code(&e), Some(Code::QuicConfig), "{e}");
        // ALPN given afterwards is enough.
        let ep = Endpoint::server("127.0.0.1:0".parse().unwrap(), server.alpn(&[b"x"])).unwrap();
        let addr = ep.local_addr().unwrap();
        let ep = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        let e = ep.connect(addr, "localhost", &client).await.err().unwrap();
        assert_eq!(code(&e), Some(Code::QuicConfig), "{e}");
    });
}

#[test]
fn unusable_certificates_and_keys_are_refused() {
    let (cert, key) = identity();
    let (_, other_key) = identity();
    for (cert, key) in [
        ("", key.as_str()),
        (
            "-----BEGIN CERTIFICATE-----\nnot base64\n-----END CERTIFICATE-----\n",
            key.as_str(),
        ),
        (cert.as_str(), ""),
        // A key that is not the certificate's.
        (cert.as_str(), other_key.as_str()),
    ] {
        let e = ServerConfig::from_pem(cert.as_bytes(), key.as_bytes())
            .err()
            .unwrap();
        assert_eq!(code(&e), Some(Code::QuicConfig), "{e}");
    }
    for roots in ["", key.as_str()] {
        let e = ClientConfig::with_root_pem(roots.as_bytes()).err().unwrap();
        assert_eq!(code(&e), Some(Code::QuicConfig), "{e}");
    }
    let e = ClientConfig::with_roots([]).err().unwrap();
    assert_eq!(code(&e), Some(Code::QuicConfig), "{e}");
}

/// The suites of a provider are those of TLS 1.2 as well as 1.3, whichever
/// version the configuration allows, so they do not tell. (rustls has TLS
/// 1.2 in every build with giong-tls.)
#[cfg(feature = "unstable-rustls")]
#[test]
#[allow(deprecated)] // *ring* alone: a peer without post-quantum groups
fn a_tls_configuration_that_allows_no_tls_1_3_is_refused() {
    use giong_quic::rustls::{self, version::TLS12};
    let provider = || std::sync::Arc::new(rustls::crypto::ring::default_provider());
    let made = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let der: CertificateDer<'static> = made.cert.der().clone();
    let key = PrivateKeyDer::Pkcs8(made.key_pair.serialize_der().into());
    let mut server = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&TLS12])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![der.clone()], key)
        .unwrap();
    server.alpn_protocols = vec![b"x".to_vec()];
    let mut roots = rustls::RootCertStore::empty();
    roots.add(der).unwrap();
    let mut client = rustls::ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&TLS12])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    client.alpn_protocols = vec![b"x".to_vec()];
    let e = ServerConfig::new(server).err().expect("a server");
    assert_eq!(code(&e), Some(Code::QuicConfig), "{e}");
    let e = ClientConfig::new(client).err().expect("a client");
    assert_eq!(code(&e), Some(Code::QuicConfig), "{e}");
}

/// A server whose certificate and private key are ML-DSA (an OpenSSL 3.5
/// chain: root ML-DSA-87, intermediate ML-DSA-65, leaf ML-DSA-44) signs
/// its handshake with giong's own ML-DSA, and the client checks it.
#[test]
fn a_server_signs_with_an_ml_dsa_key() {
    const SERVER: &[u8] = include_bytes!("../../giong-tls/tests/data/mldsa/server.pem");
    const INTERMEDIATE: &[u8] = include_bytes!("../../giong-tls/tests/data/mldsa/intermediate.pem");
    const KEY: &[u8] = include_bytes!("../../giong-tls/tests/data/mldsa/server.key");
    const ROOT: &[u8] = include_bytes!("../../giong-tls/tests/data/mldsa/root.pem");
    let chain = [SERVER, INTERMEDIATE].concat();
    let server = ServerConfig::from_pem(&chain, KEY)
        .unwrap()
        .alpn(&[b"giong-test"]);
    let client = ClientConfig::with_root_pem(ROOT)
        .unwrap()
        .alpn(&[b"giong-test"]);
    giong::Builder::new()
        .recv_buffers(64, giong::net::GRO_RECV_BUFFER)
        .block_on(async move {
            let ep = Endpoint::server("127.0.0.1:0".parse().unwrap(), server).unwrap();
            let addr = ep.local_addr().unwrap();
            giong::spawn(async move {
                let conn = ep.accept().await.unwrap();
                let (mut send, mut recv) = conn.accept_bi().await.unwrap();
                let mut req = recv.read_to_end(1024).await.unwrap();
                req.reverse();
                send.write_all(&req).await.unwrap();
                send.finish().unwrap();
                let _ = conn.accept_bi().await;
            });
            let ep = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            let conn = ep.connect(addr, "localhost", &client).await.unwrap();
            let (mut send, mut recv) = conn.open_bi().await.unwrap();
            send.write_all(b"ml-dsa").await.unwrap();
            send.finish().unwrap();
            assert_eq!(recv.read_to_end(1024).await.unwrap(), b"asd-lm");
            conn.close(0, b"");
        })
        .unwrap();
}
