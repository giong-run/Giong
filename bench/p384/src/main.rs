//! What ECDSA P-384 costs a TLS 1.3 client with giong-tls' own
//! verification (src/pq/p384.rs, on *ring*), with *ring*'s, and with
//! aws-lc-rs'. Run by bench/p384.sh.
//!
//!   bench-p384 verify <giong|ring|aws-lc-rs> <rounds>
//!   bench-p384 verify-count <giong|ring|aws-lc-rs> <n>
//!
//! One verification of a SHA-384 signature of a 64-byte message, hashing
//! included: median and fastest of `rounds` timings of 20, in
//! microseconds; `verify-count` only runs `n`, for callgrind.
//!
//!   bench-p384 handshake <p384|p256> <giong|ring|aws-lc-rs> <n>
//!
//! `n` full handshakes in memory on a chain of root, intermediate and
//! leaf on that curve (made by rcgen when the program starts): the server
//! (rustls on aws-lc-rs) sends leaf and intermediate, so the client checks
//! three signatures, two in certificates and one in CertificateVerify.
//! X25519, TLS 1.3. The client's part runs in `client_side`, which
//! callgrind counts alone. Prints the microseconds one handshake took,
//! both ends and the client alone.
//!
//!   bench-p384 secret <op> <giong|ring|aws-lc-rs> <rounds>
//!   bench-p384 secret-count <op> <who> <n>
//!
//! One operation with a private key, timed like `verify`. `sign`, `ecdh`
//! (a new key pair and the secret shared with a fixed peer), and its two
//! halves `keygen` and `agree`; `ecdh-server`, the same done as a TLS
//! server does it (giong: public key and shared point with one inversion).
//! SecP384r1MLKEM1024, giong's group against one put together from
//! aws-lc-rs' secp384r1 and ML-KEM-1024 as rustls exposes them:
//! `hybrid-client` (a key share, then the secret of a server's share) and
//! `hybrid-server` (the server's share and secret from a client's). And
//! ML-KEM-1024 alone: `mlkem1024` (key generation, encapsulation and
//! decapsulation).
//!
//!   bench-p384 server <giong|ring|aws-lc-rs> <n>
//!
//! `n` full TLS 1.3 handshakes in memory where the server has a P-384 key
//! and the two agree on secp384r1: the server's ECDH and its signature are
//! the provider's under test, the client is rustls on aws-lc-rs. The
//! server's part runs in `server_side`. Prints the microseconds one
//! handshake took, both ends and the server alone.

use std::hint::black_box;
use std::sync::Arc;
use std::time::Instant;

use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, ServerConfig, ServerConnection};

/// giong-tls' algorithms, the same files.
#[allow(dead_code, unused_imports)]
#[path = "../../../giong-tls/src/pq/mod.rs"]
mod pq;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match &args[1..] {
        [what, chain, client, n] if what == "handshake" => {
            handshakes(chain, client, n.parse().unwrap())
        }
        [what, who, n] if what == "verify" || what == "verify-count" => {
            verify(who, what == "verify-count", n.parse().unwrap())
        }
        [what, who, n] if what == "server" => servers(who, n.parse().unwrap()),
        [what, op, who, n] if what == "secret" || what == "secret-count" => {
            secret(op, who, what == "secret-count", n.parse().unwrap())
        }
        _ => panic!("see the top of src/main.rs"),
    }
}

// rustls marks *ring*'s provider as without post-quantum algorithms:
// giong-tls brings its own.
#[allow(deprecated)]
#[allow(deprecated)] // *ring* alone: a peer without post-quantum groups
fn provider(who: &str) -> CryptoProvider {
    match who {
        "giong" => pq::post_quantum(rustls::crypto::ring::default_provider()),
        "ring" => rustls::crypto::ring::default_provider(),
        "aws-lc-rs" => rustls::crypto::aws_lc_rs::default_provider(),
        _ => panic!("giong, ring or aws-lc-rs"),
    }
}

