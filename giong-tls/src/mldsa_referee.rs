//! This crate's ML-DSA verification ([`crate::pq::mldsa`]) against its
//! referees: the test vectors of NIST's ACVP server, a certificate chain
//! and a signature made by OpenSSL 3.5, and handshakes with rustls on
//! aws-lc-rs, which signs with ML-DSA (with the `post-quantum` feature,
//! which brings aws-lc-rs). A fourth, libcrux's formally verified ML-DSA,
//! is compared by the fuzz target `mldsa_reference`; OpenSSL 3.5 over the
//! network by the ignored test at the end, which needs its `openssl`.
//!
//! Kept out of `src/pq`, whose files giong-quic copies.

use std::sync::Arc;

use rustls::client::danger::ServerCertVerifier;
use rustls::client::WebPkiServerVerifier;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::WebPkiClientVerifier;
use rustls::{Error, RootCertStore, SignatureScheme};

use crate::pq::mldsa::{self, Params, ML_DSA_44, ML_DSA_65, ML_DSA_87};

fn unhex(text: &str) -> Vec<u8> {
    if text == "-" {
        return Vec::new();
    }
    assert!(text.len() % 2 == 0, "an odd number of digits");
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

fn params(set: &str) -> &'static Params {
    match set {
        "44" => &ML_DSA_44,
        "65" => &ML_DSA_65,
        "87" => &ML_DSA_87,
        other => panic!("unknown parameter set {other}"),
    }
}

/// Checks the cases of an ACVP sigVer file in the form of
/// `tests/data/mldsa-acvp.txt`, and gives how many there were.
fn check_acvp(vectors: &str) -> usize {
    let mut seen = 0;
    for line in vectors.lines().filter(|l| !l.starts_with('#')) {
        let f: Vec<&str> = line.split(' ').collect();
        let (p, case, passed) = (params(f[1]), f[2], f[3] == "1");
        let (pk, sig) = (unhex(f[4]), unhex(f[5]));
        let verified = match f[0] {
            "external" => mldsa::verify(p, &pk, &unhex(f[6]), &unhex(f[7]), &sig),
            "internal" => mldsa::verify_internal(p, &pk, &[&unhex(f[6])], &sig),
            "mu" => mldsa::verify_mu(p, &pk, &unhex(f[6]).try_into().unwrap(), &sig),
            other => panic!("unknown kind of case: {other}"),
        };
        assert_eq!(verified, passed, "{} ML-DSA-{} case {case}", f[0], f[1]);
        seen += 1;
    }
    seen
}

/// NIST's sigVer cases for the three parameter sets, through the three
/// ways in (with a context, M′ itself, μ itself): with the code this
/// processor runs, and with the code for any processor.
#[test]
fn the_acvp_vectors_of_nist_pass() {
    let vectors = include_str!("../tests/data/mldsa-acvp.txt");
    assert_eq!(check_acvp(vectors), 45);
    assert_eq!(crate::pq::portable(|| check_acvp(vectors)), 45);
}

/// The whole sigVer file, when `GIONG_MLDSA_ACVP` names a file of that
/// form made from all of it (see the header of `mldsa-acvp.txt`).
#[test]
#[ignore = "needs GIONG_MLDSA_ACVP"]
fn every_acvp_vector_passes() {
    let path = std::env::var("GIONG_MLDSA_ACVP").expect("GIONG_MLDSA_ACVP");
    let vectors = std::fs::read_to_string(path).unwrap();
    let seen = check_acvp(&vectors);
    let portable = crate::pq::portable(|| check_acvp(&vectors));
    assert_eq!(seen, portable);
    eprintln!("{seen} cases passed");
}

