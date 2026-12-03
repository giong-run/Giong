//! X25519MLKEM768 (RFC 10024): the key exchange of TLS 1.3 that stays
//! secret from an attacker with a quantum computer, as long as either
//! X25519 or ML-KEM-768 holds. X25519 is *ring*'s; ML-KEM-768 is
//! [`mlkem`], since *ring* has none.
//!
//! A connection recorded today and decrypted once such a computer exists
//! is protected by its key exchange alone, so this group is offered first.
//! A peer that does not know it gets plain X25519 with no extra round
//! trip: a client sends both key shares.
//!
//! giong-tls and giong-quic each keep an identical copy of the files in
//! `src/pq`; a change to one goes to both.

use std::ptr;
use std::sync::atomic::{compiler_fence, Ordering};

use ring::agreement::{agree_ephemeral, EphemeralPrivateKey, PublicKey, UnparsedPublicKey, X25519};
use ring::rand::{SecureRandom, SystemRandom};
use rustls::crypto::{
    ActiveKeyExchange, CompletedKeyExchange, CryptoProvider, SharedSecret, SupportedKxGroup,
};
use rustls::{Error, NamedGroup, PeerMisbehaved, ProtocolVersion};

pub(crate) mod mlkem;
pub(crate) mod sha3;

/// The bytes of an X25519 public key, and of its shared secret.
const X25519_LEN: usize = 32;
/// A client's key share: the ML-KEM encapsulation key, then the X25519
/// public key (RFC 10024, section 4.1; ML-KEM comes first in this group).
pub(crate) const CLIENT_SHARE: usize = mlkem::ENCAPS_KEY + X25519_LEN;
/// A server's key share: the ML-KEM ciphertext, then the X25519 public key.
pub(crate) const SERVER_SHARE: usize = mlkem::CIPHERTEXT + X25519_LEN;

/// An integer type: any bytes, zeros included, are a value of it.
pub(crate) trait Plain: Copy {}
impl Plain for u8 {}
impl Plain for u16 {}
impl Plain for u64 {}

/// Overwrites a secret with zeros. The writes are volatile and followed by
/// a compiler fence, so the compiler cannot drop them as dead stores to
/// memory about to be freed.
pub(crate) fn wipe<T: Plain>(secret: &mut [T]) {
    for item in secret.iter_mut() {
        // SAFETY: a valid, aligned reference, and zeros are a `T`.
        unsafe { ptr::write_volatile(item, std::mem::zeroed()) };
    }
    compiler_fence(Ordering::SeqCst);
}

/// `provider` with X25519MLKEM768 ahead of its other key exchange groups,
/// on the client and the server.
///
/// The environment variable `GIONG_TLS_KX=classical` (read once per
/// process) leaves the provider as it is, for a network path that drops a
/// ClientHello of two packets: the key share is 1,216 bytes.
pub(crate) fn offered_first(mut provider: CryptoProvider) -> CryptoProvider {
    static CLASSICAL: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let classical = *CLASSICAL
        .get_or_init(|| std::env::var_os("GIONG_TLS_KX").is_some_and(|v| v == "classical"));
    if !classical {
        provider.kx_groups.insert(0, &X25519MLKEM768);
    }
    provider
}

/// X25519MLKEM768 on *ring*'s X25519 and this crate's ML-KEM-768.
#[derive(Debug)]
pub(crate) struct Hybrid;

pub(crate) static X25519MLKEM768: Hybrid = Hybrid;

fn random<const N: usize>() -> Result<[u8; N], Error> {
    let mut bytes = [0; N];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| Error::FailedToGetRandomBytes)?;
    Ok(bytes)
}

fn x25519_key() -> Result<(EphemeralPrivateKey, PublicKey), Error> {
    let key = EphemeralPrivateKey::generate(&X25519, &SystemRandom::new())
        .map_err(|_| Error::FailedToGetRandomBytes)?;
    let public = key
        .compute_public_key()
        .map_err(|_| Error::FailedToGetRandomBytes)?;
    Ok((key, public))
}

/// The X25519 secret shared with `peer`; refused when it is all zeros (a
/// point of small order), as RFC 7748 asks.
fn x25519_agree(key: EphemeralPrivateKey, peer: &[u8]) -> Result<[u8; X25519_LEN], Error> {
    agree_ephemeral(key, &UnparsedPublicKey::new(&X25519, peer), |secret| {
        <[u8; X25519_LEN]>::try_from(secret).ok()
    })
    .ok()
    .flatten()
    .ok_or_else(invalid_share)
}

fn invalid_share() -> Error {
    PeerMisbehaved::InvalidKeyShare.into()
}

