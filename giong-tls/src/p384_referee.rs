//! This crate's ECDSA P-384 verification ([`crate::pq::p384`]) against
//! its referees: every P-384 case of Project Wycheproof, *ring* on keys and
//! signatures it makes and on signatures changed after, and certificate
//! chains made by rcgen, checked through rustls. The fuzz target
//! `p384_reference` compares it with *ring* on any input.
//!
//! And its signing and ECDH ([`crate::pq::p384::secret`]): keys *ring*
//! and rcgen write load as theirs, *ring* verifies the signatures, and
//! handshakes with *ring* on the other side agree on secp384r1 in TLS 1.3
//! and TLS 1.2. The fuzz target `p384_private_key` reads any bytes as a
//! key.
//!
//! Kept out of `src/pq`, whose files giong-quic copies.

use std::sync::Arc;

use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
use ring::rand::SystemRandom;
use ring::signature::{self, EcdsaKeyPair, KeyPair as _, UnparsedPublicKey};
use rustls::client::danger::ServerCertVerifier;
use rustls::client::WebPkiServerVerifier;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{NamedGroup, ProtocolVersion, RootCertStore, SignatureScheme};

use crate::pq::p384;
use crate::pq::p384::secret::{from_pkcs8, from_sec1, SecretKey};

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

fn digest(hash: &str, message: &[u8]) -> ring::digest::Digest {
    let algorithm = match hash {
        "384" => &ring::digest::SHA384,
        "256" => &ring::digest::SHA256,
        other => panic!("unknown hash {other}"),
    };
    ring::digest::digest(algorithm, message)
}

/// Checks every case of `tests/data/p384-wycheproof.txt`, and gives how
/// many there were.
fn check_wycheproof() -> usize {
    let vectors = include_str!("../tests/data/p384-wycheproof.txt");
    let mut key = Vec::new();
    let mut seen = 0;
    for line in vectors.lines().filter(|l| !l.starts_with('#')) {
        let f: Vec<&str> = line.split(' ').collect();
        if f[0] == "key" {
            key = unhex(f[1]);
            continue;
        }
        let (hash, case, valid) = (f[0], f[1], f[2] == "valid");
        let (message, sig) = (unhex(f[3]), unhex(f[4]));
        let verified = p384::verify(&key, digest(hash, &message).as_ref(), &sig);
        assert_eq!(verified, valid, "SHA-{hash} case {case}");
        seen += 1;
    }
    seen
}

/// Wycheproof's cases (edge values of r, s and the digest, points whose
/// sum is infinity or a doubling, every way to break the DER) with the
/// code this processor runs and with the code for any processor.
#[test]
fn every_case_of_wycheproof_passes() {
    assert_eq!(check_wycheproof(), 976);
    assert_eq!(crate::pq::portable(check_wycheproof), 976);
}

/// *ring*'s signatures verify, and after a change to the signature, the
/// message or the key the two agree on each answer.
#[test]
fn ring_agrees() {
    let rng = SystemRandom::new();
    // *ring* signs P-384 with SHA-384 only; Wycheproof covers SHA-256.
    let (sign, verify, hash) = (
        &signature::ECDSA_P384_SHA384_ASN1_SIGNING,
        &signature::ECDSA_P384_SHA384_ASN1,
        "384",
    );
    for round in 0..40u32 {
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(sign, &rng).unwrap();
        let pair = EcdsaKeyPair::from_pkcs8(sign, pkcs8.as_ref(), &rng).unwrap();
        let key = pair.public_key().as_ref().to_vec();
        let message = round.to_le_bytes().repeat(round as usize);
        let sig = pair.sign(&rng, &message).unwrap().as_ref().to_vec();
        let ours = |key: &[u8], message: &[u8], sig: &[u8]| {
            let d = digest(hash, message);
            let here = p384::verify(key, d.as_ref(), sig);
            let portable = crate::pq::portable(|| p384::verify(key, d.as_ref(), sig));
            assert_eq!(here, portable);
            here
        };
        let ring = |key: &[u8], message: &[u8], sig: &[u8]| {
            UnparsedPublicKey::new(verify, key)
                .verify(message, sig)
                .is_ok()
        };
        assert!(ours(&key, &message, &sig));
        for at in [0, 1, 3, 7, sig.len() / 2, sig.len() - 1] {
            let mut changed = sig.clone();
            changed[at] ^= 1 << (round % 8);
            assert_eq!(
                ours(&key, &message, &changed),
                ring(&key, &message, &changed)
            );
        }
        let mut other = message.clone();
        other.push(1);
        assert!(!ours(&key, &other, &sig));
        let mut key2 = key.clone();
        key2[96] ^= 1;
        assert!(!ours(&key2, &message, &sig));
    }
}