/// Checks the cases of an ACVP keyGen and sigGen file in the form of
/// `tests/data/mldsa-sign-acvp.txt`: the key pair a seed gives, the key an
/// expanded private key gives (its public key computed from it), and the
/// signature, to the byte. Gives how many cases there were.
fn check_acvp_signing(vectors: &str) -> usize {
    use crate::pq::mldsa_sign::{generate, SigningKey};
    let mut seen = 0;
    for line in vectors.lines().filter(|l| !l.starts_with('#')) {
        let f: Vec<&str> = line.split(' ').collect();
        let (kind, p, case) = (f[0], params(f[1]), f[2]);
        if kind == "keygen" {
            let seed: [u8; 32] = unhex(f[3]).try_into().unwrap();
            let (pk, sk) = generate(p, &seed);
            assert_eq!(pk, unhex(f[4]), "keyGen ML-DSA-{} case {case}: pk", f[1]);
            assert_eq!(
                *sk,
                unhex(f[5])[..],
                "keyGen ML-DSA-{} case {case}: sk",
                f[1]
            );
            let key = SigningKey::from_seed(p, &seed);
            assert_eq!(key.public_key(), pk);
            seen += 1;
            continue;
        }
        let rnd: [u8; 32] = if f[3] == "-" {
            [0; 32]
        } else {
            unhex(f[3]).try_into().unwrap()
        };
        let key = SigningKey::from_expanded(p, &unhex(f[4])).expect("a valid key");
        assert_eq!(
            key.public_key(),
            unhex(f[5]),
            "ML-DSA-{} case {case}: pk",
            f[1]
        );
        let expected = unhex(f[6]);
        let signature = match kind {
            "external" => key.sign(&unhex(f[7]), &unhex(f[8]), &rnd).unwrap(),
            "internal" => key.sign_internal(&[&unhex(f[7])], &rnd),
            "mu" => key.sign_mu(&unhex(f[7]).try_into().unwrap(), &rnd),
            other => panic!("unknown kind of case: {other}"),
        };
        assert!(
            signature == expected,
            "{kind} ML-DSA-{} case {case}: another signature",
            f[1]
        );
        seen += 1;
    }
    seen
}

/// NIST's keyGen cases and sigGen cases for the three parameter sets,
/// deterministic and hedged, through the three ways in: with the code
/// this processor runs, and with the code for any processor.
#[test]
fn the_acvp_signing_vectors_of_nist_pass() {
    let vectors = include_str!("../tests/data/mldsa-sign-acvp.txt");
    assert_eq!(check_acvp_signing(vectors), 27);
    assert_eq!(crate::pq::portable(|| check_acvp_signing(vectors)), 27);
}

/// The whole keyGen and sigGen files, when `GIONG_MLDSA_SIGN_ACVP` names a
/// file of that form made from all of them (see the header of
/// `mldsa-sign-acvp.txt`).
#[test]
#[ignore = "needs GIONG_MLDSA_SIGN_ACVP"]
fn every_acvp_signing_vector_passes() {
    let path = std::env::var("GIONG_MLDSA_SIGN_ACVP").expect("GIONG_MLDSA_SIGN_ACVP");
    let vectors = std::fs::read_to_string(path).unwrap();
    let seen = check_acvp_signing(&vectors);
    let portable = crate::pq::portable(|| check_acvp_signing(&vectors));
    assert_eq!(seen, portable);
    eprintln!("{seen} cases passed");
}

/// One signature of OpenSSL's verifies with both codes and a changed one
/// does not: the test Miri runs (it reads no files).
#[test]
fn one_signature_with_both_codes() {
    let key = public_key(&leaf(include_bytes!("../tests/data/mldsa/server.pem")));
    let message = include_bytes!("../tests/data/mldsa/message.bin");
    let mut sig = include_bytes!("../tests/data/mldsa/message.sig").to_vec();
    let check = |sig: &[u8]| mldsa::verify(&ML_DSA_44, &key, message, &[], sig);
    assert!(check(&sig));
    assert!(crate::pq::portable(|| check(&sig)));
    sig[100] ^= 1;
    assert!(!check(&sig));
    assert!(!crate::pq::portable(|| check(&sig)));
}