fn client_provider(client: &str) -> CryptoProvider {
    let mut provider = provider(client);
    // X25519 on every client, so that only the signatures differ.
    provider
        .kx_groups
        .retain(|g| g.name() == rustls::NamedGroup::X25519);
    provider
}

/// Root, intermediate, and leaf for `localhost` with its key, on `curve`.
fn chain(
    curve: &str,
) -> (
    CertificateDer<'static>,
    CertificateDer<'static>,
    CertificateDer<'static>,
    Vec<u8>,
) {
    let alg = match curve {
        "p384" => &rcgen::PKCS_ECDSA_P384_SHA384,
        "p256" => &rcgen::PKCS_ECDSA_P256_SHA256,
        _ => panic!("p384 or p256"),
    };
    let ca = || {
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params
    };
    let root_key = KeyPair::generate_for(alg).unwrap();
    let root = ca().self_signed(&root_key).unwrap();
    let inter_key = KeyPair::generate_for(alg).unwrap();
    let inter = ca().signed_by(&inter_key, &root, &root_key).unwrap();
    let leaf_key = KeyPair::generate_for(alg).unwrap();
    let leaf = CertificateParams::new(vec!["localhost".to_string()])
        .unwrap()
        .signed_by(&leaf_key, &inter, &inter_key)
        .unwrap();
    (
        root.der().clone(),
        inter.der().clone(),
        leaf.der().clone(),
        leaf_key.serialize_der(),
    )
}

fn handshakes(curve: &str, client: &str, n: usize) {
    let (root, inter, leaf, key) = chain(curve);
    let mut server_provider = rustls::crypto::aws_lc_rs::default_provider();
    server_provider
        .kx_groups
        .retain(|g| g.name() == rustls::NamedGroup::X25519);
    let server = Arc::new(
        ServerConfig::builder_with_provider(Arc::new(server_provider))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![leaf, inter],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key)),
            )
            .unwrap(),
    );
    let mut roots = RootCertStore::empty();
    roots.add(root).unwrap();
    let client = Arc::new(
        ClientConfig::builder_with_provider(Arc::new(client_provider(client)))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    );
    let mut client_us = 0.0;
    let start = Instant::now();
    for _ in 0..n {
        client_us += handshake(&client, &server);
    }
    let us = start.elapsed().as_secs_f64() * 1e6 / n as f64;
    println!("us {us:.1} client_us {:.1}", client_us / n as f64);
}

/// The server's side of `server`.
fn servers(who: &str, n: usize) {
    let (root, inter, leaf, key) = chain("p384");
    let on_p384 = |mut provider: CryptoProvider| {
        provider
            .kx_groups
            .retain(|g| g.name() == rustls::NamedGroup::secp384r1);
        assert_eq!(provider.kx_groups.len(), 1);
        Arc::new(provider)
    };
    let server = Arc::new(
        ServerConfig::builder_with_provider(on_p384(provider(who)))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![leaf, inter],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key)),
            )
            .unwrap(),
    );
    let mut roots = RootCertStore::empty();
    roots.add(root).unwrap();
    let client = Arc::new(
        ClientConfig::builder_with_provider(on_p384(rustls::crypto::aws_lc_rs::default_provider()))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    );
    let mut server_us = 0.0;
    let start = Instant::now();
    for _ in 0..n {
        server_us += server_handshake(&client, &server);
    }
    let us = start.elapsed().as_secs_f64() * 1e6 / n as f64;
    println!("us {us:.1} server_us {:.1}", server_us / n as f64);
}

/// The server's steps, apart, for callgrind's --toggle-collect.
#[inline(never)]
fn server_side(server: &mut ServerConnection, from_client: &[u8], to_client: &mut Vec<u8>) {
    let mut rest = from_client;
    while !rest.is_empty() {
        server.read_tls(&mut rest).unwrap();
        server.process_new_packets().unwrap();
    }
    while server.wants_write() {
        server.write_tls(to_client).unwrap();
    }
}

