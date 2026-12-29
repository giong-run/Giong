//! The curve a server agrees on with a client that has no post-quantum group:
//! the first in the client's list, not secp384r1 at the price of one more
//! round trip, as rustls' servers do since 0.23.49.
//!
//! On either engine: `GIONG_QUIC_ENGINE=native` for the native one.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use giong_quic::{ClientConfig, Endpoint, ServerConfig};
use rustls::crypto::ring::{self, kx_group};
use rustls::crypto::{ActiveKeyExchange, SupportedKxGroup};
use rustls::NamedGroup;

const ALPN: &[u8] = b"giong-test";

/// *ring*'s group, and how many key pairs a client made for it.
#[derive(Debug)]
struct Counted(&'static dyn SupportedKxGroup, AtomicUsize);

impl SupportedKxGroup for Counted {
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, rustls::Error> {
        self.1.fetch_add(1, Ordering::Relaxed);
        self.0.start()
    }

    fn name(&self) -> NamedGroup {
        self.0.name()
    }
}

static X25519: Counted = Counted(kx_group::X25519, AtomicUsize::new(0));
static P256: Counted = Counted(kx_group::SECP256R1, AtomicUsize::new(0));
static P384: Counted = Counted(kx_group::SECP384R1, AtomicUsize::new(0));

#[test]
fn a_client_without_a_hybrid_keeps_the_curve_it_lists_first() {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let key = cert.key_pair.serialize_pem();
    let server = ServerConfig::from_pem(cert.cert.pem().as_bytes(), key.as_bytes())
        .unwrap()
        .alpn(&[ALPN]);
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert.cert.der().clone()).unwrap();
    let roots = Arc::new(roots);
    let any = || "127.0.0.1:0".parse().unwrap();
    giong::block_on(async {
        // The configuration for early data is another one. And a ClientHello
        // of two datagrams has its groups in either of them: rustls shuffles
        // the extensions.
        let early = server.clone().early_data(true);
        let runs = [(&server, 0), (&early, 0)];
        for (server, names) in runs.into_iter().chain([(&server, 8); 6]) {
            let server = server.clone();
            let server = Endpoint::server(any(), server).unwrap();
            let to = server.local_addr().unwrap();
            let client = Endpoint::client(any()).unwrap();
            for (groups, made) in [
                // What each client lists, and the key pairs of X25519,
                // secp256r1 and secp384r1 it makes: one, for the first.
                (&[&X25519, &P256, &P384][..], [1, 0, 0]),
                (&[&P256, &P384, &X25519], [0, 1, 0]),
                (&[&P384, &X25519], [0, 0, 1]),
                (&[&P384], [0, 0, 1]),
            ] {
                #[allow(deprecated)] // a client that has never heard of ML-KEM
                let mut provider = ring::default_provider();
                provider.kx_groups = groups.iter().map(|g| *g as _).collect();
                let mut tls = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
                    .with_protocol_versions(&[&rustls::version::TLS13])
                    .unwrap()
                    .with_root_certificates(roots.clone())
                    .with_no_client_auth();
                tls.alpn_protocols = vec![ALPN.to_vec()];
                tls.alpn_protocols
                    .extend((0..names).map(|i| vec![b'a' + i; 255]));
                let config = ClientConfig::new(tls).unwrap();
                for count in [&X25519, &P256, &P384] {
                    count.1.store(0, Ordering::Relaxed);
                }
                let _ours = client.connect(to, "localhost", &config).await.unwrap();
                let _theirs = server.accept().await.unwrap();
                let counted = [&X25519, &P256, &P384].map(|c| c.1.load(Ordering::Relaxed));
                assert_eq!(counted, made, "{groups:?}");
            }
        }
    });
}