/// OpenSSL's signature verifies; with a context longer than 255 bytes or
/// another context, or a key or signature of the wrong length, it does
/// not.
#[test]
fn lengths_are_checked() {
    let key = public_key(&cert("server.pem"));
    let message = pem("message.bin");
    let sig = pem("message.sig");
    assert!(mldsa::verify(&ML_DSA_44, &key, &message, &[], &sig));
    assert!(!mldsa::verify(&ML_DSA_44, &key, &message, &[0; 256], &sig));
    assert!(!mldsa::verify(&ML_DSA_44, &key, &message, b"other", &sig));
    assert!(!mldsa::verify(&ML_DSA_44, &key[1..], &message, &[], &sig));
    assert!(!mldsa::verify(&ML_DSA_44, &key, &message, &[], &sig[1..]));
    let mut longer = sig.clone();
    longer.push(0);
    assert!(!mldsa::verify(&ML_DSA_44, &key, &message, &[], &longer));
    assert!(!mldsa::verify(&ML_DSA_65, &key, &message, &[], &sig));
}

fn leaf(pem: &[u8]) -> CertificateDer<'static> {
    CertificateDer::from_pem_slice(pem).unwrap()
}

/// A file of `tests/data/mldsa`, compiled in: CI runs some test binaries
/// away from the source tree (in virtual machines, on other kernels).
fn pem(name: &str) -> Vec<u8> {
    match name {
        "root.pem" => include_bytes!("../tests/data/mldsa/root.pem").to_vec(),
        "intermediate.pem" => include_bytes!("../tests/data/mldsa/intermediate.pem").to_vec(),
        "server.pem" => include_bytes!("../tests/data/mldsa/server.pem").to_vec(),
        "server.key" => include_bytes!("../tests/data/mldsa/server.key").to_vec(),
        "client.pem" => include_bytes!("../tests/data/mldsa/client.pem").to_vec(),
        "client.key" => include_bytes!("../tests/data/mldsa/client.key").to_vec(),
        "message.bin" => include_bytes!("../tests/data/mldsa/message.bin").to_vec(),
        "message.sig" => include_bytes!("../tests/data/mldsa/message.sig").to_vec(),
        other => panic!("no test file {other}"),
    }
}

fn cert(name: &str) -> CertificateDer<'static> {
    leaf(&pem(name))
}

/// The subjectPublicKey of a certificate: for ML-DSA, the key's bytes.
fn public_key(cert: &CertificateDer<'_>) -> Vec<u8> {
    // The last BIT STRING of the SubjectPublicKeyInfo of an ML-DSA key is
    // 1312, 1952 or 2592 bytes: find it by its header.
    let der = cert.as_ref();
    for (len, header) in [
        (1312usize, [0x03, 0x82, 0x05, 0x21, 0x00]),
        (1952, [0x03, 0x82, 0x07, 0xa1, 0x00]),
        (2592, [0x03, 0x82, 0x0a, 0x21, 0x00]),
    ] {
        if let Some(at) = der.windows(5).position(|w| w == header) {
            return der[at + 5..at + 5 + len].to_vec();
        }
    }
    panic!("no ML-DSA key in the certificate");
}

/// *ring* with this crate's post-quantum algorithms, whatever the
/// features: the default provider of giong-tls without `post-quantum`.
fn ring_with_ours() -> CryptoProvider {
    crate::pq::post_quantum(rustls::crypto::ring::default_provider())
}

fn roots() -> Arc<RootCertStore> {
    let mut roots = RootCertStore::empty();
    roots.add(cert("root.pem")).unwrap();
    Arc::new(roots)
}

fn server_verifier(provider: CryptoProvider) -> Arc<WebPkiServerVerifier> {
    WebPkiServerVerifier::builder_with_provider(roots(), Arc::new(provider))
        .build()
        .unwrap()
}

fn check_server_chain(provider: CryptoProvider, leaf: &CertificateDer<'_>) -> Result<(), Error> {
    server_verifier(provider)
        .verify_server_cert(
            leaf,
            &[cert("intermediate.pem")],
            &ServerName::try_from("localhost").unwrap(),
            &[],
            UnixTime::now(),
        )
        .map(|_| ())
}

