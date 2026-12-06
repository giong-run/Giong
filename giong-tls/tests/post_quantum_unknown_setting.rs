//! `GIONG_TLS_KX` set to a value giong-tls does not know, here a slip of
//! `post-quantum-only`: it is taken as `post-quantum-only`, so classical
//! peers are refused, and the refusal names the value. A setting meant to
//! refuse them must not let them through for a typing slip.
//!
//! The variable is read once per process: a test binary of its own.

mod pq_only;

use giong_tls::{rustls, Certificates, TlsAcceptor, TlsConnector};
use pq_only::{certificate, classical_client, classical_server, connect, refused};

#[test]
fn an_unknown_value_refuses_classical_peers() {
    std::env::set_var("GIONG_TLS_KX", "post-quantum_only");
    let (cert, key) = certificate();
    let certs = Certificates::from_pem(cert.as_bytes(), key.as_bytes()).unwrap();
    let acceptor = TlsAcceptor::with_certificates(&certs).unwrap();
    let connector = TlsConnector::with_root_pem(cert.as_bytes()).unwrap();

    giong::block_on(async move {
        let (server, client) = connect(acceptor.clone(), connector.clone()).await;
        server.unwrap();
        client.unwrap();

        let all = rustls::ALL_VERSIONS;
        let (server, client) = connect(acceptor, classical_client(&cert, all)).await;
        assert!(refused(&server), "{server:?}");
        let e = server.unwrap_err().to_string();
        assert!(e.contains("\"post-quantum_only\""), "{e}");
        assert!(e.contains("not a value giong-tls knows"), "{e}");
        assert!(client.is_err());

        let (server, client) = connect(classical_server(&cert, &key), connector).await;
        assert!(refused(&client), "{client:?}");
        assert!(server.is_err());
    });
}
