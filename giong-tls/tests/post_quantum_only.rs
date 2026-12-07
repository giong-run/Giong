//! `GIONG_TLS_KX=post-quantum-only`: the post-quantum hybrids
//! (X25519MLKEM768, SecP384r1MLKEM1024) are the only key exchanges offered
//! and accepted, and a peer without them is refused with `GIONG-E2016` on
//! both sides.
//!
//! The variable is read once per process, so this file is a test binary of
//! its own and its one test sets it before any configuration is built.

mod pq_only;

use giong_tls::{rustls, Certificates, TlsAcceptor, TlsConnector};
use pq_only::{certificate, classical_client, classical_server, connect, counted, refused};

#[test]
fn only_post_quantum_peers_get_through() {
    // Before any configuration exists: the variable is read once.
    std::env::set_var("GIONG_TLS_KX", "post-quantum-only");
    let (cert, key) = certificate();
    let certs = Certificates::from_pem(cert.as_bytes(), key.as_bytes()).unwrap();
    let acceptor = TlsAcceptor::with_certificates(&certs).unwrap();
    let connector = TlsConnector::with_root_pem(cert.as_bytes()).unwrap();

    giong::block_on(async move {
        // Both sides giong: X25519MLKEM768, as without the setting.
        let (server, client) = connect(acceptor.clone(), connector.clone()).await;
        server.unwrap();
        client.unwrap();
        assert_eq!(counted("post_quantum"), 2);
        assert_eq!(counted("classical"), 0);

        // A classical client (TLS 1.3 and 1.2) is refused by the server.
        let all = rustls::ALL_VERSIONS;
        let (server, client) = connect(acceptor.clone(), classical_client(&cert, all)).await;
        assert!(refused(&server), "{server:?}");
        let e = server.unwrap_err();
        assert!(e.to_string().contains("offered no post-quantum"), "{e}");
        assert!(client.is_err());

        // So is a client that offers TLS 1.2 alone, which has no
        // post-quantum group.
        let (server, client) = connect(
            acceptor.clone(),
            classical_client(&cert, &[&rustls::version::TLS12]),
        )
        .await;
        assert!(refused(&server), "{server:?}");
        assert!(client.is_err());

        // A classical server refuses this client, which says why.
        let (server, client) = connect(classical_server(&cert, &key), connector.clone()).await;
        assert!(refused(&client), "{client:?}");
        let e = client.unwrap_err();
        assert!(e.to_string().contains("handshake_failure"), "{e}");
        assert!(server.is_err());

        // Every refusal was counted, none got a classical key exchange.
        assert_eq!(counted("classical"), 0);
        assert!(
            counted("refused_classical") >= 4,
            "{}",
            counted("refused_classical")
        );
    });
}
