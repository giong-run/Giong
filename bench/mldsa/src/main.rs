//! What an ML-DSA certificate chain costs a TLS 1.3 client, against an
//! ECDSA P-256 one. Each chain is root, intermediate, leaf (made by
//! OpenSSL 3.5, `certs/`); the server sends leaf and intermediate, so the
//! client checks three signatures: two in certificates, one in
//! CertificateVerify. Run by bench/mldsa.sh.
//!
//!   bench-mldsa handshake <mldsa65|p256>[-elided] <giong|aws-lc-rs> <n>
//!
//! With `-elided` the server sends the leaf alone and the client trusts
//! the intermediate as its anchor (intermediate elision, as a private PKI
//! can set it up today and draft-ietf-tls-trust-anchor-ids negotiates):
//! two signatures to check, and one certificate fewer on the wire.
//!
//! `n` full handshakes in memory, X25519, server on rustls with aws-lc-rs
//! (which signs with ML-DSA), client on rustls with *ring* and giong-tls'
//! ML-DSA (`giong`, the same files as giong-tls/src/pq) or with aws-lc-rs.
//! The client's part runs in `client_side`, which callgrind counts alone.
//! Prints the bytes each way of one handshake and the microseconds one
//! took (both ends).
//!
//!   bench-mldsa verify <giong|aws-lc-rs> <44|65|87> <rounds>
//!   bench-mldsa verify-count <giong|aws-lc-rs> <44|65|87> <n>
//!
//! One ML-DSA verification of a 64-byte message: median and fastest of
//! `rounds` timings of 20, in microseconds; `verify-count` only runs `n`,
//! for callgrind.
//!
//!   bench-mldsa sign <giong|aws-lc-rs> <44|65|87> <rounds>
//!   bench-mldsa sign-count <giong|aws-lc-rs> <44|65|87> <n>
//!
//! One hedged ML-DSA signature of a 64-byte message, as a TLS 1.3 server
//! signs CertificateVerify: 32 random bytes from the system's generator
//! each time (inside aws-lc-rs; *ring*'s `SystemRandom` for giong's), the
//! messages differing so that the number of rejected attempts varies as
//! it does in use. The mean over each timing of 20, then the median and
//! fastest of `rounds` such timings.
//!
//!   bench-mldsa keygen <giong|aws-lc-rs> <44|65|87> <rounds>
//!   bench-mldsa keygen-count <giong|aws-lc-rs> <44|65|87> <n>
//!
//! One key pair from 32 random bytes, ready to sign: for giong, the key as
//! the server holds it (its parts in the NTT domain and the matrix Â).

use std::hint::black_box;
use std::sync::Arc;
use std::time::Instant;

use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, ServerConfig, ServerConnection};

/// giong-tls' post-quantum algorithms, the same files.
#[allow(dead_code, unused_imports)]
#[path = "../../../giong-tls/src/pq/mod.rs"]
mod pq;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match &args[1..] {
        [what, chain, client, n] if what == "handshake" => {
            handshakes(chain, client, n.parse().unwrap())
        }
        [what, who, set, n] if what == "verify" || what == "verify-count" => {
            verify(who, set, what == "verify-count", n.parse().unwrap())
        }
        [what, who, set, n] if what.starts_with("sign") || what.starts_with("keygen") => {
            sign(
                who,
                set,
                what.starts_with("keygen"),
                what.ends_with("-count"),
                n.parse().unwrap(),
            )
        }
        _ => panic!("see the top of src/main.rs"),
    }
}

fn file(name: &str) -> Vec<u8> {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/certs/");
    std::fs::read(format!("{dir}{name}")).unwrap()
}

fn cert(name: &str) -> CertificateDer<'static> {
    CertificateDer::from_pem_slice(&file(name)).unwrap()
}

#[allow(deprecated)] // *ring* alone: a peer without post-quantum groups
fn client_provider(client: &str) -> CryptoProvider {
    let mut provider = match client {
        // rustls marks *ring*'s provider as without post-quantum
        // algorithms: giong-tls brings its own.
        #[allow(deprecated)]
        "giong" => pq::post_quantum(rustls::crypto::ring::default_provider()),
        "aws-lc-rs" => rustls::crypto::aws_lc_rs::default_provider(),
        _ => panic!("giong or aws-lc-rs"),
    };
    // X25519 on both, so that only the certificates differ.
    provider
        .kx_groups
        .retain(|g| g.name() == rustls::NamedGroup::X25519);
    provider
}

fn handshakes(chain: &str, client: &str, n: usize) {
    let (chain, elided) = match chain.strip_suffix("-elided") {
        Some(chain) => (chain, true),
        None => (chain, false),
    };
    let mut sent = vec![cert(&format!("{chain}-leaf.pem"))];
    if !elided {
        sent.push(cert(&format!("{chain}-intermediate.pem")));
    }
    let anchor = if elided { "intermediate" } else { "root" };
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
                sent,
                PrivateKeyDer::from_pem_slice(&file(&format!("{chain}-leaf.key"))).unwrap(),
            )
            .unwrap(),
    );
    let mut roots = RootCertStore::empty();
    roots.add(cert(&format!("{chain}-{anchor}.pem"))).unwrap();
    let client = Arc::new(
        ClientConfig::builder_with_provider(Arc::new(client_provider(client)))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    );
    let mut bytes = (0, 0, 0.0);
    let mut client_us = 0.0;
    let start = Instant::now();
    for _ in 0..n {
        bytes = handshake(&client, &server);
        client_us += bytes.2;
    }
    let us = start.elapsed().as_secs_f64() * 1e6 / n as f64;
    println!(
        "client->server {} server->client {} us {us:.1} client_us {:.1}",
        bytes.0,
        bytes.1,
        client_us / n as f64
    );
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