/// OpenSSL's chain, an ML-DSA-87 root, an ML-DSA-65 intermediate and an
/// ML-DSA-44 leaf, verifies; *ring* alone cannot read it.
#[test]
fn a_chain_of_the_three_sets_verifies() {
    check_server_chain(ring_with_ours(), &cert("server.pem")).unwrap();
    let ring = rustls::crypto::ring::default_provider();
    assert!(check_server_chain(ring, &cert("server.pem")).is_err());
}

/// A client certificate on the same chain passes a server's check.
#[test]
fn a_client_chain_verifies() {
    let verifier = WebPkiClientVerifier::builder_with_provider(roots(), Arc::new(ring_with_ours()))
        .build()
        .unwrap();
    verifier
        .verify_client_cert(
            &cert("client.pem"),
            &[cert("intermediate.pem")],
            UnixTime::now(),
        )
        .unwrap();
}

/// One changed bit anywhere in the leaf's signature, or in what it signs,
/// and the chain is refused.
#[test]
fn a_changed_certificate_is_refused() {
    let good = cert("server.pem").to_vec();
    // The signature is the last 3,309 bytes (ML-DSA-65 signs the leaf)…
    let sig_at = good.len() - 3309;
    // …and the name of the subject sits in what it signs.
    let name_at = good.windows(9).position(|w| w == b"localhost").unwrap();
    for at in [
        sig_at,
        sig_at + 40,
        good.len() - 70,
        good.len() - 1,
        name_at,
    ] {
        let mut bad = good.clone();
        bad[at] ^= 0x01;
        let result = check_server_chain(ring_with_ours(), &CertificateDer::from(bad));
        assert!(result.is_err(), "a change at {at} passed");
    }
}

/// The signature a TLS 1.3 server sends in CertificateVerify, here over a
/// message of OpenSSL's, verifies with the leaf's key the way rustls
/// verifies one; a changed message does not.
#[test]
fn a_handshake_signature_verifies() {
    let cert = cert("server.pem");
    let leaf = webpki::EndEntityCert::try_from(&cert).unwrap();
    let message = pem("message.bin");
    let sig = pem("message.sig");
    let algorithms = ring_with_ours().signature_verification_algorithms;
    let alg = scheme(&algorithms, SignatureScheme::ML_DSA_44);
    leaf.verify_signature(alg, &message, &sig).unwrap();
    let mut changed = message.clone();
    changed[0] ^= 1;
    assert!(leaf.verify_signature(alg, &changed, &sig).is_err());
    // Another set's algorithm does not take this key.
    let alg = scheme(&algorithms, SignatureScheme::ML_DSA_65);
    assert!(leaf.verify_signature(alg, &message, &sig).is_err());
}

/// The algorithm rustls takes for a TLS 1.3 signature scheme.
fn scheme(
    algorithms: &rustls::crypto::WebPkiSupportedAlgorithms,
    scheme: SignatureScheme,
) -> &'static dyn rustls::pki_types::SignatureVerificationAlgorithm {
    algorithms
        .mapping
        .iter()
        .find(|(s, _)| *s == scheme)
        .unwrap()
        .1[0]
}

fn chain(leaf: &str) -> Vec<CertificateDer<'static>> {
    vec![cert(leaf), cert("intermediate.pem")]
}

fn key(name: &str) -> rustls::pki_types::PrivateKeyDer<'static> {
    rustls::pki_types::PrivateKeyDer::from_pem_slice(&pem(name)).unwrap()
}

/// Runs a handshake in memory; gives the certificates the client
/// presented (zero or more) and the bytes the server sent.
fn handshake(
    client: Arc<rustls::ClientConfig>,
    server: Arc<rustls::ServerConfig>,
) -> (usize, usize) {
    let name = ServerName::try_from("localhost").unwrap();
    let mut client = rustls::ClientConnection::new(client, name).unwrap();
    let mut server = rustls::ServerConnection::new(server).unwrap();
    let mut from_server = 0;
    while client.is_handshaking() || server.is_handshaking() {
        let mut buf = Vec::new();
        while client.wants_write() {
            client.write_tls(&mut buf).unwrap();
        }
        // read_tls takes a record or so at a time.
        let mut rest = &buf[..];
        while !rest.is_empty() {
            server.read_tls(&mut rest).unwrap();
            server.process_new_packets().unwrap();
        }
        let mut buf = Vec::new();
        while server.wants_write() {
            server.write_tls(&mut buf).unwrap();
        }
        from_server += buf.len();
        let mut rest = &buf[..];
        while !rest.is_empty() {
            client.read_tls(&mut rest).unwrap();
            client.process_new_packets().unwrap();
        }
    }
    (
        server.peer_certificates().map_or(0, <[_]>::len),
        from_server,
    )
}