/// The secret of the group: ML-KEM's, then X25519's (RFC 10024, 4.1).
fn joined(mut mlkem: [u8; mlkem::SHARED], mut x25519: [u8; X25519_LEN]) -> SharedSecret {
    let mut both = [0u8; mlkem::SHARED + X25519_LEN];
    both[..mlkem::SHARED].copy_from_slice(&mlkem);
    both[mlkem::SHARED..].copy_from_slice(&x25519);
    let secret = SharedSecret::from(&both[..]);
    wipe(&mut both);
    wipe(&mut mlkem);
    wipe(&mut x25519);
    secret
}

impl SupportedKxGroup for Hybrid {
    /// The client's side: a key pair of each kind.
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, Error> {
        let (x25519, x25519_public) = x25519_key()?;
        let mlkem = mlkem::DecapsKey::generate(random()?);
        let mut share = [0u8; CLIENT_SHARE];
        share[..mlkem::ENCAPS_KEY].copy_from_slice(mlkem.encaps_key());
        share[mlkem::ENCAPS_KEY..].copy_from_slice(x25519_public.as_ref());
        Ok(Box::new(Active {
            x25519,
            mlkem,
            share,
        }))
    }

    /// The server's side, in one step: encapsulate to the client's ML-KEM
    /// key, and X25519 with its public key.
    fn start_and_complete(&self, peer: &[u8]) -> Result<CompletedKeyExchange, Error> {
        if peer.len() != CLIENT_SHARE {
            return Err(invalid_share());
        }
        let (encaps_key, peer_x25519) = peer.split_at(mlkem::ENCAPS_KEY);
        let (ciphertext, mlkem_secret) =
            mlkem::encapsulate(encaps_key, random()?).ok_or_else(invalid_share)?;
        let (x25519, x25519_public) = x25519_key()?;
        let x25519_secret = x25519_agree(x25519, peer_x25519)?;
        let mut share = Vec::with_capacity(SERVER_SHARE);
        share.extend_from_slice(&ciphertext);
        share.extend_from_slice(x25519_public.as_ref());
        Ok(CompletedKeyExchange {
            group: self.name(),
            pub_key: share,
            secret: joined(mlkem_secret, x25519_secret),
        })
    }

    fn name(&self) -> NamedGroup {
        NamedGroup::X25519MLKEM768
    }

    /// TLS 1.3 only: the group is not defined for TLS 1.2.
    fn usable_for_version(&self, version: ProtocolVersion) -> bool {
        version == ProtocolVersion::TLSv1_3
    }
}

/// A client's half-done exchange: both private keys, until the server
/// answers.
struct Active {
    x25519: EphemeralPrivateKey,
    mlkem: Box<mlkem::DecapsKey>,
    share: [u8; CLIENT_SHARE],
}

impl ActiveKeyExchange for Active {
    fn complete(self: Box<Self>, peer: &[u8]) -> Result<SharedSecret, Error> {
        if peer.len() != SERVER_SHARE {
            return Err(invalid_share());
        }
        let (ciphertext, peer_x25519) = peer.split_at(mlkem::CIPHERTEXT);
        let ciphertext = ciphertext.try_into().map_err(|_| invalid_share())?;
        let mlkem_secret = self.mlkem.decapsulate(ciphertext);
        let x25519_secret = x25519_agree(self.x25519, peer_x25519)?;
        Ok(joined(mlkem_secret, x25519_secret))
    }

    /// The X25519 half is also sent as a key share of its own, so a server
    /// without this group answers at once instead of asking again.
    fn hybrid_component(&self) -> Option<(NamedGroup, &[u8])> {
        Some((NamedGroup::X25519, &self.share[mlkem::ENCAPS_KEY..]))
    }

    fn complete_hybrid_component(self: Box<Self>, peer: &[u8]) -> Result<SharedSecret, Error> {
        let mut secret = x25519_agree(self.x25519, peer)?;
        let shared = SharedSecret::from(&secret[..]);
        wipe(&mut secret);
        Ok(shared)
    }

    fn pub_key(&self) -> &[u8] {
        &self.share
    }