/// One handshake in memory; gives the microseconds the server's steps
/// took.
fn server_handshake(client: &Arc<ClientConfig>, server: &Arc<ServerConfig>) -> f64 {
    let name = ServerName::try_from("localhost").unwrap();
    let mut c = ClientConnection::new(client.clone(), name).unwrap();
    let started = Instant::now();
    let mut s = ServerConnection::new(server.clone()).unwrap();
    let mut in_server = started.elapsed();
    loop {
        let mut to_server = Vec::new();
        while c.wants_write() {
            c.write_tls(&mut to_server).unwrap();
        }
        let mut to_client = Vec::new();
        let at = Instant::now();
        server_side(&mut s, &to_server, &mut to_client);
        in_server += at.elapsed();
        let mut rest = &to_client[..];
        while !rest.is_empty() {
            c.read_tls(&mut rest).unwrap();
            c.process_new_packets().unwrap();
        }
        if !c.is_handshaking() && !s.is_handshaking() && !c.wants_write() {
            break;
        }
    }
    assert_eq!(
        c.negotiated_key_exchange_group().unwrap().name(),
        rustls::NamedGroup::secp384r1
    );
    in_server.as_secs_f64() * 1e6
}

/// The client's steps, apart, for callgrind's --toggle-collect.
#[inline(never)]
fn client_side(client: &mut ClientConnection, from_server: &[u8], to_server: &mut Vec<u8>) {
    // read_tls takes a record or so at a time.
    let mut rest = from_server;
    while !rest.is_empty() {
        client.read_tls(&mut rest).unwrap();
        client.process_new_packets().unwrap();
    }
    while client.wants_write() {
        client.write_tls(to_server).unwrap();
    }
}

/// One handshake in memory; gives the microseconds the client's steps
/// took.
fn handshake(client: &Arc<ClientConfig>, server: &Arc<ServerConfig>) -> f64 {
    let name = ServerName::try_from("localhost").unwrap();
    let started = Instant::now();
    let mut c = ClientConnection::new(client.clone(), name).unwrap();
    let mut in_client = started.elapsed();
    let mut s = ServerConnection::new(server.clone()).unwrap();
    let mut from_server = Vec::new();
    while c.is_handshaking() || s.is_handshaking() {
        let mut to_server = Vec::new();
        let at = Instant::now();
        client_side(&mut c, &from_server, &mut to_server);
        in_client += at.elapsed();
        let mut rest = &to_server[..];
        while !rest.is_empty() {
            s.read_tls(&mut rest).unwrap();
            s.process_new_packets().unwrap();
        }
        from_server.clear();
        while s.wants_write() {
            s.write_tls(&mut from_server).unwrap();
        }
        if from_server.is_empty() && to_server.is_empty() {
            break;
        }
    }
    assert!(!c.is_handshaking() && !s.is_handshaking());
    in_client.as_secs_f64() * 1e6
}

fn verify(who: &str, count: bool, n: usize) {
    use ring::signature::KeyPair as _;
    let rng = ring::rand::SystemRandom::new();
    let signing = &ring::signature::ECDSA_P384_SHA384_ASN1_SIGNING;
    let pkcs8 = ring::signature::EcdsaKeyPair::generate_pkcs8(signing, &rng).unwrap();
    let pair = ring::signature::EcdsaKeyPair::from_pkcs8(signing, pkcs8.as_ref(), &rng).unwrap();
    let message = [7u8; 64];
    let sig = pair.sign(&rng, &message).unwrap().as_ref().to_vec();
    let public = pair.public_key().as_ref().to_vec();
    let mut once: Box<dyn FnMut()> = match who {
        "giong" => Box::new(|| {
            let digest = ring::digest::digest(&ring::digest::SHA384, black_box(&message));
            assert!(pq::p384::verify(
                black_box(&public),
                digest.as_ref(),
                black_box(&sig)
            ))
        }),
        "ring" => Box::new(|| {
            ring::signature::UnparsedPublicKey::new(
                &ring::signature::ECDSA_P384_SHA384_ASN1,
                black_box(&public),
            )
            .verify(black_box(&message), black_box(&sig))
            .unwrap()
        }),
        "aws-lc-rs" => Box::new(|| {
            aws_lc_rs::signature::UnparsedPublicKey::new(
                &aws_lc_rs::signature::ECDSA_P384_SHA384_ASN1,
                black_box(&public),
            )
            .verify(black_box(&message), black_box(&sig))
            .unwrap()
        }),
        _ => panic!("giong, ring or aws-lc-rs"),
    };
    if count {
        for _ in 0..n {
            once();
        }
        return;
    }
    let mut ns: Vec<u128> = (0..n)
        .map(|_| {
            let start = Instant::now();
            for _ in 0..20 {
                once();
            }
            start.elapsed().as_nanos() / 20
        })
        .collect();
    ns.sort_unstable();
    println!(
        "median {:.1} fastest {:.1}",
        ns[ns.len() / 2] as f64 / 1000.0,
        ns[0] as f64 / 1000.0
    );
}

