//! This crate's ML-KEM-768 and ML-KEM-1024 ([`crate::pq::mlkem`]) against
//! its referees:
//! the test vectors of NIST's ACVP server, the accumulated vectors other
//! implementations publish, and handshakes with aws-lc-rs. (A third, the
//! formally verified ML-KEM-768 of libcrux, is compared byte for byte by
//! the fuzz target `mlkem_reference`: it needs a newer Rust than this
//! crate's tests may ask for.)
//!
//! Kept out of `src/pq`, whose files giong-quic copies: the copy is
//! checked to be identical there, so these tests stand for both.

use crate::pq::mlkem::{self, DecapsKey, Key, CIPHERTEXT};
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
/// check of an encapsulation key: with the code this processor runs, and
/// with the code for any processor.
#[test]
fn the_acvp_vectors_of_nist_pass() {
    acvp_vectors();
    crate::pq::portable(acvp_vectors);
}

fn acvp_vectors() {
    acvp_vectors_of::<3, { mlkem::ENCAPS_KEY }, CIPHERTEXT>(
        include_str!("../tests/data/mlkem768-acvp.txt"),
        mlkem::encapsulate,
    );
}

/// The same for ML-KEM-1024, the half of SecP384r1MLKEM1024.
#[test]
fn the_acvp_vectors_of_nist_pass_for_ml_kem_1024() {
    let run = || {
        acvp_vectors_of::<4, { mlkem::ENCAPS_KEY_1024 }, { mlkem::CIPHERTEXT_1024 }>(
            include_str!("../tests/data/mlkem1024-acvp.txt"),
            mlkem::encapsulate1024,
        )
    };
    run();
    crate::pq::portable(run);
}

type Encapsulate<const CT: usize> = fn(&[u8], [u8; 32]) -> Option<([u8; CT], [u8; 32])>;

