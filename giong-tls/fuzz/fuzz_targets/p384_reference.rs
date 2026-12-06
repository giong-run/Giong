//! giong-tls' ECDSA P-384 verification (src/pq/p384.rs) against *ring*'s,
//! which it replaced: a signature RustCrypto's `p384` makes (from a key
//! and a message taken from the input, deterministically) verifies with
//! both; the same signature, key or digest with bytes of the input laid
//! over it gets the same answer from both; and so do a key and a signature
//! made of the input itself, which fuzzes the parsing of points and DER.
//! Every input goes through both of our codes: the one with BMI2 and ADX,
//! and the one for any processor.
#![no_main]

use giong_tls::fuzzing::p384_verify as ours;
use libfuzzer_sys::fuzz_target;
use p384::ecdsa::signature::hazmat::PrehashSigner;
use p384::ecdsa::{Signature, SigningKey};
use ring::signature::{UnparsedPublicKey, ECDSA_P384_SHA384_ASN1};

fuzz_target!(|data: &[u8]| {
    compare(data);
    ours::portable(|| compare(data));
});

/// Our answer and *ring*'s for a SHA-384 signature of `message`: *ring*
/// hashes the message itself, so this target uses SHA-384 only (src/pq's
/// tests run Wycheproof's SHA-256 cases).
fn agree(key: &[u8], message: &[u8], signature: &[u8]) -> bool {
    let digest = ring::digest::digest(&ring::digest::SHA384, message);
    let mine = ours::verify(key, digest.as_ref(), signature);
    let theirs = UnparsedPublicKey::new(&ECDSA_P384_SHA384_ASN1, key)
        .verify(message, signature)
        .is_ok();
    assert_eq!(
        mine, theirs,
        "key {key:02x?} message {message:02x?} signature {signature:02x?}"
    );
    mine
}

fn compare(data: &[u8]) {
    // A byte that picks the case, 48 bytes of private key, then the
    // message (or the raw key and signature).
    let Some((&case, rest)) = data.split_first() else {
        return;
    };
    if case % 4 == 3 {
        // Key and signature from the input: 97 bytes of key, the rest.
        if rest.len() >= 97 {
            let (key, signature) = rest.split_at(97);
            agree(key, b"giong", signature);
        }
        return;
    }
    if rest.len() < 48 {
        return;
    }
    let (secret, message) = rest.split_at(48);
    let Ok(signing) = SigningKey::from_slice(secret) else {
        return;
    };
    let key = signing.verifying_key().to_encoded_point(false);
    let key = key.as_bytes();
    let digest = ring::digest::digest(&ring::digest::SHA384, message);
    let signature: Signature = signing.sign_prehash(digest.as_ref()).unwrap();
    let der = signature.to_der();
    let der = der.as_bytes();
    assert!(agree(key, message, der), "a valid signature was refused");

    // Lay the message's bytes over the signature (case 0), the key
    // (case 1), or change the message (case 2).
    let over = |target: &mut Vec<u8>| {
        for (i, b) in message.iter().enumerate().take(8) {
            let at = usize::from(*b) % target.len();
            target[at] ^= (i as u8).wrapping_add(1);
        }
    };
    match case % 4 {
        0 => {
            let mut changed = der.to_vec();
            over(&mut changed);
            agree(key, message, &changed);
        }
        1 => {
            let mut changed = key.to_vec();
            over(&mut changed);
            agree(&changed, message, der);
        }
        _ => {
            let mut changed = message.to_vec();
            changed.push(case);
            agree(key, &changed, der);
        }
    }
}