/// *ring* with this crate's algorithms, whatever the features.
fn ring_with_ours() -> CryptoProvider {
    crate::pq::post_quantum(rustls::crypto::ring::default_provider())
}

/// A P-384 root and a P-384 leaf for `localhost` signed by it.
fn chain() -> (CertificateDer<'static>, CertificateDer<'static>) {
    let (root, leaf, _) = chain_and_key();
    (root, leaf)
}

/// The same, and the leaf's private key in PKCS#8.
fn chain_and_key() -> (
    CertificateDer<'static>,
    CertificateDer<'static>,
    PrivateKeyDer<'static>,
) {
    let alg = &rcgen::PKCS_ECDSA_P384_SHA384;
    let root_key = KeyPair::generate_for(alg).unwrap();
    let mut root = CertificateParams::new(Vec::<String>::new()).unwrap();
    root.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let root = root.self_signed(&root_key).unwrap();
    let leaf_key = KeyPair::generate_for(alg).unwrap();
    let leaf = CertificateParams::new(vec!["localhost".to_string()])
        .unwrap()
        .signed_by(&leaf_key, &root, &root_key)
        .unwrap();
    let key = PrivatePkcs8KeyDer::from(leaf_key.serialize_der()).into();
    (root.der().clone(), leaf.der().clone(), key)
}

fn check(
    provider: CryptoProvider,
    root: &CertificateDer<'static>,
    leaf: &CertificateDer<'_>,
) -> bool {
    let mut roots = RootCertStore::empty();
    roots.add(root.clone()).unwrap();
    WebPkiServerVerifier::builder_with_provider(Arc::new(roots), Arc::new(provider))
        .build()
        .unwrap()
        .verify_server_cert(
            leaf,
            &[],
            &ServerName::try_from("localhost").unwrap(),
            &[],
            UnixTime::now(),
        )
        .is_ok()
}

/// The provider checks P-384 with this crate's code, and a P-384 chain
/// verifies through it; with a signature changed it does not.
#[test]
fn a_p384_chain_verifies_through_rustls() {
    let provider = ring_with_ours();
    let ours = |a: &&'static dyn rustls::pki_types::SignatureVerificationAlgorithm| {
        let ptr = *a as *const _ as *const ();
        ptr == &crate::pq::ECDSA_P384_SHA384 as *const _ as *const ()
            || ptr == &crate::pq::ECDSA_P384_SHA256 as *const _ as *const ()
    };
    let algorithms = provider.signature_verification_algorithms;
    assert_eq!(algorithms.all.iter().filter(|a| ours(a)).count(), 2);
    let p384_alg = rustls::pki_types::alg_id::ECDSA_P384;
    assert!(algorithms
        .all
        .iter()
        .filter(|a| a.public_key_alg_id() == p384_alg)
        .all(&ours));
    for (_, list) in algorithms.mapping {
        assert!(list
            .iter()
            .filter(|a| a.public_key_alg_id() == p384_alg)
            .all(&ours));
    }

    let (root, leaf) = chain();
    assert!(check(ring_with_ours(), &root, &leaf));
    // The signature is the last bytes of the certificate.
    let mut bad = leaf.as_ref().to_vec();
    let last = bad.len() - 3;
    bad[last] ^= 1;
    assert!(!check(ring_with_ours(), &root, &CertificateDer::from(bad)));
}

fn der(tag: u8, contents: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    match contents.len() {
        n @ 0..=0x7f => out.push(n as u8),
        n @ 0x80..=0xff => out.extend_from_slice(&[0x81, n as u8]),
        n => {
            out.push(0x82);
            out.extend_from_slice(&(n as u16).to_be_bytes());
        }
    }
    out.extend_from_slice(contents);
    out
}

const SECP384R1: &[u8] = &[0x06, 0x05, 0x2b, 0x81, 0x04, 0x00, 0x22];
const EC_PUBLIC_KEY: &[u8] = &[0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];

/// SEC 1's ECPrivateKey: the scalar, optional curve, optional public key.
fn ec_private_key(d: &[u8], curve: Option<&[u8]>, public: Option<&[u8]>) -> Vec<u8> {
    let mut body = vec![0x02, 0x01, 0x01];
    body.extend(der(0x04, d));
    if let Some(curve) = curve {
        body.extend(der(0xa0, curve));
    }
    if let Some(public) = public {
        let mut bits = vec![0];
        bits.extend_from_slice(public);
        body.extend(der(0xa1, &der(0x03, &bits)));
    }
    der(0x30, &body)
}

