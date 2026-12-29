//! The key vault through the public API: `KeyVault` on an acceptor and a
//! connector.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use giong::error::{code, Code};
use giong::net::TcpListener;
use giong_tls::rustls::pki_types::{CertificateDer, ServerName};
use giong_tls::rustls::{self, ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use giong_tls::{Certificates, KeyVault, TlsAcceptor, TlsConnector};

struct Pki {
    cert_pem: String,
    certificates: Certificates,
    roots: RootCertStore,
}

fn pki() -> Pki {
    let key = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let cert_pem = key.cert.pem();
    let key_pem = key.key_pair.serialize_pem();
    let certificates = Certificates::from_pem(cert_pem.as_bytes(), key_pem.as_bytes()).unwrap();
    let mut roots = RootCertStore::empty();
    roots
        .add(CertificateDer::from(key.cert.der().to_vec()))
        .unwrap();
    Pki {
        cert_pem,
        certificates,
        roots,
    }
}

/// A blocking rustls client limited to `versions`.
#[allow(deprecated)] // *ring* alone: a peer without post-quantum groups
fn client(
    addr: SocketAddr,
    roots: &RootCertStore,
    versions: &[&'static rustls::SupportedProtocolVersion],
) -> StreamOwned<ClientConnection, TcpStream> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(versions)
        .unwrap()
        .with_root_certificates(roots.clone())
        .with_no_client_auth();
    let tcp = TcpStream::connect(addr).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let name = ServerName::try_from("localhost").unwrap();
    StreamOwned::new(ClientConnection::new(Arc::new(config), name).unwrap(), tcp)
}

/// Accepts connections with `acceptor` and echoes one message on each; the
/// outcome of every accept goes to the returned channel.
fn with_server(
    acceptor: TlsAcceptor,
    client: impl FnOnce(SocketAddr, &mpsc::Receiver<Result<(), Option<Code>>>),
) {
    let rt = giong::Builder::new().workers(1).build().unwrap();
    let handle = rt.handle();
    let (addr_tx, addr_rx) = mpsc::channel();
    let (accepted_tx, accepted_rx) = mpsc::channel();
    let server = std::thread::spawn(move || {
        rt.run(move |_| {
            let (addr_tx, accepted_tx, acceptor) =
                (addr_tx.clone(), accepted_tx.clone(), acceptor.clone());
            async move {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                addr_tx.send(listener.local_addr().unwrap()).unwrap();
                while let Some(Ok(tcp)) = giong::until_shutdown(listener.accept()).await {
                    let (acceptor, accepted_tx) = (acceptor.clone(), accepted_tx.clone());
                    giong::spawn(async move {
                        match acceptor.accept(tcp).await {
                            Ok(tls) => {
                                let _ = accepted_tx.send(Ok(()));
                                if let Ok(data) = tls.recv().await {
                                    let _ = tls.write_all(data).await;
                                }
                                let _ = tls.shutdown().await;
                            }
                            Err(e) => {
                                let _ = accepted_tx.send(Err(code(&e)));
                            }
                        }
                    });
                }
            }
        })
        .unwrap();
    });
    client(addr_rx.recv().unwrap(), &accepted_rx);
    handle.shutdown();
    server.join().unwrap();
}

fn echo_once(stream: &mut StreamOwned<ClientConnection, TcpStream>) {
    stream.write_all(b"vaulted").unwrap();
    let mut buf = [0u8; 7];
    stream.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"vaulted");
}

/// `Required` where the machine has PKU; `None` (and the check that it
/// fails with E2014) where it has not.
fn required(acceptor: TlsAcceptor) -> Option<TlsAcceptor> {
    match acceptor.key_vault(KeyVault::Required) {
        Ok(acceptor) => Some(acceptor),
        Err(e) => {
            assert_eq!(code(&e), Some(Code::TlsKeyVaultUnavailable), "{e}");
            eprintln!("no memory protection keys on this machine: {e}");
            None
        }
    }
}

#[test]
fn the_default_is_off_and_preferred_works_anywhere() {
    let pki = pki();
    let acceptor = TlsAcceptor::with_certificates(&pki.certificates).unwrap();
    assert!(format!("{acceptor:?}").contains("key_vault: Off"));
    let acceptor = acceptor.key_vault(KeyVault::Preferred).unwrap();
    assert!(format!("{acceptor:?}").contains("key_vault: Preferred"));
    let roots = pki.roots.clone();
    with_server(acceptor, move |addr, accepted| {
        for versions in [&[&rustls::version::TLS13][..], &[&rustls::version::TLS12]] {
            let mut stream = client(addr, &roots, versions);
            echo_once(&mut stream);
            assert_eq!(accepted.recv().unwrap(), Ok(()));
        }
    });
}

#[test]
fn required_takes_tls_1_3_and_refuses_tls_1_2_with_e2015() {
    let pki = pki();
    let Some(acceptor) = required(TlsAcceptor::with_certificates(&pki.certificates).unwrap())
    else {
        return;
    };
    let roots = pki.roots.clone();
    with_server(acceptor, move |addr, accepted| {
        let mut stream = client(addr, &roots, &[&rustls::version::TLS13]);
        echo_once(&mut stream);
        assert_eq!(accepted.recv().unwrap(), Ok(()));

        // TLS 1.2: rustls keeps the keys, so the server closes the
        // connection before any data.
        let mut stream = client(addr, &roots, &[&rustls::version::TLS12]);
        let _ = stream.write_all(b"vaulted");
        let mut buf = [0u8; 7];
        assert!(stream.read_exact(&mut buf).is_err());
        assert_eq!(
            accepted.recv().unwrap(),
            Err(Some(Code::TlsKeyVaultRefused))
        );
    });
}

#[test]
fn a_connector_keeps_its_keys_in_the_vault_too() {
    let pki = pki();
    let acceptor = TlsAcceptor::with_certificates(&pki.certificates).unwrap();
    let connector = TlsConnector::with_root_pem(pki.cert_pem.as_bytes()).unwrap();
    let (acceptor, connector) = match (required(acceptor), connector.key_vault(KeyVault::Required))
    {
        (Some(a), Ok(c)) => (a, c),
        (None, Err(e)) => {
            assert_eq!(code(&e), Some(Code::TlsKeyVaultUnavailable), "{e}");
            return;
        }
        _ => panic!("the acceptor and the connector disagree on PKU"),
    };
    assert!(format!("{connector:?}").contains("key_vault: Required"));
    with_server(acceptor, move |addr, accepted| {
        giong::block_on(async move {
            let tcp = giong::net::TcpStream::connect(addr).await.unwrap();
            let tls = connector.connect("localhost", tcp).await.unwrap();
            let (res, _) = tls.write_all(b"vaulted".to_vec()).await;
            res.unwrap();
            let back = tls.recv().await.unwrap();
            assert_eq!(&back[..], b"vaulted");
        });
        assert_eq!(accepted.recv().unwrap(), Ok(()));
    });
}