/// One operation with a private key: `sign` (ECDSA, SHA-384 of a 64-byte
/// message, hashing included) or `ecdh` (a new key pair and the shared
/// secret with a fixed peer), timed like `verify`.
fn secret(op: &str, who: &str, count: bool, n: usize) {
    use ring::signature::KeyPair as _;
    let rng = ring::rand::SystemRandom::new();
    let signing = &ring::signature::ECDSA_P384_SHA384_ASN1_SIGNING;
    let pkcs8 = ring::signature::EcdsaKeyPair::generate_pkcs8(signing, &rng).unwrap();
    let pair = ring::signature::EcdsaKeyPair::from_pkcs8(signing, pkcs8.as_ref(), &rng).unwrap();
    let aws_pair = aws_lc_rs::signature::EcdsaKeyPair::from_pkcs8(
        &aws_lc_rs::signature::ECDSA_P384_SHA384_ASN1_SIGNING,
        pkcs8.as_ref(),
    )
    .unwrap();
    let peer = pair.public_key().as_ref().to_vec();
    let mut seed = [0x5au8; 48];
    seed[0] = 1;
    let ours = pq::p384::secret::SecretKey::from_bytes(&seed).unwrap();
    let message = [7u8; 64];
    let aws_rng = aws_lc_rs::rand::SystemRandom::new();
    let aws_agree_key =
        aws_lc_rs::agreement::PrivateKey::generate(&aws_lc_rs::agreement::ECDH_P384).unwrap();
    let mut once: Box<dyn FnMut()> = match (op, who) {
        ("sign", "giong") => Box::new(|| {
            let digest = ring::digest::digest(&ring::digest::SHA384, black_box(&message));
            let mut entropy = [0u8; 32];
            ring::rand::SecureRandom::fill(&rng, &mut entropy).unwrap();
            let (r, s) = ours.sign(digest.as_ref(), &entropy).unwrap();
            black_box(pq::p384::secret::encode_signature(&r, &s));
        }),
        ("sign", "ring") => Box::new(|| {
            black_box(pair.sign(&rng, black_box(&message)).unwrap());
        }),
        ("sign", "aws-lc-rs") => Box::new(|| {
            black_box(aws_pair.sign(&aws_rng, black_box(&message)).unwrap());
        }),
        ("ecdh", "giong") => Box::new(|| {
            let mut bytes = [0u8; 48];
            ring::rand::SecureRandom::fill(&rng, &mut bytes).unwrap();
            let key = pq::p384::secret::SecretKey::from_bytes(&bytes).unwrap();
            black_box(key.public_key());
            black_box(key.agree(black_box(&peer)).unwrap());
        }),
        ("keygen", "giong") => Box::new(|| {
            let mut bytes = [0u8; 48];
            ring::rand::SecureRandom::fill(&rng, &mut bytes).unwrap();
            let key = pq::p384::secret::SecretKey::from_bytes(&bytes).unwrap();
            black_box(key.public_key());
        }),
        ("agree", "giong") => Box::new(|| {
            black_box(ours.agree(black_box(&peer)).unwrap());
        }),
        ("ecdh", "ring") => Box::new(|| {
            use ring::agreement::*;
            let key = EphemeralPrivateKey::generate(&ECDH_P384, &rng).unwrap();
            black_box(key.compute_public_key().unwrap());
            agree_ephemeral(key, &UnparsedPublicKey::new(&ECDH_P384, black_box(&peer)), |s| {
                black_box(s.len())
            })
            .unwrap();
        }),
        ("ecdh", "aws-lc-rs") => Box::new(|| {
            use aws_lc_rs::agreement::*;
            let key = EphemeralPrivateKey::generate(&ECDH_P384, &aws_rng).unwrap();
            black_box(key.compute_public_key().unwrap());
            agree_ephemeral(
                key,
                UnparsedPublicKey::new(&ECDH_P384, black_box(&peer)),
                (),
                |s| Ok(black_box(s.len())),
            )
            .unwrap();
        }),
        ("keygen", "aws-lc-rs") => Box::new(|| {
            use aws_lc_rs::agreement::*;
            let key = PrivateKey::generate(&ECDH_P384).unwrap();
            black_box(key.compute_public_key().unwrap());
        }),
        ("agree", "aws-lc-rs") => Box::new(|| {
            use aws_lc_rs::agreement::*;
            agree(
                &aws_agree_key,
                UnparsedPublicKey::new(&ECDH_P384, black_box(&peer)),
                (),
                |s| Ok(black_box(s.len())),
            )
            .unwrap();
        }),
        ("ecdh-server", "giong") => Box::new(|| {
            let mut bytes = [0u8; 48];
            ring::rand::SecureRandom::fill(&rng, &mut bytes).unwrap();
            let key = pq::p384::secret::SecretKey::from_bytes(&bytes).unwrap();
            black_box(key.public_key_and_agree(black_box(&peer)).unwrap());
        }),
        ("hybrid-client", "giong") => {
            let group: &dyn SupportedKxGroup = &pq::SECP384R1MLKEM1024;
            hybrid_client(group)
        }
        ("hybrid-client", "aws-lc-rs") => hybrid_client(&aws_hybrid::AwsSecp384r1MlKem1024),
        ("hybrid-server", "giong") => {
            let group: &dyn SupportedKxGroup = &pq::SECP384R1MLKEM1024;
            hybrid_server(group)
        }
        ("hybrid-server", "aws-lc-rs") => hybrid_server(&aws_hybrid::AwsSecp384r1MlKem1024),
        ("mlkem1024", "giong") => Box::new(|| {
            let mut seed = [0u8; 64];
            ring::rand::SecureRandom::fill(&rng, &mut seed).unwrap();
            let mut m = [0u8; 32];
            ring::rand::SecureRandom::fill(&rng, &mut m).unwrap();
            let key = pq::mlkem::DecapsKey1024::generate(seed);
            let (c, k) = pq::mlkem::encapsulate1024(black_box(key.encaps_key()), m).unwrap();
            assert_eq!(key.decapsulate(black_box(&c)), k);
        }),
        ("mlkem1024", "aws-lc-rs") => Box::new(|| {
            use aws_lc_rs::kem::*;
            let key = DecapsulationKey::generate(&ML_KEM_1024).unwrap();
            let public = key.encapsulation_key().unwrap();
            let bytes = public.key_bytes().unwrap();
            let peer = EncapsulationKey::new(&ML_KEM_1024, black_box(bytes.as_ref())).unwrap();
            let (c, k) = peer.encapsulate().unwrap();
            let k2 = key.decapsulate(black_box(c.as_ref()).into()).unwrap();
            assert_eq!(k.as_ref(), k2.as_ref());
        }),
        _ => panic!("see the usage at the top of main.rs"),
    };
    once();
    if count {
        for _ in 0..n {
            once();
        }
        return;
    }
    let mut ns: Vec<u128> = (0..n)
        .map(|_| {
            let start = Instant::now();
            for _ in 0..20 {
                once();
            }
            start.elapsed().as_nanos() / 20
        })
        .collect();
    ns.sort_unstable();
    println!(
        "median {:.1} fastest {:.1}",
        ns[ns.len() / 2] as f64 / 1000.0,
        ns[0] as f64 / 1000.0
    );
}