/// The contents of the DER element of tag `tag` at the start of `input`
/// (short or one-byte lengths), and what follows.
fn tlv(input: &[u8], tag: u8) -> Option<(&[u8], &[u8])> {
    let (&first, input) = input.split_first()?;
    let (&len, mut input) = input.split_first()?;
    let len = match len {
        0..=0x7f => usize::from(len),
        0x81 => {
            let (&n, rest) = input.split_first()?;
            input = rest;
            usize::from(n)
        }
        _ => return None,
    };
    (first == tag && input.len() >= len).then(|| input.split_at(len))
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = u32::from(b[0]) << 16 | u32::from(b[1]) << 8 | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn pkcs8(inner: &[u8]) -> Vec<u8> {
    let mut algorithm = EC_PUBLIC_KEY.to_vec();
    algorithm.extend_from_slice(SECP384R1);
    let mut body = vec![0x02, 0x01, 0x00];
    body.extend(der(0x30, &algorithm));
    body.extend(der(0x04, inner));
    der(0x30, &body)
}

fn public_of(key: Option<Result<SecretKey, &'static str>>) -> [u8; 97] {
    key.expect("read as P-384").expect("accepted").public_key()
}

/// Keys *ring* and rcgen make load with the public keys they give, and
/// keys written here in each form *ring* and SEC 1 allow load as *ring*
/// loads them.
#[test]
fn keys_of_ring_and_rcgen_load_as_theirs() {
    let rng = SystemRandom::new();
    let sign = &signature::ECDSA_P384_SHA384_ASN1_SIGNING;
    for _ in 0..8 {
        let doc = EcdsaKeyPair::generate_pkcs8(sign, &rng).unwrap();
        let theirs = EcdsaKeyPair::from_pkcs8(sign, doc.as_ref(), &rng).unwrap();
        assert_eq!(
            &public_of(from_pkcs8(doc.as_ref()))[..],
            theirs.public_key().as_ref()
        );
        let rcgen = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P384_SHA384).unwrap();
        assert_eq!(
            &public_of(from_pkcs8(&rcgen.serialize_der()))[..],
            rcgen.public_key_raw()
        );
    }
    for round in 0..8u8 {
        let d = [round + 1; 48];
        let public = SecretKey::from_bytes(&d).unwrap().public_key();
        for curve in [None, Some(SECP384R1)] {
            for carried in [None, Some(&public[..])] {
                let inner = ec_private_key(&d, curve, carried);
                assert_eq!(public_of(from_pkcs8(&pkcs8(&inner))), public);
                if curve.is_some() {
                    assert_eq!(public_of(from_sec1(&inner)), public);
                }
                // *ring* wants the public key in, and the curve out.
                if carried.is_some() && curve.is_none() {
                    let theirs = EcdsaKeyPair::from_pkcs8(sign, &pkcs8(&inner), &rng).unwrap();
                    assert_eq!(theirs.public_key().as_ref(), &public[..]);
                }
            }
        }
    }
}