/// OpenSSL's ML-DSA private keys (PKCS#8 with the seed and the expanded
/// key) load, belong to their certificates, and sign, for their own
/// scheme only, what their certificates' keys verify.
#[test]
fn openssl_keys_sign_for_their_certificates() {
    use rustls::sign::CertifiedKey;
    for (key_file, cert_file, scheme) in [
        ("server.key", "server.pem", SignatureScheme::ML_DSA_44),
        ("client.key", "client.pem", SignatureScheme::ML_DSA_65),
    ] {
        let provider = ring_with_ours();
        let signing = provider
            .key_provider
            .load_private_key(key(key_file))
            .unwrap();
        CertifiedKey::new(vec![cert(cert_file)], signing.clone())
            .keys_match()
            .unwrap();
        assert!(signing
            .choose_scheme(&[SignatureScheme::ECDSA_NISTP256_SHA256])
            .is_none());
        let signer = signing.choose_scheme(&[scheme]).unwrap();
        assert_eq!(signer.scheme(), scheme);
        let leaf_cert = cert(cert_file);
        let leaf = webpki::EndEntityCert::try_from(&leaf_cert).unwrap();
        let alg = self::scheme(&provider.signature_verification_algorithms, scheme);
        let first = signer.sign(b"a TLS 1.3 CertificateVerify").unwrap();
        leaf.verify_signature(alg, b"a TLS 1.3 CertificateVerify", &first)
            .unwrap();
        // Hedged: the next signature of the same message is another one.
        assert_ne!(signer.sign(b"a TLS 1.3 CertificateVerify").unwrap(), first);
        // *ring* alone cannot load the key.
        assert!(rustls::crypto::ring::default_provider()
            .key_provider
            .load_private_key(key(key_file))
            .is_err());
    }
}

/// A server of ours with OpenSSL's ML-DSA chain and key signs its
/// handshake, which a client of ours verifies; a client of ours presents
/// the ML-DSA client certificate to a server of ours that requires one.
#[test]
fn our_server_and_client_sign_with_ml_dsa() {
    let provider = || Arc::new(ring_with_ours());
    let verifier = WebPkiClientVerifier::builder_with_provider(roots(), provider())
        .build()
        .unwrap();
    let server = rustls::ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_client_cert_verifier(verifier)
        .with_single_cert(chain("server.pem"), key("server.key"))
        .unwrap();
    let client = rustls::ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots())
        .with_client_auth_cert(chain("client.pem"), key("client.key"))
        .unwrap();
    let (presented, bytes) = handshake(Arc::new(client), Arc::new(server));
    assert_eq!(presented, 2);
    // Two ML-DSA certificates and a 2,420-byte signature.
    assert!(bytes > 12_000, "{bytes}");
}

/// Through the crate's own API: `Certificates::from_pem` with the ML-DSA
/// chain and key, and a connector trusting the ML-DSA root.
#[test]
fn certificates_from_pem_take_an_ml_dsa_key() {
    let mut chain = pem("server.pem");
    chain.extend(pem("intermediate.pem"));
    let certs = crate::Certificates::from_pem(&chain, &pem("server.key")).unwrap();
    let acceptor = crate::TlsAcceptor::with_certificates(&certs).unwrap();
    let connector = crate::TlsConnector::with_root_pem(&pem("root.pem")).unwrap();
    giong::block_on(async move {
        let listener = giong::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = giong::spawn(async move {
            let tcp = listener.accept().await.unwrap();
            let tls = acceptor.accept(tcp).await.unwrap();
            tls.write_all(b"signed with ML-DSA".to_vec())
                .await
                .0
                .unwrap();
            tls.shutdown().await.unwrap();
        });
        let tcp = giong::net::TcpStream::connect(addr).await.unwrap();
        let tls = connector.connect("localhost", tcp).await.unwrap();
        let mut got = Vec::new();
        loop {
            let data = tls.recv().await.unwrap();
            if data.is_empty() {
                break;
            }
            got.extend_from_slice(&data);
        }
        assert_eq!(got, b"signed with ML-DSA");
        server.await.unwrap();
    });
}