    fn group(&self) -> NamedGroup {
        NamedGroup::X25519MLKEM768
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Client share, server share and secret have the sizes of RFC 10024,
    /// and both sides arrive at the same secret.
    #[test]
    fn both_sides_agree_with_the_sizes_of_the_rfc() {
        let client = X25519MLKEM768.start().unwrap();
        assert_eq!(client.group(), NamedGroup::X25519MLKEM768);
        assert_eq!(client.pub_key().len(), 1216);
        let (group, x25519) = client.hybrid_component().unwrap();
        assert_eq!(group, NamedGroup::X25519);
        assert_eq!(x25519, &client.pub_key()[1184..]);

        let server = X25519MLKEM768.start_and_complete(client.pub_key()).unwrap();
        assert_eq!(server.group, NamedGroup::X25519MLKEM768);
        assert_eq!(server.pub_key.len(), 1120);
        let secret = client.complete(&server.pub_key).unwrap();
        assert_eq!(secret.secret_bytes().len(), 64);
        assert_eq!(secret.secret_bytes(), server.secret.secret_bytes());

        // Another exchange gives another secret.
        let again = X25519MLKEM768.start().unwrap();
        let other = X25519MLKEM768.start_and_complete(again.pub_key()).unwrap();
        assert_ne!(other.secret.secret_bytes(), server.secret.secret_bytes());
    }

    /// A server without the group answers the X25519 share alone, and the
    /// client completes with it.
    #[test]
    fn the_x25519_share_alone_completes_a_classical_exchange() {
        let client = X25519MLKEM768.start().unwrap();
        let (_, share) = client.hybrid_component().unwrap();
        let (key, public) = x25519_key().unwrap();
        let server = x25519_agree(key, share).unwrap();
        let secret = client.complete_hybrid_component(public.as_ref()).unwrap();
        assert_eq!(secret.secret_bytes(), server);
    }

    fn refused<T>(result: Result<T, Error>) -> bool {
        matches!(
            result,
            Err(Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare))
        )
    }

    #[test]
    fn key_shares_that_are_not_key_shares_are_refused() {
        let client = X25519MLKEM768.start().unwrap();
        let good = client.pub_key().to_vec();
        // The wrong length, either way.
        for len in [0, 32, 1184, 1215, 1217, 4096] {
            let mut share = good.clone();
            share.resize(len, 0);
            assert!(refused(X25519MLKEM768.start_and_complete(&share)), "{len}");
        }
        // An ML-KEM coefficient that is not below q.
        let mut share = good.clone();
        share[0] = 0xff;
        share[1] |= 0x0f;
        assert!(refused(X25519MLKEM768.start_and_complete(&share)));
        // An X25519 point of small order: the shared secret would be zeros.
        let mut share = good.clone();
        share[1184..].fill(0);
        assert!(refused(X25519MLKEM768.start_and_complete(&share)));

        // The same from a server.
        let server = X25519MLKEM768.start_and_complete(&good).unwrap().pub_key;
        for len in [0, 32, 1088, 1119, 1121, 1216] {
            let mut share = server.clone();
            share.resize(len, 0);
            let client = X25519MLKEM768.start().unwrap();
            assert!(refused(client.complete(&share)), "{len}");
        }
        let mut share = server.clone();
        share[1088..].fill(0);
        assert!(refused(X25519MLKEM768.start().unwrap().complete(&share)));
        let fresh = X25519MLKEM768.start().unwrap();
        assert!(refused(fresh.complete_hybrid_component(&[0; 32])));
        let fresh = X25519MLKEM768.start().unwrap();
        assert!(refused(fresh.complete_hybrid_component(&[1; 31])));
    }

    /// A server's ML-KEM ciphertext changed on the way gives the client
    /// another secret, never an error that says which half failed.
    #[test]
    fn a_changed_ciphertext_gives_another_secret() {
        let client = X25519MLKEM768.start().unwrap();
        let mut server = X25519MLKEM768.start_and_complete(client.pub_key()).unwrap();
        server.pub_key[100] ^= 1;
        let secret = client.complete(&server.pub_key).unwrap();
        assert_ne!(secret.secret_bytes(), server.secret.secret_bytes());
        // The X25519 half is untouched: only the ML-KEM half differs.
        assert_eq!(
            secret.secret_bytes()[32..],
            server.secret.secret_bytes()[32..]
        );
    }

    #[test]
    fn the_group_is_for_tls_1_3_only() {
        assert!(X25519MLKEM768.usable_for_version(ProtocolVersion::TLSv1_3));
        assert!(!X25519MLKEM768.usable_for_version(ProtocolVersion::TLSv1_2));
        assert!(X25519MLKEM768.ffdhe_group().is_none());
    }

    /// giong-tls and giong-quic keep identical copies of these files.
    #[test]
    fn the_copies_in_giong_tls_and_giong_quic_are_the_same() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        for file in ["mod.rs", "mlkem.rs", "sha3.rs"] {
            let copies: Vec<String> = ["giong-tls", "giong-quic"]
                .iter()
                .filter_map(|c| {
                    std::fs::read_to_string(root.join(c).join("src/pq").join(file)).ok()
                })
                .collect();
            if copies.len() < 2 {
                return; // a published crate, or a test binary run without the source tree
            }
            assert!(
                copies[0] == copies[1],
                "src/pq/{file} differs between giong-tls and giong-quic"
            );
        }
    }

    #[test]
    fn wiping_leaves_zeros() {
        let mut bytes = [7u8; 40];
        wipe(&mut bytes);
        assert_eq!(bytes, [0; 40]);
        let mut words = [u64::MAX; 5];
        wipe(&mut words);
        assert_eq!(words, [0; 5]);
    }
}
