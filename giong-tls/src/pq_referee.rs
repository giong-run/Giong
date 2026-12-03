//! This crate's ML-KEM-768 ([`crate::pq::mlkem`]) against its referees:
//! the test vectors of NIST's ACVP server, the accumulated vectors other
//! implementations publish, and libcrux's formally verified ML-KEM-768,
//! byte for byte.
//!
//! Kept out of `src/pq`, whose files giong-quic copies: the copy is
//! checked to be identical there, so these tests stand for both.

use crate::pq::mlkem::{self, DecapsKey, CIPHERTEXT, ENCAPS_KEY};
use crate::pq::sha3::{sha3_256, shake128};

fn unhex(text: &str) -> Vec<u8> {
    assert!(text.len() % 2 == 0, "an odd number of digits");
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

fn array<const N: usize>(text: &str) -> [u8; N] {
    unhex(text).try_into().unwrap()
}

/// Every ML-KEM-768 case NIST publishes for key generation,
/// encapsulation, decapsulation (changed ciphertexts included) and the
/// check of an encapsulation key.
#[test]
fn the_acvp_vectors_of_nist_pass() {
    let vectors = include_str!("../tests/data/mlkem768-acvp.txt");
    let mut seen = [0; 4];
    for line in vectors.lines().filter(|l| !l.starts_with('#')) {
        let fields: Vec<&str> = line.split(' ').collect();
        let case = fields[1];
        match fields[0] {
            "keygen" => {
                let mut seed = [0u8; 64];
                seed[..32].copy_from_slice(&unhex(fields[2]));
                seed[32..].copy_from_slice(&unhex(fields[3]));
                let key = DecapsKey::generate(seed);
                assert_eq!(
                    sha3_256(&[key.encaps_key()]),
                    array(fields[4]),
                    "ek of {case}"
                );
                let bytes = key.to_bytes();
                assert_eq!(sha3_256(&[&bytes]), array(fields[5]), "dk of {case}");
                // The key read back from its bytes is the same key.
                assert_eq!(DecapsKey::from_bytes(&bytes).to_bytes(), bytes);
                seen[0] += 1;
            }
            "encap" => {
                let (c, k) = mlkem::encapsulate(&unhex(fields[2]), array(fields[3])).unwrap();
                assert_eq!(sha3_256(&[&c]), array(fields[4]), "c of {case}");
                assert_eq!(k, array(fields[5]), "k of {case}");
                seen[1] += 1;
            }
            "decap" => {
                let key = DecapsKey::from_bytes(&unhex(fields[2]));
                let k = key.decapsulate(&array(fields[3]));
                assert_eq!(k, array(fields[4]), "k of {case}");
                seen[2] += 1;
            }
            "ekcheck" => {
                let taken = mlkem::encapsulate(&unhex(fields[2]), [0; 32]).is_some();
                assert_eq!(taken, fields[3] == "1", "key of {case}");
                seen[3] += 1;
            }
            other => panic!("unknown kind of case: {other}"),
        }
    }
    assert_eq!(seen, [25, 25, 10, 10]);
}

/// The accumulated vectors of FIPS 203 as Go's standard library checks
/// them (`crypto/mlkem`, `TestAccumulated`; the scheme is C2SP/CCTV's):
/// the randomness of ten thousand rounds is read from SHAKE128 of the
/// empty string, and SHAKE128 over every encapsulation key, ciphertext,
/// shared secret and the secret a random ciphertext is answered with
/// gives the 32 bytes Go expects, after 100 rounds and after all of them.
/// A build without optimisation stops at 100: the rest takes it a minute.
#[test]
#[cfg_attr(miri, ignore = "a hundred key exchanges and more")]
fn the_accumulated_vectors_pass() {
    let rounds = if cfg!(debug_assertions) { 101 } else { 10_000 };
    let mut random = shake128(&[]);
    let mut all = Vec::new();
    let mut after_100 = None;
    for round in 0..rounds {
        if round == 100 {
            after_100 = Some(digest(&all));
        }
        let mut seed = [0u8; 64];
        random.squeeze(&mut seed);
        let key = DecapsKey::generate(seed);
        all.extend_from_slice(key.encaps_key());
        let mut m = [0u8; 32];
        random.squeeze(&mut m);
        let (c, k) = mlkem::encapsulate(key.encaps_key(), m).unwrap();
        all.extend_from_slice(&c);
        all.extend_from_slice(&k);
        assert_eq!(key.decapsulate(&c), k);
        let mut other = [0u8; CIPHERTEXT];
        random.squeeze(&mut other);
        all.extend_from_slice(&key.decapsulate(&other));
    }
    assert_eq!(
        after_100.unwrap(),
        "1114b1b6699ed191734fa339376afa7e285c9e6acf6ff0177d346696ce564415"
    );
    if rounds == 10_000 {
        assert_eq!(
            digest(&all),
            "8a518cc63da366322a8e7a818c7a0d63483cb3528d34a4cf42f35d5ad73f22fc"
        );
    }
}

fn digest(all: &[u8]) -> String {
    let mut out = [0u8; 32];
    shake128(&[all]).squeeze(&mut out);
    out.iter().map(|b| format!("{b:02x}")).collect()
}

/// Random keys, messages and ciphertexts: this crate and libcrux give the
/// same bytes at every step, whichever of the two made the key or the
/// ciphertext.
#[test]
#[cfg_attr(miri, ignore = "libcrux picks its code by processor at run time")]
fn every_step_gives_the_bytes_libcrux_gives() {
    use libcrux_ml_kem::mlkem768 as referee;
    use ring::rand::{SecureRandom, SystemRandom};

    let rng = SystemRandom::new();
    for round in 0..300 {
        let mut seed = [0u8; 64];
        let mut m = [0u8; 32];
        rng.fill(&mut seed).unwrap();
        rng.fill(&mut m).unwrap();
        let context = || format!("round {round}, seed {seed:02x?}, m {m:02x?}");

        let ours = DecapsKey::generate(seed);
        let theirs = referee::generate_key_pair(seed);
        assert_eq!(
            ours.encaps_key(),
            theirs.public_key().as_slice(),
            "{}",
            context()
        );
        assert_eq!(
            ours.to_bytes(),
            theirs.private_key().as_slice(),
            "{}",
            context()
        );

        let (c, k) = mlkem::encapsulate(ours.encaps_key(), m).unwrap();
        let (their_c, their_k) = referee::encapsulate(theirs.public_key(), m);
        assert_eq!(&c, their_c.as_slice(), "{}", context());
        assert_eq!(k, their_k, "{}", context());
        assert_eq!(ours.decapsulate(&c), k, "{}", context());
        assert_eq!(
            referee::decapsulate(theirs.private_key(), &their_c),
            k,
            "{}",
            context()
        );

        // A ciphertext changed in one bit, and one of random bytes.
        let mut changed = c;
        changed[usize::from(seed[0]) * 4 + usize::from(seed[1] % 64)] ^= 1 << (seed[2] % 8);
        let mut noise = [0u8; CIPHERTEXT];
        rng.fill(&mut noise).unwrap();
        for bad in [changed, noise] {
            let their_bad = referee::MlKem768Ciphertext::from(bad);
            assert_eq!(
                ours.decapsulate(&bad),
                referee::decapsulate(theirs.private_key(), &their_bad),
                "{}, ciphertext {bad:02x?}",
                context()
            );
        }

        // Both agree on which keys are keys: one coefficient pushed to q
        // or above is refused by both.
        let mut bad_key = *ours.encaps_key();
        let pair = usize::from(seed[3]) % (ENCAPS_KEY / 3 - 11);
        bad_key[3 * pair] = 0xff;
        bad_key[3 * pair + 1] |= 0x0f;
        let their_key = referee::MlKem768PublicKey::from(bad_key);
        assert!(!referee::validate_public_key(&their_key), "{}", context());
        assert!(mlkem::encapsulate(&bad_key, m).is_none(), "{}", context());
    }
}

mod handshakes {
    use std::sync::Arc;

    use rustls::crypto::CryptoProvider;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
    use rustls::{ClientConfig, ClientConnection, NamedGroup, ServerConfig, ServerConnection};

    use crate::{Certificates, TlsAcceptor, TlsConnector};

    struct Pki {
        cert_pem: String,
        key_pem: String,
        cert: CertificateDer<'static>,
        key: Vec<u8>,
    }

    fn pki() -> Pki {
        let key = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        Pki {
            cert_pem: key.cert.pem(),
            key_pem: key.key_pair.serialize_pem(),
            cert: CertificateDer::from(key.cert.der().to_vec()),
            key: key.key_pair.serialize_der(),
        }
    }

    /// What giong-tls itself builds for a server and for a client.
    fn giong_server(pki: &Pki) -> Arc<ServerConfig> {
        let certificates =
            Certificates::from_pem(pki.cert_pem.as_bytes(), pki.key_pem.as_bytes()).unwrap();
        TlsAcceptor::with_certificates(&certificates)
            .unwrap()
            .config
    }

    fn giong_client(pki: &Pki) -> Arc<ClientConfig> {
        TlsConnector::with_root_pem(pki.cert_pem.as_bytes())
            .unwrap()
            .config
    }

    /// A peer that is not giong: rustls with `provider` as it comes.
    fn other_server(pki: &Pki, provider: CryptoProvider) -> Arc<ServerConfig> {
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pki.key.clone()));
        Arc::new(
            ServerConfig::builder_with_provider(Arc::new(provider))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![pki.cert.clone()], key)
                .unwrap(),
        )
    }

    fn other_client(pki: &Pki, provider: CryptoProvider) -> Arc<ClientConfig> {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(pki.cert.clone()).unwrap();
        Arc::new(
            ClientConfig::builder_with_provider(Arc::new(provider))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth(),
        )
    }

    /// What a handshake in memory came to.
    struct Outcome {
        group: NamedGroup,
        /// The bytes of the client's first flight: its ClientHello.
        hello: usize,
        /// How many times the client had to speak before the handshake
        /// was over: two (ClientHello, Finished) unless the server asked
        /// for another key share.
        client_flights: usize,
    }

    fn handshake(client: &Arc<ClientConfig>, server: &Arc<ServerConfig>) -> Outcome {
        let name = ServerName::try_from("localhost").unwrap();
        let mut client = ClientConnection::new(client.clone(), name).unwrap();
        let mut server = ServerConnection::new(server.clone()).unwrap();
        let (mut hello, mut client_flights) = (0, 0);
        while client.is_handshaking() || server.is_handshaking() {
            let mut wire = Vec::new();
            while client.wants_write() {
                client.write_tls(&mut wire).unwrap();
            }
            if !wire.is_empty() {
                client_flights += 1;
                if hello == 0 {
                    hello = wire.len();
                }
                let mut rest = &wire[..];
                while !rest.is_empty() {
                    server.read_tls(&mut rest).unwrap();
                    server.process_new_packets().unwrap();
                }
            }
            let mut wire = Vec::new();
            while server.wants_write() {
                server.write_tls(&mut wire).unwrap();
            }
            let mut rest = &wire[..];
            while !rest.is_empty() {
                client.read_tls(&mut rest).unwrap();
                client.process_new_packets().unwrap();
            }
        }
        // Both sides hold the same keys: a record sealed by one opens at
        // the other.
        use std::io::{Read, Write};
        client.writer().write_all(b"ping").unwrap();
        let mut wire = Vec::new();
        client.write_tls(&mut wire).unwrap();
        server.read_tls(&mut &wire[..]).unwrap();
        server.process_new_packets().unwrap();
        let mut ping = [0u8; 4];
        server.reader().read_exact(&mut ping).unwrap();
        assert_eq!(&ping, b"ping");

        let group = server.negotiated_key_exchange_group().unwrap().name();
        assert_eq!(
            client.negotiated_key_exchange_group().unwrap().name(),
            group
        );
        Outcome {
            group,
            hello,
            client_flights,
        }
    }

    fn ring_alone() -> CryptoProvider {
        rustls::crypto::ring::default_provider()
    }

    /// *ring* with this crate's group first, whatever the features: the
    /// default provider of giong-tls without `post-quantum`.
    fn ring_with_ours() -> CryptoProvider {
        let mut provider = ring_alone();
        provider.kx_groups.insert(0, &crate::pq::X25519MLKEM768);
        provider
    }

    /// The configurations giong-tls builds settle on the post-quantum
    /// group between themselves, in one round trip.
    #[test]
    fn giong_to_giong_is_post_quantum() {
        let pki = pki();
        let outcome = handshake(&giong_client(&pki), &giong_server(&pki));
        assert_eq!(outcome.group, NamedGroup::X25519MLKEM768);
        assert_eq!(outcome.client_flights, 2);
        // The ClientHello carries the 1,216-byte share and X25519's.
        assert!((1300..1700).contains(&outcome.hello), "{}", outcome.hello);
    }

    /// A peer without the group gets X25519 as before, with no extra round
    /// trip either way.
    #[test]
    fn a_classical_peer_gets_x25519_in_one_round_trip() {
        let pki = pki();
        let to_classical = handshake(&giong_client(&pki), &other_server(&pki, ring_alone()));
        assert_eq!(to_classical.group, NamedGroup::X25519);
        assert_eq!(to_classical.client_flights, 2);

        let from_classical = handshake(&other_client(&pki, ring_alone()), &giong_server(&pki));
        assert_eq!(from_classical.group, NamedGroup::X25519);
        assert_eq!(from_classical.client_flights, 2);
        assert!(from_classical.hello < 600, "{}", from_classical.hello);
    }

    /// TLS 1.2 has no such group: a peer limited to it still connects.
    #[test]
    fn a_tls_1_2_peer_still_connects() {
        let pki = pki();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(pki.cert.clone()).unwrap();
        let old_client = Arc::new(
            ClientConfig::builder_with_provider(Arc::new(ring_alone()))
                .with_protocol_versions(&[&rustls::version::TLS12])
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth(),
        );
        let outcome = handshake(&old_client, &giong_server(&pki));
        assert_ne!(outcome.group, NamedGroup::X25519MLKEM768);

        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pki.key.clone()));
        let old_server = Arc::new(
            ServerConfig::builder_with_provider(Arc::new(ring_alone()))
                .with_protocol_versions(&[&rustls::version::TLS12])
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![pki.cert.clone()], key)
                .unwrap(),
        );
        let outcome = handshake(&giong_client(&pki), &old_server);
        assert_ne!(outcome.group, NamedGroup::X25519MLKEM768);
    }

    /// This crate's group and aws-lc-rs' X25519MLKEM768 are the same
    /// group: each completes a handshake with the other, both ways.
    #[cfg(feature = "post-quantum")]
    #[test]
    fn our_group_and_aws_lc_rs_complete_each_others_handshakes() {
        let pki = pki();
        let aws = || {
            let mut provider = rustls::crypto::aws_lc_rs::default_provider();
            provider
                .kx_groups
                .retain(|g| g.name() == NamedGroup::X25519MLKEM768);
            provider
        };
        let ours = || {
            let mut provider = ring_with_ours();
            provider.kx_groups.truncate(1);
            provider
        };
        for _ in 0..20 {
            let outcome = handshake(&other_client(&pki, ours()), &other_server(&pki, aws()));
            assert_eq!(outcome.group, NamedGroup::X25519MLKEM768);
            assert_eq!(outcome.client_flights, 2);
            let outcome = handshake(&other_client(&pki, aws()), &other_server(&pki, ours()));
            assert_eq!(outcome.group, NamedGroup::X25519MLKEM768);
            assert_eq!(outcome.client_flights, 2);
        }
    }

    /// Without the `post-quantum` feature the provider is *ring* with
    /// this crate's group; with it, aws-lc-rs with its own. Either way a
    /// plain rustls peer on the other provider settles on the group.
    #[test]
    fn ring_with_our_group_talks_to_itself() {
        let pki = pki();
        let outcome = handshake(
            &other_client(&pki, ring_with_ours()),
            &other_server(&pki, ring_with_ours()),
        );
        assert_eq!(outcome.group, NamedGroup::X25519MLKEM768);
        assert_eq!(outcome.client_flights, 2);
    }
}
