//! ML-DSA-65 signing and verification and SHA-256, for giong-gateway's
//! signed receipts. Reached through [`crate::sibling`]: not part of the
//! API, outside the semver promise.

use std::fmt;
use std::ptr;

use ring::digest;
use ring::rand::{SecureRandom, SystemRandom};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{alg_id, PrivateKeyDer, SubjectPublicKeyInfoDer};

use crate::pq::{mldsa, mldsa_sign, wipe};

/// The length of an ML-DSA-65 public key (pkEncode), in bytes.
const PUBLIC_KEY_LEN: usize = 1952;

/// An ML-DSA-65 private key, ready to sign. Its secret is wiped when it is
/// dropped.
pub struct MlDsa65Key(mldsa_sign::SigningKey);

impl MlDsa65Key {
    /// Reads a PKCS#8 private key in PEM form (`-----BEGIN PRIVATE KEY-----`,
    /// as `openssl genpkey -algorithm ML-DSA-65` writes one). Err, with the
    /// reason, when it is not an ML-DSA-65 key this code can use.
    pub fn from_pem(pem: &[u8]) -> Result<MlDsa65Key, String> {
        let der = PrivateKeyDer::from_pem_slice(pem)
            .map_err(|e| format!("no PEM private key in it ({e:?})"))?;
        let PrivateKeyDer::Pkcs8(der) = der else {
            return Err("not a PKCS#8 private key (\"BEGIN PRIVATE KEY\")".into());
        };
        match mldsa_sign::from_pkcs8(der.secret_pkcs8_der()) {
            None => Err("not an ML-DSA private key".into()),
            Some(Err(why)) => Err(why.into()),
            Some(Ok(key)) if ptr::eq(key.params(), &mldsa::ML_DSA_65) => Ok(MlDsa65Key(key)),
            Some(Ok(_)) => Err("an ML-DSA key of another parameter set, not ML-DSA-65".into()),
        }
    }

    /// The public key (pkEncode, 1952 bytes).
    pub fn public_key(&self) -> &[u8] {
        self.0.public_key()
    }

    /// ML-DSA.Sign of `message` with `context`, hedged with 32 fresh
    /// random bytes (FIPS 204, 3.4). `None` when the system gives no random
    /// bytes, or `context` is longer than 255 bytes.
    pub fn sign(&self, message: &[u8], context: &[u8]) -> Option<Vec<u8>> {
        let mut rnd = [0u8; 32];
        SystemRandom::new().fill(&mut rnd).ok()?;
        let signature = self.0.sign(message, context, &rnd);
        wipe(&mut rnd);
        signature
    }
}

impl fmt::Debug for MlDsa65Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MlDsa65Key").finish_non_exhaustive()
    }
}

/// ML-DSA.Verify: whether `signature` signs `message` with `context` under
/// the ML-DSA-65 `public_key` (pkEncode).
pub fn mldsa65_verify(public_key: &[u8], message: &[u8], context: &[u8], signature: &[u8]) -> bool {
    mldsa::verify(&mldsa::ML_DSA_65, public_key, message, context, signature)
}

/// `public_key` (pkEncode) as a PEM SubjectPublicKeyInfo
/// (`-----BEGIN PUBLIC KEY-----`), the form OpenSSL reads.
pub fn mldsa65_spki_pem(public_key: &[u8]) -> String {
    let spki = rustls::sign::public_key_to_spki(&alg_id::ML_DSA_65, public_key);
    let text = base64(spki.as_ref());
    let mut pem = String::from("-----BEGIN PUBLIC KEY-----\n");
    for line in text.as_bytes().chunks(64) {
        pem.push_str(std::str::from_utf8(line).unwrap_or_default());
        pem.push('\n');
    }
    pem.push_str("-----END PUBLIC KEY-----\n");
    pem
}