/// A client offers the three ML-DSA schemes, after the others.
#[test]
fn the_schemes_are_offered_last() {
    let schemes = ring_with_ours()
        .signature_verification_algorithms
        .supported_schemes();
    let n = schemes.len();
    assert_eq!(
        schemes[n - 3..],
        [
            SignatureScheme::ML_DSA_44,
            SignatureScheme::ML_DSA_65,
            SignatureScheme::ML_DSA_87
        ]
    );
    let ring = rustls::crypto::ring::default_provider()
        .signature_verification_algorithms
        .supported_schemes();
    assert_eq!(schemes[..n - 3], ring[..]);
}

/// Handshakes with rustls on aws-lc-rs, which signs with ML-DSA: a server
/// with the ML-DSA chain, and a client presenting the ML-DSA client
/// certificate to a server of ours that asks for one.
#[cfg(feature = "post-quantum")]
mod handshakes {
    use std::sync::Arc;

    use rustls::crypto::CryptoProvider;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    use rustls::server::WebPkiClientVerifier;
    use rustls::{ClientConfig, ServerConfig};

    use super::{chain, handshake, key, ring_with_ours, roots};

    fn aws() -> Arc<CryptoProvider> {
        Arc::new(rustls::crypto::aws_lc_rs::default_provider())
    }