use rustls::crypto::SupportedKxGroup;

/// A client's side of a hybrid exchange: a key share, then the secret of
/// a server's share (made once, for another key pair: the work is the
/// same, ML-KEM answering a ciphertext that is not for it with a secret
/// all the same).
fn hybrid_client(group: &'static dyn SupportedKxGroup) -> Box<dyn FnMut()> {
    let other = group.start().unwrap();
    let server = group.start_and_complete(other.pub_key()).unwrap().pub_key;
    Box::new(move || {
        let client = group.start().unwrap();
        black_box(client.pub_key());
        black_box(client.complete(black_box(&server)).unwrap());
    })
}

/// A server's side: its share and the secret, from a client's share.
fn hybrid_server(group: &'static dyn SupportedKxGroup) -> Box<dyn FnMut()> {
    let client = group.start().unwrap().pub_key().to_vec();
    Box::new(move || {
        black_box(group.start_and_complete(black_box(&client)).unwrap());
    })
}

/// SecP384r1MLKEM1024 from aws-lc-rs' secp384r1 and ML-KEM-1024 groups,
/// laid out as draft-ietf-tls-ecdhe-mlkem says (the same as giong-tls'
/// referee in src/pq_referee.rs).
mod aws_hybrid {
    use rustls::crypto::aws_lc_rs::kx_group::{MLKEM1024, SECP384R1};
    use rustls::crypto::{ActiveKeyExchange, CompletedKeyExchange, SharedSecret, SupportedKxGroup};
    use rustls::{Error, NamedGroup};