/// What is not a P-384 key is left to the next reader; what claims to be
/// one and is not well formed is refused.
#[test]
fn bad_keys_are_refused_and_others_passed_on() {
    let rng = SystemRandom::new();
    let p256 =
        EcdsaKeyPair::generate_pkcs8(&signature::ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
    assert!(from_pkcs8(p256.as_ref()).is_none());
    let d = [7u8; 48];
    // SEC 1 without the curve, or with another, is not ours to read.
    assert!(from_sec1(&ec_private_key(&d, None, None)).is_none());
    let p256_oid = [0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];
    assert!(from_sec1(&ec_private_key(&[7; 32], Some(&p256_oid), None)).is_none());
    let refused = |der: &[u8]| matches!(from_pkcs8(der), Some(Err(_)));
    let mut wrong_public = SecretKey::from_bytes(&[8; 48]).unwrap().public_key();
    assert!(refused(&pkcs8(&ec_private_key(
        &d,
        None,
        Some(&wrong_public)
    ))));
    wrong_public[0] = 2;
    assert!(refused(&pkcs8(&ec_private_key(
        &d,
        None,
        Some(&wrong_public)
    ))));
    // Zero, the order n, a short scalar, another curve inside.
    let n = unhex(concat!(
        "ffffffffffffffffffffffffffffffffffffffffffffffffc7634d81f4372ddf",
        "581a0db248b0a77aecec196accc52973"
    ));
    for bad in [
        ec_private_key(&[0; 48], None, None),
        ec_private_key(&n, None, None),
        ec_private_key(&d[1..], None, None),
        ec_private_key(&d, Some(&p256_oid), None),
    ] {
        assert!(refused(&pkcs8(&bad)));
    }
    let mut trailing = pkcs8(&ec_private_key(&d, None, None));
    trailing.push(0);
    assert!(from_pkcs8(&trailing).is_none());
    let mut inner_trailing = ec_private_key(&d, None, None);
    inner_trailing[1] += 1;
    inner_trailing.push(0);
    assert!(refused(&pkcs8(&inner_trailing)));
}

/// A key loaded through the provider signs for ECDSA with SHA-384 only,
/// *ring* verifies what it signs, and two signatures of one message differ
/// (hedged).
#[test]
fn ring_verifies_our_signatures() {
    let (_, leaf, key) = chain_and_key();
    let provider = ring_with_ours();
    let signing = provider
        .key_provider
        .load_private_key(key.clone_key())
        .unwrap();
    rustls::sign::CertifiedKey::new(vec![leaf], signing.clone())
        .keys_match()
        .unwrap();
    assert!(signing
        .choose_scheme(&[SignatureScheme::ECDSA_NISTP256_SHA256])
        .is_none());
    let signer = signing
        .choose_scheme(&[SignatureScheme::ECDSA_NISTP384_SHA384])
        .unwrap();
    let PrivateKeyDer::Pkcs8(pkcs8) = &key else {
        unreachable!()
    };
    let public = public_of(from_pkcs8(pkcs8.secret_pkcs8_der()));
    for round in 0..20u32 {
        let message = round.to_le_bytes().repeat(round as usize + 1);
        let sig = signer.sign(&message).unwrap();
        UnparsedPublicKey::new(&signature::ECDSA_P384_SHA384_ASN1, &public)
            .verify(&message, &sig)
            .unwrap();
        assert!(p384::verify(
            &public,
            digest("384", &message).as_ref(),
            &sig
        ));
    }
    let a = signer.sign(b"same").unwrap();
    let b = signer.sign(b"same").unwrap();
    assert_ne!(a, b);
}

/// The provider's secp384r1 is this crate's.
#[test]
fn the_provider_has_our_secp384r1() {
    let provider = ring_with_ours();
    let group = provider
        .kx_groups
        .iter()
        .find(|g| g.name() == NamedGroup::secp384r1)
        .unwrap();
    assert!(std::ptr::addr_eq(
        *group as *const dyn rustls::crypto::SupportedKxGroup,
        &crate::pq::SECP384R1 as *const crate::pq::Secp384r1
    ));
}

/// *ring* alone with secp384r1 as its only group.
fn ring_on_p384() -> Arc<CryptoProvider> {
    let mut provider = rustls::crypto::ring::default_provider();
    provider.kx_groups = vec![rustls::crypto::ring::kx_group::SECP384R1];
    Arc::new(provider)
}

/// Runs a handshake in memory and a message each way; gives the group and
/// the version agreed.
fn handshake(
    client: rustls::ClientConfig,
    server: rustls::ServerConfig,
) -> (NamedGroup, ProtocolVersion) {
    use std::io::{Read, Write};
    let name = ServerName::try_from("localhost").unwrap();
    let mut client = rustls::ClientConnection::new(Arc::new(client), name).unwrap();
    let mut server = rustls::ServerConnection::new(Arc::new(server)).unwrap();
    client.writer().write_all(b"ping").unwrap();
    server.writer().write_all(b"pong").unwrap();
    for _ in 0..10 {
        let mut buf = Vec::new();
        while client.wants_write() {
            client.write_tls(&mut buf).unwrap();
        }
        let mut rest = &buf[..];
        while !rest.is_empty() {
            server.read_tls(&mut rest).unwrap();
            server.process_new_packets().unwrap();
        }
        let mut buf = Vec::new();
        while server.wants_write() {
            server.write_tls(&mut buf).unwrap();
        }
        let mut rest = &buf[..];
        while !rest.is_empty() {
            client.read_tls(&mut rest).unwrap();
            client.process_new_packets().unwrap();
        }
    }
    let mut got = [0; 4];
    server.reader().read_exact(&mut got).unwrap();
    assert_eq!(&got, b"ping");
    client.reader().read_exact(&mut got).unwrap();
    assert_eq!(&got, b"pong");
    (
        client.negotiated_key_exchange_group().unwrap().name(),
        client.protocol_version().unwrap(),
    )
}

/// A server of ours with a P-384 key, and a client of *ring* alone that
/// speaks only secp384r1: they agree, and *ring* checks our
/// CertificateVerify (TLS 1.3) or ServerKeyExchange (TLS 1.2). Then the
/// other way: a client of ours and a server of *ring* alone.
#[test]
fn handshakes_with_ring_agree_on_secp384r1() {
    let (root, leaf, key) = chain_and_key();
    let mut roots = RootCertStore::empty();
    roots.add(root).unwrap();
    let roots = Arc::new(roots);
    for version in [&rustls::version::TLS13, &rustls::version::TLS12] {
        let ours = Arc::new(ring_with_ours());
        let server = |provider: Arc<CryptoProvider>| {
            rustls::ServerConfig::builder_with_provider(provider)
                .with_protocol_versions(&[version])
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![leaf.clone()], key.clone_key())
                .unwrap()
        };
        let client = |provider: Arc<CryptoProvider>| {
            rustls::ClientConfig::builder_with_provider(provider)
                .with_protocol_versions(&[version])
                .unwrap()
                .with_root_certificates(roots.clone())
                .with_no_client_auth()
        };
        let want = (NamedGroup::secp384r1, version.version);
        assert_eq!(
            handshake(client(ring_on_p384()), server(ours.clone())),
            want
        );
        assert_eq!(
            handshake(client(ours.clone()), server(ring_on_p384())),
            want
        );
        // And both ours, with the group forced.
        let mut only = ring_with_ours();
        only.kx_groups.retain(|g| g.name() == NamedGroup::secp384r1);
        let only = Arc::new(only);
        assert_eq!(handshake(client(only.clone()), server(only)), want);
    }
}