/// One handshake in memory; gives the bytes each way and the
/// microseconds the client's steps took.
fn handshake(client: &Arc<ClientConfig>, server: &Arc<ServerConfig>) -> (usize, usize, f64) {
    let name = ServerName::try_from("localhost").unwrap();
    let started = Instant::now();
    let mut c = ClientConnection::new(client.clone(), name).unwrap();
    let mut in_client = started.elapsed();
    let mut s = ServerConnection::new(server.clone()).unwrap();
    let (mut up, mut down) = (0, 0);
    let mut from_server = Vec::new();
    while c.is_handshaking() || s.is_handshaking() {
        let mut to_server = Vec::new();
        let at = Instant::now();
        client_side(&mut c, &from_server, &mut to_server);
        in_client += at.elapsed();
        up += to_server.len();
        let mut rest = &to_server[..];
        while !rest.is_empty() {
            s.read_tls(&mut rest).unwrap();
            s.process_new_packets().unwrap();
        }
        from_server.clear();
        while s.wants_write() {
            s.write_tls(&mut from_server).unwrap();
        }
        down += from_server.len();
        if from_server.is_empty() && to_server.is_empty() {
            break;
        }
    }
    assert!(!c.is_handshaking() && !s.is_handshaking());
    (up, down, in_client.as_secs_f64() * 1e6)
}

fn verify(who: &str, set: &str, count: bool, n: usize) {
    use aws_lc_rs::signature::{KeyPair, UnparsedPublicKey};
    use aws_lc_rs::signature::{
        PqdsaKeyPair, ML_DSA_44_SIGNING, ML_DSA_65_SIGNING, ML_DSA_87_SIGNING,
    };
    let (signing, verifying, params) = match set {
        "44" => (
            &ML_DSA_44_SIGNING,
            &aws_lc_rs::signature::ML_DSA_44,
            &pq::mldsa::ML_DSA_44,
        ),
        "65" => (
            &ML_DSA_65_SIGNING,
            &aws_lc_rs::signature::ML_DSA_65,
            &pq::mldsa::ML_DSA_65,
        ),
        "87" => (
            &ML_DSA_87_SIGNING,
            &aws_lc_rs::signature::ML_DSA_87,
            &pq::mldsa::ML_DSA_87,
        ),
        _ => panic!("44, 65 or 87"),
    };
    let pair = PqdsaKeyPair::generate(signing).unwrap();
    let message = [7u8; 64];
    let mut sig = vec![0; signing.signature_len()];
    pair.sign(&message, &mut sig).unwrap();
    let public = pair.public_key().as_ref().to_vec();
    let mut once: Box<dyn FnMut()> = match who {
        "giong" => Box::new(|| {
            assert!(pq::mldsa::verify(
                params,
                black_box(&public),
                black_box(&message),
                &[],
                black_box(&sig)
            ))
        }),
        "aws-lc-rs" => Box::new(|| {
            UnparsedPublicKey::new(verifying, black_box(&public))
                .verify(black_box(&message), black_box(&sig))
                .unwrap()
        }),
        _ => panic!("giong or aws-lc-rs"),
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

/// Hedged signing, or key generation: see the top of this file.
fn sign(who: &str, set: &str, keygen: bool, count: bool, n: usize) {
    use aws_lc_rs::signature::{
        PqdsaKeyPair, ML_DSA_44_SIGNING, ML_DSA_65_SIGNING, ML_DSA_87_SIGNING,
    };
    use ring::rand::{SecureRandom, SystemRandom};
    let (signing, params) = match set {
        "44" => (&ML_DSA_44_SIGNING, &pq::mldsa::ML_DSA_44),
        "65" => (&ML_DSA_65_SIGNING, &pq::mldsa::ML_DSA_65),
        "87" => (&ML_DSA_87_SIGNING, &pq::mldsa::ML_DSA_87),
        _ => panic!("44, 65 or 87"),
    };
    let random = SystemRandom::new();
    let fresh = || {
        let mut bytes = [0u8; 32];
        random.fill(&mut bytes).unwrap();
        bytes
    };
    let ours = pq::mldsa_sign::SigningKey::from_seed(params, &fresh());
    let theirs = PqdsaKeyPair::generate(signing).unwrap();
    let mut message = [7u8; 64];
    let mut sig = vec![0; signing.signature_len()];
    let mut i = 0u64;
    let mut once: Box<dyn FnMut()> = match (who, keygen) {
        ("giong", false) => Box::new(|| {
            i += 1;
            message[..8].copy_from_slice(&i.to_le_bytes());
            let rnd = fresh();
            black_box(ours.sign(black_box(&message), &[], &rnd).unwrap());
        }),
        ("aws-lc-rs", false) => Box::new(|| {
            i += 1;
            message[..8].copy_from_slice(&i.to_le_bytes());
            theirs.sign(black_box(&message), &mut sig).unwrap();
            black_box(&sig);
        }),
        ("giong", true) => Box::new(|| {
            black_box(pq::mldsa_sign::SigningKey::from_seed(params, &fresh()));
        }),
        ("aws-lc-rs", true) => Box::new(|| {
            black_box(PqdsaKeyPair::generate(signing).unwrap());
        }),
        _ => panic!("giong or aws-lc-rs"),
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
