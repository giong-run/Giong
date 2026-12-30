//! The certificates an ACME client keeps: an empty set refuses clients and
//! still answers the authority's TLS-ALPN-01 checks, which go on being
//! answered beside ordinary clients once there is a certificate.

use std::cell::RefCell;
use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use giong::error::{code, Code};
use giong::net::{TcpListener, TcpStream};
use giong_tls::rustls::client::danger::{
    HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
};
use giong_tls::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use giong_tls::rustls::{self, ClientConfig, ClientConnection, DigitallySignedStruct};
use giong_tls::sibling::acme::certificates;
use giong_tls::{Certificates, Ktls, TlsAcceptor, TlsConnector};

const DIGEST: [u8; 32] = [0xa5; 32];

/// What RFC 8737 puts before the digest: the extension's identifier,
/// critical, an octet string in an octet string.
const EXTENSION: &[u8] = &[
    0x06, 0x08, 0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x01, 0x1f, 0x01, 0x01, 0xff, 0x04, 0x22, 0x04,
    0x20,
];

/// Takes any certificate, as an authority's check does. rustls checks no
/// signature by a certificate with a critical extension it does not know.
#[derive(Debug)]
struct Anyone;

impl ServerCertVerifier for Anyone {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    #[allow(deprecated)] // *ring* alone: a peer without post-quantum groups
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// `f` again while it fails with `Interrupted`, as a socket read with a
/// timeout does when the kernel interrupts the thread. It does so once to a
/// thread that had a ring, when it frees the ring; in a sandbox every thread
/// of the runtime has had one (`GIONG_SANDBOX`, src/sandbox/linux.rs).
fn retry<T>(mut f: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    loop {
        match f() {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            result => return result,
        }
    }
}

/// An authority's check of `name`, its bytes sent `piece` at a time: the
/// certificate it is shown, once the server has ended the connection.
#[allow(deprecated)] // *ring* alone: a peer without post-quantum groups
fn check(
    addr: SocketAddr,
    name: &str,
    piece: usize,
    versions: &[&'static rustls::SupportedProtocolVersion],
) -> io::Result<Vec<u8>> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(versions)
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Anyone))
        .with_no_client_auth();
    config.alpn_protocols = vec![b"acme-tls/1".to_vec()];
    let name = ServerName::try_from(name.to_owned()).unwrap();
    let mut conn = ClientConnection::new(Arc::new(config), name).unwrap();
    let mut tcp = std::net::TcpStream::connect(addr)?;
    tcp.set_nodelay(true)?;
    tcp.set_read_timeout(Some(Duration::from_secs(30)))?;
    loop {
        let mut out = Vec::new();
        while conn.wants_write() {
            conn.write_tls(&mut out)?;
        }
        for part in out.chunks(piece) {
            tcp.write_all(part)?;
        }
        if !conn.is_handshaking() {
            break;
        }
        if retry(|| conn.read_tls(&mut tcp))? == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        conn.process_new_packets().map_err(io::Error::other)?;
    }
    assert_eq!(conn.alpn_protocol(), Some(&b"acme-tls/1"[..]));
    let shown = conn.peer_certificates().unwrap()[0].to_vec();
    // The server says goodbye, and sends nothing before it.
    let mut rest = Vec::new();
    while retry(|| conn.read_tls(&mut tcp))? != 0 {
        let state = conn.process_new_packets().map_err(io::Error::other)?;
        assert_eq!(state.plaintext_bytes_to_read(), 0);
        if state.peer_has_closed() {
            break;
        }
    }
    assert_eq!(conn.reader().read_to_end(&mut rest)?, 0);
    Ok(shown)
}

fn shows_the_digest(certificate: &[u8]) -> bool {
    let wanted = [EXTENSION, &DIGEST].concat();
    certificate.windows(wanted.len()).any(|w| w == wanted)
}

type Outcomes = Rc<RefCell<Vec<io::Result<()>>>>;

/// Accepts connections; one whose handshake passes gets "ok".
fn serve(acceptor: TlsAcceptor) -> (SocketAddr, Outcomes) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let outcomes = Outcomes::default();
    let seen = outcomes.clone();
    giong::spawn(async move {
        while let Ok(tcp) = listener.accept().await {
            let (acceptor, seen) = (acceptor.clone(), seen.clone());
            giong::spawn(async move {
                let result = acceptor.accept(tcp).await;
                if let Ok(tls) = &result {
                    let _ = tls.write_all(b"ok".to_vec()).await;
                    let _ = tls.shutdown().await;
                }
                seen.borrow_mut().push(result.map(drop));
            });
        }
    });
    (addr, outcomes)
}

/// The next outcome of a handshake, as the server saw it.
async fn next(outcomes: &Outcomes) -> Option<Code> {
    loop {
        if let Some(outcome) = outcomes.borrow_mut().pop() {
            return outcome.err().map(|e| code(&e).expect("a coded error"));
        }
        giong::time::sleep(Duration::from_millis(1)).await;
    }
}

/// The set of a client whose authority checks `example.com`.
fn kept() -> Certificates {
    certificates(|name| (name == "example.com").then_some(DIGEST))
}

async fn ask(addr: SocketAddr, name: &str, ca: &str, alpn: &[&[u8]]) -> io::Result<Vec<u8>> {
    let connector = TlsConnector::with_root_pem(ca.as_bytes())?.alpn(alpn);
    let tls = connector
        .connect(name, TcpStream::connect(addr).await?)
        .await?;
    let mut all = Vec::new();
    loop {
        let data = tls.recv().await?;
        if data.is_empty() {
            return Ok(all);
        }
        all.extend_from_slice(&data);
    }
}

