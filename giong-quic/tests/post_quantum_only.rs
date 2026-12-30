//! `GIONG_TLS_KX=post-quantum-only` over QUIC: configurations giong-quic
//! builds offer and accept only the post-quantum hybrids (X25519MLKEM768
//! first), and a client refused by a server without them fails with
//! `GIONG-E2016`.
//!
//! The variable is read once per process, so this file is a test binary of
//! its own and its one test sets it before any configuration is built.

use std::sync::Arc;

use giong::error::{code, Code};
use giong_quic::{ClientConfig, Endpoint, ServerConfig};

const ALPN: &[u8] = b"giong-test";

/// *ring*'s classical provider: a peer that has never heard of ML-KEM.
#[allow(deprecated)] // *ring* alone: a peer without post-quantum groups
fn classical() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

async fn serve(ep: Endpoint) {
    while let Some(conn) = ep.accept().await {
        giong::spawn(async move {
            while let Ok((mut send, mut recv)) = conn.accept_bi().await {
                let data = recv.read_to_end(1 << 10).await.unwrap();
                send.write_all(&data).await.unwrap();
                send.finish().unwrap();
            }
        });
    }
}

/// A server on loopback: its address.
fn server(config: ServerConfig) -> std::net::SocketAddr {
    let ep = Endpoint::server("127.0.0.1:0".parse().unwrap(), config).unwrap();
    let addr = ep.local_addr().unwrap();
    giong::spawn(serve(ep));
    addr
}

#[test]
fn only_post_quantum_peers_get_through() {
    // Before any configuration exists: the variable is read once.
    std::env::set_var("GIONG_TLS_KX", "post-quantum-only");
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let cert_pem = cert.cert.pem();
    let key_pem = cert.key_pair.serialize_pem();
    let der = cert.cert.der().clone();
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der());

    giong::Builder::new()
        .block_on(async move {
            let ours = ServerConfig::from_pem(cert_pem.as_bytes(), key_pem.as_bytes())
                .unwrap()
                .alpn(&[ALPN]);
            let ours = server(ours);
            let client = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            let cfg = ClientConfig::with_root_pem(cert_pem.as_bytes())
                .unwrap()
                .alpn(&[ALPN]);

            // Both sides giong-quic: X25519MLKEM768, as without the setting.
            let conn = client.connect(ours, "localhost", &cfg).await.unwrap();
            let (mut send, mut recv) = conn.open_bi().await.unwrap();
            send.write_all(b"pq").await.unwrap();
            send.finish().unwrap();
            assert_eq!(recv.read_to_end(1 << 10).await.unwrap(), b"pq");

            // A server without X25519MLKEM768 refuses this client.
            let mut tls = rustls::ServerConfig::builder_with_provider(classical())
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![der.clone()], key.into())
                .unwrap();
            tls.alpn_protocols = vec![ALPN.to_vec()];
            let theirs = server(ServerConfig::new(tls).unwrap());
            let e = match client.connect(theirs, "localhost", &cfg).await {
                Ok(_) => panic!("a classical server took a post-quantum-only client"),
                Err(e) => e,
            };
            assert_eq!(code(&e), Some(Code::TlsNotPostQuantum), "{e}");

            // A client without it is refused by this server.
            let mut roots = rustls::RootCertStore::empty();
            roots.add(der).unwrap();
            let mut tls = rustls::ClientConfig::builder_with_provider(classical())
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth();
            tls.alpn_protocols = vec![ALPN.to_vec()];
            let cfg = ClientConfig::new(tls).unwrap();
            assert!(client.connect(ours, "localhost", &cfg).await.is_err());
        })
        .unwrap();
}