fn acvp_vectors_of<const K: usize, const EK: usize, const CT: usize>(
    vectors: &str,
    encapsulate: Encapsulate<CT>,
) {
    type DecapsKey<const K: usize, const EK: usize, const CT: usize> = Key<K, EK, CT>;
    let mut seen = [0; 4];
    for line in vectors.lines().filter(|l| !l.starts_with('#')) {
        let fields: Vec<&str> = line.split(' ').collect();
        let case = fields[1];
        match fields[0] {
            "keygen" => {
                let mut seed = [0u8; 64];
                seed[..32].copy_from_slice(&unhex(fields[2]));
                seed[32..].copy_from_slice(&unhex(fields[3]));
                let key = DecapsKey::<K, EK, CT>::generate(seed);
                assert_eq!(
                    sha3_256(&[key.encaps_key()]),
                    array(fields[4]),
                    "ek of {case}"
                );
                let bytes = key.to_bytes();
                assert_eq!(sha3_256(&[&bytes]), array(fields[5]), "dk of {case}");
                // The key read back from its bytes is the same key.
                assert_eq!(DecapsKey::<K, EK, CT>::from_bytes(&bytes).to_bytes(), bytes);
                seen[0] += 1;
            }
            "encap" => {
                let (c, k) = encapsulate(&unhex(fields[2]), array(fields[3])).unwrap();
                assert_eq!(sha3_256(&[&c]), array(fields[4]), "c of {case}");
                assert_eq!(k, array(fields[5]), "k of {case}");
                seen[1] += 1;
            }
            "decap" => {
                let key = DecapsKey::<K, EK, CT>::from_bytes(&unhex(fields[2]));
                let k = key.decapsulate(&array(fields[3]));
                assert_eq!(k, array(fields[4]), "k of {case}");
                seen[2] += 1;
            }
            "ekcheck" => {
                let taken = encapsulate(&unhex(fields[2]), [0; 32]).is_some();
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
/// With the code this processor runs, and with the code for any processor.
#[test]
#[cfg_attr(miri, ignore = "a hundred key exchanges and more")]
fn the_accumulated_vectors_pass() {
    accumulated_vectors();
    crate::pq::portable(accumulated_vectors);
}

fn accumulated_vectors() {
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
    fn giong_acceptor(pki: &Pki) -> TlsAcceptor {
        let certificates =
            Certificates::from_pem(pki.cert_pem.as_bytes(), pki.key_pem.as_bytes()).unwrap();
        TlsAcceptor::with_certificates(&certificates).unwrap()
    }

    fn giong_server(pki: &Pki) -> Arc<ServerConfig> {
        giong_acceptor(pki).config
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
        crate::ring_provider()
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
    /// trip either way. As OpenSSL before 3.5: rustls since 0.23.48 lists
    /// secp384r1 first, and its servers since 0.23.49 take it from everyone.
    #[test]
    fn a_classical_peer_gets_x25519_in_one_round_trip() {
        use rustls::crypto::ring::kx_group::{SECP256R1, SECP384R1, X25519};
        let pki = pki();
        let mut classical = ring_alone();
        classical.kx_groups = vec![X25519, SECP256R1];
        let to_classical = handshake(&giong_client(&pki), &other_server(&pki, classical.clone()));
        assert_eq!(to_classical.group, NamedGroup::X25519);
        assert_eq!(to_classical.client_flights, 2);

        classical.kx_groups.push(SECP384R1);
        let client = other_client(&pki, classical);
        let mut hello = Vec::new();
        let name = ServerName::try_from("localhost").unwrap();
        let mut first = ClientConnection::new(client.clone(), name).unwrap();
        first.write_tls(&mut hello).unwrap();
        let from_classical = handshake(&client, &giong_acceptor(&pki).config_for(&hello));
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

    /// Plain X25519 on giong's side is this crate's: a peer on *ring*'s
    /// X25519 alone settles on it, over TLS 1.3 and 1.2, either side
    /// being the client.
    #[cfg(not(feature = "post-quantum"))]
    #[test]
    fn our_x25519_and_rings_complete_each_others_handshakes() {
        use rustls::SupportedProtocolVersion;

        let pki = pki();
        let x25519_alone = |mut provider: CryptoProvider| {
            provider
                .kx_groups
                .retain(|g| g.name() == NamedGroup::X25519);
            Arc::new(provider)
        };
        let ours = || {
            let provider = x25519_alone(crate::pq::post_quantum(ring_alone()));
            assert!(std::ptr::addr_eq(
                provider.kx_groups[0],
                &crate::pq::X25519_GROUP
            ));
            provider
        };
        let theirs = || x25519_alone(ring_alone());
        let client = |provider, version: &'static SupportedProtocolVersion| {
            let mut roots = rustls::RootCertStore::empty();
            roots.add(pki.cert.clone()).unwrap();
            Arc::new(
                ClientConfig::builder_with_provider(provider)
                    .with_protocol_versions(&[version])
                    .unwrap()
                    .with_root_certificates(roots)
                    .with_no_client_auth(),
            )
        };
        let server = |provider, version: &'static SupportedProtocolVersion| {
            let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pki.key.clone()));
            Arc::new(
                ServerConfig::builder_with_provider(provider)
                    .with_protocol_versions(&[version])
                    .unwrap()
                    .with_no_client_auth()
                    .with_single_cert(vec![pki.cert.clone()], key)
                    .unwrap(),
            )
        };
        for version in [&rustls::version::TLS13, &rustls::version::TLS12] {
            for _ in 0..10 {
                let outcome = handshake(&client(ours(), version), &server(theirs(), version));
                assert_eq!(outcome.group, NamedGroup::X25519);
                let outcome = handshake(&client(theirs(), version), &server(ours(), version));
                assert_eq!(outcome.group, NamedGroup::X25519);
            }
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

    /// SecP384r1MLKEM1024 put together from aws-lc-rs' own parts, as
    /// rustls exposes them (its secp384r1 and ML-KEM-1024 groups) and laid
    /// out as draft-ietf-tls-ecdhe-mlkem says: the curve's share first,
    /// then ML-KEM's, and the ECDH secret before the ML-KEM secret. rustls
    /// has no such group of its own, so this is the referee.
    #[cfg(feature = "post-quantum")]
    mod aws_hybrid {
        use rustls::crypto::aws_lc_rs::kx_group::{MLKEM1024, SECP384R1};
        use rustls::crypto::{
            ActiveKeyExchange, CompletedKeyExchange, SharedSecret, SupportedKxGroup,
        };
        use rustls::{Error, NamedGroup, ProtocolVersion};

        const POINT: usize = 97;

        #[derive(Debug)]
        pub(super) struct AwsSecp384r1MlKem1024;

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
                assert!(peer.len() > POINT);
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
                NamedGroup::from(0x11ed)
            }

            fn usable_for_version(&self, version: ProtocolVersion) -> bool {
                version == ProtocolVersion::TLSv1_3
            }
        }

        struct Active {
            ecdh: Box<dyn ActiveKeyExchange>,
            mlkem: Box<dyn ActiveKeyExchange>,
            share: Vec<u8>,
        }

        impl ActiveKeyExchange for Active {
            fn complete(self: Box<Self>, peer: &[u8]) -> Result<SharedSecret, Error> {
                assert!(peer.len() > POINT);
                let (point, ciphertext) = peer.split_at(POINT);
                let ecdh = self.ecdh.complete(point)?;
                let mlkem = self.mlkem.complete(ciphertext)?;
                Ok(joined(&ecdh, &mlkem))
            }

            fn pub_key(&self) -> &[u8] {
                &self.share
            }

            fn group(&self) -> NamedGroup {
                NamedGroup::from(0x11ed)
            }
        }
    }

    /// This crate's SecP384r1MLKEM1024 and the one put together from
    /// aws-lc-rs' P-384 and ML-KEM-1024 complete each other's handshakes,
    /// both ways, in one round trip; and both shares have the sizes of
    /// the draft (1,665 bytes each way).
    #[cfg(feature = "post-quantum")]
    #[test]
    fn our_p384_hybrid_and_aws_lc_rs_parts_complete_each_others_handshakes() {
        static AWS: aws_hybrid::AwsSecp384r1MlKem1024 = aws_hybrid::AwsSecp384r1MlKem1024;
        let pki = pki();
        let aws = || {
            let mut provider = rustls::crypto::aws_lc_rs::default_provider();
            provider.kx_groups = vec![&AWS];
            provider
        };
        let ours = || {
            let mut provider = ring_alone();
            provider.kx_groups = vec![&crate::pq::SECP384R1MLKEM1024];
            provider
        };
        for _ in 0..20 {
            let outcome = handshake(&other_client(&pki, ours()), &other_server(&pki, aws()));
            assert_eq!(outcome.group, rustls::NamedGroup::secp384r1MLKEM1024);
            assert_eq!(outcome.client_flights, 2);
            assert!(outcome.hello > 1665, "{}", outcome.hello);
            let outcome = handshake(&other_client(&pki, aws()), &other_server(&pki, ours()));
            assert_eq!(outcome.group, rustls::NamedGroup::secp384r1MLKEM1024);
            assert_eq!(outcome.client_flights, 2);
        }
    }

    /// A server giong-tls builds takes SecP384r1MLKEM1024 from a client
    /// that sends it, in one round trip; a client giong-tls builds still
    /// sends X25519MLKEM768 first, and names the larger group only in its
    /// list of groups.
    #[cfg(not(feature = "post-quantum"))]
    #[test]
    fn a_client_that_asks_for_p384_with_ml_kem_1024_gets_it() {
        let pki = pki();
        let mut provider = ring_alone();
        provider.kx_groups = vec![
            &crate::pq::SECP384R1MLKEM1024,
            rustls::crypto::ring::kx_group::X25519,
        ];
        let outcome = handshake(&other_client(&pki, provider), &giong_server(&pki));
        assert_eq!(outcome.group, rustls::NamedGroup::secp384r1MLKEM1024);
        assert_eq!(outcome.client_flights, 2);
        // And the other way: a server that has only this group asks a
        // giong client for its share once (HelloRetryRequest), then
        // settles on it.
        let mut provider = ring_alone();
        provider.kx_groups = vec![&crate::pq::SECP384R1MLKEM1024];
        let outcome = handshake(&giong_client(&pki), &other_server(&pki, provider));
        assert_eq!(outcome.group, rustls::NamedGroup::secp384r1MLKEM1024);
        assert_eq!(outcome.client_flights, 3);
    }
}