/// The ML-DSA-65 public key (pkEncode) in a PEM SubjectPublicKeyInfo:
/// `None` when there is none, or it is of another algorithm.
pub fn mldsa65_public_key_from_pem(pem: &[u8]) -> Option<Vec<u8>> {
    let spki = SubjectPublicKeyInfoDer::from_pem_slice(pem).ok()?;
    let spki: &[u8] = spki.as_ref();
    let prefix_len = spki.len().checked_sub(PUBLIC_KEY_LEN)?;
    // The encoding of the algorithm and the lengths before the key are
    // the same for every ML-DSA-65 key.
    let like = rustls::sign::public_key_to_spki(&alg_id::ML_DSA_65, [0; PUBLIC_KEY_LEN]);
    let like: &[u8] = like.as_ref();
    (like.len() == spki.len() && like[..prefix_len] == spki[..prefix_len])
        .then(|| spki[prefix_len..].to_vec())
}

/// SHA-256, from *ring* (with the processor's SHA instructions where it
/// has them).
pub struct Sha256(digest::Context);

impl Sha256 {
    /// A hash of nothing yet.
    pub fn new() -> Sha256 {
        Sha256(digest::Context::new(&digest::SHA256))
    }

    /// Adds `data`.
    pub fn update(&mut self, data: &[u8]) {
        self.0.update(data);
    }

    /// The hash of all that was added.
    pub fn finish(self) -> [u8; 32] {
        let mut out = [0; 32];
        out.copy_from_slice(self.0.finish().as_ref());
        out
    }

    /// The hash of `data`.
    pub fn digest(data: &[u8]) -> [u8; 32] {
        let mut h = Sha256::new();
        h.update(data);
        h.finish()
    }
}

impl Default for Sha256 {
    fn default() -> Sha256 {
        Sha256::new()
    }
}

impl fmt::Debug for Sha256 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sha256").finish_non_exhaustive()
    }
}

/// Standard base64 with padding (RFC 4648, 4).
pub(crate) fn base64(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for group in data.chunks(3) {
        let n = group
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, &b)| n | u32::from(b) << (16 - 8 * i));
        for i in 0..4 {
            if i <= group.len() {
                out.push(char::from(ALPHABET[(n >> (18 - 6 * i)) as usize & 63]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_the_rfc_examples() {
        // RFC 4648, 10.
        for (plain, coded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(plain.as_bytes()), coded);
        }
    }

    #[test]
    fn sha256_of_abc() {
        let hex: String = Sha256::digest(b"abc")
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(
            hex,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn a_receipt_key_signs_and_its_public_key_round_trips_through_pem() {
        let (public, secret) = mldsa_sign::generate(&mldsa::ML_DSA_65, &[7; 32]);
        let key =
            MlDsa65Key(mldsa_sign::SigningKey::from_expanded(&mldsa::ML_DSA_65, &secret).unwrap());
        assert_eq!(key.public_key(), &public[..]);
        let signature = key.sign(b"root", b"giong-gateway").unwrap();
        assert!(mldsa65_verify(
            &public,
            b"root",
            b"giong-gateway",
            &signature
        ));
        assert!(!mldsa65_verify(
            &public,
            b"root!",
            b"giong-gateway",
            &signature
        ));
        assert!(!mldsa65_verify(&public, b"root", b"other", &signature));
        let pem = mldsa65_spki_pem(&public);
        assert!(pem.starts_with("-----BEGIN PUBLIC KEY-----\n"));
        assert_eq!(mldsa65_public_key_from_pem(pem.as_bytes()).unwrap(), public);
        assert!(mldsa65_public_key_from_pem(b"no key here").is_none());
    }

    #[test]
    fn only_an_ml_dsa_65_private_key_is_taken() {
        // OpenSSL 3.5's keys (tests/data/mldsa/README.md): client.key is
        // ML-DSA-65, server.key ML-DSA-44.
        let key = MlDsa65Key::from_pem(include_bytes!("../tests/data/mldsa/client.key")).unwrap();
        let signature = key.sign(b"root", b"").unwrap();
        assert!(mldsa65_verify(key.public_key(), b"root", b"", &signature));
        let other = MlDsa65Key::from_pem(include_bytes!("../tests/data/mldsa/server.key"));
        assert!(other.unwrap_err().contains("ML-DSA-65"));
        assert!(MlDsa65Key::from_pem(b"nothing").is_err());
    }
}