    const POINT: usize = 97;

    #[derive(Debug)]
    pub struct AwsSecp384r1MlKem1024;

    fn joined(ecdh: &SharedSecret, mlkem: &SharedSecret) -> SharedSecret {
        let mut both = ecdh.secret_bytes().to_vec();
        both.extend_from_slice(mlkem.secret_bytes());
        SharedSecret::from(both)
    }

    impl SupportedKxGroup for AwsSecp384r1MlKem1024 {
        fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, Error> {
            let ecdh = SECP384R1.start()?;
            let mlkem = MLKEM1024.start()?;
            let mut share = ecdh.pub_key().to_vec();
            share.extend_from_slice(mlkem.pub_key());
            Ok(Box::new(Active { ecdh, mlkem, share }))
        }

        fn start_and_complete(&self, peer: &[u8]) -> Result<CompletedKeyExchange, Error> {
            let (point, encaps_key) = peer.split_at(POINT);
            let ecdh = SECP384R1.start_and_complete(point)?;
            let mlkem = MLKEM1024.start_and_complete(encaps_key)?;
            let mut pub_key = ecdh.pub_key.clone();
            pub_key.extend_from_slice(&mlkem.pub_key);
            Ok(CompletedKeyExchange {
                group: self.name(),
                pub_key,
                secret: joined(&ecdh.secret, &mlkem.secret),
            })
        }

        fn name(&self) -> NamedGroup {
            NamedGroup::Unknown(0x11ed)
        }
    }

    struct Active {
        ecdh: Box<dyn ActiveKeyExchange>,
        mlkem: Box<dyn ActiveKeyExchange>,
        share: Vec<u8>,
    }

    impl ActiveKeyExchange for Active {
        fn complete(self: Box<Self>, peer: &[u8]) -> Result<SharedSecret, Error> {
            let (point, ciphertext) = peer.split_at(POINT);
            let ecdh = self.ecdh.complete(point)?;
            let mlkem = self.mlkem.complete(ciphertext)?;
            Ok(joined(&ecdh, &mlkem))
        }

        fn pub_key(&self) -> &[u8] {
            &self.share
        }

        fn group(&self) -> NamedGroup {
            NamedGroup::Unknown(0x11ed)
        }
    }
}