    /// A server on aws-lc-rs with the ML-DSA-44 leaf: our client verifies
    /// its chain and its CertificateVerify.
    #[test]
    fn our_client_verifies_an_ml_dsa_server() {
        for _ in 0..5 {
            let server = ServerConfig::builder_with_provider(aws())
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(chain("server.pem"), key("server.key"))
                .unwrap();
            let client = ClientConfig::builder_with_provider(Arc::new(ring_with_ours()))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots())
                .with_no_client_auth();
            let (_, bytes) = handshake(Arc::new(client), Arc::new(server));
            // Two ML-DSA certificates and a 2,420-byte signature.
            assert!(bytes > 12_000, "{bytes}");
        }
    }

    /// The other way round: a server of ours signs with the ML-DSA-44 key
    /// and requires a client certificate; a client on aws-lc-rs verifies
    /// our signature and presents its own ML-DSA certificate. Our
    /// signatures are hedged, so each handshake checks a new one.
    #[test]
    fn aws_lc_rs_verifies_our_ml_dsa_signatures() {
        for _ in 0..5 {
            let verifier =
                WebPkiClientVerifier::builder_with_provider(roots(), Arc::new(ring_with_ours()))
                    .build()
                    .unwrap();
            let server = ServerConfig::builder_with_provider(Arc::new(ring_with_ours()))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_client_cert_verifier(verifier)
                .with_single_cert(chain("server.pem"), key("server.key"))
                .unwrap();
            let client = ClientConfig::builder_with_provider(aws())
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots())
                .with_client_auth_cert(chain("client.pem"), key("client.key"))
                .unwrap();
            let (presented, _) = handshake(Arc::new(client), Arc::new(server));
            assert_eq!(presented, 2);
        }
    }

    /// A client on aws-lc-rs presents the ML-DSA-65 client certificate to
    /// a server of ours that asks for one on the ML-DSA root.
    #[test]
    fn our_server_verifies_an_ml_dsa_client() {
        let pki = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let server_root = CertificateDer::from(pki.cert.der().to_vec());
        let verifier =
            WebPkiClientVerifier::builder_with_provider(roots(), Arc::new(ring_with_ours()))
                .build()
                .unwrap();
        let server = ServerConfig::builder_with_provider(Arc::new(ring_with_ours()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_client_cert_verifier(verifier)
            .with_single_cert(
                vec![server_root.clone()],
                PrivateKeyDer::Pkcs8(pki.key_pair.serialize_der().into()),
            )
            .unwrap();
        let mut client_roots = rustls::RootCertStore::empty();
        client_roots.add(server_root).unwrap();
        let client = ClientConfig::builder_with_provider(aws())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(client_roots)
            .with_client_auth_cert(chain("client.pem"), key("client.key"))
            .unwrap();
        let (presented, _) = handshake(Arc::new(client), Arc::new(server));
        assert_eq!(presented, 2);
    }
}

/// OpenSSL 3.5 over loopback: `openssl s_server` with the ML-DSA chain,
/// which a giong-tls client verifies, and `openssl s_client` presenting
/// the ML-DSA client certificate to a giong-tls server that requires one.
/// `GIONG_OPENSSL` names an `openssl` of version 3.5 or later.
#[test]
#[ignore = "needs GIONG_OPENSSL, an OpenSSL 3.5"]
#[cfg(not(feature = "post-quantum"))]
fn openssl_3_5_interoperates() {
    use std::io::{Read, Write};
    use std::process::{Command, Stdio};

    let openssl = std::env::var("GIONG_OPENSSL").expect("GIONG_OPENSSL");
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/mldsa");

    // OpenSSL serves; giong-tls connects.
    let port = 47_000 + (std::process::id() % 1000) as u16;
    let mut server = Command::new(&openssl)
        .args(["s_server", "-quiet", "-tls1_3", "-accept"])
        .arg(port.to_string())
        .args(["-cert", "server.pem", "-key", "server.key"])
        .args(["-cert_chain", "intermediate.pem"])
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(500));
    let connector = crate::TlsConnector::with_root_pem(&pem("root.pem")).unwrap();
    giong::block_on(async move {
        let tcp = giong::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let tls = connector.connect("localhost", tcp).await.unwrap();
        tls.write_all(b"giong to openssl\n".to_vec())
            .await
            .0
            .unwrap();
        assert_eq!(tls.peer_certificates().unwrap().len(), 2);
    });
    let mut line = [0u8; 17];
    server
        .stdout
        .as_mut()
        .unwrap()
        .read_exact(&mut line)
        .unwrap();
    assert_eq!(&line, b"giong to openssl\n");
    server.kill().unwrap();
    server.wait().unwrap();

    // giong-tls serves (ECDSA, from rcgen) and requires a client
    // certificate on the ML-DSA root; OpenSSL presents the ML-DSA one.
    let pki = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let certificates = crate::Certificates::from_pem(
        pki.cert.pem().as_bytes(),
        pki.key_pair.serialize_pem().as_bytes(),
    )
    .unwrap();
    let acceptor = crate::TlsAcceptor::with_certificates(&certificates)
        .unwrap()
        .require_client_cert(&pem("root.pem"))
        .unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        giong::block_on(async move {
            let listener = giong::net::TcpListener::bind("127.0.0.1:0").unwrap();
            tx.send(listener.local_addr().unwrap().port()).unwrap();
            let tcp = listener.accept().await.unwrap();
            let tls = acceptor.accept(tcp).await.unwrap();
            let peer = tls.peer_certificates().unwrap();
            let data = tls.recv().await.unwrap();
            (peer.len(), data.to_vec())
        })
    });
    let port = rx.recv().unwrap();
    let mut client = Command::new(&openssl)
        .args(["s_client", "-quiet", "-tls1_3", "-connect"])
        .arg(format!("127.0.0.1:{port}"))
        .args(["-cert", "client.pem", "-key", "client.key"])
        .args(["-cert_chain", "intermediate.pem"])
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    client
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"openssl to giong\n")
        .unwrap();
    let (peer, data) = server.join().unwrap();
    assert_eq!(peer, 2);
    assert_eq!(data, b"openssl to giong\n");
    client.kill().ok();
    client.wait().unwrap();
}
