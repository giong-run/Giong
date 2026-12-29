//! What the tests of `GIONG_TLS_KX=post-quantum-only` share: each is a
//! test binary of its own, since the variable is read once per process.

#![allow(dead_code)]

use std::io;
use std::sync::Arc;

use giong::error::{code, Code};
use giong::net::{TcpListener, TcpStream};
use giong_tls::rustls;
use giong_tls::TlsAcceptor;
use giong_tls::TlsConnector;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};

/// A server certificate for `localhost` and its key, as PEM.
pub fn certificate() -> (String, String) {
    let key = rcgen::KeyPair::generate().unwrap();
    let cert = rcgen::CertificateParams::new(vec!["localhost".to_string()])
        .unwrap()
        .self_signed(&key)
        .unwrap();
    (cert.pem(), key.serialize_pem())
}

/// *ring*'s classical provider, as a peer that has never heard of ML-KEM
/// uses it.
#[allow(deprecated)] // *ring* alone: a peer without post-quantum groups
pub fn classical() -> Arc<rustls::crypto::CryptoProvider> {
    let mut provider = rustls::crypto::ring::default_provider();
    provider
        .kx_groups
        .retain(|g| g.name() != rustls::NamedGroup::X25519MLKEM768);
    Arc::new(provider)
}

pub fn classical_server(cert: &str, key: &str) -> TlsAcceptor {
    let config = rustls::ServerConfig::builder_with_provider(classical())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from_pem_slice(cert.as_bytes()).unwrap()],
            PrivateKeyDer::from_pem_slice(key.as_bytes()).unwrap(),
        )
        .unwrap();
    TlsAcceptor::from_rustls(Arc::new(config))
}

pub fn classical_client(
    cert: &str,
    versions: &[&'static rustls::SupportedProtocolVersion],
) -> TlsConnector {
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_slice(cert.as_bytes()).unwrap())
        .unwrap();
    let config = rustls::ClientConfig::builder_with_provider(classical())
        .with_protocol_versions(versions)
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    TlsConnector::from_rustls(Arc::new(config))
}

/// One connection over loopback: the server's and the client's results,
/// a byte echoed when both handshakes finish.
pub async fn connect(
    acceptor: TlsAcceptor,
    connector: TlsConnector,
) -> (io::Result<()>, io::Result<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = giong::spawn(async move {
        let tcp = listener.accept().await.unwrap();
        let tls = acceptor.accept(tcp).await?;
        let data = tls.recv().await?;
        tls.write_all(data.to_vec()).await.0?;
        Ok(())
    });
    let tcp = TcpStream::connect(addr).await.unwrap();
    let client = async {
        let tls = connector.connect("localhost", tcp).await?;
        tls.write_all(vec![b'x']).await.0?;
        assert_eq!(&tls.recv().await?[..], b"x");
        Ok(())
    }
    .await;
    (server.await.unwrap(), client)
}

/// The `key exchange` source's count named `stat`, summed over the
/// sources this worker lists.
pub fn counted(stat: &str) -> u64 {
    giong::observe::snapshot()
        .sources
        .iter()
        .filter(|s| s.kind == "tls" && s.name == "key exchange")
        .flat_map(|s| s.stats.iter())
        .filter(|(name, _)| *name == stat)
        .map(|(_, n)| n)
        .sum()
}

pub fn refused(result: &io::Result<()>) -> bool {
    match result {
        Err(e) => code(e) == Some(Code::TlsNotPostQuantum),
        Ok(()) => false,
    }
}