/// Through the crate's own API: `Certificates::from_pem` with a P-384
/// chain and its key in PKCS#8 and in SEC 1.
#[test]
fn certificates_from_pem_take_a_p384_key() {
    let (root, leaf, key) = chain_and_key();
    let PrivateKeyDer::Pkcs8(pkcs8) = &key else {
        unreachable!()
    };
    let pem = |label: &str, der: &[u8]| {
        let text = base64(der);
        let mut out = format!("-----BEGIN {label}-----\n");
        for line in text.as_bytes().chunks(64) {
            out.push_str(std::str::from_utf8(line).unwrap());
            out.push('\n');
        }
        out.push_str(&format!("-----END {label}-----\n"));
        out.into_bytes()
    };
    // The PKCS#8 of rcgen holds the ECPrivateKey as SEC 1 has it, curve
    // aside.
    let sec1 = {
        let (body, _) = tlv(pkcs8.secret_pkcs8_der(), 0x30).unwrap();
        let (_, body) = tlv(body, 0x02).unwrap();
        let (_, body) = tlv(body, 0x30).unwrap();
        let (inner, _) = tlv(body, 0x04).unwrap();
        let (fields, _) = tlv(inner, 0x30).unwrap();
        let (_, rest) = tlv(fields, 0x02).unwrap();
        let (d, rest) = tlv(rest, 0x04).unwrap();
        let rest = tlv(rest, 0xa0).map_or(rest, |(_, after)| after);
        let (public, _) = tlv(rest, 0xa1).unwrap();
        let (bits, _) = tlv(public, 0x03).unwrap();
        ec_private_key(d, Some(SECP384R1), Some(&bits[1..]))
    };
    let chain_pem = pem("CERTIFICATE", leaf.as_ref());
    let root_pem = pem("CERTIFICATE", root.as_ref());
    for key_pem in [
        pem("PRIVATE KEY", pkcs8.secret_pkcs8_der()),
        pem("EC PRIVATE KEY", &sec1),
    ] {
        let certs = crate::Certificates::from_pem(&chain_pem, &key_pem).unwrap();
        let acceptor = crate::TlsAcceptor::with_certificates(&certs).unwrap();
        let connector = crate::TlsConnector::with_root_pem(&root_pem).unwrap();
        giong::block_on(async move {
            let listener = giong::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let server = giong::spawn(async move {
                let tcp = listener.accept().await.unwrap();
                let tls = acceptor.accept(tcp).await.unwrap();
                tls.write_all(b"signed on P-384".to_vec()).await.0.unwrap();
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
            assert_eq!(got, b"signed on P-384");
            server.await.unwrap();
        });
    }
}