fn pair(name: &str) -> (String, String) {
    let key = rcgen::KeyPair::generate().unwrap();
    let cert = rcgen::CertificateParams::new(vec![name.to_owned()])
        .unwrap()
        .self_signed(&key)
        .unwrap();
    (cert.pem(), key.serialize_pem())
}

const BOTH: &[&rustls::SupportedProtocolVersion] =
    &[&rustls::version::TLS13, &rustls::version::TLS12];

async fn checked(
    addr: SocketAddr,
    name: &'static str,
    piece: usize,
    versions: &'static [&'static rustls::SupportedProtocolVersion],
) -> io::Result<Vec<u8>> {
    giong::spawn_blocking(move || check(addr, name, piece, versions))
        .await
        .unwrap()
}

#[test]
fn an_empty_set_refuses_clients_and_answers_the_authority() {
    let certs = kept();
    assert!(certs.is_empty());
    let (pem, key) = pair("example.com");
    // Acceptors with and without protocols of their own, and one that asks
    // clients for a certificate, which an authority does not have.
    let plain = TlsAcceptor::with_certificates(&certs).unwrap();
    let http = plain.clone().alpn(&[b"h2", b"http/1.1"]);
    let mutual = plain.clone().require_client_cert(pem.as_bytes()).unwrap();
    giong::block_on(async move {
        for acceptor in [plain, http, mutual] {
            let (addr, outcomes) = serve(acceptor);
            ask(addr, "example.com", &pem, &[b"h2"]).await.unwrap_err();
            assert_eq!(next(&outcomes).await, Some(Code::AcmeNoCertificate));
            // Whole, and in pieces that end inside every part of it.
            for piece in [usize::MAX, 100, 7] {
                for versions in [BOTH, &BOTH[1..]] {
                    let shown = checked(addr, "example.com", piece, versions).await.unwrap();
                    assert!(shows_the_digest(&shown));
                    assert_eq!(next(&outcomes).await, Some(Code::AcmeCheck));
                }
            }
            // A name no order is open for.
            checked(addr, "other.org", usize::MAX, BOTH)
                .await
                .unwrap_err();
            assert!(next(&outcomes).await.is_some());
        }
        // The first certificate: clients are served, checks still answered.
        let acceptor = TlsAcceptor::with_certificates(&certs)
            .unwrap()
            .alpn(&[b"h2"]);
        let (addr, outcomes) = serve(acceptor);
        certs
            .clone()
            .replace_pem(&[(pem.as_bytes(), key.as_bytes())])
            .unwrap();
        assert!(!certs.is_empty());
        assert_eq!(
            ask(addr, "example.com", &pem, &[b"h2"]).await.unwrap(),
            b"ok"
        );
        assert_eq!(next(&outcomes).await, None);
        let shown = checked(addr, "example.com", 100, BOTH).await.unwrap();
        assert!(shows_the_digest(&shown));
        assert_eq!(next(&outcomes).await, Some(Code::AcmeCheck));
        // A check nobody asked for is refused like any unknown protocol.
        checked(addr, "other.org", usize::MAX, BOTH)
            .await
            .unwrap_err();
        assert_eq!(next(&outcomes).await, Some(Code::TlsProtocol));
    });
}

/// A set made from PEM answers no check, whatever the client offers.
#[test]
fn a_set_from_pem_answers_no_check() {
    let (pem, key) = pair("example.com");
    let certs = Certificates::from_pem(pem.as_bytes(), key.as_bytes()).unwrap();
    let acceptor = TlsAcceptor::with_certificates(&certs)
        .unwrap()
        .alpn(&[b"h2"]);
    giong::block_on(async move {
        let (addr, outcomes) = serve(acceptor);
        checked(addr, "example.com", usize::MAX, BOTH)
            .await
            .unwrap_err();
        assert_eq!(next(&outcomes).await, Some(Code::TlsProtocol));
    });
}

/// With kernel TLS the ClientHello is read by other code.
#[test]
fn checks_are_answered_with_kernel_tls() {
    let certs = kept();
    let (pem, key) = pair("example.com");
    let acceptor = match TlsAcceptor::with_certificates(&certs)
        .unwrap()
        .ktls(Ktls::Required)
    {
        Ok(acceptor) => acceptor,
        Err(e) if std::env::var_os("GIONG_KTLS_REQUIRED").is_none() => {
            eprintln!("skipped: {e}");
            return;
        }
        Err(e) => panic!("{e}"),
    };
    giong::block_on(async move {
        let (addr, outcomes) = serve(acceptor);
        ask(addr, "example.com", &pem, &[]).await.unwrap_err();
        assert_eq!(next(&outcomes).await, Some(Code::AcmeNoCertificate));
        for piece in [usize::MAX, 100] {
            let shown = checked(addr, "example.com", piece, BOTH).await.unwrap();
            assert!(shows_the_digest(&shown));
            assert_eq!(next(&outcomes).await, Some(Code::AcmeCheck));
        }
        certs
            .replace_pem(&[(pem.as_bytes(), key.as_bytes())])
            .unwrap();
        assert_eq!(ask(addr, "example.com", &pem, &[]).await.unwrap(), b"ok");
        assert_eq!(next(&outcomes).await, None);
    });
}
