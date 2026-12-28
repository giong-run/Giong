//! What the handshakes of this worker agreed on, for [`giong::observe`]:
//! how many used a post-quantum key exchange and how many a classical one.
//!
//! [`giong::observe::snapshot`] lists it as a source of kind `tls` named
//! `key exchange`, and giong-mcp's `sources` tool reports it with the
//! worker's other sources, so an operator or an agent can read which share
//! of a service's connections a recording could still be decrypted from
//! later.

use std::cell::Cell;
use std::rc::{Rc, Weak};

use giong::observe::Source;
use rustls::NamedGroup;

/// The handshakes completed on a worker, by key exchange.
#[derive(Default)]
struct KeyExchanges {
    /// X25519MLKEM768 or another group with ML-KEM in it.
    post_quantum: Cell<u64>,
    /// An elliptic curve or finite field group alone.
    classical: Cell<u64>,
    /// A TLS 1.2 session resumed: its keys come from the earlier
    /// connection's exchange.
    resumed_without: Cell<u64>,
    /// Handshakes `GIONG_TLS_KX=post-quantum-only` refused: the peer had
    /// no post-quantum group (`GIONG-E2016`).
    refused_classical: Cell<u64>,
    /// Whether the worker's snapshots list this.
    registered: Cell<bool>,
}

impl Source for KeyExchanges {
    fn kind(&self) -> &'static str {
        "tls"
    }

    fn name(&self) -> String {
        "key exchange".to_string()
    }

    fn stats(&self) -> Vec<(&'static str, u64)> {
        vec![
            ("post_quantum", self.post_quantum.get()),
            ("classical", self.classical.get()),
            ("resumed_without", self.resumed_without.get()),
            ("refused_classical", self.refused_classical.get()),
        ]
    }
}

thread_local! {
    static KEY_EXCHANGES: Rc<KeyExchanges> = Rc::default();
}

/// `true` for the groups that stay secret from a quantum computer: the
/// ML-KEM ones, alone or combined with a curve.
fn is_post_quantum(group: NamedGroup) -> bool {
    matches!(
        group,
        NamedGroup::X25519MLKEM768
            | NamedGroup::secp256r1MLKEM768
            | NamedGroup::MLKEM512
            | NamedGroup::MLKEM768
            | NamedGroup::MLKEM1024
    ) || group == crate::pq::secp384r1_mlkem1024()
}

/// Counts a completed handshake on this worker by the group it agreed on
/// (`None`: a resumed TLS 1.2 session, which has no exchange of its own).
pub(crate) fn count(group: Option<NamedGroup>) {
    KEY_EXCHANGES.with(|counts| {
        let cell = match group {
            Some(group) if is_post_quantum(group) => &counts.post_quantum,
            Some(_) => &counts.classical,
            None => &counts.resumed_without,
        };
        bump(counts, cell);
    });
}

/// Counts a handshake `GIONG_TLS_KX=post-quantum-only` refused on this
/// worker.
pub(crate) fn count_refused() {
    KEY_EXCHANGES.with(|counts| bump(counts, &counts.refused_classical));
}

/// Adds one to `cell`, one of `counts`, and lists `counts` in the
/// worker's snapshots if it is not yet.
fn bump(counts: &Rc<KeyExchanges>, cell: &Cell<u64>) {
    cell.set(cell.get() + 1);
    if !counts.registered.get() {
        // `false` outside a runtime (a test driving rustls by hand):
        // tried again at the next handshake.
        let source: Weak<dyn Source> = Rc::downgrade(counts) as _;
        counts.registered.set(giong::observe::register(source));
    }
}

#[cfg(test)]
pub(crate) fn counted() -> (u64, u64, u64) {
    KEY_EXCHANGES.with(|c| {
        (
            c.post_quantum.get(),
            c.classical.get(),
            c.resumed_without.get(),
        )
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use giong::net::{TcpListener, TcpStream};
    use rustls::pki_types::CertificateDer;

    use super::*;
    use crate::{Certificates, TlsAcceptor, TlsConnector};

    /// One connection over loopback: handshake, a byte each way, close.
    async fn connect(acceptor: TlsAcceptor, connector: TlsConnector) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = giong::spawn(async move {
            let tcp = listener.accept().await.unwrap();
            let tls = acceptor.accept(tcp).await.unwrap();
            let data = tls.recv().await.unwrap();
            tls.write_all(data.to_vec()).await.0.unwrap();
        });
        let tcp = TcpStream::connect(addr).await.unwrap();
        let tls = connector.connect("localhost", tcp).await.unwrap();
        tls.write_all(vec![b'x']).await.0.unwrap();
        assert_eq!(&tls.recv().await.unwrap()[..], b"x");
        server.await.unwrap();
    }

    /// Both ends of a handshake are counted by what they agreed on, and the
    /// worker's snapshot lists the counts.
    #[test]
    fn a_worker_reports_what_its_handshakes_agreed_on() {
        let key = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let cert = key.cert.pem();
        let acceptor = TlsAcceptor::with_certificates(
            &Certificates::from_pem(cert.as_bytes(), key.key_pair.serialize_pem().as_bytes())
                .unwrap(),
        )
        .unwrap();
        let connector = TlsConnector::with_root_pem(cert.as_bytes()).unwrap();
        // A client that knows no post-quantum group: *ring* as it comes.
        let mut classical = connector.clone();
        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(CertificateDer::from(key.cert.der().to_vec()))
            .unwrap();
        classical.config = Arc::new(
            rustls::ClientConfig::builder_with_provider(Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth(),
        );
        giong::block_on(async move {
            let (post_quantum, classic, without) = counted();
            connect(acceptor.clone(), connector).await;
            assert_eq!(counted(), (post_quantum + 2, classic, without));
            connect(acceptor, classical).await;
            assert_eq!(counted(), (post_quantum + 2, classic + 2, without));

            let snapshot = giong::observe::snapshot();
            let listed: Vec<_> = snapshot
                .sources
                .iter()
                .filter(|s| s.kind == "tls" && s.name == "key exchange")
                .collect();
            assert_eq!(listed.len(), 1, "{:?}", snapshot.sources);
            assert_eq!(
                listed[0].stats,
                vec![
                    ("post_quantum", post_quantum + 2),
                    ("classical", classic + 2),
                    ("resumed_without", without),
                    ("refused_classical", 0),
                ]
            );
        });
    }

    #[test]
    fn the_ml_kem_groups_are_the_post_quantum_ones() {
        assert!(is_post_quantum(NamedGroup::X25519MLKEM768));
        assert!(is_post_quantum(NamedGroup::secp256r1MLKEM768));
        assert!(is_post_quantum(NamedGroup::MLKEM768));
        assert!(!is_post_quantum(NamedGroup::X25519));
        assert!(!is_post_quantum(NamedGroup::secp256r1));
        assert!(!is_post_quantum(NamedGroup::FFDHE2048));
    }
}
